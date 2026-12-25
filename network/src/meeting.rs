use std::net::{SocketAddr, SocketAddrV4};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use boringtun::x25519::{PublicKey, StaticSecret};
use ring::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, Nonce, UnboundKey};
use ring::signature::{Ed25519KeyPair, KeyPair};

use crate::core::{JOIN_PATIENCE, refusal, refusal_code};
use crate::dht::{Dht, Done, ENOUGH, Item};
use crate::door::Door;
use crate::invite::{Secret, invite};
use crate::key::{self, Bytes, Key, Signature};
use crate::pack::{self, take};
use crate::players::Refusal;

const CONTEXT: &[u8] = b"throwback network meeting";
const MAILBOX: &[u8] = b"throwback network mailbox";
const HOST: &[u8] = b"throwback network host";
const ENTRANCE: &[u8] = b"throwback network entrance";
const LETTER: &[u8] = b"throwback network letter";
const REPLY: &[u8] = b"throwback network reply";
const WARM: &[u8] = b"throwback network warm";
const REPUBLISH: Duration = Duration::from_secs(60 * 60);
const LOST: Duration = Duration::from_secs(20);
const RETRY: Duration = Duration::from_secs(30);
const PATIENCE: Duration = Duration::from_secs(5 * 60);
const SPACING: Duration = Duration::from_secs(60);
const CHECK: Duration = Duration::from_secs(5);
const HASTE: Duration = Duration::from_secs(1);
const RESEND: Duration = Duration::from_secs(10);
const BURST: u32 = 3;
const SKEW: i64 = 24 * 60 * 60 * 1000;
const FRESH: i64 = 3 * 60 * 1000;
pub const MEMBER: usize = 16;
const SEEN: u8 = 0;
const ACCEPTED: u8 = 1;
const REFUSED: u8 = 2;

#[derive(Debug, PartialEq)]
pub enum Found {
    Partner(Key, Vec<SocketAddr>),
    Joiner(Key, Box<Letter>),
    Accepted([u8; 32], Vec<SocketAddr>),
    Refused([u8; 32], Refusal),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Verdict {
    Seen,
    Accepted,
    Refused(Refusal),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Letter {
    pub guest: [u8; 32],
    pub key: Key,
    pub proof: Signature,
    pub name: String,
    pub addresses: Vec<SocketAddr>,
    pub created: i64,
    pub member: [u8; MEMBER],
    pub door: Option<[u8; 32]>,
}

pub struct Entrance<'a> {
    pub host: Key,
    pub door: &'a Door,
    pub secret: [u8; 32],
}

pub struct Caller<'a> {
    pub secret: &'a Secret,
    pub throwaway: &'a StaticSecret,
    pub proof: &'a Signature,
    pub name: &'a str,
    pub member: [u8; MEMBER],
}

struct Partner {
    player: Key,
    mine: Record,
    theirs: Record,
    published: Option<Instant>,
    failed: bool,
    lost: Option<Instant>,
    asked: Option<Instant>,
    pause: Duration,
    seq: i64,
    seen: i64,
}

struct Record {
    signer: Ed25519KeyPair,
    record: [u8; 32],
    cipher: LessSafeKey,
}

struct Post {
    network: Key,
    token: [u8; 32],
    secret: [u8; 32],
    sign: Vec<u8>,
    mailbox: Record,
    entrance: Record,
    host: Option<Record>,
    at: Option<Instant>,
    more: bool,
    last: Option<(i64, Vec<u8>)>,
    published: Option<Instant>,
    seq: i64,
    failed: bool,
}

struct Reply {
    guest: [u8; 32],
    door: Option<[u8; 32]>,
    verdict: Verdict,
    record: [u8; 32],
    published: Option<Instant>,
    seq: i64,
    until: Instant,
    failed: bool,
}

struct Way {
    public: [u8; 32],
    door: bool,
    seal: LessSafeKey,
    reply: Record,
}

struct Visit {
    secret: Secret,
    throwaway: StaticSecret,
    letter: Letter,
    mailbox: Record,
    entrance: Record,
    host: Record,
    closed: bool,
    fallback: Option<Way>,
    reached: Option<Way>,
    checked: Option<Instant>,
    at: Option<Instant>,
    seq: i64,
    raised: bool,
    heard: i64,
}

pub struct Meeting {
    secret: StaticSecret,
    own: Key,
    pub dht: Dht,
    partners: Vec<Partner>,
    posts: Vec<Post>,
    replies: Vec<Reply>,
    visit: Option<Visit>,
    noise: [u8; 32],
    addresses: Vec<SocketAddr>,
    rounds: u32,
    refilled: Option<Instant>,
    warm: bool,
    warming: Option<(Instant, [u8; 32], u64)>,
}

pub(crate) fn unix() -> i64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |since| since.as_millis() as i64)
}

fn nonce(seq: i64) -> Nonce {
    let mut bytes = [0; 12];
    bytes[4..].copy_from_slice(&seq.to_be_bytes());
    Nonce::assume_unique_for_key(bytes)
}

fn cipher(bytes: [u8; 32]) -> Option<LessSafeKey> {
    Some(LessSafeKey::new(
        UnboundKey::new(&CHACHA20_POLY1305, &bytes).ok()?,
    ))
}

fn shared(secret: &StaticSecret, public: [u8; 32]) -> Option<[u8; 32]> {
    let shared = secret.diffie_hellman(&PublicKey::from(public));
    shared.was_contributory().then(|| shared.to_bytes())
}

fn partner(secret: &StaticSecret, own: &Key, player: &Key) -> Option<Partner> {
    let shared = shared(secret, key::tunnel(player)?.0)?;
    let side = |from: &Key, to: &Key| record(&shared, &[CONTEXT, &from.0, &to.0].concat());
    Some(Partner {
        player: *player,
        mine: side(own, player)?,
        theirs: side(player, own)?,
        published: None,
        failed: false,
        lost: None,
        asked: None,
        pause: RETRY,
        seq: 0,
        seen: 0,
    })
}

fn record(seed: &[u8], context: &[u8]) -> Option<Record> {
    let derive = |label: &[u8]| key::derive::<32>(seed, &[context, label].concat());
    let signer = Ed25519KeyPair::from_seed_unchecked(&derive(b"key")).ok()?;
    Some(Record {
        record: signer.public_key().as_ref().try_into().ok()?,
        signer,
        cipher: cipher(derive(b"seal"))?,
    })
}

fn packed(addresses: &[SocketAddr]) -> Vec<u8> {
    let mut value = Vec::new();
    pack::put_all(&mut value, addresses);
    value
}

fn cover(
    seal: &LessSafeKey,
    record: &[u8; 32],
    noise: &[u8; 32],
    mut value: Vec<u8>,
    seq: i64,
) -> Option<Vec<u8>> {
    let place = [&record[..], &seq.to_be_bytes()].concat();
    let unique: [u8; 12] = key::derive(noise, &[&place[..], &value].concat());
    let nonce = Nonce::assume_unique_for_key(unique);
    seal.seal_in_place_append_tag(nonce, Aad::from(place), &mut value)
        .ok()?;
    Some([&unique[..], &value].concat())
}

fn uncover(seal: &LessSafeKey, record: &[u8; 32], value: &[u8], seq: i64) -> Option<Vec<u8>> {
    let (unique, sealed) = value.split_first_chunk::<12>()?;
    let mut sealed = sealed.to_vec();
    let nonce = Nonce::assume_unique_for_key(*unique);
    let place = Aad::from([&record[..], &seq.to_be_bytes()].concat());
    let length = seal.open_in_place(nonce, place, &mut sealed).ok()?.len();
    sealed.truncate(length);
    Some(sealed)
}

impl Record {
    fn sign(&self, value: Vec<u8>, seq: i64) -> Option<Item> {
        let signature = self.signer.sign(&Item::signable(seq, &value));
        Some(Item {
            key: self.record,
            seq,
            value,
            signature: signature.as_ref().try_into().ok()?,
        })
    }

    fn seal(&self, mut value: Vec<u8>, seq: i64) -> Option<Item> {
        let aad = Aad::from(self.record);
        self.cipher
            .seal_in_place_append_tag(nonce(seq), aad, &mut value)
            .ok()?;
        self.sign(value, seq)
    }

    fn share(&self, noise: &[u8; 32], value: Vec<u8>, seq: i64) -> Option<Item> {
        self.sign(cover(&self.cipher, &self.record, noise, value, seq)?, seq)
    }

    fn unveil(&self, item: &Item) -> Option<Vec<u8>> {
        uncover(&self.cipher, &self.record, &item.value, item.seq)
    }

    fn open(&self, item: &Item) -> Option<Vec<u8>> {
        let mut sealed = item.value.clone();
        let aad = Aad::from(self.record);
        let plain = self.cipher.open_in_place(nonce(item.seq), aad, &mut sealed);
        let length = plain.ok()?.len();
        sealed.truncate(length);
        Some(sealed)
    }
}

impl Letter {
    pub fn pack(&self, door: bool) -> Vec<u8> {
        let (created, length) = (self.created.to_be_bytes(), [self.name.len() as u8]);
        let mut plain = [&self.key.0[..], &self.proof.0, &created, &length].concat();
        plain.extend_from_slice(self.name.as_bytes());
        pack::put_all(&mut plain, &self.addresses);
        if door {
            plain.extend_from_slice(&self.member);
        }
        plain
    }

    pub fn parse(guest: [u8; 32], plain: &[u8], door: Option<[u8; 32]>) -> Option<Self> {
        let (mut plain, member) = match door {
            Some(_) => plain
                .split_last_chunk()
                .map(|(plain, member)| (plain, *member))?,
            None => (plain, [0; MEMBER]),
        };
        let (key, proof) = (Bytes(take(&mut plain)?), Bytes(take(&mut plain)?));
        let created = i64::from_be_bytes(take(&mut plain)?);
        if created < unix().saturating_sub(SKEW) {
            return None;
        }
        let [length] = take(&mut plain)?;
        let (name, addresses) = plain.split_at_checked(usize::from(length))?;
        Some(Self {
            guest,
            key,
            proof,
            name: std::str::from_utf8(name).ok()?.to_owned(),
            addresses: pack::sockets(addresses)?,
            created,
            member,
            door,
        })
    }
}

