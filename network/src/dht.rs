use std::net::{Ipv4Addr, SocketAddrV4};
use std::time::{Duration, Instant};

use ring::digest::{SHA1_FOR_LEGACY_USE_ONLY, digest};

use crate::key::{self, Bytes};
use crate::players::{NETWORK_LIMIT, NETWORKS};

pub const BOOTSTRAP: [&str; 3] = [
    "router.bittorrent.com:6881",
    "dht.transmissionbt.com:6881",
    "dht.libtorrent.org:25401",
];

const ALPHA: usize = 8;
const FLIGHT: usize = ALPHA * NETWORK_LIMIT;
const CLOSEST: usize = 8;
pub const ENOUGH: usize = CLOSEST / 2;
const CANDIDATES: usize = 128;
const KNOWN: usize = 32;
const NEAREST: usize = 2 * NETWORKS * NETWORK_LIMIT;
const NEAREST_LIFE: Duration = Duration::from_secs(5 * 60);

type Nodes = Vec<(SocketAddrV4, [u8; 20])>;
const REQUEST: Duration = Duration::from_secs(1);
const LATE: Duration = Duration::from_millis(500);
const DEADLINE: Duration = Duration::from_secs(20);
const STORE: Duration = Duration::from_secs(3);
const VALUE_LIMIT: usize = 1000;
const DEPTH: usize = 4;
const NODE: usize = 26;
const SEEN: usize = 16;
const STALE: Duration = Duration::from_secs(60);
const QUIET: Duration = Duration::from_secs(5 * 60);

#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub key: [u8; 32],
    pub seq: i64,
    pub value: Vec<u8>,
    pub signature: [u8; 64],
}

impl Item {
    pub fn signable(seq: i64, value: &[u8]) -> Vec<u8> {
        let mut signable = format!("3:seqi{seq}e1:v{}:", value.len()).into_bytes();
        signable.extend_from_slice(value);
        signable
    }

    fn valid(&self) -> bool {
        let signable = Self::signable(self.seq, &self.value);
        self.value.len() <= VALUE_LIMIT
            && key::verify(&Bytes(self.key), &signable, &Bytes(self.signature))
    }
}

#[derive(Debug, PartialEq)]
pub enum Done {
    Got([u8; 32], Option<Item>),
    Put([u8; 32], usize, Option<i64>),
}

enum State {
    Fresh,
    Asked(u32, Instant, u64),
    Answered(Vec<u8>),
    Storing(u32),
    Stored,
    Failed,
}

struct Candidate {
    address: SocketAddrV4,
    id: Option<[u8; 20]>,
    state: State,
}

impl Candidate {
    fn late(&self, now: Instant) -> bool {
        matches!(self.state, State::Asked(_, at, _) if now >= at + LATE)
    }
}

struct Query {
    key: [u8; 32],
    target: [u8; 20],
    store: Option<Item>,
    told: Option<i64>,
    found: Option<Item>,
    candidates: Vec<Candidate>,
    deadline: Option<Instant>,
    storing: Option<Instant>,
    narrow: bool,
}

pub struct Dht {
    id: [u8; 20],
    boot: Vec<SocketAddrV4>,
    known: Nodes,
    seen: Vec<Vote>,
    chosen: Option<SocketAddrV4>,
    queries: Vec<Query>,
    nearest: Vec<([u8; 32], Instant, Nodes)>,
    secret: [u8; 32],
    counter: u64,
    answers: u64,
    asking: Option<Instant>,
}

enum Value<'a> {
    Int(i64),
    Bytes(&'a [u8]),
    List,
    Dict(Vec<(&'a [u8], Value<'a>)>),
}

impl<'a> Value<'a> {
    fn get(&self, name: &[u8]) -> Option<&Value<'a>> {
        match self {
            Value::Dict(pairs) => pairs.iter().find(|(key, _)| *key == name).map(|(_, v)| v),
            _ => None,
        }
    }

    fn bytes(&self) -> Option<&'a [u8]> {
        match self {
            Value::Bytes(bytes) => Some(bytes),
            _ => None,
        }
    }

    fn int(&self) -> Option<i64> {
        match self {
            Value::Int(number) => Some(*number),
            _ => None,
        }
    }
}

fn decode(mut bytes: &[u8]) -> Option<Value<'_>> {
    let value = value(&mut bytes, DEPTH)?;
    bytes.is_empty().then_some(value)
}

fn number<T: std::str::FromStr>(digits: &[u8]) -> Option<T> {
    std::str::from_utf8(digits).ok()?.parse().ok()
}

fn value<'a>(rest: &mut &'a [u8], depth: usize) -> Option<Value<'a>> {
    let (&first, tail) = rest.split_first()?;
    match first {
        b'i' => {
            let end = tail.iter().position(|&byte| byte == b'e')?;
            *rest = &tail[end + 1..];
            Some(Value::Int(number(&tail[..end])?))
        }
        b'l' | b'd' if depth > 0 => {
            *rest = tail;
            let mut pairs = Vec::new();
            while *rest.first()? != b'e' {
                let item = value(rest, depth - 1)?;
                if first == b'd' {
                    pairs.push((item.bytes()?, value(rest, depth - 1)?));
                }
            }
            *rest = &rest[1..];
            Some(match first {
                b'l' => Value::List,
                _ => Value::Dict(pairs),
            })
        }
        b'0'..=b'9' => {
            let colon = rest.iter().position(|&byte| byte == b':')?;
            let length: usize = number(&rest[..colon])?;
            let end = (colon + 1).checked_add(length)?;
            let bytes = rest.get(colon + 1..end)?;
            *rest = &rest[end..];
            Some(Value::Bytes(bytes))
        }
        _ => None,
    }
}

fn string(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(format!("{}:", bytes.len()).as_bytes());
    out.extend_from_slice(bytes);
}

fn query(method: &[u8], arguments: &[u8], transaction: u32) -> Vec<u8> {
    let mut out = b"d1:ad".to_vec();
    out.extend_from_slice(arguments);
    out.extend_from_slice(b"e1:q");
    string(&mut out, method);
    out.extend_from_slice(b"2:roi1e1:t");
    string(&mut out, &transaction.to_be_bytes());
    out.extend_from_slice(b"1:y1:qe");
    out
}

fn get(id: &[u8; 20], target: &[u8; 20], transaction: u32) -> Vec<u8> {
    let mut arguments = Vec::new();
    for (name, field) in [(&b"id"[..], &id[..]), (b"target", target)] {
        string(&mut arguments, name);
        string(&mut arguments, field);
    }
    query(b"get", &arguments, transaction)
}

fn put(id: &[u8; 20], item: &Item, token: &[u8], transaction: u32) -> Vec<u8> {
    let mut arguments = Vec::new();
    for (name, field) in [(&b"id"[..], &id[..]), (b"k", &item.key)] {
        string(&mut arguments, name);
        string(&mut arguments, field);
    }
    string(&mut arguments, b"seq");
    arguments.extend_from_slice(format!("i{}e", item.seq).as_bytes());
    for (name, field) in [
        (&b"sig"[..], &item.signature[..]),
        (b"token", token),
        (b"v", &item.value),
    ] {
        string(&mut arguments, name);
        string(&mut arguments, field);
    }
    query(b"put", &arguments, transaction)
}

type Vote = (Ipv4Addr, SocketAddrV4, Instant);

fn plurality<T: Copy + PartialEq>(
    seen: &[Vote],
    part: impl Fn(&SocketAddrV4) -> T,
    chosen: Option<T>,
) -> Option<T> {
    let seen: Vec<T> = seen.iter().map(|(_, seen, _)| part(seen)).collect();
    let votes = |part: &T| seen.iter().filter(|seen| *seen == part).count();
    let top = seen.iter().max_by_key(|seen| votes(seen))?;
    let count = votes(top);
    let rival = seen.iter().filter(|seen| *seen != top);
    let second = rival.map(votes).max().unwrap_or(0);
    if count < 2 || count * 3 <= seen.len() {
        return None;
    }
    match count > second {
        true => Some(*top),
        false => chosen.filter(|chosen| votes(chosen) == count),
    }
}

fn draw(secret: &[u8; 32], counter: &mut u64) -> u32 {
    *counter += 1;
    u32::from_be_bytes(key::derive(secret, &counter.to_be_bytes()))
}

fn target(key: &[u8; 32]) -> [u8; 20] {
    let hash = digest(&SHA1_FOR_LEGACY_USE_ONLY, key);
    std::array::from_fn(|index| hash.as_ref()[index])
}

fn distance(id: &Option<[u8; 20]>, target: &[u8; 20]) -> Option<[u8; 20]> {
    id.map(|id| std::array::from_fn(|index| id[index] ^ target[index]))
}

fn public(address: &SocketAddrV4) -> bool {
    let ip = address.ip();
    let unusable = ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_multicast();
    address.port() != 0 && !unusable
}

