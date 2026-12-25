use std::net::{SocketAddr, SocketAddrV4};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use boringtun::x25519::{PublicKey, StaticSecret};
use ring::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, Nonce, UnboundKey};
use ring::signature::{Ed25519KeyPair, KeyPair};

use crate::core::{JOIN_PATIENCE, refusal, refusal_code};
use crate::dht::{Dht, Done, ENOUGH, Item};
use crate::invite::{Secret, invite};
use crate::key::{self, Bytes, Key, Signature};
use crate::pack::{self, take};
use crate::players::Refusal;

const CONTEXT: &[u8] = b"throwback network meeting";
const MAILBOX: &[u8] = b"throwback network mailbox";
const HOST: &[u8] = b"throwback network host";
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
const SEEN: u8 = 0;
const ACCEPTED: u8 = 1;
const REFUSED: u8 = 2;

#[derive(Debug, PartialEq)]
pub enum Found {
    Partner(Key, Vec<SocketAddr>),
    Joiner([u8; 32], Letter),
    Accepted([u8; 32], Vec<SocketAddr>),
    Refused([u8; 32], Refusal),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Verdict {
    Seen,
    Accepted,
    Refused(Refusal),
}

#[derive(Debug, PartialEq)]
pub struct Letter {
    pub guest: [u8; 32],
    pub key: Key,
    pub proof: Signature,
    pub name: String,
    pub addresses: Vec<SocketAddr>,
    pub created: i64,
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
    seen: i64,
}

struct Record {
    signer: Ed25519KeyPair,
    record: [u8; 32],
    cipher: LessSafeKey,
}

struct Post {
    token: [u8; 32],
    mailbox: Record,
    host: Record,
    at: Option<Instant>,
    more: bool,
    last: Option<(i64, Vec<u8>)>,
    published: Option<Instant>,
    seq: i64,
    failed: bool,
}

struct Reply {
    item: Item,
    published: Instant,
    until: Instant,
    failed: bool,
}

struct Visit {
    secret: Secret,
    throwaway: StaticSecret,
    plain: Vec<u8>,
    mailbox: Record,
    host: Record,
    reached: Option<(LessSafeKey, Record)>,
    checked: Option<Instant>,
    at: Option<Instant>,
    pause: Duration,
    seq: i64,
    raised: bool,
    heard: i64,
    sent: Vec<SocketAddr>,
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
    seq: i64,
    rounds: u32,
    refilled: Option<Instant>,
    warm: bool,
    warming: Option<(Instant, [u8; 32], u64)>,
}

fn unix() -> i64 {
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

impl Record {
    fn seal(&self, mut value: Vec<u8>, seq: i64) -> Option<Item> {
        let aad = Aad::from(self.record);
        self.cipher
            .seal_in_place_append_tag(nonce(seq), aad, &mut value)
            .ok()?;
        let signature = self.signer.sign(&Item::signable(seq, &value));
        Some(Item {
            key: self.record,
            seq,
            value,
            signature: signature.as_ref().try_into().ok()?,
        })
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

fn visit(
    own: &Key,
    secret: &Secret,
    throwaway: &StaticSecret,
    proof: &Signature,
    name: &str,
) -> Option<Visit> {
    let (created, length) = (unix().to_be_bytes(), [name.len() as u8]);
    let [first, ..] = PublicKey::from(throwaway).to_bytes();
    Some(Visit {
        secret: *secret,
        throwaway: throwaway.clone(),
        plain: [&own.0[..], &proof.0, &created, &length, name.as_bytes()].concat(),
        mailbox: record(secret, MAILBOX)?,
        host: record(secret, HOST)?,
        reached: None,
        checked: None,
        at: None,
        pause: RESEND * (256 + u32::from(first)) / 256,
        seq: 0,
        raised: false,
        heard: 0,
        sent: Vec::new(),
    })
}

fn reach(visit: &Visit, item: &Item) -> Option<(LessSafeKey, Record)> {
    let plain = visit.host.open(item)?;
    let (host, token) = plain.split_first_chunk::<32>()?;
    let (host, token) = (Bytes(*host), token.try_into().ok()?);
    if invite(&token, &host) != visit.secret {
        return None;
    }
    let shared = shared(&visit.throwaway, key::tunnel(&host)?.0)?;
    Some((
        cipher(key::derive(&shared, LETTER))?,
        record(&shared, REPLY)?,
    ))
}

fn write(visit: &Visit, noise: &[u8; 32], addresses: &[SocketAddr], seq: i64) -> Option<Item> {
    let (seal, _) = visit.reached.as_ref()?;
    let mailbox = &visit.mailbox;
    let mut value = [&visit.plain[..], &packed(addresses)].concat();
    let unique: [u8; 12] = key::derive(
        noise,
        &[&mailbox.record[..], &seq.to_be_bytes(), &value].concat(),
    );
    let aad = Aad::from([&mailbox.record[..], &seq.to_be_bytes()].concat());
    let nonce = Nonce::assume_unique_for_key(unique);
    seal.seal_in_place_append_tag(nonce, aad, &mut value).ok()?;
    let guest = PublicKey::from(&visit.throwaway);
    let value = [guest.as_bytes(), &unique[..], &value].concat();
    let signature = mailbox.signer.sign(&Item::signable(seq, &value));
    Some(Item {
        key: mailbox.record,
        seq,
        value,
        signature: signature.as_ref().try_into().ok()?,
    })
}

fn read(secret: &StaticSecret, mailbox: &Record, item: &Item) -> Option<Letter> {
    let (guest, rest) = item.value.split_first_chunk::<32>()?;
    let (unique, sealed) = rest.split_first_chunk::<12>()?;
    let seal = cipher(key::derive(&shared(secret, *guest)?, LETTER))?;
    let mut sealed = sealed.to_vec();
    let nonce = Nonce::assume_unique_for_key(*unique);
    let aad = Aad::from([&mailbox.record[..], &item.seq.to_be_bytes()].concat());
    let mut plain: &[u8] = seal.open_in_place(nonce, aad, &mut sealed).ok()?;
    let (key, proof) = (Bytes(take(&mut plain)?), Bytes(take(&mut plain)?));
    let created = i64::from_be_bytes(take(&mut plain)?);
    if created < unix().saturating_sub(SKEW) {
        return None;
    }
    let [length] = take(&mut plain)?;
    let (name, addresses) = plain.split_at_checked(usize::from(length))?;
    Some(Letter {
        guest: *guest,
        key,
        proof,
        name: std::str::from_utf8(name).ok()?.to_owned(),
        addresses: pack::sockets(addresses)?,
        created,
    })
}

fn answer(
    secret: &StaticSecret,
    guest: [u8; 32],
    verdict: Verdict,
    addresses: &[SocketAddr],
    seq: i64,
) -> Option<Item> {
    let answer = record(&shared(secret, guest)?, REPLY)?;
    let plain = match verdict {
        Verdict::Seen => vec![SEEN],
        Verdict::Accepted => [&[ACCEPTED][..], &packed(addresses)].concat(),
        Verdict::Refused(refusal) => vec![REFUSED, refusal_code(refusal)],
    };
    answer.seal(plain, seq)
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
            seq: 0,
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
        tokens: &[[u8; 32]],
        joining: Option<(&Secret, &StaticSecret, &Signature, &str)>,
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
        for gone in self
            .posts
            .extract_if(.., |post| !tokens.contains(&post.token))
        {
            self.dht.forget(&gone.mailbox.record);
            self.dht.forget(&gone.host.record);
        }
        for token in tokens {
            if self.posts.iter().any(|post| post.token == *token) {
                continue;
            }
            let secret = invite(token, &self.own);
            let records = record(&secret, MAILBOX).zip(record(&secret, HOST));
            self.posts.extend(records.map(|(mailbox, host)| Post {
                token: *token,
                mailbox,
                host,
                at: None,
                more: false,
                last: None,
                published: None,
                seq: 0,
                failed: false,
            }));
        }
        let same = |visit: &Visit| {
            let held = visit.throwaway.as_bytes();
            joining.is_some_and(|(_, throwaway, ..)| throwaway.as_bytes() == held)
        };
        if !self.visit.as_ref().is_some_and(same) {
            self.visit = joining.and_then(|(secret, throwaway, proof, name)| {
                visit(&self.own, secret, throwaway, proof, name)
            });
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
                let plain = [&self.own.0[..], &post.token].concat();
                if let Some(item) = post.host.seal(plain, post.seq) {
                    self.dht.put(item, now);
                }
                post.published = Some(now);
                post.failed = false;
            }
        }
        self.replies.retain(|reply| reply.until > now);
        for reply in &mut self.replies {
            if reply.failed && now.duration_since(reply.published) >= SPACING {
                self.dht.put(reply.item.clone(), now);
                (reply.published, reply.failed) = (now, false);
            }
        }
        if let Some(visit) = self.visit.as_mut() {
            match &visit.reached {
                None if due(visit.checked, CHECK) => {
                    self.dht.follow(visit.host.record, Some(0), now);
                    self.dht.get(visit.mailbox.record, now);
                    visit.checked = Some(now);
                }
                None => {}
                Some((_, reply)) => {
                    let moved = visit.at.is_some() && visit.sent != self.addresses;
                    let raise = visit.at.is_none();
                    if raise || (visit.heard == 0 && due(visit.at, visit.pause)) || moved {
                        visit.raised &= visit.at.is_none();
                        visit.seq = visit.seq.saturating_add(1).max(unix);
                        if let Some(item) = write(visit, &self.noise, &self.addresses, visit.seq) {
                            self.dht.put(item, now);
                        }
                        visit.at = Some(now);
                        visit.sent.clone_from(&self.addresses);
                    }
                    if due(visit.checked, CHECK) {
                        self.dht.follow(reply.record, Some(visit.heard), now);
                        visit.checked = Some(now);
                    }
                }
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
                self.seq = self.seq.saturating_add(1).max(unix);
                if let Some(item) = partner.mine.seal(packed(&self.addresses), self.seq) {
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

    pub fn reply(&mut self, guest: [u8; 32], verdict: Verdict, now: Instant) {
        self.seq = self.seq.saturating_add(1).max(unix());
        let Some(item) = answer(&self.secret, guest, verdict, &self.addresses, self.seq) else {
            return;
        };
        let same = |reply: &Reply| reply.item.key == item.key;
        let held = self.replies.iter().position(same);
        let until = held.map_or(now + JOIN_PATIENCE, |held| self.replies.remove(held).until);
        self.dht.put(item.clone(), now);
        self.replies.push(Reply {
            item,
            published: now,
            until,
            failed: false,
        });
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
        match done {
            Done::Got(key, Some(item)) => {
                let mut posts = self.posts.iter_mut();
                if let Some(post) = posts.find(|post| post.mailbox.record == key) {
                    let letter = Some((item.seq, item.value.clone()));
                    if post.last == letter {
                        return None;
                    }
                    let joiner = read(&self.secret, &post.mailbox, &item)?;
                    let last = post.last.as_ref().map(|(seq, _)| *seq);
                    post.more |= last < Some(item.seq);
                    post.last = letter;
                    return Some(Found::Joiner(post.token, joiner));
                }
                if let Some(visit) = self.visit.as_mut() {
                    if visit.host.record == key && visit.reached.is_none() {
                        visit.reached = reach(visit, &item);
                        return None;
                    }
                    let answer = visit.reached.as_ref().map(|(_, reply)| reply);
                    if let Some(reply) = answer.filter(|reply| reply.record == key) {
                        if item.seq <= visit.heard {
                            return None;
                        }
                        let plain = reply.open(&item)?;
                        visit.heard = item.seq;
                        let guest = *PublicKey::from(&visit.throwaway).as_bytes();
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
                if let Some(reply) = self.replies.iter_mut().find(|reply| reply.item.key == key) {
                    reply.failed = stored < ENOUGH;
                    return None;
                }
                let ahead = ahead.filter(|seq| *seq <= unix().saturating_add(SKEW));
                let post = self.posts.iter_mut().find(|post| post.host.record == key);
                let (failed, held) = match post {
                    Some(post) => (&mut post.failed, &mut post.seq),
                    None => {
                        let mut partners = self.partners.iter_mut();
                        let partner = partners.find(|partner| partner.mine.record == key)?;
                        (&mut partner.failed, &mut self.seq)
                    }
                };
                if let Some(seq) = ahead {
                    *held = (*held).max(seq);
                }
                *failed = ahead.is_some() || stored < ENOUGH;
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
        assert!(meeting.seq < far);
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
        assert!(meeting.seq > ahead);
        assert_eq!(meeting.settle(Done::Put(record, 3, Some(i64::MAX))), None);
        (meeting.seq, meeting.partners[0].published) = (i64::MAX, None);
        meeting.steer(&listed, meeting.addresses.clone(), &[], None, now + SPACING);
        assert_eq!(meeting.partners[0].published, Some(now + SPACING));
        assert_eq!(meeting.seq, i64::MAX);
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
        let visit = visit(&identity().key(), &code, &throwaway, &PROOF, "Joiner").unwrap();
        assert!(reach(&visit, &announce(&code, &other.key(), &TOKEN, 1)).is_none());
        assert!(reach(&visit, &announce(&code, &host.key(), &[9; 32], 1)).is_none());
        let foreign = invite(&TOKEN, &other.key());
        assert!(reach(&visit, &announce(&foreign, &other.key(), &TOKEN, 1)).is_none());
        let (_, reply) = reach(&visit, &announce(&code, &host.key(), &TOKEN, 1)).unwrap();
        let guest = *PublicKey::from(&throwaway).as_bytes();
        let shared = shared(&StaticSecret::from(host.tunnel_secret()), guest).unwrap();
        assert_eq!(reply.record, record(&shared, REPLY).unwrap().record);
    }

    #[test]
    fn a_letter_opens_only_for_the_host_of_the_code() {
        let (host, holder, joiner) = (identity(), identity(), identity());
        let code = invite(&TOKEN, &host.key());
        let throwaway = StaticSecret::from([4; 32]);
        let mut visit = visit(&joiner.key(), &code, &throwaway, &PROOF, "Joiner").unwrap();
        assert_eq!(write(&visit, &[1; 32], &addresses(), 7), None);
        visit.reached = reach(&visit, &announce(&code, &host.key(), &TOKEN, 1));
        let item = write(&visit, &[1; 32], &addresses(), 7).unwrap();
        let mailbox = record(&code, MAILBOX).unwrap();
        assert_eq!(item.key, mailbox.record);
        let secret = StaticSecret::from(host.tunnel_secret());
        let letter = read(&secret, &mailbox, &item).unwrap();
        assert_eq!(letter.guest, *PublicKey::from(&throwaway).as_bytes());
        assert_eq!((letter.key, letter.proof), (joiner.key(), PROOF));
        assert_eq!(
            (letter.name.as_str(), letter.addresses),
            ("Joiner", addresses())
        );
        assert!(unix() - letter.created < CHECK.as_millis() as i64);
        let other = StaticSecret::from(holder.tunnel_secret());
        assert_eq!(read(&other, &mailbox, &item), None);
        let stranger = record(&[6; 8], MAILBOX).unwrap();
        assert_eq!(read(&secret, &stranger, &item), None);
        assert!(
            !item
                .value
                .windows(4)
                .any(|window| window == [192, 168, 1, 7])
        );
        let again = write(&visit, &[1; 32], &addresses(), 7).unwrap();
        assert_eq!(again.value, item.value);
        let moved = write(&visit, &[1; 32], &addresses()[1..], 7).unwrap();
        assert_ne!(moved.value[32..44], item.value[32..44]);
        let mut broken = item.clone();
        broken.value[50] ^= 1;
        assert_eq!(read(&secret, &mailbox, &broken), None);
        let replayed = Item {
            seq: item.seq + 1,
            ..item.clone()
        };
        assert_eq!(read(&secret, &mailbox, &replayed), None);
        let dated = |visit: &mut Visit, created: i64| {
            let stamp = created.to_be_bytes();
            visit.plain = [&joiner.key().0[..], &PROOF.0, &stamp, &[6], b"Joiner"].concat();
            write(visit, &[1; 32], &addresses(), 8).unwrap()
        };
        let behind = unix() - 60 * 60 * 1000;
        let letter = read(&secret, &mailbox, &dated(&mut visit, behind));
        assert_eq!(letter.map(|letter| letter.created), Some(behind));
        let stale = dated(&mut visit, unix() - SKEW - 1);
        assert_eq!(read(&secret, &mailbox, &stale), None);
    }

    #[test]
    fn a_joiner_posts_once_the_host_is_found_and_raises_its_letter_past_a_newer_one() {
        let (host, own) = (identity(), identity());
        let mut joiner = Meeting::new(own.tunnel_secret(), own.key(), [1; 20], [2; 32]);
        let mut now = Instant::now();
        warm(&mut joiner, now);
        let code = invite(&TOKEN, &host.key());
        let throwaway = StaticSecret::from([4; 32]);
        let joining = Some((&code, &throwaway, &PROOF, "Joiner"));
        joiner.steer(&[], addresses(), &[], joining, now);
        let visit = joiner.visit.as_ref().unwrap();
        assert_eq!((visit.checked, visit.at), (Some(now), None));
        let lookup = visit.host.record;
        let forged = announce(&code, &own.key(), &TOKEN, 2);
        assert_eq!(joiner.settle(Done::Got(lookup, Some(forged))), None);
        now += CHECK / 2;
        joiner.steer(&[], addresses(), &[], joining, now);
        let visit = joiner.visit.as_ref().unwrap();
        assert_eq!((visit.checked, visit.at), (Some(now - CHECK / 2), None));
        now += CHECK;
        joiner.steer(&[], addresses(), &[], joining, now);
        assert_eq!(joiner.visit.as_ref().unwrap().checked, Some(now));
        let real = announce(&code, &host.key(), &TOKEN, 3);
        assert_eq!(joiner.settle(Done::Got(lookup, Some(real))), None);
        joiner.steer(&[], addresses(), &[], joining, now);
        let letter = joiner.visit.as_ref().unwrap();
        assert_eq!(letter.at, Some(now));
        let (record, first) = (letter.mailbox.record, letter.seq);
        assert!(first > 0);
        let pause = letter.pause;
        assert!((RESEND..RESEND * 2).contains(&pause));
        now += pause - TICK;
        joiner.steer(&[], addresses(), &[], joining, now);
        let letter = joiner.visit.as_ref().unwrap();
        assert_eq!((letter.seq, letter.at), (first, Some(now + TICK - pause)));
        let far = unix() + 3 * SKEW;
        assert_eq!(joiner.settle(Done::Put(record, 8, Some(far))), None);
        joiner.steer(&[], addresses(), &[], joining, now);
        let letter = joiner.visit.as_ref().unwrap();
        assert!(letter.seq > far);
        assert_eq!(letter.at, Some(now));
        let farther = far + 1_000;
        let raised = now;
        now += Duration::from_secs(1);
        assert_eq!(joiner.settle(Done::Put(record, 8, Some(farther))), None);
        joiner.steer(&[], addresses(), &[], joining, now);
        assert_eq!(joiner.visit.as_ref().unwrap().at, Some(raised));
        now = raised + pause;
        joiner.steer(&[], addresses(), &[], joining, now);
        let letter = joiner.visit.as_ref().unwrap();
        assert_eq!(letter.at, Some(now));
        assert!(letter.seq > farther);
        let beaten = letter.seq + 1_000;
        now += Duration::from_secs(1);
        assert_eq!(joiner.settle(Done::Put(record, 8, Some(beaten))), None);
        joiner.steer(&[], addresses(), &[], joining, now);
        let letter = joiner.visit.as_ref().unwrap();
        assert_eq!(letter.at, Some(now));
        assert!(letter.seq > beaten);
        let reposted = now;
        now += Duration::from_secs(1);
        assert_eq!(
            joiner.settle(Done::Put(record, 8, Some(beaten + 1_000))),
            None
        );
        joiner.steer(&[], addresses(), &[], joining, now);
        assert_eq!(joiner.visit.as_ref().unwrap().at, Some(reposted));
        let again = StaticSecret::from([8; 32]);
        let joining = Some((&code, &again, &PROOF, "Joiner"));
        joiner.steer(&[], addresses(), &[], joining, now);
        assert!(joiner.visit.as_ref().unwrap().reached.is_none());
        joiner.steer(&[], addresses(), &[], None, now);
        assert!(joiner.visit.is_none());
    }

    #[test]
    fn a_reply_reaches_only_its_joiner_and_any_reply_ends_the_letters() {
        let (host, own) = (identity(), identity());
        let secret = StaticSecret::from(host.tunnel_secret());
        let mut joiner = Meeting::new(own.tunnel_secret(), own.key(), [1; 20], [2; 32]);
        let mut now = Instant::now();
        warm(&mut joiner, now);
        let code = invite(&TOKEN, &host.key());
        let throwaway = StaticSecret::from([4; 32]);
        let guest = *PublicKey::from(&throwaway).as_bytes();
        let joining = Some((&code, &throwaway, &PROOF, "Joiner"));
        joiner.steer(&[], addresses(), &[], joining, now);
        let lookup = joiner.visit.as_ref().unwrap().host.record;
        let real = announce(&code, &host.key(), &TOKEN, 1);
        assert_eq!(joiner.settle(Done::Got(lookup, Some(real))), None);
        joiner.steer(&[], addresses(), &[], joining, now);
        let posted = joiner.visit.as_ref().unwrap().at;
        assert_eq!(posted, Some(now));
        let other = *PublicKey::from(&StaticSecret::from([7; 32])).as_bytes();
        let stray = answer(&secret, other, Verdict::Accepted, &addresses(), 5).unwrap();
        assert_eq!(joiner.settle(Done::Got(stray.key, Some(stray))), None);
        let seen = answer(&secret, guest, Verdict::Seen, &[], 6).unwrap();
        let key = seen.key;
        assert_eq!(joiner.settle(Done::Got(key, Some(seen))), None);
        now += SPACING;
        joiner.steer(&[], addresses(), &[], joining, now);
        let visit = joiner.visit.as_ref().unwrap();
        assert_eq!((visit.at, visit.checked), (posted, Some(now)));
        let accepted = answer(&secret, guest, Verdict::Accepted, &addresses(), 8).unwrap();
        let found = joiner.settle(Done::Got(key, Some(accepted.clone())));
        assert_eq!(found, Some(Found::Accepted(guest, addresses())));
        assert_eq!(joiner.settle(Done::Got(key, Some(accepted))), None);
        let declined = Verdict::Refused(Refusal::Declined);
        let late = answer(&secret, guest, declined, &[], 7).unwrap();
        assert_eq!(joiner.settle(Done::Got(key, Some(late))), None);
        let full = Verdict::Refused(Refusal::Full);
        let refused = answer(&secret, guest, full, &[], 9).unwrap();
        let found = joiner.settle(Done::Got(key, Some(refused)));
        assert_eq!(found, Some(Found::Refused(guest, Refusal::Full)));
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
        let joining = Some((&code, &throwaway, &PROOF, "Joiner"));
        joiner.steer(&[], addresses(), &[], joining, now);
        let lookup = joiner.visit.as_ref().unwrap().host.record;
        let real = announce(&code, &host.key(), &TOKEN, 1);
        assert_eq!(joiner.settle(Done::Got(lookup, Some(real))), None);
        joiner.steer(&[], addresses(), &[], joining, now);
        let posted = joiner.visit.as_ref().unwrap().at;
        assert_eq!(joiner.visit.as_ref().unwrap().sent, addresses());
        let seen = answer(&secret, guest, Verdict::Seen, &[], 6).unwrap();
        assert_eq!(joiner.settle(Done::Got(seen.key, Some(seen))), None);
        now += SPACING;
        joiner.steer(&[], addresses(), &[], joining, now);
        assert_eq!(joiner.visit.as_ref().unwrap().at, posted);
        let mut moved = addresses();
        moved.push(SocketAddr::from((Ipv4Addr::new(198, 51, 100, 9), 4_000)));
        now += Duration::from_secs(1);
        joiner.steer(&[], moved.clone(), &[], joining, now);
        let visit = joiner.visit.as_ref().unwrap();
        assert_eq!((visit.at, &visit.sent), (Some(now), &moved));
        let (mailbox, newer) = (visit.mailbox.record, visit.seq + 5);
        assert_eq!(joiner.settle(Done::Put(mailbox, 3, Some(newer))), None);
        now += Duration::from_secs(1);
        joiner.steer(&[], moved.clone(), &[], joining, now);
        assert_eq!(joiner.visit.as_ref().unwrap().at, Some(now));
        moved.push(SocketAddr::from((Ipv4Addr::new(198, 51, 100, 10), 4_000)));
        now += Duration::from_secs(1);
        joiner.steer(&[], moved.clone(), &[], joining, now);
        assert_eq!(joiner.settle(Done::Put(mailbox, 0, None)), None);
        now += Duration::from_secs(1);
        joiner.steer(&[], moved.clone(), &[], joining, now);
        assert_eq!(joiner.visit.as_ref().unwrap().at, Some(now));
    }

    #[test]
    fn a_reply_that_too_few_nodes_stored_is_put_again_until_its_request_ends() {
        let own = identity();
        let mut host = Meeting::new(own.tunnel_secret(), own.key(), [1; 20], [2; 32]);
        let first = Instant::now();
        warm(&mut host, first);
        let guest = |seed: u8| *PublicKey::from(&StaticSecret::from([seed; 32])).as_bytes();
        host.reply(guest(4), Verdict::Seen, first);
        let now = first + CHECK;
        host.reply(guest(4), Verdict::Accepted, now);
        assert_eq!(host.replies.len(), 1);
        assert_eq!(host.replies[0].item.seq, host.seq);
        host.reply(guest(5), Verdict::Accepted, now);
        let (lost, kept) = (host.replies[0].item.key, host.replies[1].item.key);
        let published = |host: &Meeting| {
            host.replies
                .iter()
                .map(|reply| reply.published)
                .collect::<Vec<_>>()
        };
        assert_eq!(host.settle(Done::Put(lost, ENOUGH - 1, None)), None);
        assert_eq!(host.settle(Done::Put(kept, ENOUGH, None)), None);
        host.steer(&[], addresses(), &[], None, now + SPACING / 2);
        assert_eq!(published(&host), [now, now]);
        host.steer(&[], addresses(), &[], None, now + SPACING);
        assert_eq!(published(&host), [now + SPACING, now]);
        assert_eq!(host.settle(Done::Put(lost, ENOUGH - 1, None)), None);
        host.steer(&[], addresses(), &[], None, first + JOIN_PATIENCE);
        assert_eq!(published(&host), [now]);
        host.steer(&[], addresses(), &[], None, now + JOIN_PATIENCE);
        assert!(host.replies.is_empty());
    }

    #[test]
    fn the_host_checks_its_mailbox_and_hands_on_each_changed_letter_once() {
        let own = identity();
        let mut host = Meeting::new(own.tunnel_secret(), own.key(), [1; 20], [2; 32]);
        let mut now = Instant::now();
        warm(&mut host, now);
        host.steer(&[], addresses(), &[TOKEN], None, now);
        let checked = host.posts[0].at;
        now += CHECK / 2;
        host.steer(&[], addresses(), &[TOKEN], None, now);
        assert_eq!(host.posts[0].at, checked);
        now += CHECK;
        host.steer(&[], addresses(), &[TOKEN], None, now);
        assert_eq!(host.posts[0].at, Some(now));
        let joiner = identity();
        let code = invite(&TOKEN, &own.key());
        let throwaway = StaticSecret::from([4; 32]);
        let mut visit = visit(&joiner.key(), &code, &throwaway, &PROOF, "Joiner").unwrap();
        visit.reached = reach(&visit, &announce(&code, &own.key(), &TOKEN, 1));
        let letter = |noise: u8, seq: i64| write(&visit, &[noise; 32], &addresses(), seq);
        let record = host.posts[0].mailbox.record;
        let handed = |found: Option<Found>| match found {
            Some(Found::Joiner(token, letter)) => token == TOKEN && letter.key == joiner.key(),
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
        host.steer(&[], addresses(), &[[7; 32]], None, now);
        let renewed = &host.posts[0];
        assert_ne!(renewed.mailbox.record, record);
        assert_eq!(renewed.last, None);
        assert!(!host.dht.wants(&record));
        assert_eq!(host.settle(Done::Got(record, letter(3, fresh))), None);
    }

    #[test]
    fn the_host_announces_its_key_and_token_under_the_code_and_again_when_needed() {
        let own = identity();
        let mut host = Meeting::new(own.tunnel_secret(), own.key(), [1; 20], [2; 32]);
        let mut now = Instant::now();
        warm(&mut host, now);
        let published = |host: &Meeting| host.posts.first().and_then(|post| post.published);
        assert_eq!(published(&host), None);
        host.steer(&[], addresses(), &[TOKEN], None, now);
        assert_eq!(published(&host), Some(now));
        let post = &host.posts[0];
        let reader = record(&invite(&TOKEN, &own.key()), HOST).unwrap();
        let plain = [&own.key().0[..], &post.token].concat();
        let item = post.host.seal(plain, 7).unwrap();
        assert_eq!(item.key, reader.record);
        let plain = [&own.key().0[..], &TOKEN].concat();
        assert_eq!(reader.open(&item), Some(plain));
        let key = post.host.record;
        let first = now;
        now += SPACING / 2;
        assert_eq!(host.settle(Done::Put(key, ENOUGH - 1, None)), None);
        host.steer(&[], addresses(), &[TOKEN], None, now);
        assert_eq!(published(&host), Some(first));
        now = first + SPACING;
        host.steer(&[], addresses(), &[TOKEN], None, now);
        assert_eq!(published(&host), Some(now));
        let ahead = unix() + SKEW / 2;
        assert_eq!(host.settle(Done::Put(key, 8, Some(ahead))), None);
        host.steer(&[], addresses(), &[TOKEN], None, now + SPACING / 2);
        assert_eq!(published(&host), Some(now));
        now += SPACING;
        host.steer(&[], addresses(), &[TOKEN], None, now);
        assert_eq!(published(&host), Some(now));
        assert!(host.posts[0].seq > ahead && host.seq < ahead);
        assert_eq!(host.settle(Done::Put(key, 8, None)), None);
        host.steer(&[], addresses(), &[TOKEN], None, now + REPUBLISH / 2);
        assert_eq!(published(&host), Some(now));
        now += REPUBLISH;
        host.steer(&[], addresses(), &[TOKEN], None, now);
        assert_eq!(published(&host), Some(now));
        now += Duration::from_secs(1);
        host.steer(&[], addresses(), &[[6; 32]], None, now);
        assert_eq!(published(&host), Some(now));
        assert_ne!(host.posts[0].host.record, key);
        assert!(!host.dht.wants(&key));
    }

    #[test]
    fn newcomers_who_write_at_the_same_moment_are_all_heard_in_time() {
        let host = identity();
        let code = invite(&TOKEN, &host.key());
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
                        let joining = (&code, &throwaways[joiner], &PROOF, "Joiner");
                        meeting.steer(&[], addresses(), &[], Some(joining), now);
                    }
                    None => meeting.steer(&[], addresses(), &[TOKEN], None, now),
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
                    meetings[0].reply(letter.guest, Verdict::Seen, now);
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
    fn after_a_new_letter_the_mailbox_is_read_again_a_second_later() {
        let own = identity();
        let mut host = Meeting::new(own.tunnel_secret(), own.key(), [1; 20], [2; 32]);
        let start = Instant::now();
        warm(&mut host, start);
        let code = invite(&TOKEN, &own.key());
        let mailbox = record(&code, MAILBOX).unwrap().record;
        let read = |host: &mut Meeting, ended: bool, after: Duration| {
            if ended {
                host.dht.drain();
            }
            host.steer(&[], addresses(), &[TOKEN], None, start + after);
            ended && host.dht.wants(&mailbox)
        };
        assert!(read(&mut host, true, Duration::ZERO));
        let throwaway = StaticSecret::from([4; 32]);
        let mut visit = visit(&identity().key(), &code, &throwaway, &PROOF, "Joiner").unwrap();
        visit.reached = reach(&visit, &announce(&code, &own.key(), &TOKEN, 1));
        let letter = write(&visit, &[1; 32], &addresses(), unix());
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
        let mut visit = visit(&joiner.key(), &code, &throwaway, &PROOF, "Joiner").unwrap();
        visit.reached = reach(&visit, &announce(&code, &own.key(), &TOKEN, 1));
        let letter = write(&visit, &[1; 32], &addresses(), unix());
        let mailbox = record(&code, MAILBOX).unwrap().record;
        now += REPUBLISH;
        meeting.steer(&[], addresses(), &[], None, now);
        assert!(meeting.posts.is_empty() && !meeting.dht.wants(&mailbox));
        assert_eq!(meeting.settle(Done::Got(mailbox, letter.clone())), None);
        meeting.steer(&[], addresses(), &[TOKEN], None, now);
        let post = &meeting.posts[0];
        assert_eq!((post.at, post.published), (Some(now), Some(now)));
        let found = meeting.settle(Done::Got(mailbox, letter));
        assert!(matches!(found, Some(Found::Joiner(TOKEN, letter)) if letter.key == joiner.key()));
        meeting.steer(&[], addresses(), &[], None, now + REPUBLISH);
        assert!(meeting.posts.is_empty() && !meeting.dht.wants(&mailbox));
    }

    #[test]
    fn several_posts_are_each_announced_and_checked_and_hand_on_their_token() {
        let own = identity();
        let mut host = Meeting::new(own.tunnel_secret(), own.key(), [1; 20], [2; 32]);
        let mut now = Instant::now();
        warm(&mut host, now);
        let tokens = [TOKEN, [6; 32]];
        host.steer(&[], addresses(), &tokens, None, now);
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
        for token in tokens {
            let code = invite(&token, &own.key());
            let mut visit = visit(&joiner.key(), &code, &throwaway, &PROOF, "Joiner").unwrap();
            visit.reached = reach(&visit, &announce(&code, &own.key(), &token, 1));
            let letter = write(&visit, &[1; 32], &addresses(), unix());
            let mailbox = record(&code, MAILBOX).unwrap().record;
            let found = host.settle(Done::Got(mailbox, letter));
            assert!(matches!(found, Some(Found::Joiner(held, _)) if held == token));
        }
        let failed = host.posts[1].host.record;
        assert_eq!(host.settle(Done::Put(failed, 0, None)), None);
        let first = now;
        now = first + SPACING;
        host.steer(&[], addresses(), &tokens, None, now);
        let retried = [
            (TOKEN, Some(now), Some(first)),
            ([6; 32], Some(now), Some(now)),
        ];
        assert_eq!(stamps(&host), retried);
    }

    #[test]
    fn a_new_token_replaces_only_its_post() {
        let own = identity();
        let mut host = Meeting::new(own.tunnel_secret(), own.key(), [1; 20], [2; 32]);
        let mut now = Instant::now();
        warm(&mut host, now);
        host.steer(&[], addresses(), &[TOKEN, [6; 32]], None, now);
        let kept = &host.posts[1];
        let held = (kept.token, kept.at, kept.published, kept.seq);
        let gone = host.posts[0].mailbox.record;
        now += CHECK / 2;
        host.steer(&[], addresses(), &[[7; 32], [6; 32]], None, now);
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