impl Visit {
    fn new(own: &Key, caller: &Caller<'_>) -> Option<Self> {
        Some(Self {
            secret: *caller.secret,
            throwaway: caller.throwaway.clone(),
            letter: Letter {
                guest: PublicKey::from(caller.throwaway).to_bytes(),
                key: *own,
                proof: *caller.proof,
                name: caller.name.to_owned(),
                addresses: Vec::new(),
                created: unix(),
                member: caller.member,
                door: None,
            },
            mailbox: record(caller.secret, MAILBOX)?,
            entrance: record(caller.secret, ENTRANCE)?,
            host: record(caller.secret, HOST)?,
            closed: false,
            fallback: None,
            reached: None,
            checked: None,
            at: None,
            seq: 0,
            raised: false,
            heard: 0,
        })
    }

    fn way(&self, item: &Item, door: bool) -> Option<Way> {
        let plain = match door {
            true => self.entrance.unveil(item)?,
            false => self.host.open(item)?,
        };
        let (host, rest) = plain.split_first_chunk::<32>()?;
        let host = Bytes(*host);
        let (invite, public) = match door {
            true => Door::parse(rest, &host).map(|door| (door.invite, door.public))?,
            false => (invite(rest.try_into().ok()?, &host), key::tunnel(&host)?.0),
        };
        let shared = (invite == self.secret).then(|| shared(&self.throwaway, public))??;
        Some(Way {
            public,
            door,
            seal: cipher(key::derive(&shared, LETTER))?,
            reply: record(&shared, REPLY)?,
        })
    }

    fn look(&mut self, key: &[u8; 32], item: Option<&Item>) -> bool {
        let door = *key == self.entrance.record;
        if !door && *key != self.host.record {
            return false;
        }
        if self.heard != 0 {
            return true;
        }
        let known = self.reached.as_ref().map(|way| way.public);
        match item.and_then(|item| self.way(item, door)) {
            Some(way) if !door => self.fallback = Some(way),
            Some(way) if known != Some(way.public) => (self.reached, self.at) = (Some(way), None),
            None if door => self.closed = true,
            _ => {}
        }
        if self.closed && self.reached.is_none() {
            self.reached = self.fallback.take();
        }
        true
    }

    fn pause(&self) -> Duration {
        match self.letter.member == [0; MEMBER] {
            true => RESEND * (256 + u32::from(self.letter.guest[0])) / 256,
            false => SPACING,
        }
    }

    fn write(&self, noise: &[u8; 32], seq: i64) -> Option<Item> {
        let way = self.reached.as_ref()?;
        let plain = self.letter.pack(way.door);
        let sealed = cover(&way.seal, &self.mailbox.record, noise, plain, seq)?;
        let value = [&self.letter.guest[..], &sealed].concat();
        self.mailbox.sign(value, seq)
    }
}

fn post(entrance: &Entrance<'_>, own: &Key) -> Option<Post> {
    let door = entrance.door;
    let host = match entrance.host == *own {
        true => Some(record(&door.invite, HOST)?),
        false => None,
    };
    Some(Post {
        network: door.network,
        token: door.token,
        secret: entrance.secret,
        sign: [&entrance.host.0[..], door.bytes()].concat(),
        mailbox: record(&door.invite, MAILBOX)?,
        entrance: record(&door.invite, ENTRANCE)?,
        host,
        at: None,
        more: false,
        last: None,
        published: None,
        seq: 0,
        failed: false,
    })
}

fn read(post: &Post, own: &StaticSecret, item: &Item) -> Option<Letter> {
    let (guest, sealed) = item.value.split_first_chunk::<32>()?;
    let open = |secret: &StaticSecret| {
        let seal = cipher(key::derive(&shared(secret, *guest)?, LETTER))?;
        uncover(&seal, &post.mailbox.record, sealed, item.seq)
    };
    if let Some(plain) = open(&StaticSecret::from(post.secret)) {
        return Letter::parse(*guest, &plain, Some(post.secret));
    }
    let plain = post.host.as_ref().and_then(|_| open(own))?;
    Letter::parse(*guest, &plain, None)
}

fn answer(
    reply: &Reply,
    own: &StaticSecret,
    noise: &[u8; 32],
    addresses: &[SocketAddr],
) -> Option<Item> {
    let secret = reply.door.map_or_else(|| own.clone(), StaticSecret::from);
    let answer = record(&shared(&secret, reply.guest)?, REPLY)?;
    let plain = match reply.verdict {
        Verdict::Seen => vec![SEEN],
        Verdict::Accepted => [&[ACCEPTED][..], &packed(addresses)].concat(),
        Verdict::Refused(refusal) => vec![REFUSED, refusal_code(refusal)],
    };
    match reply.door {
        Some(_) => answer.share(noise, plain, reply.seq),
        None => answer.seal(plain, reply.seq),
    }
}

impl Meeting {
    pub fn new(tunnel_secret: [u8; 32], own: Key, id: [u8; 20], draw: [u8; 32]) -> Self {
        Self {
            secret: StaticSecret::from(tunnel_secret),
            own,
            dht: Dht::new(id, draw),
            partners: Vec::new(),
            posts: Vec::new(),
            replies: Vec::new(),
            visit: None,
            noise: draw,
            addresses: Vec::new(),
            rounds: BURST,
            refilled: None,
            warm: false,
            warming: None,
        }
    }

    pub fn steer(
        &mut self,
        players: &[(Key, bool)],
        addresses: Vec<SocketAddr>,
        entrances: &[Entrance<'_>],
        caller: Option<Caller<'_>>,
        now: Instant,
    ) {
        let listed = |player: &Key| players.iter().any(|(listed, _)| listed == player);
        for gone in self
            .partners
            .extract_if(.., |partner| !listed(&partner.player))
        {
            self.dht.forget(&gone.mine.record);
            self.dht.forget(&gone.theirs.record);
        }
        for (player, _) in players {
            if !self
                .partners
                .iter()
                .any(|partner| partner.player == *player)
            {
                self.partners
                    .extend(partner(&self.secret, &self.own, player));
            }
        }
        let serves = |post: &Post, entrance: &Entrance<'_>| {
            (post.network, post.token) == (entrance.door.network, entrance.door.token)
        };
        let kept = |post: &Post| entrances.iter().any(|entrance| serves(post, entrance));
        for gone in self.posts.extract_if(.., |post| !kept(post)) {
            self.dht.forget(&gone.mailbox.record);
            self.dht.forget(&gone.entrance.record);
            if let Some(host) = &gone.host {
                self.dht.forget(&host.record);
            }
        }
        for entrance in entrances {
            if !self.posts.iter().any(|post| serves(post, entrance)) {
                self.posts.extend(post(entrance, &self.own));
            }
        }
        let same = |visit: &Visit| {
            let held = visit.throwaway.as_bytes();
            let caller = caller.as_ref();
            caller.is_some_and(|caller| caller.throwaway.as_bytes() == held)
        };
        if !self.visit.as_ref().is_some_and(same) {
            self.visit = caller.and_then(|caller| Visit::new(&self.own, &caller));
        }
        if self
            .refilled
            .is_some_and(|at| now.duration_since(at) >= SPACING)
        {
            self.rounds += 1;
            self.refilled = (self.rounds < BURST).then_some(now);
        }
        if addresses != self.addresses && self.rounds > 0 {
            self.rounds -= 1;
            self.refilled.get_or_insert(now);
            self.addresses = addresses;
            for partner in &mut self.partners {
                partner.published = None;
            }
        }
        if !self.dht.ready() {
            return;
        }
        if !self.warm {
            let due = self
                .warming
                .is_none_or(|(at, ..)| now.duration_since(at) >= CHECK);
            let target = key::derive::<32>(&self.noise, WARM);
            if due && self.dht.follow(target, None, now) {
                self.warming = Some((now, target, self.dht.answers()));
            }
            return;
        }
        let unix = unix();
        let due = |at: Option<Instant>, pause: Duration| {
            at.is_none_or(|at| now.duration_since(at) >= pause)
        };
        for post in &mut self.posts {
            if due(post.at, if post.more { HASTE } else { CHECK }) {
                let last = post.last.as_ref().map(|(seq, _)| *seq);
                post.more &= !self.dht.follow(post.mailbox.record, last, now);
                post.at = Some(now);
            }
            if due(post.published, REPUBLISH) || (post.failed && due(post.published, SPACING)) {
                post.seq = post.seq.saturating_add(1).max(unix);
                let sign = post
                    .entrance
                    .share(&self.noise, post.sign.clone(), post.seq);
                let host = post.host.as_ref().and_then(|host| {
                    let plain = [&self.own.0[..], &post.token].concat();
                    host.seal(plain, post.seq)
                });
                for item in sign.into_iter().chain(host) {
                    self.dht.put(item, now);
                }
                post.published = Some(now);
                post.failed = false;
            }
        }
        self.deliver(now);
        if let Some(visit) = self.visit.as_mut() {
            if visit.reached.is_some() {
                let moved = visit.at.is_some() && visit.letter.addresses != self.addresses;
                let raise = visit.at.is_none();
                if raise || (visit.heard == 0 && due(visit.at, visit.pause())) || moved {
                    visit.raised &= visit.at.is_none();
                    visit.seq = visit.seq.saturating_add(1).max(unix);
                    visit.letter.addresses.clone_from(&self.addresses);
                    if let Some(item) = visit.write(&self.noise, visit.seq) {
                        self.dht.put(item, now);
                    }
                    visit.at = Some(now);
                }
            }
            if due(visit.checked, CHECK) {
                if visit.heard == 0 {
                    self.dht.follow(visit.entrance.record, Some(0), now);
                }
                match &visit.reached {
                    Some(way) => {
                        self.dht.follow(way.reply.record, Some(visit.heard), now);
                    }
                    None => {
                        self.dht.follow(visit.host.record, Some(0), now);
                        self.dht.get(visit.mailbox.record, now);
                    }
                }
                visit.checked = Some(now);
            }
        }
        for partner in &mut self.partners {
            let up = players
                .iter()
                .any(|(player, up)| *player == partner.player && *up);
            match up {
                true => (partner.lost, partner.asked) = (None, None),
                false => _ = partner.lost.get_or_insert(now),
            }
            let since = |pause: Duration| {
                partner
                    .published
                    .is_none_or(|at| now.duration_since(at) >= pause)
            };
            let due = (partner.failed && since(SPACING)) || since(REPUBLISH);
            if due && !self.addresses.is_empty() {
                partner.seq = partner.seq.saturating_add(1).max(unix);
                if let Some(item) = partner.mine.seal(packed(&self.addresses), partner.seq) {
                    self.dht.put(item, now);
                }
                (partner.published, partner.failed) = (Some(now), false);
            }
            let down = partner
                .lost
                .is_some_and(|since| now.duration_since(since) >= LOST);
            let due = partner
                .asked
                .is_none_or(|at| now.duration_since(at) >= partner.pause);
            if down && due {
                self.dht
                    .follow(partner.theirs.record, Some(partner.seen), now);
                partner.pause = match partner.asked {
                    None => RETRY,
                    Some(_) => (partner.pause * 2).min(PATIENCE),
                };
                partner.asked = Some(now);
            }
        }
    }