fn compact(bytes: &[u8]) -> Option<SocketAddrV4> {
    let bytes: [u8; 6] = bytes.try_into().ok()?;
    let address = SocketAddrV4::new(
        [bytes[0], bytes[1], bytes[2], bytes[3]].into(),
        u16::from_be_bytes([bytes[4], bytes[5]]),
    );
    public(&address).then_some(address)
}

struct Reply<'a> {
    transaction: u32,
    failed: bool,
    seen: Option<SocketAddrV4>,
    id: Option<[u8; 20]>,
    nodes: Vec<([u8; 20], SocketAddrV4)>,
    token: Option<&'a [u8]>,
    item: Option<Item>,
}

fn reply(bytes: &[u8]) -> Option<Reply<'_>> {
    let message = decode(bytes)?;
    let transaction = u32::from_be_bytes(message.get(b"t")?.bytes()?.try_into().ok()?);
    let kind = message.get(b"y")?.bytes()?;
    let seen = message.get(b"ip").and_then(Value::bytes).and_then(compact);
    if kind == b"e" {
        return Some(Reply {
            transaction,
            failed: true,
            seen,
            id: None,
            nodes: Vec::new(),
            token: None,
            item: None,
        });
    }
    let body = (kind == b"r").then(|| message.get(b"r")).flatten()?;
    let field = |name: &[u8]| body.get(name).and_then(Value::bytes);
    let (nodes, _) = field(b"nodes").unwrap_or_default().as_chunks::<NODE>();
    let node = |chunk: &[u8; NODE]| Some((chunk[..20].try_into().ok()?, compact(&chunk[20..])?));
    let item = (|| {
        Some(Item {
            key: field(b"k")?.try_into().ok()?,
            seq: body.get(b"seq")?.int()?,
            value: field(b"v")?.to_vec(),
            signature: field(b"sig")?.try_into().ok()?,
        })
    })();
    Some(Reply {
        transaction,
        failed: false,
        seen,
        id: field(b"id").and_then(|id| id.try_into().ok()),
        nodes: nodes.iter().filter_map(node).take(CLOSEST).collect(),
        token: field(b"token"),
        item,
    })
}

impl Query {
    fn sort(&mut self) {
        let target = self.target;
        self.candidates
            .sort_by_key(|candidate| (candidate.id.is_none(), distance(&candidate.id, &target)));
    }

    fn closest(&mut self, now: Instant) -> impl Iterator<Item = &mut Candidate> {
        let live = move |candidate: &&mut Candidate| {
            !matches!(candidate.state, State::Failed) && !candidate.late(now)
        };
        self.candidates.iter_mut().filter(live).take(CLOSEST)
    }

    fn trim(&mut self) {
        let spare = |candidate: &Candidate| matches!(candidate.state, State::Fresh | State::Failed);
        while self.candidates.len() > CANDIDATES {
            let Some(index) = self.candidates.iter().rposition(spare) else {
                break;
            };
            self.candidates.remove(index);
        }
    }

    fn settled(&mut self, now: Instant) -> bool {
        let pending =
            |candidate: &mut Candidate| matches!(candidate.state, State::Fresh | State::Asked(..));
        let late = self.candidates.iter().any(|candidate| candidate.late(now));
        let short = self.closest(now).count() < CLOSEST;
        !self.closest(now).any(pending) && !(late && short)
    }
}

impl Dht {
    pub fn new(id: [u8; 20], secret: [u8; 32]) -> Self {
        Self {
            id,
            boot: Vec::new(),
            known: Vec::new(),
            seen: Vec::new(),
            chosen: None,
            queries: Vec::new(),
            nearest: Vec::new(),
            secret,
            counter: 0,
            answers: 0,
            asking: None,
        }
    }

    pub fn boot(&mut self, addresses: Vec<SocketAddrV4>) {
        self.boot = addresses;
    }

    pub fn ready(&self) -> bool {
        !self.boot.is_empty() || !self.known.is_empty()
    }

    pub fn quiet(&self, now: Instant) -> bool {
        let long = |since: Instant| now.duration_since(since) >= QUIET;
        self.known.is_empty() || self.asking.is_some_and(long)
    }

    pub fn answers(&self) -> u64 {
        self.answers
    }

    pub fn reflexive(&self) -> Option<SocketAddrV4> {
        self.chosen
    }

    pub fn outside(&self) -> Option<Ipv4Addr> {
        plurality(&self.seen, |seen| *seen.ip(), None)
    }

    pub fn get(&mut self, key: [u8; 32], now: Instant) {
        self.follow(key, None, now);
    }

    pub fn follow(&mut self, key: [u8; 32], told: Option<i64>, now: Instant) -> bool {
        let running = |query: &Query| query.key == key && query.store.is_none();
        let begins = !self.queries.iter().any(running);
        if begins {
            self.start(key, None, told, now);
        }
        begins
    }

    pub fn forget(&mut self, key: &[u8; 32]) {
        self.queries.retain(|query| query.key != *key);
    }

    #[cfg(test)]
    pub(crate) fn drain(&mut self) -> Vec<([u8; 32], Option<Item>)> {
        let queries = self.queries.drain(..);
        queries.map(|query| (query.key, query.store)).collect()
    }

    #[cfg(test)]
    pub(crate) fn wants(&self, key: &[u8; 32]) -> bool {
        self.queries.iter().any(|query| query.key == *key)
    }

    pub fn put(&mut self, item: Item, now: Instant) {
        self.queries
            .retain(|query| query.key != item.key || query.store.is_none());
        self.start(item.key, Some(item), None, now);
    }

    fn start(&mut self, key: [u8; 32], store: Option<Item>, told: Option<i64>, now: Instant) {
        let fresh = |(held, at, _): &&([u8; 32], Instant, _)| {
            *held == key && now.duration_since(*at) < NEAREST_LIFE
        };
        let nearest = self.nearest.iter().find(fresh).map(|(_, _, nodes)| nodes);
        let mut query = Query {
            key,
            target: target(&key),
            store,
            told,
            found: None,
            candidates: Vec::new(),
            deadline: None,
            storing: None,
            narrow: nearest.is_some(),
        };
        let known = match nearest {
            Some(nearest) => nearest.iter(),
            None => self.known.iter(),
        };
        let known = known.map(|(address, id)| (*address, Some(*id)));
        let boot = self.boot.iter().filter(|_| !query.narrow);
        let boot = boot.map(|address| (*address, None));
        for (address, id) in known.chain(boot) {
            let listed = |candidate: &Candidate| candidate.address.ip() == address.ip();
            if !query.candidates.iter().any(listed) {
                query.candidates.push(Candidate {
                    address,
                    id,
                    state: State::Fresh,
                });
            }
        }
        query.sort();
        self.queries.push(query);
    }

    #[cfg(test)]
    pub(crate) fn heard_from(&mut self, address: SocketAddrV4, id: [u8; 20]) {
        self.answers += 1;
        self.remember(address, id);
    }

    fn remember(&mut self, address: SocketAddrV4, id: [u8; 20]) {
        self.known.retain(|(known, _)| known.ip() != address.ip());
        self.known.insert(0, (address, id));
        self.known.truncate(KNOWN);
    }

    pub fn datagram(&mut self, from: SocketAddrV4, bytes: &[u8], now: Instant) -> bool {
        let Some(reply) = reply(bytes) else {
            return false;
        };
        let waiting = |candidate: &Candidate| {
            candidate.address == from
                && matches!(candidate.state, State::Asked(transaction, ..) | State::Storing(transaction)
                    if transaction == reply.transaction)
        };
        let mut matched = None;
        for (index, query) in self.queries.iter().enumerate() {
            if let Some(position) = query.candidates.iter().position(waiting) {
                matched = Some((index, position));
                break;
            }
        }
        let Some((index, position)) = matched else {
            return false;
        };
        self.answers += 1;
        self.asking = None;
        let query = &mut self.queries[index];
        let candidate = &mut query.candidates[position];
        if candidate.id.is_some_and(|id| reply.id != Some(id)) {
            candidate.state = State::Failed;
            return true;
        }
        if let Some(seen) = reply.seen {
            let voter = *from.ip();
            self.seen.retain(|(other, ..)| *other != voter);
            self.seen.push((voter, seen, now));
            let excess = self.seen.len().saturating_sub(SEEN);
            self.seen.drain(..excess);
            let recent = |address: &SocketAddrV4| {
                let fresh =
                    |(_, vote, at): &Vote| vote == address && now.duration_since(*at) < STALE;
                self.seen.iter().any(fresh)
            };
            let current: Vec<_> = self
                .seen
                .iter()
                .copied()
                .filter(|(_, vote, _)| recent(vote))
                .collect();
            let whole = |seen: &SocketAddrV4| *seen;
            let agreed = plurality(&current, whole, self.chosen).is_some()
                || plurality(&current, |seen| *seen.ip(), None).is_some();
            if agreed {
                self.seen = current;
            }
            self.chosen = plurality(&self.seen, whole, self.chosen);
        }
        let query = &mut self.queries[index];
        let candidate = &mut query.candidates[position];
        let asked = matches!(candidate.state, State::Asked(..));
        candidate.state = match (&candidate.state, reply.failed) {
            (_, true) => State::Failed,
            (State::Storing(_), false) => State::Stored,
            _ => State::Answered(reply.token.unwrap_or_default().to_vec()),
        };
        if reply.failed {
            return true;
        }
        if candidate.id.is_none() {
            candidate.id = reply.id;
        }
        let target = query.target;
        let ranks = query
            .candidates
            .iter()
            .filter_map(|candidate| distance(&candidate.id, &target));
        let farthest = ranks.max();
        for (id, address) in reply.nodes {
            let new = !query
                .candidates
                .iter()
                .any(|known| known.address.ip() == address.ip());
            let closer = distance(&Some(id), &target) < farthest;
            if new && (!query.narrow || closer) {
                query.candidates.push(Candidate {
                    address,
                    id: Some(id),
                    state: State::Fresh,
                });
            }
        }
        if let Some(item) = reply.item.filter(|_| asked) {
            let newer = query
                .found
                .as_ref()
                .is_none_or(|found| found.seq < item.seq);
            if item.key == query.key && newer && item.valid() {
                query.found = Some(item);
            }
        }
        query.sort();
        query.trim();
        if let Some(id) = reply.id {
            self.remember(from, id);
        }
        true
    }

    pub fn tick(&mut self, now: Instant, send: &mut impl FnMut(SocketAddrV4, &[u8])) -> Vec<Done> {
        let mut done = Vec::new();
        let (id, secret) = (self.id, self.secret);
        let (mut counter, answers) = (self.counter, self.answers);
        let (mut silent, mut sent, mut noted) = (Vec::new(), false, Vec::new());
        let waiting = |candidate: &&Candidate| matches!(candidate.state, State::Asked(_, at, _) if now < at + REQUEST);
        let candidates = self.queries.iter().flat_map(|query| &query.candidates);
        let mut flight = candidates.filter(waiting).count();
        self.queries.retain_mut(|query| {
            for candidate in &mut query.candidates {
                if let State::Asked(_, at, heard) = candidate.state
                    && now >= at + LATE
                {
                    if answers > heard {
                        silent.push(candidate.address);
                    }
                    if now >= at + REQUEST {
                        candidate.state = State::Failed;
                    }
                }
            }
            let told = query.told;
            let newer = |item: &&Item| told.is_some_and(|told| item.seq > told);
            if let Some(item) = query.found.as_ref().filter(newer) {
                query.told = Some(item.seq);
                done.push(Done::Got(query.key, Some(item.clone())));
            }
            if let Some(until) = query.storing {
                if now < until {
                    return true;
                }
                let stored = query.candidates.iter();
                let stored = stored.filter(|candidate| matches!(candidate.state, State::Stored));
                let ahead = |found: &&Item| {
                    query.store.as_ref().is_some_and(|item| {
                        found.seq > item.seq || found.seq == item.seq && found.value != item.value
                    })
                };
                let ahead = query.found.as_ref().filter(ahead).map(|found| found.seq);
                done.push(Done::Put(query.key, stored.count(), ahead));
                return false;
            }
            if query.settled(now) || query.deadline.is_some_and(|deadline| now >= deadline) {
                let answered = query.candidates.iter();
                let answered =
                    answered.filter(|candidate| matches!(candidate.state, State::Answered(_)));
                let nodes =
                    answered.filter_map(|candidate| Some((candidate.address, candidate.id?)));
                let nodes: Nodes = nodes.take(CLOSEST).collect();
                noted.push((query.key, nodes, query.narrow));
                let Some(item) = query.store.take() else {
                    done.push(Done::Got(query.key, query.found.take()));
                    return false;
                };
                let taken = |found: &Item| found.seq == item.seq && found.value != item.value;
                if query.found.as_ref().is_some_and(taken) {
                    done.push(Done::Put(query.key, 0, Some(item.seq)));
                    return false;
                }
                let writable = |candidate: &&mut Candidate| {
                    matches!(&candidate.state, State::Answered(token) if !token.is_empty())
                };
                for candidate in query.candidates.iter_mut().filter(writable).take(CLOSEST) {
                    if let State::Answered(token) = &candidate.state {
                        let transaction = draw(&secret, &mut counter);
                        send(candidate.address, &put(&id, &item, token, transaction));
                        sent = true;
                        candidate.state = State::Storing(transaction);
                    }
                }
                query.store = Some(item);
                query.storing = Some(now + STORE);
                return true;
            }
            let asked = |candidate: &Candidate| {
                matches!(candidate.state, State::Asked(..)) && !candidate.late(now)
            };
            let mut flying = query
                .candidates
                .iter()
                .filter(|candidate| asked(candidate))
                .count();
            let target = query.target;
            for candidate in query.closest(now) {
                if flying < ALPHA && flight < FLIGHT && matches!(candidate.state, State::Fresh) {
                    let transaction = draw(&secret, &mut counter);
                    send(candidate.address, &get(&id, &target, transaction));
                    sent = true;
                    candidate.state = State::Asked(transaction, now, answers);
                    flying += 1;
                    flight += 1;
                }
            }
            if flying > 0 {
                query.deadline.get_or_insert(now + DEADLINE);
            }
            true
        });
        self.counter = counter;
        self.known.retain(|(address, _)| !silent.contains(address));
        for (key, nodes, narrow) in noted {
            let held = self.nearest.iter().find(|(held, ..)| *held == key);
            let since = match narrow {
                true => held.map(|(_, at, _)| *at),
                false => Some(now),
            };
            self.nearest.retain(|(held, ..)| *held != key);
            if let Some(at) = since.filter(|_| nodes.len() >= ENOUGH) {
                self.nearest.insert(0, (key, at, nodes));
            }
            self.nearest.truncate(NEAREST);
        }
        if sent {
            self.asking.get_or_insert(now);
        }
        done
    }
}

#[cfg(test)]
pub mod tests {
    use std::net::Ipv4Addr;

    use ring::signature::{Ed25519KeyPair, KeyPair};

    use super::*;

    fn hex(text: &str) -> Vec<u8> {
        crate::pack::unhex(text).unwrap()
    }

    fn signed(seed: u8, seq: i64, value: &[u8]) -> Item {
        let pair = Ed25519KeyPair::from_seed_unchecked(&[seed; 32]).unwrap();
        let signature = pair.sign(&Item::signable(seq, value));
        Item {
            key: pair.public_key().as_ref().try_into().unwrap(),
            seq,
            value: value.to_vec(),
            signature: signature.as_ref().try_into().unwrap(),
        }
    }

    #[test]
    fn the_test_vector_of_the_mutable_item_spec_verifies() {
        let item = Item {
            key: hex("77ff84905a91936367c01360803104f92432fcd904a43511876df5cdf3e7e548")
                .try_into()
                .unwrap(),
            seq: 1,
            value: b"Hello World!".to_vec(),
            signature: hex(concat!(
                "305ac8aeb6c9c151fa120f120ea2cfb923564e11552d06a5d856091e5e853cff",
                "1260d3f39e4999684aa92eb73ffd136e6f4f3ecbfda0ce53a1608ecd7ae21f01"
            ))
            .try_into()
            .unwrap(),
        };
        assert_eq!(
            Item::signable(1, &item.value),
            b"3:seqi1e1:v12:Hello World!"
        );
        assert!(item.valid());
        assert_eq!(
            target(&item.key).to_vec(),
            hex("4a533d47ec9c7d95b1ad75f576cffc641853b750")
        );
        let mut tampered = item;
        tampered.seq = 2;
        assert!(!tampered.valid());
    }

    #[test]
    fn queries_are_canonical_bencode_and_read_only() {
        let message = get(&[1; 20], &[2; 20], 0x0102_0304);
        let mut expected = b"d1:ad2:id20:".to_vec();
        expected.extend_from_slice(&[1; 20]);
        expected.extend_from_slice(b"6:target20:");
        expected.extend_from_slice(&[2; 20]);
        expected.extend_from_slice(b"e1:q3:get2:roi1e1:t4:\x01\x02\x03\x041:y1:qe");
        assert_eq!(message, expected);
        let item = signed(3, 7, b"value");
        let stored = put(&[1; 20], &item, b"tok", 9);
        let parsed = decode(&stored).unwrap();
        let arguments = parsed.get(b"a").unwrap();
        assert_eq!(arguments.get(b"seq").unwrap().int(), Some(7));
        assert_eq!(arguments.get(b"token").unwrap().bytes(), Some(&b"tok"[..]));
        assert_eq!(arguments.get(b"v").unwrap().bytes(), Some(&b"value"[..]));
        assert_eq!(parsed.get(b"ro").unwrap().int(), Some(1));
    }