    pub fn reply(
        &mut self,
        guest: [u8; 32],
        door: Option<[u8; 32]>,
        verdict: Verdict,
        now: Instant,
    ) {
        let same = |reply: &Reply| (reply.guest, reply.door) == (guest, door);
        let held = self.replies.iter().position(same);
        let held = held.map(|held| self.replies.remove(held));
        let (seq, until) = held.map_or((0, now + JOIN_PATIENCE), |held| (held.seq, held.until));
        self.replies.push(Reply {
            guest,
            door,
            verdict,
            record: [0; 32],
            published: None,
            seq,
            until,
            failed: false,
        });
        self.deliver(now);
    }

    fn deliver(&mut self, now: Instant) {
        self.replies.retain(|reply| reply.until > now);
        for reply in &mut self.replies {
            let again = |at: Instant| reply.failed && now.duration_since(at) >= SPACING;
            if !reply.published.is_none_or(again) {
                continue;
            }
            let lead = match reply.verdict {
                Verdict::Seen => Duration::ZERO,
                Verdict::Accepted | Verdict::Refused(_) => JOIN_PATIENCE,
            };
            let least = unix().saturating_add(lead.as_millis() as i64);
            reply.seq = reply.seq.saturating_add(1).max(least);
            if let Some(item) = answer(reply, &self.secret, &self.noise, &self.addresses) {
                reply.record = item.key;
                self.dht.put(item, now);
            }
            (reply.published, reply.failed) = (Some(now), false);
        }
    }

    #[cfg(test)]
    pub fn partners(&self) -> Vec<Key> {
        self.partners.iter().map(|partner| partner.player).collect()
    }

    pub fn tick(&mut self, now: Instant, send: &mut impl FnMut(SocketAddrV4, &[u8])) -> Vec<Found> {
        let done = self.dht.tick(now, send);
        done.into_iter()
            .filter_map(|done| self.settle(done))
            .collect()
    }

    fn settle(&mut self, done: Done) -> Option<Found> {
        if let Done::Got(key, _) = &done
            && let Some((_, warming, answers)) = self.warming
            && warming == *key
        {
            self.warm |= self.dht.answers() > answers;
        }
        if let (Done::Got(key, item), Some(visit)) = (&done, self.visit.as_mut())
            && visit.look(key, item.as_ref())
        {
            return None;
        }
        match done {
            Done::Got(key, Some(item)) => {
                let mut posts = self.posts.iter_mut();
                if let Some(post) = posts.find(|post| post.mailbox.record == key) {
                    let letter = Some((item.seq, item.value.clone()));
                    if post.last == letter {
                        return None;
                    }
                    let joiner = read(post, &self.secret, &item)?;
                    let last = post.last.as_ref().map(|(seq, _)| *seq);
                    let late = last.is_none() && item.seq < unix().saturating_sub(FRESH);
                    post.more |= last < Some(item.seq);
                    post.last = letter;
                    return (!late).then_some(Found::Joiner(post.network, Box::new(joiner)));
                }
                if let Some(visit) = self.visit.as_mut() {
                    let way = visit.reached.as_ref();
                    if let Some(way) = way.filter(|way| way.reply.record == key) {
                        if item.seq <= visit.heard {
                            return None;
                        }
                        let plain = match way.door {
                            true => way.reply.unveil(&item)?,
                            false => way.reply.open(&item)?,
                        };
                        visit.heard = item.seq;
                        let guest = visit.letter.guest;
                        return match plain.split_first()? {
                            (&ACCEPTED, addresses) => {
                                Some(Found::Accepted(guest, pack::sockets(addresses)?))
                            }
                            (&REFUSED, &[code]) => Some(Found::Refused(guest, refusal(code))),
                            _ => None,
                        };
                    }
                }
                let (player, addresses) = self.learn(key, &item)?;
                Some(Found::Partner(player, addresses))
            }
            Done::Got(key, None) => {
                let mut posts = self.posts.iter_mut();
                if let Some(post) = posts.find(|post| post.mailbox.record == key) {
                    post.last.get_or_insert_default();
                }
                None
            }
            Done::Put(key, stored, ahead) => {
                let mine = |visit: &&mut Visit| visit.mailbox.record == key;
                if let Some(visit) = self.visit.as_mut().filter(mine) {
                    if let Some(seq) = ahead {
                        visit.seq = visit.seq.max(seq);
                    }
                    if (ahead.is_some() || stored == 0) && !visit.raised {
                        (visit.at, visit.raised) = (None, true);
                    }
                    return None;
                }
                let ahead = ahead.filter(|seq| *seq <= unix().saturating_add(SKEW));
                if let Some(reply) = self.replies.iter_mut().find(|reply| reply.record == key) {
                    if reply.verdict == Verdict::Seen {
                        return None;
                    }
                    reply.failed = stored < ENOUGH && ahead.is_none();
                    if let Some(seq) = ahead {
                        (reply.seq, reply.published) = (reply.seq.max(seq), None);
                    }
                    return None;
                }
                let post = self.posts.iter_mut().find(|post| {
                    let host = post.host.as_ref().is_some_and(|host| host.record == key);
                    host || post.entrance.record == key
                });
                let (failed, held) = match post {
                    Some(post) => (&mut post.failed, &mut post.seq),
                    None => {
                        let mut partners = self.partners.iter_mut();
                        let partner = partners.find(|partner| partner.mine.record == key)?;
                        (&mut partner.failed, &mut partner.seq)
                    }
                };
                if let Some(seq) = ahead {
                    *held = (*held).max(seq);
                }
                *failed |= ahead.is_some() || stored < ENOUGH;
                None
            }
        }
    }