    #[test]
    fn hostile_input_is_rejected_without_panics() {
        for input in [
            &b""[..],
            b"d",
            b"i12",
            b"5:abc",
            b"99999999999999999999:x",
            b"dddddddddde",
            b"lllllllllllle",
            b"d1:ti1ee",
            b"d1:t4:abcd1:y1:re",
            b"d1:rd2:id3:abce1:t4:abcd1:y1:re",
        ] {
            let _ = reply(input);
        }
        let odd = [
            &b"d2:ip6:"[..],
            &[1, 2, 3, 4, 5, 6],
            b"1:rd2:id20:",
            &[b'a'; 20],
            b"5:nodes27:",
            &[b'a'; 27],
            b"e1:t4:abcd1:y1:re",
        ]
        .concat();
        let parsed = reply(&odd).unwrap();
        assert_eq!(
            parsed.seen,
            Some(SocketAddrV4::new(Ipv4Addr::new(1, 2, 3, 4), 0x0506))
        );
        assert_eq!(parsed.nodes.len(), 1);
        assert!(decode(b"llllleeeee").is_none());
        assert!(decode(b"lllleeee").is_some());
        assert!(decode(b"i1ex").is_none());
    }

    pub struct Node {
        id: [u8; 20],
        pub address: SocketAddrV4,
        stored: Vec<Item>,
    }

    pub struct Swarm {
        pub nodes: Vec<Node>,
        seen: Vec<SocketAddrV4>,
        mute: Vec<SocketAddrV4>,
        tokenless: Vec<SocketAddrV4>,
        echo: Option<Item>,
    }