    fn learn(&mut self, key: [u8; 32], item: &Item) -> Option<(Key, Vec<SocketAddr>)> {
        let newer =
            |partner: &&mut Partner| partner.theirs.record == key && item.seq > partner.seen;
        let partner = self.partners.iter_mut().find(newer)?;
        let addresses = pack::sockets(&partner.theirs.open(item)?)?;
        partner.seen = item.seq;
        Some((partner.player, addresses))
    }
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, Ipv6Addr};

    use super::*;
    use crate::key::Identity;
    use crate::key::tests::identity;

    fn addresses() -> Vec<SocketAddr> {
        vec![
            SocketAddr::from((Ipv6Addr::new(0x2001, 0xdb8, 1, 2, 3, 4, 5, 6), 50_000)),
            SocketAddr::from((Ipv4Addr::new(192, 168, 1, 7), 50_000)),
        ]
    }

    const TICK: Duration = Duration::from_millis(250);
    const TOKEN: [u8; 32] = [5; 32];
    const PROOF: Signature = Bytes([3; 64]);
    const SECRET: [u8; 32] = [8; 32];
    const NETWORK: Key = Bytes([7; 32]);

    fn door(host: &Identity, token: [u8; 32]) -> Door {
        Door::seal(1, NETWORK, token, &SECRET, host)
    }

    fn entrance(host: Key, door: &Door) -> Entrance<'_> {
        Entrance {
            host,
            door,
            secret: SECRET,
        }
    }

    fn caller<'a>(secret: &'a Secret, throwaway: &'a StaticSecret) -> Caller<'a> {
        Caller {
            secret,
            throwaway,
            proof: &PROOF,
            name: "Joiner",
            member: [0; MEMBER],
        }
    }

    fn call(player: &Identity, code: &Secret, throwaway: &StaticSecret) -> Visit {
        let mut visit = Visit::new(&player.key(), &caller(code, throwaway)).unwrap();
        visit.letter.addresses = addresses();
        visit
    }

    fn shown(code: &Secret, host: &Identity, door: &Door, seq: i64) -> Item {
        let record = record(code, ENTRANCE).unwrap();
        let plain = [&host.key().0[..], door.bytes()].concat();
        record.share(&[2; 32], plain, seq).unwrap()
    }

    fn replied(verdict: Verdict, guest: [u8; 32], door: Option<[u8; 32]>, seq: i64) -> Reply {
        Reply {
            guest,
            door,
            verdict,
            record: [0; 32],
            published: None,
            seq,
            until: Instant::now(),
            failed: false,
        }
    }

    fn announce(code: &Secret, host: &Key, token: &[u8; 32], seq: i64) -> Item {
        let record = record(code, HOST).unwrap();
        let plain = [&host.0[..], token].concat();
        record.seal(plain, seq).unwrap()
    }

    fn sealed(partner: &Partner, addresses: &[SocketAddr], seq: i64) -> Option<Item> {
        partner.mine.seal(packed(addresses), seq)
    }

    fn opened(partner: &Partner, item: &Item) -> Option<Vec<SocketAddr>> {
        pack::sockets(&partner.theirs.open(item)?)
    }

    fn pair() -> (Partner, Partner) {
        let (first, second) = (identity(), identity());
        let one = StaticSecret::from(first.tunnel_secret());
        let two = StaticSecret::from(second.tunnel_secret());
        (
            partner(&one, &first.key(), &second.key()).unwrap(),
            partner(&two, &second.key(), &first.key()).unwrap(),
        )
    }

    #[test]
    fn each_side_reads_exactly_what_the_other_publishes() {
        let (first, second) = pair();
        assert_eq!(first.mine.record, second.theirs.record);
        assert_eq!(second.mine.record, first.theirs.record);
        assert_ne!(first.mine.record, first.theirs.record);
        let item = sealed(&first, &addresses(), 7).unwrap();
        assert_eq!(opened(&second, &item), Some(addresses()));
        assert_eq!(opened(&first, &item), None);
        let mut moved = item.clone();
        moved.seq = 8;
        assert_eq!(opened(&second, &moved), None);
    }

    #[test]
    fn a_stranger_can_neither_read_nor_find_a_record() {
        let (first, second) = pair();
        let (from, to) = (second.player, first.player);
        let outsider = StaticSecret::from(identity().tunnel_secret());
        let known = shared(&outsider, key::tunnel(&to).unwrap().0).unwrap();
        let guess = record(&known, &[CONTEXT, &from.0, &to.0].concat()).unwrap();
        let item = sealed(&first, &addresses(), 9).unwrap();
        assert_ne!(guess.record, item.key);
        assert_eq!(guess.open(&item), None);
        assert!(
            !item
                .value
                .windows(4)
                .any(|window| window == [192, 168, 1, 7])
        );
    }

    #[test]
    fn a_partner_that_leaves_the_lists_takes_its_lookups_along() {
        let (own, first, second) = (identity(), identity(), identity());
        let mut meeting = Meeting::new(own.tunnel_secret(), own.key(), [1; 20], [2; 32]);
        let now = Instant::now();
        let both = [(first.key(), true), (second.key(), true)];
        meeting.steer(&both, addresses(), &[], None, now);
        let records: Vec<[u8; 32]> = meeting
            .partners
            .iter()
            .flat_map(|partner| [partner.mine.record, partner.theirs.record])
            .collect();
        for record in &records {
            meeting.dht.get(*record, now);
        }
        meeting.steer(&both[..1], addresses(), &[], None, now);
        let kept: Vec<bool> = records
            .iter()
            .map(|record| meeting.dht.wants(record))
            .collect();
        assert_eq!(kept, [true, true, false, false]);
    }

    fn players(meeting: &Meeting, up: bool) -> Vec<(Key, bool)> {
        meeting
            .partners
            .iter()
            .map(|partner| (partner.player, up))
            .collect()
    }

    #[test]
    fn records_are_published_again_after_a_move_or_failure_and_lost_partners_are_looked_up() {
        let (own, other) = (identity(), identity());
        let mut meeting = Meeting::new(own.tunnel_secret(), own.key(), [1; 20], [2; 32]);
        meeting
            .dht
            .boot(vec![SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 1), 6881)]);
        let mut now = Instant::now();
        let listed = [(other.key(), true)];
        meeting.steer(&listed, addresses(), &[], None, now);
        assert_eq!(meeting.partners[0].published, None);
        let (_, lookup, _) = meeting.warming.unwrap();
        let record = meeting.partners[0].mine.record;
        assert_eq!(meeting.settle(Done::Got(lookup, None)), None);
        assert!(!meeting.warm);
        let begun = |meeting: &Meeting| meeting.warming.map(|(at, ..)| at);
        meeting.steer(&listed, addresses(), &[], None, now + CHECK);
        assert_eq!(begun(&meeting), Some(now));
        meeting.dht.forget(&lookup);
        meeting.steer(&listed, addresses(), &[], None, now + CHECK / 2);
        assert_eq!(begun(&meeting), Some(now));
        meeting.steer(&listed, addresses(), &[], None, now + CHECK);
        assert_eq!(begun(&meeting), Some(now + CHECK));
        let node = SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 2), 6881);
        meeting.dht.heard_from(node, [9; 20]);
        assert_eq!(meeting.settle(Done::Put(record, 8, None)), None);
        assert_eq!(meeting.settle(Done::Got([3; 32], None)), None);
        assert!(!meeting.warm);
        assert_eq!(meeting.settle(Done::Got(lookup, None)), None);
        assert!(meeting.warm);
        meeting.steer(&listed, addresses(), &[], None, now);
        let first = meeting.partners[0].published;
        assert_eq!(first, Some(now));
        now += Duration::from_secs(1);
        meeting.steer(&listed, addresses(), &[], None, now);
        assert_eq!(meeting.partners[0].published, first);
        let moved = vec![SocketAddr::from((Ipv4Addr::new(192, 168, 1, 8), 50_000))];
        meeting.steer(&listed, moved.clone(), &[], None, now);
        assert_eq!(meeting.partners[0].published, Some(now));
        let mut published = Vec::new();
        for step in 0..150 {
            now += Duration::from_secs(1);
            let flapping = if step % 2 == 0 {
                addresses()
            } else {
                moved.clone()
            };
            meeting.steer(&listed, flapping, &[], None, now);
            published.extend(meeting.partners[0].published.filter(|at| *at == now));
        }
        let start = first.unwrap();
        let offsets: Vec<u64> = published.iter().map(|at| (*at - start).as_secs()).collect();
        assert_eq!(offsets, [2, 61, 120]);
        let current = meeting.addresses.clone();
        let record = meeting.partners[0].mine.record;
        let last = meeting.partners[0].published.unwrap();
        assert_eq!(meeting.settle(Done::Put(record, ENOUGH - 1, None)), None);
        meeting.steer(
            &listed,
            current.clone(),
            &[],
            None,
            now + Duration::from_secs(1),
        );
        assert_eq!(meeting.partners[0].published, Some(last));
        now = last + SPACING;
        meeting.steer(&listed, current.clone(), &[], None, now);
        assert_eq!(meeting.partners[0].published, Some(now));
        assert_eq!(meeting.settle(Done::Put(record, ENOUGH, None)), None);
        meeting.steer(&listed, current.clone(), &[], None, now + SPACING);
        assert_eq!(meeting.partners[0].published, Some(now));
        let far = unix() + 2 * SKEW;
        assert_eq!(meeting.settle(Done::Put(record, 3, Some(far))), None);
        assert!(meeting.partners[0].seq < far);
        let ahead = unix() + SKEW / 2;
        let last = meeting.partners[0].published.unwrap();
        assert_eq!(meeting.settle(Done::Put(record, 3, Some(ahead))), None);
        meeting.steer(
            &listed,
            current.clone(),
            &[],
            None,
            now + Duration::from_secs(1),
        );
        assert_eq!(meeting.partners[0].published, Some(last));
        now = last + SPACING;
        meeting.steer(&listed, current, &[], None, now);
        assert_eq!(meeting.partners[0].published, Some(now));
        assert!(meeting.partners[0].seq > ahead);
        assert_eq!(meeting.settle(Done::Put(record, 3, Some(i64::MAX))), None);
        let partner = &mut meeting.partners[0];
        (partner.seq, partner.published) = (i64::MAX, None);
        meeting.steer(&listed, meeting.addresses.clone(), &[], None, now + SPACING);
        assert_eq!(meeting.partners[0].published, Some(now + SPACING));
        assert_eq!(meeting.partners[0].seq, i64::MAX);
        meeting.steer(&players(&meeting, false), moved.clone(), &[], None, now);
        assert_eq!(meeting.partners[0].asked, None);
        now += LOST;
        meeting.steer(&players(&meeting, false), moved.clone(), &[], None, now);
        assert_eq!(meeting.partners[0].asked, Some(now));
        let mut asked = vec![now];
        for _ in 0..1200 {
            now += Duration::from_secs(1);
            meeting.steer(&players(&meeting, false), moved.clone(), &[], None, now);
            asked.extend(meeting.partners[0].asked.filter(|at| *at == now));
        }
        let pauses: Vec<u64> = asked
            .windows(2)
            .map(|pair| (pair[1] - pair[0]).as_secs())
            .collect();
        assert_eq!(pauses, [30, 60, 120, 240, 300, 300]);
        meeting.steer(&players(&meeting, true), moved, &[], None, now);
        assert_eq!(meeting.partners[0].lost, None);
        meeting.steer(&[], Vec::new(), &[], None, now);
        assert!(meeting.partners.is_empty());
        assert!(meeting.warm);
    }

    fn warm(meeting: &mut Meeting, now: Instant) {
        meeting
            .dht
            .boot(vec![SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 1), 6881)]);
        meeting.steer(&[], addresses(), &[], None, now);
        let (_, check, _) = meeting.warming.unwrap();
        let node = SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 2), 6881);
        meeting.dht.heard_from(node, [9; 20]);
        assert_eq!(meeting.settle(Done::Got(check, None)), None);
        assert!(meeting.warm);
    }

    #[test]
    fn a_joiner_trusts_only_an_announcement_bound_to_the_code() {
        let (host, other) = (identity(), identity());
        let code = invite(&TOKEN, &host.key());
        let throwaway = StaticSecret::from([4; 32]);
        let visit = call(&identity(), &code, &throwaway);
        let way = |item: Item| visit.way(&item, false);
        assert!(way(announce(&code, &other.key(), &TOKEN, 1)).is_none());
        assert!(way(announce(&code, &host.key(), &[9; 32], 1)).is_none());
        let foreign = invite(&TOKEN, &other.key());
        assert!(way(announce(&foreign, &other.key(), &TOKEN, 1)).is_none());
        let found = way(announce(&code, &host.key(), &TOKEN, 1)).unwrap();
        let guest = visit.letter.guest;
        let shared = shared(&StaticSecret::from(host.tunnel_secret()), guest).unwrap();
        assert_eq!(found.reply.record, record(&shared, REPLY).unwrap().record);
    }

    #[test]
    fn a_joiner_trusts_only_a_door_its_host_signed_for_the_code() {
        let (host, other) = (identity(), identity());
        let code = invite(&TOKEN, &host.key());
        let throwaway = StaticSecret::from([4; 32]);
        let visit = call(&identity(), &code, &throwaway);
        let way = |item: Item| visit.way(&item, true);
        let real = door(&host, TOKEN);
        assert!(way(shown(&code, &other, &door(&other, TOKEN), 1)).is_none());
        assert!(way(shown(&code, &host, &door(&host, [9; 32]), 1)).is_none());
        assert!(way(shown(&code, &host, &door(&other, TOKEN), 1)).is_none());
        assert!(visit.way(&shown(&code, &host, &real, 1), false).is_none());
        let item = shown(&code, &host, &real, 1);
        let moved = Item {
            seq: 2,
            ..item.clone()
        };
        assert!(way(moved).is_none());
        let found = way(item).unwrap();
        let shared = shared(&StaticSecret::from(SECRET), visit.letter.guest).unwrap();
        assert_eq!(found.reply.record, record(&shared, REPLY).unwrap().record);
    }

    #[test]
    fn a_letter_opens_only_for_the_host_of_the_code() {
        let (host, holder, joiner) = (identity(), identity(), identity());
        let code = invite(&TOKEN, &host.key());
        let throwaway = StaticSecret::from([4; 32]);
        let mut visit = call(&joiner, &code, &throwaway);
        assert_eq!(visit.write(&[1; 32], 7), None);
        visit.reached = visit.way(&announce(&code, &host.key(), &TOKEN, 1), false);
        let item = visit.write(&[1; 32], 7).unwrap();
        let door = door(&host, TOKEN);
        let mailbox = post(&entrance(host.key(), &door), &host.key()).unwrap();
        assert_eq!(item.key, mailbox.mailbox.record);
        let secret = StaticSecret::from(host.tunnel_secret());
        let letter = read(&mailbox, &secret, &item).unwrap();
        assert_eq!(letter.guest, *PublicKey::from(&throwaway).as_bytes());
        assert_eq!((letter.key, letter.proof), (joiner.key(), PROOF));
        assert_eq!((letter.door, letter.member), (None, [0; MEMBER]));
        assert_eq!(
            (letter.name.as_str(), letter.addresses),
            ("Joiner", addresses())
        );
        assert!(unix() - letter.created < CHECK.as_millis() as i64);
        let other = StaticSecret::from(holder.tunnel_secret());
        assert_eq!(read(&mailbox, &other, &item), None);
        let fellow = post(&entrance(host.key(), &door), &holder.key()).unwrap();
        assert_eq!(read(&fellow, &secret, &item), None);
        let mut stranger = post(&entrance(host.key(), &door), &host.key()).unwrap();
        stranger.mailbox = record(&[6; 8], MAILBOX).unwrap();
        assert_eq!(read(&stranger, &secret, &item), None);
        assert!(
            !item
                .value
                .windows(4)
                .any(|window| window == [192, 168, 1, 7])
        );
        let again = visit.write(&[1; 32], 7).unwrap();
        assert_eq!(again.value, item.value);
        visit.letter.addresses.remove(0);
        let moved = visit.write(&[1; 32], 7).unwrap();
        assert_ne!(moved.value[32..44], item.value[32..44]);
        let mut broken = item.clone();
        broken.value[50] ^= 1;
        assert_eq!(read(&mailbox, &secret, &broken), None);
        let replayed = Item {
            seq: item.seq + 1,
            ..item.clone()
        };
        assert_eq!(read(&mailbox, &secret, &replayed), None);
        let dated = |visit: &mut Visit, created: i64| {
            visit.letter.created = created;
            visit.write(&[1; 32], 8).unwrap()
        };
        let behind = unix() - 60 * 60 * 1000;
        let letter = read(&mailbox, &secret, &dated(&mut visit, behind));
        assert_eq!(letter.map(|letter| letter.created), Some(behind));
        let stale = dated(&mut visit, unix() - SKEW - 1);
        assert_eq!(read(&mailbox, &secret, &stale), None);
    }

    #[test]
    fn a_letter_to_the_door_opens_for_every_player_and_can_be_passed_on() {
        let (host, fellow, joiner) = (identity(), identity(), identity());
        let code = invite(&TOKEN, &host.key());
        let throwaway = StaticSecret::from([4; 32]);
        let mut visit = call(&joiner, &code, &throwaway);
        visit.letter.member = [4; MEMBER];
        let door = door(&host, TOKEN);
        visit.reached = visit.way(&shown(&code, &host, &door, 1), true);
        let item = visit.write(&[1; 32], 7).unwrap();
        for player in [&host, &fellow] {
            let mailbox = post(&entrance(host.key(), &door), &player.key()).unwrap();
            let secret = StaticSecret::from(player.tunnel_secret());
            let letter = read(&mailbox, &secret, &item).unwrap();
            assert_eq!(
                (letter.key, letter.addresses.clone()),
                (joiner.key(), addresses())
            );
            assert_eq!((letter.door, letter.member), (Some(SECRET), [4; MEMBER]));
            let passed = Letter::parse(letter.guest, &letter.pack(true), Some(SECRET));
            assert_eq!(passed, Some(letter));
            let mut changed = post(&entrance(host.key(), &door), &player.key()).unwrap();
            changed.secret = [9; 32];
            assert_eq!(read(&changed, &secret, &item), None);
        }
    }

    #[test]
    fn a_joiner_posts_once_the_host_is_found_and_raises_its_letter_past_a_newer_one() {
        let (host, own) = (identity(), identity());
        let mut joiner = Meeting::new(own.tunnel_secret(), own.key(), [1; 20], [2; 32]);
        let mut now = Instant::now();
        warm(&mut joiner, now);
        let code = invite(&TOKEN, &host.key());
        let throwaway = StaticSecret::from([4; 32]);
        let joining = || Some(caller(&code, &throwaway));
        joiner.steer(&[], addresses(), &[], joining(), now);
        let visit = joiner.visit.as_ref().unwrap();
        assert_eq!((visit.checked, visit.at), (Some(now), None));
        let (lookup, door) = (visit.host.record, visit.entrance.record);
        assert_eq!(joiner.settle(Done::Got(door, None)), None);
        let forged = announce(&code, &own.key(), &TOKEN, 2);
        assert_eq!(joiner.settle(Done::Got(lookup, Some(forged))), None);
        now += CHECK / 2;
        joiner.steer(&[], addresses(), &[], joining(), now);
        let visit = joiner.visit.as_ref().unwrap();
        assert_eq!((visit.checked, visit.at), (Some(now - CHECK / 2), None));
        now += CHECK;
        joiner.steer(&[], addresses(), &[], joining(), now);
        assert_eq!(joiner.visit.as_ref().unwrap().checked, Some(now));
        let real = announce(&code, &host.key(), &TOKEN, 3);
        assert_eq!(joiner.settle(Done::Got(lookup, Some(real))), None);
        joiner.steer(&[], addresses(), &[], joining(), now);
        let letter = joiner.visit.as_ref().unwrap();
        assert_eq!(letter.at, Some(now));
        let (record, first) = (letter.mailbox.record, letter.seq);
        assert!(first > 0);
        let pause = letter.pause();
        assert!((RESEND..RESEND * 2).contains(&pause));
        now += pause - TICK;
        joiner.steer(&[], addresses(), &[], joining(), now);
        let letter = joiner.visit.as_ref().unwrap();
        assert_eq!((letter.seq, letter.at), (first, Some(now + TICK - pause)));
        let far = unix() + 3 * SKEW;
        assert_eq!(joiner.settle(Done::Put(record, 8, Some(far))), None);
        joiner.steer(&[], addresses(), &[], joining(), now);
        let letter = joiner.visit.as_ref().unwrap();
        assert!(letter.seq > far);
        assert_eq!(letter.at, Some(now));
        let farther = far + 1_000;
        let raised = now;
        now += Duration::from_secs(1);
        assert_eq!(joiner.settle(Done::Put(record, 8, Some(farther))), None);
        joiner.steer(&[], addresses(), &[], joining(), now);
        assert_eq!(joiner.visit.as_ref().unwrap().at, Some(raised));
        now = raised + pause;
        joiner.steer(&[], addresses(), &[], joining(), now);
        let letter = joiner.visit.as_ref().unwrap();
        assert_eq!(letter.at, Some(now));
        assert!(letter.seq > farther);
        let beaten = letter.seq + 1_000;
        now += Duration::from_secs(1);
        assert_eq!(joiner.settle(Done::Put(record, 8, Some(beaten))), None);
        joiner.steer(&[], addresses(), &[], joining(), now);
        let letter = joiner.visit.as_ref().unwrap();
        assert_eq!(letter.at, Some(now));
        assert!(letter.seq > beaten);
        let reposted = now;
        now += Duration::from_secs(1);
        assert_eq!(
            joiner.settle(Done::Put(record, 8, Some(beaten + 1_000))),
            None
        );
        joiner.steer(&[], addresses(), &[], joining(), now);
        assert_eq!(joiner.visit.as_ref().unwrap().at, Some(reposted));
        let again = StaticSecret::from([8; 32]);
        joiner.steer(&[], addresses(), &[], Some(caller(&code, &again)), now);
        assert!(joiner.visit.as_ref().unwrap().reached.is_none());
        joiner.steer(&[], addresses(), &[], None, now);
        assert!(joiner.visit.is_none());
    }

    #[test]
    fn a_joiner_writes_to_the_host_only_without_a_door_and_to_the_door_once_it_is_there() {
        let (host, own) = (identity(), identity());
        let mut joiner = Meeting::new(own.tunnel_secret(), own.key(), [1; 20], [2; 32]);
        let mut now = Instant::now();
        warm(&mut joiner, now);
        let code = invite(&TOKEN, &host.key());
        let throwaway = StaticSecret::from([4; 32]);
        let joining = || Some(caller(&code, &throwaway));
        joiner.steer(&[], addresses(), &[], joining(), now);
        let (host_at, door_at) = {
            let visit = joiner.visit.as_ref().unwrap();
            (visit.host.record, visit.entrance.record)
        };
        assert!(joiner.dht.wants(&host_at) && joiner.dht.wants(&door_at));
        let to = |joiner: &Meeting| {
            let visit = joiner.visit.as_ref().unwrap();
            (visit.reached.as_ref().map(|way| way.door), visit.at)
        };
        let announced = || Some(announce(&code, &host.key(), &TOKEN, 1));
        assert_eq!(joiner.settle(Done::Got(host_at, announced())), None);
        joiner.steer(&[], addresses(), &[], joining(), now);
        assert_eq!(to(&joiner), (None, None));
        assert_eq!(joiner.settle(Done::Got(door_at, None)), None);
        joiner.steer(&[], addresses(), &[], joining(), now);
        assert_eq!(to(&joiner), (Some(false), Some(now)));
        now += CHECK;
        joiner.steer(&[], addresses(), &[], joining(), now);
        assert_eq!(to(&joiner), (Some(false), Some(now - CHECK)));
        let real = door(&host, TOKEN);
        let open = || Some(shown(&code, &host, &real, 1));
        assert_eq!(joiner.settle(Done::Got(door_at, open())), None);
        joiner.steer(&[], addresses(), &[], joining(), now);
        assert_eq!(to(&joiner), (Some(true), Some(now)));
        let first = now;
        now += CHECK;
        assert_eq!(joiner.settle(Done::Got(door_at, open())), None);
        assert_eq!(joiner.settle(Done::Got(host_at, announced())), None);
        joiner.steer(&[], addresses(), &[], joining(), now);
        assert_eq!(to(&joiner), (Some(true), Some(first)));
    }

    #[test]
    fn a_reply_reaches_only_its_joiner_and_any_reply_ends_the_letters() {
        for sealed in [None, Some(SECRET)] {
            let (host, own) = (identity(), identity());
            let secret = StaticSecret::from(host.tunnel_secret());
            let mut joiner = Meeting::new(own.tunnel_secret(), own.key(), [1; 20], [2; 32]);
            let mut now = Instant::now();
            warm(&mut joiner, now);
            let code = invite(&TOKEN, &host.key());
            let throwaway = StaticSecret::from([4; 32]);
            let guest = *PublicKey::from(&throwaway).as_bytes();
            let joining = || Some(caller(&code, &throwaway));
            joiner.steer(&[], addresses(), &[], joining(), now);
            let visit = joiner.visit.as_ref().unwrap();
            let (lookup, door_at) = (visit.host.record, visit.entrance.record);
            let real = announce(&code, &host.key(), &TOKEN, 1);
            let open = sealed.map(|_| shown(&code, &host, &door(&host, TOKEN), 1));
            assert_eq!(joiner.settle(Done::Got(lookup, Some(real))), None);
            assert_eq!(joiner.settle(Done::Got(door_at, open)), None);
            joiner.steer(&[], addresses(), &[], joining(), now);
            let posted = joiner.visit.as_ref().unwrap().at;
            assert_eq!(posted, Some(now));
            let answer = |guest: [u8; 32], verdict: Verdict, seq: i64| {
                let reply = replied(verdict, guest, sealed, seq);
                answer(&reply, &secret, &[3; 32], &addresses()).unwrap()
            };
            let other = *PublicKey::from(&StaticSecret::from([7; 32])).as_bytes();
            let stray = answer(other, Verdict::Accepted, 5);
            assert_eq!(joiner.settle(Done::Got(stray.key, Some(stray))), None);
            let seen = answer(guest, Verdict::Seen, 6);
            let key = seen.key;
            assert_eq!(joiner.settle(Done::Got(key, Some(seen))), None);
            now += SPACING;
            joiner.steer(&[], addresses(), &[], joining(), now);
            let visit = joiner.visit.as_ref().unwrap();
            assert_eq!((visit.at, visit.checked), (posted, Some(now)));
            let accepted = answer(guest, Verdict::Accepted, 8);
            let found = joiner.settle(Done::Got(key, Some(accepted.clone())));
            assert_eq!(found, Some(Found::Accepted(guest, addresses())));
            assert_eq!(joiner.settle(Done::Got(key, Some(accepted))), None);
            let late = answer(guest, Verdict::Refused(Refusal::Declined), 7);
            assert_eq!(joiner.settle(Done::Got(key, Some(late))), None);
            let refused = answer(guest, Verdict::Refused(Refusal::Full), 9);
            let found = joiner.settle(Done::Got(key, Some(refused)));
            assert_eq!(found, Some(Found::Refused(guest, Refusal::Full)));
        }
    }

    #[test]
    fn a_joiner_the_host_has_seen_stays_with_the_host() {
        let (host, own) = (identity(), identity());
        let secret = StaticSecret::from(host.tunnel_secret());
        let mut joiner = Meeting::new(own.tunnel_secret(), own.key(), [1; 20], [2; 32]);
        let now = Instant::now();
        warm(&mut joiner, now);
        let code = invite(&TOKEN, &host.key());
        let throwaway = StaticSecret::from([4; 32]);
        let joining = || Some(caller(&code, &throwaway));
        joiner.steer(&[], addresses(), &[], joining(), now);
        let visit = joiner.visit.as_ref().unwrap();
        let (guest, lookup) = (visit.letter.guest, visit.host.record);
        let door_at = visit.entrance.record;
        let real = announce(&code, &host.key(), &TOKEN, 1);
        assert_eq!(joiner.settle(Done::Got(door_at, None)), None);
        assert_eq!(joiner.settle(Done::Got(lookup, Some(real))), None);
        joiner.steer(&[], addresses(), &[], joining(), now);
        let seen = replied(Verdict::Seen, guest, None, 6);
        let seen = answer(&seen, &secret, &[3; 32], &[]).unwrap();
        assert_eq!(joiner.settle(Done::Got(seen.key, Some(seen))), None);
        let open = shown(&code, &host, &door(&host, TOKEN), 1);
        assert_eq!(joiner.settle(Done::Got(door_at, Some(open))), None);
        let way = joiner.visit.as_ref().unwrap().reached.as_ref();
        assert!(way.is_some_and(|way| !way.door));
    }

    #[test]
    fn a_joiner_sends_its_letter_again_when_its_addresses_change_after_the_host_saw_it() {
        let (host, own) = (identity(), identity());
        let secret = StaticSecret::from(host.tunnel_secret());
        let mut joiner = Meeting::new(own.tunnel_secret(), own.key(), [1; 20], [2; 32]);
        let mut now = Instant::now();
        warm(&mut joiner, now);
        let code = invite(&TOKEN, &host.key());
        let throwaway = StaticSecret::from([4; 32]);
        let guest = *PublicKey::from(&throwaway).as_bytes();
        let joining = || Some(caller(&code, &throwaway));
        joiner.steer(&[], addresses(), &[], joining(), now);
        let visit = joiner.visit.as_ref().unwrap();
        let (lookup, door_at) = (visit.host.record, visit.entrance.record);
        let real = announce(&code, &host.key(), &TOKEN, 1);
        assert_eq!(joiner.settle(Done::Got(door_at, None)), None);
        assert_eq!(joiner.settle(Done::Got(lookup, Some(real))), None);
        joiner.steer(&[], addresses(), &[], joining(), now);
        let posted = joiner.visit.as_ref().unwrap().at;
        assert_eq!(joiner.visit.as_ref().unwrap().letter.addresses, addresses());
        let seen = replied(Verdict::Seen, guest, None, 6);
        let seen = answer(&seen, &secret, &[3; 32], &[]).unwrap();
        assert_eq!(joiner.settle(Done::Got(seen.key, Some(seen))), None);
        now += SPACING;
        joiner.steer(&[], addresses(), &[], joining(), now);
        assert_eq!(joiner.visit.as_ref().unwrap().at, posted);
        let mut moved = addresses();
        moved.push(SocketAddr::from((Ipv4Addr::new(198, 51, 100, 9), 4_000)));
        now += Duration::from_secs(1);
        joiner.steer(&[], moved.clone(), &[], joining(), now);
        let visit = joiner.visit.as_ref().unwrap();
        assert_eq!((visit.at, &visit.letter.addresses), (Some(now), &moved));
        let (mailbox, newer) = (visit.mailbox.record, visit.seq + 5);
        assert_eq!(joiner.settle(Done::Put(mailbox, 3, Some(newer))), None);
        now += Duration::from_secs(1);
        joiner.steer(&[], moved.clone(), &[], joining(), now);
        assert_eq!(joiner.visit.as_ref().unwrap().at, Some(now));
        moved.push(SocketAddr::from((Ipv4Addr::new(198, 51, 100, 10), 4_000)));
        now += Duration::from_secs(1);
        joiner.steer(&[], moved.clone(), &[], joining(), now);
        assert_eq!(joiner.settle(Done::Put(mailbox, 0, None)), None);
        now += Duration::from_secs(1);
        joiner.steer(&[], moved.clone(), &[], joining(), now);
        assert_eq!(joiner.visit.as_ref().unwrap().at, Some(now));
    }

    #[test]
    fn a_player_who_comes_back_leaves_the_mailbox_to_newcomers() {
        let (host, own) = (identity(), identity());
        let mut player = Meeting::new(own.tunnel_secret(), own.key(), [1; 20], [2; 32]);
        let start = Instant::now();
        warm(&mut player, start);
        let door = door(&host, TOKEN);
        let throwaway = StaticSecret::from([4; 32]);
        let coming = || Caller {
            member: [4; MEMBER],
            ..caller(&door.invite, &throwaway)
        };
        player.steer(&[], addresses(), &[], Some(coming()), start);
        let entrance = player.visit.as_ref().unwrap().entrance.record;
        let open = shown(&door.invite, &host, &door, 1);
        assert_eq!(player.settle(Done::Got(entrance, Some(open))), None);
        for (wait, written) in [
            (Duration::ZERO, start),
            (SPACING - TICK, start),
            (SPACING, start + SPACING),
        ] {
            player.steer(&[], addresses(), &[], Some(coming()), start + wait);
            assert_eq!(player.visit.as_ref().unwrap().at, Some(written));
        }
    }

    #[test]
    fn newcomers_who_write_at_the_same_moment_are_all_heard_in_time() {
        let host = identity();
        let door = door(&host, TOKEN);
        let mut now = Instant::now();
        let meeting = |player: &Identity| {
            let mut meeting = Meeting::new(player.tunnel_secret(), player.key(), [1; 20], [2; 32]);
            warm(&mut meeting, now);
            meeting
        };
        let mut meetings = vec![meeting(&host)];
        meetings.extend((0..24).map(|_| meeting(&identity())));
        let throwaways: Vec<_> = (0..24).map(|seed| StaticSecret::from([seed; 32])).collect();
        let mut held: Vec<Item> = Vec::new();
        let mut running = Vec::new();
        for _ in 0..JOIN_PATIENCE.as_secs() * 4 {
            now += TICK;
            for (index, meeting) in meetings.iter_mut().enumerate() {
                match index.checked_sub(1) {
                    Some(joiner) => {
                        let caller = caller(&door.invite, &throwaways[joiner]);
                        meeting.steer(&[], addresses(), &[], Some(caller), now);
                    }
                    None => {
                        let entrances = [entrance(host.key(), &door)];
                        meeting.steer(&[], addresses(), &entrances, None, now);
                    }
                }
                let started = meeting.dht.drain();
                if started.iter().any(|(_, store)| store.is_some()) {
                    std::thread::sleep(Duration::from_millis(1));
                }
                running.extend(started.into_iter().map(|(key, store)| {
                    let takes = Duration::from_secs(1 + u64::from(store.is_some()));
                    (now + takes, index, key, store)
                }));
            }
            for (_, index, key, store) in running.extract_if(.., |(at, ..)| *at <= now) {
                let done = match store {
                    Some(item) => {
                        held.retain(|held| held.key != key);
                        held.push(item);
                        Done::Put(key, 8, None)
                    }
                    None => Done::Got(key, held.iter().find(|held| held.key == key).cloned()),
                };
                if let Some(Found::Joiner(_, letter)) = meetings[index].settle(done) {
                    meetings[0].reply(letter.guest, letter.door, Verdict::Seen, now);
                }
            }
        }
        let heard = |meeting: &Meeting| meeting.visit.as_ref().map(|visit| visit.heard != 0);
        assert!(
            meetings[1..]
                .iter()
                .all(|joiner| heard(joiner) == Some(true))
        );
    }

    #[test]
    fn a_reply_that_too_few_nodes_stored_is_put_again_until_its_request_ends() {
        let own = identity();
        let mut host = Meeting::new(own.tunnel_secret(), own.key(), [1; 20], [2; 32]);
        let first = Instant::now();
        warm(&mut host, first);
        let guest = |seed: u8| *PublicKey::from(&StaticSecret::from([seed; 32])).as_bytes();
        host.reply(guest(4), None, Verdict::Seen, first);
        let now = first + CHECK;
        host.reply(guest(4), None, Verdict::Accepted, now);
        assert_eq!(host.replies.len(), 1);
        host.reply(guest(5), Some(SECRET), Verdict::Accepted, now);
        let (lost, kept) = (host.replies[0].record, host.replies[1].record);
        let published = |host: &Meeting| {
            host.replies
                .iter()
                .map(|reply| reply.published)
                .collect::<Vec<_>>()
        };
        assert_eq!(host.settle(Done::Put(lost, ENOUGH - 1, None)), None);
        assert_eq!(host.settle(Done::Put(kept, ENOUGH, None)), None);
        host.steer(&[], addresses(), &[], None, now + SPACING / 2);
        assert_eq!(published(&host), [Some(now); 2]);
        host.steer(&[], addresses(), &[], None, now + SPACING);
        assert_eq!(published(&host), [Some(now + SPACING), Some(now)]);
        assert_eq!(host.settle(Done::Put(lost, ENOUGH - 1, None)), None);
        host.steer(&[], addresses(), &[], None, first + JOIN_PATIENCE);
        assert_eq!(published(&host), [Some(now)]);
        host.steer(&[], addresses(), &[], None, now + JOIN_PATIENCE);
        assert!(host.replies.is_empty());
    }

    #[test]
    fn an_answer_goes_past_the_one_of_another_player_and_a_mere_seen_does_not() {
        let own = identity();
        let mut player = Meeting::new(own.tunnel_secret(), own.key(), [1; 20], [2; 32]);
        let mut now = Instant::now();
        warm(&mut player, now);
        let guest = *PublicKey::from(&StaticSecret::from([4; 32])).as_bytes();
        for (verdict, raised) in [
            (Verdict::Seen, false),
            (Verdict::Accepted, true),
            (Verdict::Refused(Refusal::Declined), true),
        ] {
            now += CHECK;
            player.reply(guest, Some(SECRET), verdict, now);
            let (key, first) = (player.replies[0].record, now);
            let newer = player.replies[0].seq + 1_000;
            assert_eq!(player.settle(Done::Put(key, 0, Some(newer))), None);
            now += CHECK;
            player.steer(&[], addresses(), &[], None, now);
            let at = if raised { now } else { first };
            assert_eq!(player.replies[0].published, Some(at));
            assert_eq!(player.replies[0].seq > newer, raised);
            let far = unix() + 2 * SKEW;
            assert_eq!(player.settle(Done::Put(key, 3, Some(far))), None);
            player.steer(&[], addresses(), &[], None, now + CHECK);
            assert_eq!(player.replies[0].published, Some(at));
            assert!(player.replies[0].seq < far);
            assert_eq!(player.settle(Done::Put(key, 0, None)), None);
            assert_eq!(player.replies[0].failed, raised);
        }
    }

    #[test]
    fn a_decision_outranks_whatever_another_player_says_about_the_same_letter_later() {
        let guest = *PublicKey::from(&StaticSecret::from([4; 32])).as_bytes();
        let now = Instant::now();
        let said = |verdict: Verdict| {
            let own = identity();
            let mut player = Meeting::new(own.tunnel_secret(), own.key(), [1; 20], [2; 32]);
            warm(&mut player, now);
            player.reply(guest, Some(SECRET), Verdict::Seen, now);
            player.reply(guest, Some(SECRET), verdict, now);
            (player.replies[0].record, player.replies[0].seq)
        };
        for verdict in [Verdict::Accepted, Verdict::Refused(Refusal::Full)] {
            let (record, decided) = said(verdict);
            std::thread::sleep(Duration::from_millis(2));
            let (same, seen) = said(Verdict::Seen);
            assert_eq!(record, same);
            assert!(decided > seen + 100_000);
        }
    }

    #[test]
    fn a_number_a_guest_picks_stays_with_its_answer() {
        let (own, other) = (identity(), identity());
        let mut player = Meeting::new(own.tunnel_secret(), own.key(), [1; 20], [2; 32]);
        let now = Instant::now();
        warm(&mut player, now);
        let guest = *PublicKey::from(&StaticSecret::from([4; 32])).as_bytes();
        player.reply(guest, Some(SECRET), Verdict::Accepted, now);
        let (record, far) = (player.replies[0].record, unix() + SKEW / 2);
        assert_eq!(player.settle(Done::Put(record, 0, Some(far))), None);
        player.steer(&[(other.key(), true)], addresses(), &[], None, now);
        assert!(player.replies[0].seq > far && player.partners[0].seq < far);
    }

    #[test]
    fn the_host_checks_its_mailbox_and_hands_on_each_changed_letter_once() {
        let own = identity();
        let mut host = Meeting::new(own.tunnel_secret(), own.key(), [1; 20], [2; 32]);
        let mut now = Instant::now();
        warm(&mut host, now);
        let door = door(&own, TOKEN);
        let entrances = || [entrance(own.key(), &door)];
        host.steer(&[], addresses(), &entrances(), None, now);
        let checked = host.posts[0].at;
        now += CHECK / 2;
        host.steer(&[], addresses(), &entrances(), None, now);
        assert_eq!(host.posts[0].at, checked);
        now += CHECK;
        host.steer(&[], addresses(), &entrances(), None, now);
        assert_eq!(host.posts[0].at, Some(now));
        let joiner = identity();
        let code = invite(&TOKEN, &own.key());
        let throwaway = StaticSecret::from([4; 32]);
        let mut visit = call(&joiner, &code, &throwaway);
        visit.reached = visit.way(&announce(&code, &own.key(), &TOKEN, 1), false);
        let letter = |noise: u8, seq: i64| visit.write(&[noise; 32], seq);
        let record = host.posts[0].mailbox.record;
        let handed = |found: Option<Found>| match found {
            Some(Found::Joiner(network, letter)) => {
                network == NETWORK && letter.key == joiner.key()
            }
            _ => false,
        };
        assert_eq!(host.posts[0].last, None);
        assert_eq!(host.settle(Done::Got(record, None)), None);
        assert_eq!(host.posts[0].last, Some((0, Vec::new())));
        let fresh = unix();
        assert!(handed(host.settle(Done::Got(record, letter(1, fresh)))));
        assert_eq!(host.settle(Done::Got(record, None)), None);
        assert_eq!(host.settle(Done::Got(record, letter(1, fresh))), None);
        assert!(handed(host.settle(Done::Got(record, letter(2, fresh)))));
        let far = unix() + 3 * SKEW;
        assert!(handed(host.settle(Done::Got(record, letter(1, far)))));
        assert!(handed(host.settle(Done::Got(record, letter(1, fresh - 1)))));
        let renewed = super::tests::door(&own, [7; 32]);
        host.steer(
            &[],
            addresses(),
            &[entrance(own.key(), &renewed)],
            None,
            now,
        );
        let post = &host.posts[0];
        assert_ne!(post.mailbox.record, record);
        assert_eq!(post.last, None);
        assert!(!host.dht.wants(&record));
        assert_eq!(host.settle(Done::Got(record, letter(3, fresh))), None);
    }

    #[test]
    fn after_a_new_letter_the_mailbox_is_read_again_a_second_later() {
        let own = identity();
        let mut host = Meeting::new(own.tunnel_secret(), own.key(), [1; 20], [2; 32]);
        let start = Instant::now();
        warm(&mut host, start);
        let door = door(&own, TOKEN);
        let mailbox = record(&door.invite, MAILBOX).unwrap().record;
        let read = |host: &mut Meeting, ended: bool, after: Duration| {
            if ended {
                host.dht.drain();
            }
            let entrances = [entrance(own.key(), &door)];
            host.steer(&[], addresses(), &entrances, None, start + after);
            ended && host.dht.wants(&mailbox)
        };
        assert!(read(&mut host, true, Duration::ZERO));
        let mut visit = call(&identity(), &door.invite, &StaticSecret::from([4; 32]));
        visit.reached = visit.way(&shown(&door.invite, &own, &door, 1), true);
        let letter = visit.write(&[1; 32], unix());
        let found = host.settle(Done::Got(mailbox, letter.clone()));
        assert!(found.is_some());
        assert!(!read(&mut host, true, HASTE - TICK));
        host.dht.follow(mailbox, None, start);
        assert!(!read(&mut host, false, HASTE));
        assert!(!read(&mut host, true, 2 * HASTE - TICK));
        assert!(read(&mut host, true, 2 * HASTE));
        assert_eq!(host.settle(Done::Got(mailbox, letter)), None);
        assert!(!read(&mut host, true, 2 * HASTE + CHECK - TICK));
        assert!(read(&mut host, true, 2 * HASTE + CHECK));
    }

    #[test]
    fn a_letter_that_lay_there_for_minutes_before_the_first_look_counts_only_once_it_changes() {
        let own = identity();
        let now = Instant::now();
        let door = door(&own, TOKEN);
        let code = invite(&TOKEN, &own.key());
        let throwaway = StaticSecret::from([4; 32]);
        let mut visit = call(&identity(), &code, &throwaway);
        visit.reached = visit.way(&shown(&code, &own, &door, 1), true);
        let letter = |seq: i64| visit.write(&[1; 32], seq);
        for (age, taken) in [(FRESH - 60_000, true), (FRESH + 60_000, false)] {
            let mut host = Meeting::new(own.tunnel_secret(), own.key(), [1; 20], [2; 32]);
            warm(&mut host, now);
            host.steer(&[], addresses(), &[entrance(own.key(), &door)], None, now);
            let record = host.posts[0].mailbox.record;
            let old = unix() - age;
            let found = host.settle(Done::Got(record, letter(old)));
            assert_eq!(found.is_some(), taken);
            assert_eq!(host.settle(Done::Got(record, letter(old))), None);
            let again = host.settle(Done::Got(record, letter(old + 1)));
            assert!(matches!(again, Some(Found::Joiner(NETWORK, _))));
        }
    }

    #[test]
    fn the_host_announces_its_key_and_token_under_the_code_and_again_when_needed() {
        let own = identity();
        let mut host = Meeting::new(own.tunnel_secret(), own.key(), [1; 20], [2; 32]);
        let mut now = Instant::now();
        warm(&mut host, now);
        let door = door(&own, TOKEN);
        let entrances = || [entrance(own.key(), &door)];
        let published = |host: &Meeting| host.posts.first().and_then(|post| post.published);
        assert_eq!(published(&host), None);
        host.steer(&[], addresses(), &entrances(), None, now);
        assert_eq!(published(&host), Some(now));
        let post = &host.posts[0];
        let announced = post.host.as_ref().unwrap();
        let reader = record(&invite(&TOKEN, &own.key()), HOST).unwrap();
        let plain = [&own.key().0[..], &post.token].concat();
        let item = announced.seal(plain, 7).unwrap();
        assert_eq!(item.key, reader.record);
        let plain = [&own.key().0[..], &TOKEN].concat();
        assert_eq!(reader.open(&item), Some(plain));
        let (key, sign) = (announced.record, post.entrance.record);
        assert!(host.dht.wants(&key) && host.dht.wants(&sign));
        for lost in [key, sign] {
            let first = now;
            now += SPACING / 2;
            assert_eq!(host.settle(Done::Put(lost, ENOUGH - 1, None)), None);
            assert_eq!(host.settle(Done::Put(lost, 8, None)), None);
            host.steer(&[], addresses(), &entrances(), None, now);
            assert_eq!(published(&host), Some(first));
            now = first + SPACING;
            host.steer(&[], addresses(), &entrances(), None, now);
            assert_eq!(published(&host), Some(now));
        }
        let ahead = unix() + SKEW / 2;
        assert_eq!(host.settle(Done::Put(key, 8, Some(ahead))), None);
        host.steer(&[], addresses(), &entrances(), None, now + SPACING / 2);
        assert_eq!(published(&host), Some(now));
        now += SPACING;
        host.steer(&[], addresses(), &entrances(), None, now);
        assert_eq!(published(&host), Some(now));
        assert!(host.posts[0].seq > ahead);
        assert_eq!(host.settle(Done::Put(key, 8, None)), None);
        host.steer(&[], addresses(), &entrances(), None, now + REPUBLISH / 2);
        assert_eq!(published(&host), Some(now));
        now += REPUBLISH;
        host.steer(&[], addresses(), &entrances(), None, now);
        assert_eq!(published(&host), Some(now));
        now += Duration::from_secs(1);
        let renewed = super::tests::door(&own, [6; 32]);
        host.steer(
            &[],
            addresses(),
            &[entrance(own.key(), &renewed)],
            None,
            now,
        );
        assert_eq!(published(&host), Some(now));
        assert_ne!(host.posts[0].host.as_ref().unwrap().record, key);
        assert!(!host.dht.wants(&key) && !host.dht.wants(&sign));
    }

    #[test]
    fn a_player_who_is_not_the_host_shows_only_the_door() {
        let (host, own) = (identity(), identity());
        let mut player = Meeting::new(own.tunnel_secret(), own.key(), [1; 20], [2; 32]);
        let now = Instant::now();
        warm(&mut player, now);
        let door = door(&host, TOKEN);
        let code = invite(&TOKEN, &host.key());
        player.steer(&[], addresses(), &[entrance(host.key(), &door)], None, now);
        let post = &player.posts[0];
        assert!(post.host.is_none());
        let item = post
            .entrance
            .share(&player.noise, post.sign.clone(), post.seq);
        assert!(player.dht.wants(&post.entrance.record));
        assert!(!player.dht.wants(&record(&code, HOST).unwrap().record));
        let visit = call(&identity(), &code, &StaticSecret::from([4; 32]));
        assert!(visit.way(&item.unwrap(), true).is_some());
    }

    #[test]
    fn a_player_without_a_network_of_their_own_neither_announces_nor_checks_a_mailbox() {
        let own = identity();
        let mut meeting = Meeting::new(own.tunnel_secret(), own.key(), [1; 20], [2; 32]);
        let mut now = Instant::now();
        warm(&mut meeting, now);
        let target = meeting.warming.map(|(_, target, _)| target);
        assert_eq!(target, Some(key::derive(&[2; 32], WARM)));
        let joiner = identity();
        let code = invite(&TOKEN, &own.key());
        let throwaway = StaticSecret::from([4; 32]);
        let mut visit = call(&joiner, &code, &throwaway);
        visit.reached = visit.way(&announce(&code, &own.key(), &TOKEN, 1), false);
        let letter = visit.write(&[1; 32], unix());
        let mailbox = record(&code, MAILBOX).unwrap().record;
        now += REPUBLISH;
        meeting.steer(&[], addresses(), &[], None, now);
        assert!(meeting.posts.is_empty() && !meeting.dht.wants(&mailbox));
        assert_eq!(meeting.settle(Done::Got(mailbox, letter.clone())), None);
        let door = door(&own, TOKEN);
        meeting.steer(&[], addresses(), &[entrance(own.key(), &door)], None, now);
        let post = &meeting.posts[0];
        assert_eq!((post.at, post.published), (Some(now), Some(now)));
        let found = meeting.settle(Done::Got(mailbox, letter));
        assert!(
            matches!(found, Some(Found::Joiner(NETWORK, letter)) if letter.key == joiner.key())
        );
        meeting.steer(&[], addresses(), &[], None, now + REPUBLISH);
        assert!(meeting.posts.is_empty() && !meeting.dht.wants(&mailbox));
    }

    #[test]
    fn several_posts_are_each_announced_and_checked_and_hand_on_their_network() {
        let own = identity();
        let mut host = Meeting::new(own.tunnel_secret(), own.key(), [1; 20], [2; 32]);
        let mut now = Instant::now();
        warm(&mut host, now);
        let tokens = [TOKEN, [6; 32]];
        let doors = [
            door(&own, TOKEN),
            Door::seal(1, Bytes([9; 32]), tokens[1], &SECRET, &own),
        ];
        let entrances = || doors.each_ref().map(|door| entrance(own.key(), door));
        host.steer(&[], addresses(), &entrances(), None, now);
        let stamps = |host: &Meeting| {
            let posts = host.posts.iter();
            posts
                .map(|post| (post.token, post.at, post.published))
                .collect::<Vec<_>>()
        };
        let both = [
            (TOKEN, Some(now), Some(now)),
            ([6; 32], Some(now), Some(now)),
        ];
        assert_eq!(stamps(&host), both);
        let joiner = identity();
        let throwaway = StaticSecret::from([4; 32]);
        for door in &doors {
            let code = door.invite;
            let mut visit = call(&joiner, &code, &throwaway);
            visit.reached = visit.way(&shown(&code, &own, door, 1), true);
            let letter = visit.write(&[1; 32], unix());
            let mailbox = record(&code, MAILBOX).unwrap().record;
            let found = host.settle(Done::Got(mailbox, letter));
            assert!(matches!(found, Some(Found::Joiner(network, _)) if network == door.network));
        }
        let failed = host.posts[1].host.as_ref().unwrap().record;
        assert_eq!(host.settle(Done::Put(failed, 0, None)), None);
        let first = now;
        now = first + SPACING;
        host.steer(&[], addresses(), &entrances(), None, now);
        let retried = [
            (TOKEN, Some(now), Some(first)),
            ([6; 32], Some(now), Some(now)),
        ];
        assert_eq!(stamps(&host), retried);
    }

    #[test]
    fn a_token_copied_by_another_host_closes_no_entrance() {
        let (host, copier, own) = (identity(), identity(), identity());
        let mut player = Meeting::new(own.tunnel_secret(), own.key(), [1; 20], [2; 32]);
        let now = Instant::now();
        warm(&mut player, now);
        let real = door(&host, TOKEN);
        let copied = Door::seal(1, Bytes([9; 32]), TOKEN, &SECRET, &copier);
        let entrances = [entrance(copier.key(), &copied), entrance(host.key(), &real)];
        player.steer(&[], addresses(), &entrances, None, now);
        let mailbox = record(&real.invite, MAILBOX).unwrap().record;
        assert!(player.dht.wants(&mailbox));
        player.steer(&[], addresses(), &entrances[..1], None, now);
        assert!(!player.dht.wants(&mailbox));
    }

    #[test]
    fn a_new_token_replaces_only_its_post() {
        let own = identity();
        let mut host = Meeting::new(own.tunnel_secret(), own.key(), [1; 20], [2; 32]);
        let mut now = Instant::now();
        warm(&mut host, now);
        let doors = [[7; 32], [6; 32], TOKEN].map(|token| door(&own, token));
        let entrances = |first: usize| [first, 1].map(|place| entrance(own.key(), &doors[place]));
        host.steer(&[], addresses(), &entrances(2), None, now);
        let kept = &host.posts[1];
        let held = (kept.token, kept.at, kept.published, kept.seq);
        let gone = host.posts[0].mailbox.record;
        now += CHECK / 2;
        host.steer(&[], addresses(), &entrances(0), None, now);
        let tokens: Vec<[u8; 32]> = host.posts.iter().map(|post| post.token).collect();
        assert_eq!(tokens, [[6; 32], [7; 32]]);
        let kept = &host.posts[0];
        assert_eq!((kept.token, kept.at, kept.published, kept.seq), held);
        let fresh = &host.posts[1];
        assert_eq!((fresh.at, fresh.published), (Some(now), Some(now)));
        assert!(!host.dht.wants(&gone));
    }

    #[test]
    fn only_newer_records_of_a_partner_are_handed_on() {
        let (first, second) = pair();
        let (player, key) = (second.player, second.theirs.record);
        let own = identity();
        let mut meeting = Meeting::new(own.tunnel_secret(), own.key(), [1; 20], [2; 32]);
        meeting.partners.push(second);
        let fresh = sealed(&first, &addresses(), 5).unwrap();
        assert_eq!(meeting.learn(key, &fresh), Some((player, addresses())));
        assert_eq!(meeting.learn(key, &fresh), None);
        assert_eq!(
            meeting.learn(key, &sealed(&first, &addresses(), 4).unwrap()),
            None
        );
        assert_eq!(
            meeting.learn([3; 32], &sealed(&first, &addresses(), 6).unwrap()),
            None
        );
        let later = sealed(&first, &addresses()[..1], 6).unwrap();
        assert_eq!(
            meeting.learn(key, &later),
            Some((player, addresses()[..1].to_vec()))
        );
    }
}