    impl Swarm {
        pub fn new(count: u8) -> Self {
            let nodes = (0..count)
                .map(|index| Node {
                    id: std::array::from_fn(|byte| index.wrapping_mul(37).wrapping_add(byte as u8)),
                    address: SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, index + 1), 6881),
                    stored: Vec::new(),
                })
                .collect();
            Self {
                nodes,
                seen: Vec::new(),
                mute: Vec::new(),
                tokenless: Vec::new(),
                echo: None,
            }
        }

        pub fn answer(&mut self, to: SocketAddrV4, bytes: &[u8]) -> Option<Vec<u8>> {
            if self.mute.contains(&to) {
                return None;
            }
            let message = decode(bytes)?;
            let transaction = message.get(b"t")?.bytes()?.to_vec();
            let method = message.get(b"q")?.bytes()?.to_vec();
            let arguments = message.get(b"a")?;
            let index = self.nodes.iter().position(|node| node.address == to)?;
            let mut body = Vec::new();
            string(&mut body, b"id");
            string(&mut body, &self.nodes[index].id);
            if method == b"get" {
                let target: [u8; 20] = arguments.get(b"target")?.bytes()?.try_into().ok()?;
                let mut held = self.nodes[index].stored.iter();
                let stored = held.find(|item| super::target(&item.key) == target);
                if let Some(item) = stored {
                    string(&mut body, b"k");
                    string(&mut body, &item.key);
                }
                let mut others: Vec<&Node> = self.nodes.iter().collect();
                others.sort_by_key(|node| distance(&Some(node.id), &target));
                let closest = others.iter().take(CLOSEST);
                string(&mut body, b"nodes");
                string(
                    &mut body,
                    &compact(closest.map(|node| (&node.id, &node.address))),
                );
                if let Some(item) = stored {
                    string(&mut body, b"seq");
                    body.extend_from_slice(format!("i{}e", item.seq).as_bytes());
                    string(&mut body, b"sig");
                    string(&mut body, &item.signature);
                }
                if !self.tokenless.contains(&to) {
                    string(&mut body, b"token");
                    string(&mut body, b"secret");
                }
                if let Some(item) = stored {
                    string(&mut body, b"v");
                    string(&mut body, &item.value);
                }
            } else {
                assert_eq!(arguments.get(b"token")?.bytes()?, b"secret");
                let item = Item {
                    key: arguments.get(b"k")?.bytes()?.try_into().ok()?,
                    seq: arguments.get(b"seq")?.int()?,
                    value: arguments.get(b"v")?.bytes()?.to_vec(),
                    signature: arguments.get(b"sig")?.bytes()?.try_into().ok()?,
                };
                assert!(item.valid());
                if let Some(echo) = &self.echo {
                    string(&mut body, b"k");
                    string(&mut body, &echo.key);
                    string(&mut body, b"seq");
                    body.extend_from_slice(format!("i{}e", echo.seq).as_bytes());
                    for (name, field) in [(&b"sig"[..], &echo.signature[..]), (b"v", &echo.value)] {
                        string(&mut body, name);
                        string(&mut body, field);
                    }
                }
                let stored = &mut self.nodes[index].stored;
                let newer = |held: &Item| held.key == item.key && held.seq > item.seq;
                if stored.iter().any(newer) {
                    return Some(outdated(&transaction));
                }
                stored.retain(|held| held.key != item.key);
                stored.push(item);
            }
            let seen = self.seen.get(index % self.seen.len().max(1)).copied();
            Some(envelope(seen, &body, &transaction))
        }

        fn run(&mut self, dht: &mut Dht, now: &mut Instant) -> Vec<Done> {
            let mut done = Vec::new();
            for _ in 0..200 {
                let mut sent = Vec::new();
                done.extend(dht.tick(*now, &mut |to, bytes| sent.push((to, bytes.to_vec()))));
                for (to, bytes) in sent {
                    if let Some(answer) = self.answer(to, &bytes) {
                        dht.datagram(to, &answer, *now);
                    }
                }
                *now += Duration::from_millis(250);
                if dht.queries.is_empty() {
                    break;
                }
            }
            done
        }
    }

    #[test]
    fn an_item_is_stored_at_the_closest_nodes_and_found_again() {
        let mut swarm = Swarm::new(40);
        let mut now = Instant::now();
        let mut writer = Dht::new([9; 20], [9; 32]);
        writer.boot(vec![swarm.nodes[0].address]);
        let item = signed(5, 42, b"addresses");
        writer.put(item.clone(), now);
        let done = swarm.run(&mut writer, &mut now);
        assert!(
            matches!(done[..], [Done::Put(key, stored, None)] if key == item.key && stored == CLOSEST)
        );
        let target = target(&item.key);
        let mut ids: Vec<[u8; 20]> = swarm.nodes.iter().map(|node| node.id).collect();
        ids.sort_by_key(|id| distance(&Some(*id), &target));
        let holders: Vec<[u8; 20]> = swarm
            .nodes
            .iter()
            .filter(|node| !node.stored.is_empty())
            .map(|node| node.id)
            .collect();
        assert!(ids[..CLOSEST].iter().all(|id| holders.contains(id)));

        let mut reader = Dht::new([7; 20], [7; 32]);
        reader.boot(vec![swarm.nodes[39].address]);
        reader.get(item.key, now);
        assert_eq!(
            swarm.run(&mut reader, &mut now),
            [Done::Got(item.key, Some(item))]
        );
    }

    #[test]
    fn the_newest_valid_item_wins_and_forgeries_are_ignored() {
        let mut swarm = Swarm::new(6);
        let older = signed(5, 1, b"old");
        let newer = signed(5, 2, b"new");
        let mut forged = signed(5, 3, b"forged");
        forged.signature[0] ^= 1;
        swarm.nodes[3].stored = vec![older];
        swarm.nodes[4].stored = vec![newer.clone()];
        swarm.nodes[5].stored = vec![forged];
        let mut now = Instant::now();
        let mut reader = Dht::new([7; 20], [7; 32]);
        reader.boot(swarm.nodes.iter().map(|node| node.address).collect());
        reader.get(newer.key, now);
        assert_eq!(
            swarm.run(&mut reader, &mut now),
            [Done::Got(newer.key, Some(newer))]
        );
    }

    #[test]
    fn a_followed_item_is_told_while_silent_nodes_are_still_awaited() {
        let mut swarm = Swarm::new(6);
        let item = signed(5, 2, b"new");
        swarm.nodes[4].stored = vec![item.clone()];
        swarm.mute = vec![swarm.nodes[0].address];
        let found = || Done::Got(item.key, Some(item.clone()));
        for (told, early) in [(Some(1), true), (Some(2), false), (None, false)] {
            let mut now = Instant::now();
            let mut reader = Dht::new([7; 20], [7; 32]);
            reader.boot(swarm.nodes.iter().map(|node| node.address).collect());
            reader.follow(item.key, told, now);
            let mut asked = Vec::new();
            reader.tick(now, &mut |to, bytes| asked.push((to, bytes.to_vec())));
            for (to, bytes) in asked {
                if let Some(answer) = swarm.answer(to, &bytes) {
                    reader.datagram(to, &answer, now);
                }
            }
            let first = reader.tick(now, &mut |_, _| {});
            assert_eq!(first, early.then(found).into_iter().collect::<Vec<_>>());
            assert_eq!(reader.tick(now, &mut |_, _| {}), []);
            now += REQUEST;
            assert_eq!(swarm.run(&mut reader, &mut now), [found()]);
        }
    }

    #[test]
    fn silent_nodes_hold_a_lookup_up_only_briefly() {
        let mut swarm = Swarm::new(40);
        let item = signed(5, 42, b"addresses");
        let target = target(&item.key);
        swarm
            .nodes
            .sort_by_key(|node| distance(&Some(node.id), &target));
        let (silent, others) = swarm.nodes.split_at_mut(CLOSEST);
        swarm.mute = silent.iter().map(|node| node.address).collect();
        for holder in &mut others[..CLOSEST] {
            holder.stored = vec![item.clone()];
        }
        let start = Instant::now();
        let mut now = start;
        let mut reader = Dht::new([7; 20], [7; 32]);
        for node in swarm.nodes.iter().rev() {
            reader.heard_from(node.address, node.id);
        }
        reader.get(item.key, now);
        assert_eq!(
            swarm.run(&mut reader, &mut now),
            [Done::Got(item.key, Some(item))]
        );
        assert!(now <= start + REQUEST);
        let mut known = reader.known.iter();
        assert!(known.all(|(address, _)| !swarm.mute.contains(address)));
    }

    #[test]
    fn a_slow_answer_counts_while_fewer_than_eight_nodes_have_answered() {
        let mut swarm = Swarm::new(12);
        let item = signed(5, 42, b"addresses");
        for node in &mut swarm.nodes {
            node.stored = vec![item.clone()];
        }
        let mut now = Instant::now();
        let mut reader = Dht::new([7; 20], [7; 32]);
        reader.boot(vec![swarm.nodes[0].address]);
        reader.get(item.key, now);
        let (mut under_way, mut done) = (Vec::new(), Vec::new());
        while done.is_empty() {
            now += LATE / 5;
            done = reader.tick(now, &mut |to, bytes| {
                under_way.push((now + LATE + LATE / 2, to, bytes.to_vec()));
            });
            for (_, to, bytes) in under_way.extract_if(.., |(at, ..)| *at <= now) {
                let answer = swarm.answer(to, &bytes).unwrap();
                reader.datagram(to, &answer, now);
            }
        }
        assert_eq!(done, [Done::Got(item.key, Some(item))]);
    }

    #[test]
    fn the_own_public_address_is_what_most_answering_nodes_report() {
        let own = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 9), 50_000);
        let liar = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 66), 1);
        let mut swarm = Swarm::new(20);
        swarm.seen = vec![own, own, liar];
        let mut now = Instant::now();
        let mut dht = Dht::new([7; 20], [7; 32]);
        assert_eq!(dht.reflexive(), None);
        dht.boot(vec![swarm.nodes[0].address]);
        dht.get([4; 32], now);
        swarm.run(&mut dht, &mut now);
        assert_eq!(dht.reflexive(), Some(own));
        let moved = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 10), 50_001);
        swarm.seen = vec![moved];
        dht.get([5; 32], now);
        swarm.run(&mut dht, &mut now);
        assert_eq!(dht.reflexive(), Some(moved));
        let mut scattered = Swarm::new(20);
        scattered.seen = (0..20)
            .map(|port| SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 9), 40_000 + port))
            .collect();
        let mut symmetric = Dht::new([7; 20], [7; 32]);
        symmetric.boot(vec![scattered.nodes[0].address]);
        symmetric.get([4; 32], now);
        scattered.run(&mut symmetric, &mut now);
        assert_eq!(symmetric.reflexive(), None);
        assert_eq!(symmetric.outside(), Some(*own.ip()));
        let mut single = Swarm::new(1);
        single.seen = vec![liar];
        let mut lone = Dht::new([7; 20], [7; 32]);
        lone.boot(vec![single.nodes[0].address]);
        for key in 0..3 {
            lone.get([key; 32], now);
            single.run(&mut lone, &mut now);
        }
        assert_eq!(lone.reflexive(), None);
        assert_eq!(lone.outside(), None);
    }

    #[test]
    fn lookups_start_at_the_known_nodes_closest_to_their_target() {
        let mut swarm = Swarm::new(40);
        let mut now = Instant::now();
        let mut dht = Dht::new([7; 20], [7; 32]);
        dht.boot(vec![swarm.nodes[0].address]);
        dht.get([4; 32], now);
        swarm.run(&mut dht, &mut now);
        assert!(dht.known.len() > ALPHA);
        let key = [9; 32];
        let mut known = dht.known.clone();
        known.sort_by_key(|(_, id)| distance(&Some(*id), &target(&key)));
        let closest: Vec<SocketAddrV4> = known
            .iter()
            .take(ALPHA)
            .map(|(address, _)| *address)
            .collect();
        dht.get(key, now);
        let mut first = Vec::new();
        dht.tick(now, &mut |to, _| first.push(to));
        assert_eq!(first, closest);
    }

    #[test]
    fn a_full_lookup_makes_room_for_closer_nodes() {
        let mut dht = Dht::new([7; 20], [7; 32]);
        let key = [4; 32];
        dht.get(key, Instant::now());
        let target = target(&key);
        let far = |index: usize| -> [u8; 20] {
            std::array::from_fn(|byte| match byte {
                0 => !target[0],
                1 => index as u8,
                _ => target[byte],
            })
        };
        let address =
            |index: usize| SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, index as u8), 6881);
        let query = &mut dht.queries[0];
        query.candidates = (0..CANDIDATES)
            .map(|index| Candidate {
                address: address(index),
                id: Some(far(index)),
                state: State::Fresh,
            })
            .collect();
        query.candidates[0].state = State::Asked(77, Instant::now(), 0);
        let near = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 1), 6881);
        let mut reply = b"d1:rd2:id20:".to_vec();
        reply.extend_from_slice(&far(0));
        reply.extend_from_slice(b"5:nodes26:");
        reply.extend_from_slice(&target);
        reply.extend_from_slice(&[198, 51, 100, 1, 0x1a, 0xe1]);
        reply.extend_from_slice(b"e1:t4:\x00\x00\x00\x4d1:y1:re");
        dht.datagram(address(0), &reply, Instant::now());
        let candidates = &dht.queries[0].candidates;
        assert_eq!(candidates.len(), CANDIDATES);
        assert_eq!(candidates[0].address, near);
    }

    #[test]
    fn transaction_ids_are_four_unpredictable_bytes() {
        let boot = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 1), 6881);
        let first = |secret: u8| {
            let mut dht = Dht::new([7; 20], [secret; 32]);
            dht.boot(vec![boot]);
            dht.get([4; 32], Instant::now());
            let mut sent = Vec::new();
            dht.tick(Instant::now(), &mut |_, bytes| sent.push(bytes.to_vec()));
            let message = decode(&sent[0]).unwrap();
            message.get(b"t").unwrap().bytes().unwrap().to_vec()
        };
        assert_eq!(first(1).len(), 4);
        assert_ne!(first(1), first(2));
    }

    #[test]
    fn nodes_that_stop_answering_are_forgotten_but_not_during_an_outage() {
        let mut swarm = Swarm::new(20);
        let mut now = Instant::now();
        let mut dht = Dht::new([7; 20], [7; 32]);
        dht.boot(vec![swarm.nodes[0].address]);
        dht.get([4; 32], now);
        swarm.run(&mut dht, &mut now);
        let known = dht.known.len();
        assert!(known > ALPHA);
        dht.get([5; 32], now);
        for _ in 0..100 {
            dht.tick(now, &mut |_, _| {});
            now += Duration::from_millis(250);
        }
        assert_eq!(dht.known.len(), known);
        let key = [6; 32];
        let mut near = dht.known.clone();
        near.sort_by_key(|(_, id)| distance(&Some(*id), &target(&key)));
        swarm.mute = near.iter().take(2).map(|(address, _)| *address).collect();
        dht.get(key, now);
        swarm.run(&mut dht, &mut now);
        let remembered =
            |muted: &SocketAddrV4| dht.known.iter().any(|(address, _)| address == muted);
        assert!(!swarm.mute.iter().any(remembered));
        assert!(!dht.known.is_empty());
    }

    fn envelope(seen: Option<SocketAddrV4>, body: &[u8], transaction: &[u8]) -> Vec<u8> {
        let mut out = b"d".to_vec();
        if let Some(seen) = seen {
            string(&mut out, b"ip");
            string(
                &mut out,
                &[&seen.ip().octets()[..], &seen.port().to_be_bytes()].concat(),
            );
        }
        out.extend_from_slice(b"1:rd");
        out.extend_from_slice(body);
        out.extend_from_slice(b"e1:t");
        string(&mut out, transaction);
        out.extend_from_slice(b"1:y1:re");
        out
    }

    fn outdated(transaction: &[u8]) -> Vec<u8> {
        let mut out = b"d1:eli302e8:outdatede1:t".to_vec();
        string(&mut out, transaction);
        out.extend_from_slice(b"1:y1:ee");
        out
    }

    fn compact<'a>(nodes: impl Iterator<Item = (&'a [u8; 20], &'a SocketAddrV4)>) -> Vec<u8> {
        let mut listed = Vec::new();
        for (id, address) in nodes {
            listed.extend_from_slice(id);
            listed.extend_from_slice(&address.ip().octets());
            listed.extend_from_slice(&address.port().to_be_bytes());
        }
        listed
    }

    fn answer(
        id: &[u8; 20],
        transaction: u32,
        seen: Option<SocketAddrV4>,
        nodes: &[([u8; 20], SocketAddrV4)],
    ) -> Vec<u8> {
        let mut body = Vec::new();
        string(&mut body, b"id");
        string(&mut body, id);
        if !nodes.is_empty() {
            let listed = nodes.iter().map(|(id, address)| (id, address));
            string(&mut body, b"nodes");
            string(&mut body, &compact(listed));
        }
        envelope(seen, &body, &transaction.to_be_bytes())
    }

    fn asking(dht: &mut Dht, addresses: &[SocketAddrV4], first: u32) {
        if dht.queries.is_empty() {
            dht.get([4; 32], Instant::now());
        }
        dht.queries[0].candidates = addresses
            .iter()
            .enumerate()
            .map(|(index, address)| Candidate {
                address: *address,
                id: None,
                state: State::Asked(first + index as u32, Instant::now(), 0),
            })
            .collect();
    }

    fn voter(index: u8) -> SocketAddrV4 {
        SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, index + 1), 6881)
    }

    #[test]
    fn one_host_counts_once_however_many_ports_it_answers_from() {
        let honest = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 9), 50_000);
        let forged = SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 200), 4444);
        let ports: Vec<SocketAddrV4> = (0..9)
            .map(|port| SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 66), 7000 + port))
            .collect();
        let others: Vec<SocketAddrV4> = (0..7).map(voter).collect();
        let mut dht = Dht::new([7; 20], [7; 32]);
        asking(&mut dht, &[&ports[..], &others[..]].concat(), 0);
        for (index, port) in ports.iter().enumerate() {
            dht.datagram(
                *port,
                &answer(&[1; 20], index as u32, Some(forged), &[]),
                Instant::now(),
            );
        }
        for (index, other) in others.iter().enumerate() {
            dht.datagram(
                *other,
                &answer(&[2; 20], 9 + index as u32, Some(honest), &[]),
                Instant::now(),
            );
        }
        assert_eq!(dht.reflexive(), Some(honest));
    }

    #[test]
    fn a_lookup_asks_one_node_per_host_and_remembers_only_consistent_ids() {
        let referrer = voter(0);
        let mut dht = Dht::new([7; 20], [7; 32]);
        asking(&mut dht, &[referrer], 0);
        let victim: Vec<([u8; 20], SocketAddrV4)> = (0..5)
            .map(|port| {
                (
                    [port as u8; 20],
                    SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 7), 7000 + port),
                )
            })
            .collect();
        dht.datagram(
            referrer,
            &answer(&[1; 20], 0, None, &victim),
            Instant::now(),
        );
        let candidates = &dht.queries[0].candidates;
        let listed = candidates
            .iter()
            .filter(|candidate| candidate.address.ip() == victim[0].1.ip());
        assert_eq!(listed.count(), 1);
        let claimed = candidates
            .iter()
            .find(|candidate| candidate.address.ip() == victim[0].1.ip())
            .unwrap();
        let (address, referred) = (claimed.address, claimed.id.unwrap());
        dht.queries[0]
            .candidates
            .iter_mut()
            .find(|candidate| candidate.address == address)
            .unwrap()
            .state = State::Asked(9, Instant::now(), 0);
        dht.datagram(address, &answer(&[0xee; 20], 9, None, &[]), Instant::now());
        assert_ne!(referred, [0xee; 20]);
        assert!(dht.known.iter().all(|(known, _)| *known != address));
        assert!(dht.known.iter().any(|(known, _)| *known == referrer));
    }

    #[test]
    fn the_learned_address_moves_without_a_gap() {
        let (old, new) = (
            SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 9), 50_000),
            SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 10), 50_001),
        );
        let voters: Vec<SocketAddrV4> = (0..SEEN as u8).map(voter).collect();
        let mut dht = Dht::new([7; 20], [7; 32]);
        asking(&mut dht, &voters, 0);
        for (index, address) in voters.iter().enumerate() {
            dht.datagram(
                *address,
                &answer(&[1; 20], index as u32, Some(old), &[]),
                Instant::now(),
            );
        }
        assert_eq!(dht.reflexive(), Some(old));
        asking(&mut dht, &voters, 100);
        let mut shown = Vec::new();
        for (index, address) in voters.iter().enumerate() {
            dht.datagram(
                *address,
                &answer(&[1; 20], 100 + index as u32, Some(new), &[]),
                Instant::now(),
            );
            shown.push(dht.reflexive());
        }
        assert!(
            shown
                .iter()
                .all(|shown| *shown == Some(old) || *shown == Some(new))
        );
        assert_eq!(dht.reflexive(), Some(new));
    }

    #[test]
    fn records_in_put_replies_and_equal_records_are_not_ahead() {
        let item = signed(5, 40, b"addresses");
        let put = |swarm: &mut Swarm| {
            let mut now = Instant::now();
            let mut writer = Dht::new([9; 20], [9; 32]);
            writer.boot(vec![swarm.nodes[0].address]);
            writer.put(item.clone(), now);
            swarm.run(&mut writer, &mut now)
        };
        let unchanged = |done: &[Done]| matches!(done, [Done::Put(key, stored, None)] if *key == item.key && *stored > 0);
        for echo in [item.clone(), signed(5, 90, b"newer")] {
            let mut swarm = Swarm::new(12);
            swarm.echo = Some(echo);
            assert!(unchanged(&put(&mut swarm)));
        }
        let mut swarm = Swarm::new(12);
        for node in &mut swarm.nodes {
            node.stored = vec![item.clone()];
        }
        assert!(unchanged(&put(&mut swarm)));
    }

    #[test]
    fn a_put_reports_a_newer_record_already_stored() {
        let stored = signed(5, 90, b"from an earlier run");
        let mut swarm = Swarm::new(12);
        for node in &mut swarm.nodes {
            node.stored = vec![stored.clone()];
        }
        let mut now = Instant::now();
        let mut writer = Dht::new([9; 20], [9; 32]);
        writer.boot(vec![swarm.nodes[0].address]);
        writer.put(signed(5, 40, b"after the clock went back"), now);
        let done = swarm.run(&mut writer, &mut now);
        assert!(matches!(done[..], [Done::Put(key, _, Some(90))] if key == stored.key));
    }

    #[test]
    fn a_put_whose_seq_already_holds_another_value_is_not_sent() {
        let stored = signed(5, 40, b"another letter");
        let mut swarm = Swarm::new(12);
        for node in &mut swarm.nodes {
            node.stored = vec![stored.clone()];
        }
        let mut now = Instant::now();
        let mut writer = Dht::new([9; 20], [9; 32]);
        writer.boot(vec![swarm.nodes[0].address]);
        writer.put(signed(5, 40, b"after the clock went back"), now);
        let done = swarm.run(&mut writer, &mut now);
        assert!(matches!(done[..], [Done::Put(key, 0, Some(40))] if key == stored.key));
        assert!(
            swarm
                .nodes
                .iter()
                .all(|node| node.stored == [stored.clone()])
        );
    }

    #[test]
    fn a_put_skips_nodes_that_gave_no_write_token() {
        let mut swarm = Swarm::new(40);
        let item = signed(5, 42, b"addresses");
        let target = target(&item.key);
        let mut nodes: Vec<(SocketAddrV4, [u8; 20])> = swarm
            .nodes
            .iter()
            .map(|node| (node.address, node.id))
            .collect();
        nodes.sort_by_key(|(_, id)| distance(&Some(*id), &target));
        let closest: Vec<SocketAddrV4> = nodes
            .iter()
            .take(CLOSEST)
            .map(|(address, _)| *address)
            .collect();
        swarm.tokenless = closest[..2].to_vec();
        let mut now = Instant::now();
        let mut writer = Dht::new([9; 20], [9; 32]);
        writer.boot(vec![swarm.nodes[0].address]);
        writer.put(item.clone(), now);
        let done = swarm.run(&mut writer, &mut now);
        assert!(matches!(done[..], [Done::Put(key, _, None)] if key == item.key));
        let holds = |address: &SocketAddrV4| {
            let node = swarm.nodes.iter().find(|node| node.address == *address);
            node.is_some_and(|node| node.stored.contains(&item))
        };
        assert!(!closest[..2].iter().any(holds));
        assert!(closest[2..].iter().all(holds));
    }

    #[test]
    fn an_early_majority_fades_once_the_votes_scatter() {
        let forged = SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 99), 4242);
        let voters: Vec<SocketAddrV4> = (0..8).map(voter).collect();
        let mut dht = Dht::new([7; 20], [7; 32]);
        asking(&mut dht, &voters, 0);
        let honest = |port: u16| Some(SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 9), port));
        dht.datagram(
            voters[0],
            &answer(&[1; 20], 0, honest(40_000), &[]),
            Instant::now(),
        );
        for (index, address) in voters.iter().enumerate().take(3).skip(1) {
            dht.datagram(
                *address,
                &answer(&[1; 20], index as u32, Some(forged), &[]),
                Instant::now(),
            );
        }
        assert_eq!(dht.reflexive(), Some(forged));
        for (index, address) in voters.iter().enumerate().take(6).skip(3) {
            let seen = honest(40_000 + index as u16);
            dht.datagram(
                *address,
                &answer(&[1; 20], index as u32, seen, &[]),
                Instant::now(),
            );
        }
        assert_eq!(dht.reflexive(), None);
    }

    #[test]
    fn a_reply_adds_at_most_eight_nodes() {
        let referrer = voter(0);
        let mut dht = Dht::new([7; 20], [7; 32]);
        asking(&mut dht, &[referrer], 0);
        let many: Vec<([u8; 20], SocketAddrV4)> = (0..75u8)
            .map(|index| {
                (
                    [index; 20],
                    SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, index + 1), 6881),
                )
            })
            .collect();
        dht.datagram(referrer, &answer(&[1; 20], 0, None, &many), Instant::now());
        assert_eq!(dht.queries[0].candidates.len(), 1 + CLOSEST);
    }

    #[test]
    fn asking_long_without_an_answer_counts_as_quiet() {
        let mut swarm = Swarm::new(20);
        let mut now = Instant::now();
        let mut dht = Dht::new([7; 20], [7; 32]);
        assert!(dht.quiet(now));
        dht.boot(vec![swarm.nodes[0].address]);
        dht.get([4; 32], now);
        swarm.run(&mut dht, &mut now);
        assert!(!dht.quiet(now));
        swarm.mute = swarm.nodes.iter().map(|node| node.address).collect();
        let start = now;
        let mut key = 5;
        while now < start + QUIET + Duration::from_secs(30) {
            dht.get([key; 32], now);
            swarm.run(&mut dht, &mut now);
            key = key.wrapping_add(1);
        }
        assert!(!dht.known.is_empty());
        assert!(dht.quiet(now));
        swarm.mute.clear();
        dht.get([key; 32], now);
        swarm.run(&mut dht, &mut now);
        assert!(!dht.quiet(now));
        now += QUIET * 10;
        dht.get([key.wrapping_add(1); 32], now);
        dht.tick(now, &mut |_, _| {});
        assert!(!dht.quiet(now));
    }

    fn vote(dht: &mut Dht, voters: &[SocketAddrV4], first: u32, seen: SocketAddrV4, now: Instant) {
        asking(dht, voters, first);
        for (index, address) in voters.iter().enumerate() {
            let answer = answer(&[1; 20], first + index as u32, Some(seen), &[]);
            dht.datagram(*address, &answer, now);
        }
    }

    #[test]
    fn a_move_shows_once_the_old_votes_are_stale_even_with_a_silent_voter() {
        let (old, new) = (
            SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 9), 50_000),
            SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 10), 50_001),
        );
        let voters: Vec<SocketAddrV4> = (0..SEEN as u8).map(voter).collect();
        let mut dht = Dht::new([7; 20], [7; 32]);
        let start = Instant::now();
        vote(&mut dht, &voters, 0, old, start);
        let remembered = &voters[1..SEEN / 2];
        let mut now = start;
        for round in 1..=12 {
            now += Duration::from_secs(5);
            vote(&mut dht, remembered, 100 * round, new, now);
            let shown = if now < start + STALE { old } else { new };
            assert_eq!(dht.reflexive(), Some(shown));
        }
    }

    #[test]
    fn a_move_shows_even_when_every_node_sees_another_port() {
        let old = Ipv4Addr::new(198, 51, 100, 9);
        let new = Ipv4Addr::new(198, 51, 100, 10);
        let voters: Vec<SocketAddrV4> = (0..SEEN as u8).map(voter).collect();
        let mut dht = Dht::new([7; 20], [7; 32]);
        let mut poll = |voters: &[SocketAddrV4], round: u32, ip, now| {
            for (index, voter) in voters.iter().enumerate() {
                let seen = SocketAddrV4::new(ip, 40_000 + index as u16);
                vote(&mut dht, &[*voter], 100 * round + index as u32, seen, now);
            }
            (dht.reflexive(), dht.outside())
        };
        let start = Instant::now();
        assert_eq!(poll(&voters, 0, old, start), (None, Some(old)));
        let remembered = &voters[1..SEEN / 2];
        assert_eq!(poll(remembered, 1, new, start + STALE), (None, Some(new)));
    }

    #[test]
    fn a_tie_between_fresh_votes_keeps_the_chosen_address_whatever_the_reply_order() {
        let (one, other) = (
            SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 9), 50_000),
            SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 10), 50_000),
        );
        let voters: Vec<SocketAddrV4> = (0..SEEN as u8).map(voter).collect();
        let mut dht = Dht::new([7; 20], [7; 32]);
        let mut now = Instant::now();
        vote(&mut dht, &voters, 0, one, now);
        let (first, second) = voters.split_at(SEEN / 2);
        for round in 1..=30 {
            now += Duration::from_secs(5);
            let order = match round % 2 {
                0 => [(first, one), (second, other)],
                _ => [(second, other), (first, one)],
            };
            for (index, (group, seen)) in order.into_iter().enumerate() {
                vote(&mut dht, group, 100 * round + 50 * index as u32, seen, now);
            }
            assert_eq!(dht.reflexive(), Some(one));
        }
    }

    #[test]
    fn liars_among_the_remembered_nodes_cannot_drop_older_votes_while_honest_ones_answer() {
        let (own, forged) = (
            SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 9), 50_000),
            SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 66), 4242),
        );
        let voters: Vec<SocketAddrV4> = (0..SEEN as u8).map(voter).collect();
        let mut dht = Dht::new([7; 20], [7; 32]);
        let mut now = Instant::now();
        vote(&mut dht, &voters, 0, own, now);
        let (liars, honest) = voters[SEEN / 2..].split_at(5);
        for round in 1..=36 {
            now += Duration::from_secs(5);
            vote(&mut dht, liars, 100 * round, forged, now);
            vote(&mut dht, honest, 100 * round + 50, own, now);
            assert_eq!(dht.reflexive(), Some(own));
        }
    }

    #[test]
    fn after_a_minute_without_votes_a_new_address_or_a_stray_vote_opens_no_gap() {
        let (old, new, stray) = (
            SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 9), 50_000),
            SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 10), 50_001),
            SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 7), 7),
        );
        let voters: Vec<SocketAddrV4> = (0..SEEN as u8).map(voter).collect();
        for (first, rest) in [(new, new), (stray, old)] {
            let mut dht = Dht::new([7; 20], [7; 32]);
            let start = Instant::now();
            vote(&mut dht, &voters, 0, old, start);
            let later = start + STALE + Duration::from_secs(1);
            vote(&mut dht, &voters[..1], 100, first, later);
            assert_eq!(dht.reflexive(), Some(old));
            for (index, voter) in voters[1..4].iter().enumerate() {
                vote(&mut dht, &[*voter], 200 + index as u32, rest, later);
                assert_eq!(dht.reflexive(), Some(rest));
            }
        }
    }

    #[test]
    fn a_stray_vote_does_not_open_a_gap_during_a_move() {
        let (old, new, stray) = (
            SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 9), 50_000),
            SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 10), 50_001),
            SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 7), 7),
        );
        let voters: Vec<SocketAddrV4> = (0..SEEN as u8).map(voter).collect();
        let mut dht = Dht::new([7; 20], [7; 32]);
        asking(&mut dht, &voters, 0);
        for (index, address) in voters.iter().enumerate() {
            let seen = if index == SEEN - 1 { stray } else { old };
            dht.datagram(
                *address,
                &answer(&[1; 20], index as u32, Some(seen), &[]),
                Instant::now(),
            );
        }
        assert_eq!(dht.reflexive(), Some(old));
        asking(&mut dht, &voters[..SEEN - 1], 100);
        for (index, address) in voters[..SEEN - 1].iter().enumerate() {
            dht.datagram(
                *address,
                &answer(&[1; 20], 100 + index as u32, Some(new), &[]),
                Instant::now(),
            );
            assert!(dht.reflexive().is_some());
        }
        assert_eq!(dht.reflexive(), Some(new));
    }

    #[test]
    fn a_second_lookup_of_the_same_key_starts_at_its_nearest_nodes() {
        let mut swarm = Swarm::new(40);
        let mut now = Instant::now();
        let mut dht = Dht::new([7; 20], [7; 32]);
        let boot = swarm.nodes[0].address;
        dht.boot(vec![boot]);
        let key = [4; 32];
        dht.get(key, now);
        swarm.run(&mut dht, &mut now);
        let held = dht.nearest.iter().find(|(held, ..)| *held == key);
        let nearest = held.map(|(_, _, nodes)| nodes.clone()).unwrap();
        assert_eq!(nearest.len(), CLOSEST);
        let first = |dht: &mut Dht, now: Instant| {
            dht.known.clear();
            dht.get(key, now);
            let mut sent = Vec::new();
            dht.tick(now, &mut |to, _| sent.push(to));
            dht.queries.clear();
            sent
        };
        let closest = nearest.iter().take(ALPHA).map(|(address, _)| *address);
        assert_eq!(first(&mut dht, now), closest.collect::<Vec<_>>());
        assert_eq!(first(&mut dht, now + NEAREST_LIFE), [boot]);
    }

    #[test]
    fn a_lookup_from_memory_heals_with_closer_nodes_and_keeps_its_age() {
        let mut swarm = Swarm::new(40);
        let mut now = Instant::now();
        let mut dht = Dht::new([7; 20], [7; 32]);
        dht.boot(vec![swarm.nodes[0].address]);
        let key = [4; 32];
        dht.get(key, now);
        swarm.run(&mut dht, &mut now);
        let held = |dht: &Dht| {
            let held = dht.nearest.iter().find(|(held, ..)| *held == key);
            held.map(|(_, at, nodes)| (*at, nodes.clone()))
        };
        let (at, nodes) = held(&dht).unwrap();
        let newcomer = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 200), 6881);
        swarm.nodes.push(Node {
            id: target(&key),
            address: newcomer,
            stored: Vec::new(),
        });
        now += Duration::from_secs(30);
        dht.get(key, now);
        let mut asked = Vec::new();
        for _ in 0..40 {
            let mut sent = Vec::new();
            dht.tick(now, &mut |to, bytes| sent.push((to, bytes.to_vec())));
            for (to, bytes) in sent {
                asked.push(to);
                if let Some(answer) = swarm.answer(to, &bytes) {
                    dht.datagram(to, &answer, now);
                }
            }
            now += Duration::from_millis(250);
        }
        assert!(dht.queries.is_empty());
        let remembered = |to: &SocketAddrV4| nodes.iter().any(|(address, _)| address == to);
        assert!(asked.iter().all(|to| remembered(to) || *to == newcomer));
        assert!(asked.contains(&newcomer));
        let (healed_at, healed) = held(&dht).unwrap();
        assert_eq!(healed_at, at);
        assert_eq!(healed[0].0, newcomer);
        swarm.mute = healed.iter().map(|(address, _)| *address).collect();
        dht.get(key, now);
        swarm.run(&mut dht, &mut now);
        assert_eq!(held(&dht), None);
        dht.get(key, now);
        assert!(!dht.queries[0].narrow);
    }

    #[test]
    fn a_remembered_node_that_missed_one_check_comes_back_at_the_next() {
        let mut swarm = Swarm::new(40);
        let mut now = Instant::now();
        let mut dht = Dht::new([7; 20], [7; 32]);
        dht.boot(vec![swarm.nodes[0].address]);
        let key = [4; 32];
        dht.get(key, now);
        swarm.run(&mut dht, &mut now);
        let held = |dht: &Dht| {
            let held = dht.nearest.iter().find(|(held, ..)| *held == key);
            held.map(|(_, _, nodes)| nodes.clone()).unwrap()
        };
        let nodes = held(&dht);
        let lost = nodes[0].0;
        swarm.mute = vec![lost];
        dht.get(key, now);
        swarm.run(&mut dht, &mut now);
        assert!(held(&dht).iter().all(|(address, _)| *address != lost));
        swarm.mute.clear();
        dht.get(key, now);
        swarm.run(&mut dht, &mut now);
        assert_eq!(held(&dht), nodes);
    }

    #[test]
    fn a_lookup_that_hardly_any_node_answered_is_not_remembered() {
        let item = signed(5, 42, b"addresses");
        let target = target(&item.key);
        for (answering, stored) in [(1, CLOSEST), (ENOUGH - 1, CLOSEST), (ENOUGH, ENOUGH)] {
            let mut swarm = Swarm::new(40);
            swarm
                .nodes
                .sort_by_key(|node| distance(&Some(node.id), &target));
            let silent = swarm.nodes[answering..].iter();
            swarm.mute = silent.map(|node| node.address).collect();
            let mut now = Instant::now();
            let mut dht = Dht::new([7; 20], [7; 32]);
            dht.boot(vec![swarm.nodes[0].address]);
            dht.get(item.key, now);
            swarm.run(&mut dht, &mut now);
            swarm.mute.clear();
            dht.put(item.clone(), now);
            let done = swarm.run(&mut dht, &mut now);
            assert_eq!(done, [Done::Put(item.key, stored, None)], "{answering}");
        }
    }

    #[test]
    fn a_lookup_from_memory_takes_only_closer_referrals_and_a_false_id_counts_as_silence() {
        let mut dht = Dht::new([7; 20], [7; 32]);
        let key = [4; 32];
        dht.get(key, Instant::now());
        let target = target(&key);
        let rank = |rank: u8| -> [u8; 20] {
            std::array::from_fn(|byte| match byte {
                0 => target[0] ^ rank,
                _ => target[byte],
            })
        };
        let (referrer, liar) = (voter(0), voter(1));
        let asked = |id: [u8; 20], transaction: u32, address: SocketAddrV4| Candidate {
            address,
            id: Some(id),
            state: State::Asked(transaction, Instant::now(), 0),
        };
        dht.queries[0].narrow = true;
        dht.queries[0].candidates =
            vec![asked(rank(0x40), 0, referrer), asked(rank(0x41), 1, liar)];
        let closer = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 1), 6881);
        let farther = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 2), 6881);
        let referred = [(rank(0x01), closer), (rank(0x80), farther)];
        dht.datagram(
            referrer,
            &answer(&rank(0x40), 0, None, &referred),
            Instant::now(),
        );
        let listed: Vec<SocketAddrV4> = dht.queries[0]
            .candidates
            .iter()
            .map(|candidate| candidate.address)
            .collect();
        assert!(listed.contains(&closer) && !listed.contains(&farther));
        dht.datagram(liar, &answer(&rank(0x02), 1, None, &[]), Instant::now());
        let lied = dht.queries[0]
            .candidates
            .iter()
            .find(|candidate| candidate.address == liar);
        assert!(matches!(lied.unwrap().state, State::Failed));
        assert!(dht.known.iter().all(|(address, _)| *address != liar));
    }

    #[test]
    fn silent_nodes_time_out_and_unasked_replies_are_ignored() {
        let mut dht = Dht::new([1; 20], [1; 32]);
        let silent = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 1), 6881);
        dht.boot(vec![silent]);
        let mut now = Instant::now();
        dht.get([4; 32], now);
        let mut sent = Vec::new();
        assert!(
            dht.tick(now, &mut |_, bytes| sent.push(bytes.to_vec()))
                .is_empty()
        );
        assert_eq!(sent.len(), 1);
        let asked = decode(&sent[0]).unwrap();
        let transaction = u32::from_be_bytes(
            asked
                .get(b"t")
                .unwrap()
                .bytes()
                .unwrap()
                .try_into()
                .unwrap(),
        );
        let stranger = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 2), 6881);
        dht.datagram(
            stranger,
            &answer(&[3; 20], transaction, None, &[]),
            Instant::now(),
        );
        assert!(dht.known.is_empty());
        now += REQUEST;
        assert_eq!(dht.tick(now, &mut |_, _| {}), [Done::Got([4; 32], None)]);
    }

    #[test]
    fn lookups_wait_their_turn_once_the_requests_in_flight_reach_the_limit() {
        let mut dht = Dht::new([1; 20], [1; 32]);
        for index in 0..KNOWN as u8 {
            let address = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, index + 1), 6881);
            dht.heard_from(address, [index; 20]);
        }
        let now = Instant::now();
        for key in 0..FLIGHT / ALPHA + 2 {
            dht.get([key as u8; 32], now);
        }
        let mut sent = 0;
        dht.tick(now, &mut |_, _| sent += 1);
        assert_eq!(sent, FLIGHT);
        dht.tick(now, &mut |_, _| sent += 1);
        assert_eq!(sent, FLIGHT);
        let mut waited = dht.queries.last().unwrap().candidates.iter();
        assert!(waited.all(|candidate| matches!(candidate.state, State::Fresh)));
        dht.tick(now + REQUEST, &mut |_, _| sent += 1);
        assert_eq!(sent, 2 * FLIGHT);
    }

    #[test]
    fn a_lookup_that_waits_longer_than_the_deadline_for_its_turn_still_runs() {
        let mut dht = Dht::new([1; 20], [1; 32]);
        for index in 0..KNOWN as u8 {
            let address = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, index + 1), 6881);
            dht.heard_from(address, [index; 20]);
        }
        let start = Instant::now();
        let last = [(6 * FLIGHT / ALPHA) as u8; 32];
        for key in 0..=last[0] {
            dht.get([key; 32], start);
        }
        let asked = |dht: &Dht| {
            let query = dht.queries.iter().find(|query| query.key == last);
            let mut candidates = query.into_iter().flat_map(|query| &query.candidates);
            candidates.any(|candidate| matches!(candidate.state, State::Asked(..)))
        };
        let mut now = start;
        while !asked(&dht) && now < start + 2 * DEADLINE {
            let done = dht.tick(now, &mut |_, _| {});
            assert!(!done.contains(&Done::Got(last, None)));
            now += REQUEST;
        }
        assert!(asked(&dht) && now > start + DEADLINE);
    }
}
