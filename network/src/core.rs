use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::time::{Duration, Instant};

use boringtun::noise::errors::WireGuardError;
use boringtun::noise::handshake::parse_handshake_anon;
use boringtun::noise::rate_limiter::RateLimiter;
use boringtun::noise::{HandshakeInit, Packet, Tunn, TunnResult};
use boringtun::x25519::{PublicKey, StaticSecret};

use crate::door::Door;
use crate::filter::Filter;
use crate::invite::{Secret, invite};
use crate::key::{self, Bytes, Identity, Key, Signature, verify};
use crate::meeting::{Caller, Entrance, Letter, MEMBER, Verdict};
use crate::message::{self, Message};
use crate::pack::put;
use crate::packet::{self, ETHERNET, EVERYONE, Mac, Payload};
use crate::players::{self, BURIED, NETWORK_LIMIT, NETWORKS, Player, Refusal, Roster, named};

const PACKET_LIMIT: usize = 1500;
const TUNNEL_OVERHEAD: usize = 32;
const SEALED: usize = PACKET_LIMIT + TUNNEL_OVERHEAD;
const BUFFER: usize = SEALED + message::WRAP + TUNNEL_OVERHEAD;
const BEAT: Duration = Duration::from_secs(1);
const PATH_SILENCE: Duration = Duration::from_secs(6);
const EAGER: Duration = Duration::from_secs(15);
const KNOCK_IDLE: Duration = Duration::from_secs(15);
const SEARCH_EVERY: Duration = Duration::from_secs(5);
const LINKS_BEATS: u64 = 3;
const DIGEST_BEATS: u64 = 5;
const HELLO_BEATS: u64 = 30;
const IDLE_BEATS: u64 = 25;
const IDLE: Duration = Duration::from_secs(IDLE_BEATS);
const SYNC_PAUSE: Duration = Duration::from_secs(2);
const SYNC_PATIENCE: u32 = 7;
const GUEST_LIFE: Duration = Duration::from_secs(60);
const GUEST_LIMIT: usize = 8;
const GUEST_PAUSE: Duration = Duration::from_millis(500);
const REQUESTS: usize = 10;
const PUNCH_LIFE: Duration = Duration::from_secs(60);
pub const JOIN_PATIENCE: Duration = Duration::from_secs(120);
const RETURN_PATIENCE: Duration = Duration::from_secs(60);
const RETURN_EVERY: Duration = Duration::from_secs(5 * 60);
const ARRIVAL: Duration = Duration::from_secs(30);
const SERVERS: usize = 2;
const SERVING: Duration = Duration::from_secs(60);
const TURN: Duration = Duration::from_secs(10);
const JOIN_REPLY: Duration = Duration::from_secs(5);
const CANDIDATE_LIMIT: usize = 8;
const WITNESSES: usize = 2;
const PUNCHES: usize = NETWORK_LIMIT;
const PUNCH_TARGETS: usize = 3;
const DECLINED_LIMIT: usize = 64;
const RELAY_BUDGET: u32 = 2000;
const LIST_BUDGET: u32 = (3 * NETWORKS + BURIED) as u32;
const NAME_BUDGET: u32 = 1;
const LETTER_BUDGET: u32 = 4;
const LEAVE_BUDGET: u32 = 4;
const HANDSHAKE_LIMIT: u64 = 400;
const GUEST_HANDSHAKES: u64 = 8;
const SOURCE_LIMIT: u32 = 20;
const SOURCE_SEATS: usize = GUEST_LIMIT / 2;
const SOURCES: usize = 1024;
const PUNCH: [u8; 9] = [0x80; 9];
const GUESTS: u32 = 0x4000;
const JOINING: u32 = 0x7fff;
const INVITE_CONTEXT: &[u8] = b"throwback network invite";
const JOIN_CONTEXT: &[u8] = b"throwback network join";
const PING_CONTEXT: &[u8] = b"throwback network ping";
const VERDICT_CONTEXT: &[u8] = b"throwback network verdict";
const RENEW_CONTEXT: &[u8] = b"throwback network renew";
const SECRET_CONTEXT: &[u8] = b"throwback network letters";
const MEMBER_CONTEXT: &[u8] = b"throwback network member";
const INDEX_CONTEXT: &[u8] = b"throwback network index";

pub trait Wire {
    fn send(&mut self, to: SocketAddr, datagram: &[u8]);
    fn open(&mut self, to: SocketAddr, datagram: &[u8]);
    fn deliver(&mut self, frame: &[u8]);
}

pub type Known = Vec<(Key, Vec<SocketAddr>)>;

#[derive(Clone, Debug, PartialEq)]
pub struct Applicant {
    pub identity: Key,
    pub name: String,
}

#[derive(Debug, PartialEq)]
pub enum Event {
    Roster(Key),
    Path(Key, SocketAddr),
    Refused(Refusal),
    TimedOut,
    Removed(Key),
    Reply([u8; 32], Option<[u8; 32]>, Verdict),
    Door(Key),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Link {
    Offline,
    Direct,
    Relayed,
    Blocked,
    Apart,
}

#[derive(Clone, Copy)]
enum Path {
    Direct(SocketAddr),
    Via(Ipv4Addr),
}

pub struct Core {
    identity: Identity,
    secret: StaticSecret,
    public: PublicKey,
    name: String,
    hardware: Mac,
    rosters: Vec<Roster>,
    resting: Vec<Roster>,
    buried: Vec<Roster>,
    hosting: Vec<Hosting>,
    address: Ipv4Addr,
    known: Known,
    peers: Vec<Option<Peer>>,
    filter: Filter,
    shared: Vec<SocketAddr>,
    seen: Vec<(Key, SocketAddr)>,
    seed: [u8; 32],
    mask: u32,
    guard: Arc<RateLimiter>,
    sources: HashMap<(bool, IpAddr), u32>,
    guests: [Option<Guest>; GUEST_LIMIT],
    punches: Vec<Punch>,
    joining: Option<Joining>,
    farewells: Vec<(Key, Key)>,
    serial: u64,
    round: u64,
    beat: Option<Instant>,
    beats: u64,
    events: Vec<Event>,
}

struct Peer {
    player: Key,
    address: Ipv4Addr,
    public: Key,
    tunnel: Tunn,
    candidates: Vec<SocketAddr>,
    shared: Vec<SocketAddr>,
    direct: Option<SocketAddr>,
    answered: Vec<SocketAddr>,
    asked: Option<Instant>,
    relay: Option<Ipv4Addr>,
    relayed: bool,
    trial: Instant,
    eager: Instant,
    knocked: Option<Instant>,
    probed: Option<Instant>,
    searched: Option<Instant>,
    played: Option<Instant>,
    apart: bool,
    told: bool,
    gone: bool,
    ping: u64,
    links: Vec<Ipv4Addr>,
    reported: Vec<Ipv4Addr>,
    backoffs: Vec<Backoff>,
    relays: Budget,
    lists: Budget,
    names: Budget,
    letters: Budget,
}

struct Backoff {
    network: Key,
    synced: Option<Instant>,
    stale: u32,
    shown: Option<[u8; 32]>,
    serving: Option<Instant>,
}

struct Guest {
    public: [u8; 32],
    tunnel: Tunn,
    from: SocketAddr,
    opening: Vec<u8>,
    notice: bool,
    lease: Instant,
    served: Option<Instant>,
    token: [u8; 32],
    boot: [u8; 32],
    door: Option<[u8; 32]>,
    list: Vec<u8>,
}

struct Request {
    applicant: Applicant,
    guest: [u8; 32],
    door: Option<[u8; 32]>,
    member: bool,
    addresses: Vec<SocketAddr>,
    created: i64,
    since: Instant,
    accepted: bool,
}

struct Punch {
    network: Key,
    targets: Vec<SocketAddr>,
    until: Instant,
    next: Instant,
}

struct Own {
    network: Identity,
    seed: [u8; 32],
}

struct Hosting {
    own: Option<Own>,
    door: Door,
    secret: [u8; 32],
    boot: StaticSecret,
    boot_public: PublicKey,
    boot_guard: Arc<RateLimiter>,
    requests: Vec<Request>,
    declined: Vec<Key>,
    leaves: Budget,
    since: Instant,
    returned: Option<Instant>,
}

impl Hosting {
    fn new(own: Option<Own>, door: Door, secret: [u8; 32], now: Instant) -> Self {
        let boot = boot(&door.invite);
        let boot_public = PublicKey::from(&boot);
        Self {
            own,
            door,
            secret,
            boot_guard: Arc::new(RateLimiter::new(&boot_public, GUEST_HANDSHAKES)),
            boot_public,
            boot,
            requests: Vec::new(),
            declined: Vec::new(),
            leaves: (now, 0),
            since: now,
            returned: None,
        }
    }

    fn found(own: Own, held: Option<&Door>, serial: u64, host: &Identity, now: Instant) -> Self {
        let secret = key::derive(&own.seed, SECRET_CONTEXT);
        let token = token(&own.seed, &host.key());
        let serial = held.map_or(serial, |held| serial.max(held.serial.saturating_add(1)));
        let door = Door::seal(serial, own.network.key(), token, &secret, host);
        Self::new(Some(own), door, secret, now)
    }

    fn signer(&self) -> Option<&Identity> {
        self.own.as_ref().map(|own| &own.network)
    }

    fn bytes(&self) -> Vec<u8> {
        [&self.secret[..], self.door.bytes()].concat()
    }
}

struct Joining {
    tunnel: Tunn,
    secret: Secret,
    throwaway: StaticSecret,
    guest: [u8; 32],
    boot: [u8; 32],
    proof: Signature,
    candidates: Vec<SocketAddr>,
    knocked: Option<SocketAddr>,
    from: Option<SocketAddr>,
    heard: Option<Instant>,
    started: Instant,
    asked: Option<Instant>,
    request: Vec<u8>,
    list: Vec<u8>,
    unlisted: ([u8; 32], Vec<u8>),
    left: Vec<Key>,
    returning: bool,
}

impl Joining {
    fn vouched(
        &self,
        inviter: &Key,
        token: &[u8; 32],
        signature: &Signature,
        decision: &[u8],
    ) -> bool {
        let said = ruling(&self.guest, &self.boot, decision);
        invite(token, inviter) == self.secret && verify(inviter, &said, signature)
    }

    fn doubt(&mut self, forged: bool) {
        let Some(from) = self.from.take() else {
            return;
        };
        if forged {
            self.candidates.retain(|candidate| *candidate != from);
            self.knocked = self.knocked.filter(|knocked| *knocked != from);
        }
        self.heard = None;
    }
}

pub(crate) fn token(seed: &[u8; 32], own: &Key) -> [u8; 32] {
    key::derive(seed, &own.0)
}

fn member(secret: &[u8; 32], guest: &[u8; 32], player: &Key) -> [u8; MEMBER] {
    key::derive(secret, &[MEMBER_CONTEXT, guest, &player.0].concat())
}

fn ruling(guest: &[u8; 32], boot: &[u8; 32], decision: &[u8]) -> Vec<u8> {
    [VERDICT_CONTEXT, guest, boot, decision].concat()
}

pub fn refusal_code(refusal: Refusal) -> u8 {
    match refusal {
        Refusal::Full => 1,
        Refusal::Address => 2,
        Refusal::Declined => 3,
        Refusal::Locked => 4,
    }
}

pub fn refusal(code: u8) -> Refusal {
    match code {
        1 => Refusal::Full,
        2 => Refusal::Address,
        4 => Refusal::Locked,
        _ => Refusal::Declined,
    }
}

fn boot(secret: &Secret) -> StaticSecret {
    StaticSecret::from(key::derive::<32>(secret, INVITE_CONTEXT))
}

fn transcript(guest: &[u8; 32], boot: &[u8; 32]) -> Vec<u8> {
    [JOIN_CONTEXT, guest, boot].concat()
}

fn nonce(seed: &[u8; 32], round: u64, path: Path) -> u64 {
    let mut data = [PING_CONTEXT, &round.to_be_bytes()].concat();
    match path {
        Path::Direct(to) => put(&mut data, to),
        Path::Via(relay) => data.extend_from_slice(&relay.octets()),
    }
    u64::from_be_bytes(key::derive(seed, &data))
}

type Budget = (Instant, u32);

fn source(address: IpAddr) -> IpAddr {
    match address {
        IpAddr::V6(address) => IpAddr::V6(Ipv6Addr::from_bits(address.to_bits() & !0 << 64)),
        address => address,
    }
}

fn witness(seen: &mut Vec<(Key, SocketAddr)>, player: Key, address: SocketAddr) {
    match seen.iter_mut().find(|(witness, _)| *witness == player) {
        Some(entry) => entry.1 = address,
        None => seen.push((player, address)),
    }
}

fn merge(known: &mut Vec<SocketAddr>, fresh: &[SocketAddr]) {
    for address in fresh.iter().rev() {
        known.retain(|other| other != address);
        known.insert(0, *address);
    }
    known.truncate(CANDIDATE_LIMIT);
}

fn offer(known: &mut Vec<SocketAddr>, fresh: &[SocketAddr]) -> bool {
    let kept = known.len().min(CANDIDATE_LIMIT / 2);
    let before = known.clone();
    for address in fresh.iter().take(CANDIDATE_LIMIT - kept).rev() {
        if !known.contains(address) {
            known.insert(kept, *address);
        }
    }
    known.truncate(CANDIDATE_LIMIT);
    known.iter().any(|address| !before.contains(address))
}

fn seal<'a>(tunnel: &mut Tunn, packet: &[u8], buffer: &'a mut [u8; BUFFER]) -> Option<&'a [u8]> {
    if packet.len() + TUNNEL_OVERHEAD > BUFFER {
        return None;
    }
    match tunnel.encapsulate(packet, buffer) {
        TunnResult::WriteToNetwork(sealed) => Some(sealed),
        _ => None,
    }
}

fn drain(
    tunnel: &mut Tunn,
    from: IpAddr,
    datagram: &[u8],
    buffer: &mut [u8; BUFFER],
    mut reply: impl FnMut(&[u8]),
) -> (Option<usize>, bool) {
    let (mut pending, mut answered) = (datagram, false);
    loop {
        match tunnel.decapsulate(Some(from), pending, buffer) {
            TunnResult::WriteToNetwork(sealed) => {
                reply(sealed);
                let cookie = Tunn::parse_incoming_packet(sealed);
                if matches!(cookie, Ok(Packet::PacketCookieReply(_))) {
                    return (None, answered);
                }
                answered = true;
                pending = &[];
            }
            TunnResult::WriteToTunnelV4(packet, _) => return (Some(packet.len()), answered),
            _ => return (None, answered),
        }
    }
}

fn spend(budget: &mut Budget, limit: u32, now: Instant) -> bool {
    if now.duration_since(budget.0) >= BEAT {
        *budget = (now, 0);
    }
    budget.1 += 1;
    budget.1 <= limit
}

fn idle(peer: &Peer, now: Instant) -> bool {
    peer.played.is_none_or(|at| now.duration_since(at) >= IDLE)
}

fn reached(peer: &Peer) -> bool {
    peer.direct.is_some() || peer.relayed
}

fn knows(roster: &Roster, peer: &Peer) -> bool {
    roster.player(&peer.player).is_some() || roster.gone(&peer.public)
}

impl Peer {
    fn holds(&self, network: &Key) -> bool {
        let mut told = self.backoffs.iter();
        told.any(|backoff| backoff.network == *network)
    }

    fn backoff(&mut self, network: Key) -> &mut Backoff {
        let mut backoffs = self.backoffs.iter();
        let place = backoffs.position(|backoff| backoff.network == network);
        let place = place.unwrap_or_else(|| {
            self.backoffs.push(Backoff {
                network,
                synced: None,
                stale: 0,
                shown: None,
                serving: None,
            });
            self.backoffs.len() - 1
        });
        &mut self.backoffs[place]
    }
}

impl Core {
    #[expect(clippy::too_many_arguments)]
    pub fn new(
        identity: Identity,
        hosted: Vec<Identity>,
        chains: &[(Key, [u8; 32])],
        doors: &[(Key, Vec<u8>)],
        name: &str,
        rosters: Vec<Roster>,
        off: &[Key],
        known: Known,
        seed: [u8; 32],
        serial: u64,
        now: Instant,
    ) -> Self {
        let secret = StaticSecret::from(identity.tunnel_secret());
        let public = PublicKey::from(&secret);
        let own = identity.key();
        let mut events = Vec::new();
        let unlock = |network: &Key, host: &Key| {
            let (_, door) = doors.iter().find(|(held, _)| held == network)?;
            Door::unlock(door, host)
        };
        let mut hosting = Vec::new();
        for network in hosted {
            let key = network.key();
            let chain = chains.iter().find(|(held, _)| *held == key);
            let seed = chain.map_or_else(|| key::derive(&seed, &key.0), |(_, chain)| *chain);
            let held = unlock(&key, &own).map(|(_, door)| door);
            let mine = Own { network, seed };
            hosting.push(Hosting::found(mine, held.as_ref(), serial, &identity, now));
            events.push(Event::Door(key));
        }
        for roster in rosters.iter().filter(|roster| roster.host() != own) {
            let held = unlock(&roster.network(), &roster.host());
            hosting.extend(held.map(|(secret, door)| Hosting::new(None, door, secret, now)));
        }
        let (resting, rosters) = rosters
            .into_iter()
            .partition(|roster| off.contains(&roster.network()));
        let mut core = Self {
            identity,
            public,
            secret,
            name: name.to_owned(),
            hardware: Mac::default(),
            rosters,
            resting,
            buried: Vec::new(),
            hosting,
            address: players::home(&own),
            known,
            peers: Vec::new(),
            filter: Filter::default(),
            shared: Vec::new(),
            seen: Vec::new(),
            seed,
            mask: u32::from_be_bytes(key::derive(&seed, INDEX_CONTEXT)) >> 8,
            guard: Arc::new(RateLimiter::new(&public, HANDSHAKE_LIMIT)),
            sources: HashMap::new(),
            guests: Default::default(),
            punches: Vec::new(),
            joining: None,
            farewells: Vec::new(),
            serial,
            round: 0,
            beat: None,
            beats: 0,
            events,
        };
        core.reconcile(now);
        core
    }

    pub fn key(&self) -> Key {
        self.identity.key()
    }

    pub fn rosters(&self) -> &[Roster] {
        &self.rosters
    }

    pub fn resting(&self) -> &[Roster] {
        &self.resting
    }

    pub fn held(&self) -> usize {
        self.rosters.len() + self.resting.len()
    }

    pub fn owns(&self, secret: &Secret) -> bool {
        let mut own = self.hosting.iter().filter(|entry| entry.own.is_some());
        own.any(|entry| entry.door.invite == *secret)
    }

    pub fn mine(&self, network: &Key) -> bool {
        self.chain(network).is_some()
    }

    pub fn address(&self) -> Ipv4Addr {
        self.address
    }

    pub fn door(&self, network: &Key) -> Option<&Door> {
        let entry = self.hosted(network)?;
        Some(&self.hosting[entry].door)
    }

    pub fn door_bytes(&self, network: &Key) -> Option<Vec<u8>> {
        let entry = self.hosted(network)?;
        Some(self.hosting[entry].bytes())
    }

    pub fn entrances(&self, now: Instant) -> Vec<Entrance<'_>> {
        let serving = self.hosting.iter().filter_map(|entry| {
            let (_, held) = self.active(&entry.door.network)?;
            let roster = &self.rosters[held];
            let arrived = now.duration_since(entry.since) >= ARRIVAL;
            let turn = entry.own.is_some() || arrived && self.rank(roster, now) < SERVERS;
            turn.then(|| Entrance {
                host: roster.host(),
                door: &entry.door,
                secret: entry.secret,
            })
        });
        serving.collect()
    }

    pub fn entered(&self) -> Option<&Secret> {
        let joining = self.joining.as_ref().filter(|joining| !joining.returning);
        joining.map(|joining| &joining.secret)
    }

    fn waiting(&self, network: &Key, accepted: bool) -> Vec<Applicant> {
        let Some((entry, held)) = self.active(network) else {
            return Vec::new();
        };
        let (hosting, roster) = (&self.hosting[entry], &self.rosters[held]);
        let shown = |request: &&Request| {
            request.accepted == accepted
                && !request.member
                && roster.player(&request.applicant.identity).is_none()
                && (accepted || roster.locked() && hosting.own.is_some())
        };
        let shown = hosting.requests.iter().filter(shown);
        shown.map(|request| request.applicant.clone()).collect()
    }

    pub fn applicants(&self, network: &Key) -> Vec<Applicant> {
        self.waiting(network, false)
    }

    pub fn accepted(&self, network: &Key) -> Vec<Applicant> {
        self.waiting(network, true)
    }

    pub fn caller(&self) -> Option<Caller<'_>> {
        let joining = self.joining.as_ref()?;
        let mut held = self.hosting.iter().filter(|_| joining.returning);
        let held = held.find(|entry| entry.door.invite == joining.secret);
        let member = held.map(|entry| member(&entry.secret, &joining.guest, &self.key()));
        Some(Caller {
            secret: &joining.secret,
            throwaway: &joining.throwaway,
            proof: &joining.proof,
            name: &self.name,
            member: member.unwrap_or_default(),
        })
    }

    pub fn events(&mut self) -> Vec<Event> {
        std::mem::take(&mut self.events)
    }

    pub fn attach(&mut self, hardware: Mac) {
        self.hardware = hardware;
    }

    pub fn announce(&mut self, addresses: Vec<SocketAddr>) {
        if self.shared != addresses {
            self.shared = addresses;
            self.beats = 0;
        }
    }

    pub fn set_farewells(&mut self, farewells: &[(Key, Key)]) {
        let farewell = |(network, host): &(Key, Key)| Some((*network, key::tunnel(host)?));
        self.farewells = farewells.iter().filter_map(farewell).collect();
    }

    pub fn set_buried(&mut self, buried: &[Roster]) {
        self.buried = buried.to_vec();
    }

    pub fn rest(&mut self, network: &Key, now: Instant, wire: &mut impl Wire) {
        let mut held = self.rosters.iter();
        let Some(held) = held.position(|roster| roster.network() == *network) else {
            return;
        };
        let roster = self.rosters.remove(held);
        let listed = |player: &Key| {
            self.rosters
                .iter()
                .any(|kept| kept.player(player).is_some())
        };
        let parting = (0..self.peers.len()).filter(|slot| {
            let peer = self.peers[*slot].as_ref();
            peer.is_some_and(|peer| !listed(&peer.player))
        });
        let parting: Vec<usize> = parting.collect();
        self.inform(parting, &Message::Bye, wire);
        self.resting.push(roster);
        if let Some(entry) = self.hosted(network) {
            let Hosting { requests, door, .. } = &mut self.hosting[entry];
            requests.clear();
            let back = |joining: &mut Joining| joining.returning && joining.secret == door.invite;
            self.joining.take_if(back);
        }
        self.punches.retain(|punch| punch.network != *network);
        self.reconcile(now);
    }

    pub fn wake(&mut self, network: &Key, now: Instant) {
        let mut held = self.resting.iter();
        let Some(held) = held.position(|roster| roster.network() == *network) else {
            return;
        };
        let roster = self.resting.remove(held);
        self.rosters.push(roster);
        if let Some(entry) = self.hosted(network) {
            (self.hosting[entry].since, self.hosting[entry].returned) = (now, None);
        }
        self.reconcile(now);
    }

    pub fn chain(&self, network: &Key) -> Option<[u8; 32]> {
        let entry = self.hosted(network)?;
        self.hosting[entry].own.as_ref().map(|own| own.seed)
    }

    fn place(&self, player: &Key) -> Option<usize> {
        let held = |peer: &Option<Peer>| peer.as_ref().is_some_and(|peer| peer.player == *player);
        self.peers.iter().position(held)
    }

    fn hosted(&self, network: &Key) -> Option<usize> {
        let mut hosting = self.hosting.iter();
        hosting.position(|entry| entry.door.network == *network)
    }

    fn active(&self, network: &Key) -> Option<(usize, usize)> {
        let held = self
            .rosters
            .iter()
            .position(|roster| roster.network() == *network);
        Some((self.hosted(network)?, held?))
    }

    fn issued(&self, boot: &[u8; 32]) -> Option<&Hosting> {
        let mut hosting = self.hosting.iter();
        hosting.find(|entry| entry.boot_public.as_bytes() == boot)
    }

    fn reaches(&self, player: &Key) -> bool {
        let mut peers = self.peers.iter().flatten();
        peers.any(|peer| peer.player == *player && reached(peer))
    }

    fn rank(&self, roster: &Roster, now: Instant) -> usize {
        let network = roster.network();
        let serves = |player: &&Player| {
            let mut peers = self.peers.iter().flatten();
            let peer = peers.find(|peer| peer.player == player.key);
            peer.filter(|peer| reached(peer)).is_some_and(|peer| {
                let mut backoffs = peer.backoffs.iter();
                let told = backoffs.find(|backoff| backoff.network == network);
                let told = told.and_then(|backoff| backoff.serving);
                told.is_some_and(|at| now.duration_since(at) < SERVING)
            })
        };
        let own = self.key();
        let before = roster.players().iter();
        let before = before.take_while(|player| player.key != own);
        before.filter(serves).count()
    }

    pub fn reflexive(&self) -> Option<SocketAddrV4> {
        let direct = |witness: &Key| {
            let mut peers = self.peers.iter().flatten();
            peers.any(|peer| peer.player == *witness && peer.direct.is_some())
        };
        let seen = self.seen.iter().filter(|(witness, _)| direct(witness));
        let seen = seen.filter_map(|(_, address)| match address {
            SocketAddr::V4(address) if !self.shared.contains(&SocketAddr::V4(*address)) => {
                Some(*address)
            }
            _ => None,
        });
        let seen: Vec<SocketAddrV4> = seen.collect();
        let votes = |address: &SocketAddrV4| seen.iter().filter(|other| *other == address).count();
        let shown = seen.iter().copied().max_by_key(votes);
        shown.filter(|address| votes(address) >= WITNESSES)
    }

    pub fn players(&self, network: &Key) -> Vec<(Player, Option<Link>)> {
        let own = self.identity.key();
        let active = self
            .rosters
            .iter()
            .any(|roster| roster.network() == *network);
        let shown = |player: &Player| match (player.key == own, active) {
            (true, _) => (
                Player {
                    name: self.name.clone(),
                    ..player.clone()
                },
                None,
            ),
            (false, true) => (player.clone(), Some(self.status(player))),
            (false, false) => (player.clone(), Some(Link::Offline)),
        };
        let held = self.rosters.iter().chain(&self.resting);
        let held = held.filter(|roster| roster.network() == *network);
        held.flat_map(Roster::players).map(shown).collect()
    }

    pub fn link(&self, player: &Player) -> Link {
        let sighted = |address: Ipv4Addr| {
            let peers = self.peers.iter().flatten();
            peers
                .filter(|peer| peer.direct.is_some())
                .any(|peer| peer.links.contains(&address))
        };
        let mut peers = self.peers.iter().flatten();
        match peers.find(|peer| peer.player == player.key) {
            Some(peer) if peer.direct.is_some() => Link::Direct,
            Some(peer) if peer.relayed => Link::Relayed,
            Some(peer) if !peer.gone && sighted(peer.address) => Link::Blocked,
            None if self.clash(player) => Link::Blocked,
            _ => Link::Offline,
        }
    }

    fn status(&self, player: &Player) -> Link {
        let mut peers = self.peers.iter().flatten();
        let peer = peers.find(|peer| peer.player == player.key);
        match self.link(player) {
            Link::Direct | Link::Relayed if peer.is_some_and(|peer| !self.playable(peer)) => {
                Link::Apart
            }
            link => link,
        }
    }

    fn admits(&self, player: &Key) -> bool {
        let closed = |roster: &&Roster| roster.locked() && roster.players().len() > 1;
        let mut closed = self.rosters.iter().filter(closed);
        closed.all(|roster| roster.player(player).is_some())
    }

    fn playable(&self, peer: &Peer) -> bool {
        !peer.apart && self.admits(&peer.player)
    }

    fn clash(&self, player: &Player) -> bool {
        let mut listed = self.rosters.iter().flat_map(Roster::players);
        listed.any(|other| {
            let twin = other.address == player.address || other.public == player.public;
            twin && other.key != player.key
        })
    }

    fn together(&self, first: &Key, second: &Key) -> bool {
        let mut held = self.rosters.iter();
        held.any(|roster| roster.player(first).is_some() && roster.player(second).is_some())
    }

    fn retire(&mut self, network: &Key) -> Option<(usize, Hosting)> {
        let place = self.hosted(network)?;
        let mut retired = self.hosting.remove(place);
        for request in std::mem::take(&mut retired.requests) {
            let declined = Verdict::Refused(Refusal::Declined);
            self.events
                .push(Event::Reply(request.guest, request.door, declined));
        }
        self.punches.retain(|punch| punch.network != *network);
        Some((place, retired))
    }

    pub fn renew(&mut self, network: &Key, now: Instant, wire: &mut impl Wire) {
        let retired = self.mine(network).then(|| self.retire(network)).flatten();
        let Some((place, Hosting { own, door, .. })) = retired else {
            return;
        };
        let Some(mut own) = own else {
            return;
        };
        own.seed = key::derive(&own.seed, RENEW_CONTEXT);
        let renewed = Hosting::found(own, Some(&door), self.serial, &self.identity, now);
        self.hosting.insert(place, renewed);
        self.events.push(Event::Door(*network));
        if let Some((entry, held)) = self.active(network) {
            let fellows = self.fellows(&self.rosters[held]);
            let door = self.hosting[entry].bytes();
            self.inform(fellows, &Message::Door(&door), wire);
        }
    }

    fn fellows(&self, roster: &Roster) -> Vec<usize> {
        let listed = |peer: &Peer| roster.player(&peer.player).is_some();
        let slots = 0..self.peers.len();
        slots
            .filter(|slot| self.peers[*slot].as_ref().is_some_and(listed))
            .collect()
    }

    fn relabel(&mut self, player: &Key, name: &str) -> Vec<Key> {
        let mut renamed = Vec::new();
        for entry in &self.hosting {
            let Some(identity) = entry.signer() else {
                continue;
            };
            let network = entry.door.network;
            let mut held = self.rosters.iter_mut();
            let held = held.find(|roster| roster.network() == network);
            if held.is_some_and(|roster| roster.rename(player, name, self.serial, identity)) {
                renamed.push(network);
            }
        }
        renamed
    }

    fn introduce(&mut self, now: Instant, wire: &mut impl Wire) {
        let (own, name) = (self.identity.key(), self.name.clone());
        for network in self.relabel(&own, &name) {
            self.spread(&network, now, wire);
        }
        let stale = |roster: &&Roster| {
            let listed = roster.player(&own);
            roster.host() != own && listed.is_some_and(|listed| listed.name != name)
        };
        let mut hosts: Vec<Key> = self
            .rosters
            .iter()
            .filter(stale)
            .map(Roster::host)
            .collect();
        hosts.sort();
        hosts.dedup();
        for host in hosts {
            if let Some(slot) = self.place(&host) {
                self.tell(slot, &Message::Name(&name), wire);
            }
        }
    }

    pub fn rename(&mut self, name: &str, now: Instant, wire: &mut impl Wire) {
        if named(name) {
            self.name = name.to_owned();
            self.introduce(now, wire);
        }
    }

    pub fn create(&mut self, network: Identity, now: Instant, wire: &mut impl Wire) -> bool {
        let (key, own) = (network.key(), self.identity.key());
        let Some(roster) = Roster::found(&network, own, &self.name, self.serial) else {
            return false;
        };
        let seed = key::derive(&self.seed, &key.0);
        self.rosters.push(roster);
        let mine = Own { network, seed };
        let founded = Hosting::found(mine, None, self.serial, &self.identity, now);
        self.hosting.push(founded);
        self.events.push(Event::Door(key));
        self.spread(&key, now, wire);
        true
    }

    pub fn join(&mut self, secret: &Secret, salt: u64, now: Instant) {
        let target = PublicKey::from(&boot(secret));
        let seed = [JOIN_CONTEXT, secret, &salt.to_be_bytes()].concat();
        let throwaway = key::derive::<32>(&self.identity.tunnel_secret(), &seed);
        let throwaway = StaticSecret::from(throwaway);
        let guest = PublicKey::from(&throwaway);
        let proof = self
            .identity
            .sign(&transcript(guest.as_bytes(), target.as_bytes()));
        let request = Message::Join(proof, self.identity.key(), &self.name);
        self.joining = Some(Joining {
            tunnel: Tunn::new(
                throwaway.clone(),
                target,
                None,
                None,
                JOINING ^ self.mask,
                None,
            ),
            secret: *secret,
            throwaway,
            guest: *guest.as_bytes(),
            boot: *target.as_bytes(),
            proof,
            candidates: Vec::new(),
            knocked: None,
            from: None,
            heard: None,
            started: now,
            asked: None,
            request: message::build(&request, Ipv4Addr::UNSPECIFIED, Ipv4Addr::UNSPECIFIED),
            list: Vec::new(),
            unlisted: ([0; 32], Vec::new()),
            left: Vec::new(),
            returning: false,
        });
    }

    pub fn cancel(&mut self) {
        self.joining = None;
    }

    fn accept(&mut self, network: Key, offered: Vec<SocketAddr>, now: Instant) {
        let mut addresses = Vec::new();
        for address in offered {
            if !addresses.contains(&address) && addresses.len() < PUNCH_TARGETS {
                addresses.push(address);
            }
        }
        let met = |address: &SocketAddr| {
            let mut peers = self.peers.iter().flatten();
            peers.any(|peer| peer.direct == Some(*address))
        };
        if addresses.iter().any(met) {
            return;
        }
        self.punches
            .retain(|punch| punch.network != network || punch.targets != addresses);
        if !addresses.is_empty() {
            let excess = (self.punches.len() + 1).saturating_sub(PUNCHES);
            self.punches.drain(..excess);
            self.punches.push(Punch {
                network,
                targets: addresses,
                until: now + PUNCH_LIFE,
                next: now,
            });
        }
    }

    pub fn letter(&mut self, network: &Key, letter: Letter, now: Instant, wire: &mut impl Wire) {
        if letter.door.is_some()
            && let Some((entry, held)) = self.active(network)
            && self.sender(entry, &letter).is_some()
        {
            let passed = [&letter.guest[..], &letter.pack(true)].concat();
            let fellows = self.fellows(&self.rosters[held]);
            self.inform(fellows, &Message::Letter(*network, &passed), wire);
        }
        self.ask(network, letter, now);
    }

    fn ask(&mut self, network: &Key, letter: Letter, now: Instant) {
        let Some((entry, held)) = self.active(network) else {
            return;
        };
        let Some(applicant) = self.sender(entry, &letter) else {
            return;
        };
        let (guest, door, created) = (letter.guest, letter.door, letter.created);
        let identity = applicant.identity;
        let first = self.rank(&self.rosters[held], now) == 0;
        let (hosting, own) = (&mut self.hosting[entry], &self.rosters[held]);
        let reply = |verdict: Verdict| Event::Reply(guest, door, verdict);
        let refused = |refusal: Refusal| first.then_some(reply(Verdict::Refused(refusal)));
        if hosting.declined.contains(&identity) {
            return self.events.extend(refused(Refusal::Declined));
        }
        let player = own.player(&identity).is_some();
        let member = door.is_some_and(|door| letter.member == member(&door, &guest, &identity));
        if own.locked() && hosting.own.is_none() && !player && !member {
            return;
        }
        let mut requests = hosting.requests.iter_mut();
        match requests.find(|request| request.applicant.identity == identity) {
            Some(request) if request.guest != guest && created <= request.created => return,
            Some(request) => {
                if request.guest != guest {
                    (request.guest, request.created, request.since) = (guest, created, now);
                    request.accepted &= !player;
                }
                (request.applicant, request.door, request.member) = (applicant, door, member);
                request.addresses = letter.addresses;
                if request.accepted {
                    let addresses = request.addresses.clone();
                    self.events.push(reply(Verdict::Accepted));
                    return self.accept(*network, addresses, now);
                }
            }
            None if !player && !member && own.players().len() >= NETWORK_LIMIT => {
                return self.events.extend(refused(Refusal::Full));
            }
            None => {
                let open = |request: &Request| !request.accepted;
                let waiting = hosting
                    .requests
                    .iter()
                    .filter(|request| open(request))
                    .count();
                let oldest = hosting.requests.iter().position(open);
                if let Some(oldest) = oldest.filter(|_| !player && waiting >= REQUESTS) {
                    let evicted = hosting.requests.remove(oldest);
                    let full = Verdict::Refused(Refusal::Full);
                    let full = Event::Reply(evicted.guest, evicted.door, full);
                    self.events.extend(first.then_some(full));
                }
                hosting.requests.push(Request {
                    applicant,
                    guest,
                    door,
                    member,
                    addresses: letter.addresses,
                    created,
                    since: now,
                    accepted: false,
                });
            }
        }
        self.events.extend(first.then_some(reply(Verdict::Seen)));
        self.approve(entry, now);
    }

    fn approve(&mut self, entry: usize, now: Instant) {
        let network = self.hosting[entry].door.network;
        let Some((_, held)) = self.active(&network) else {
            return;
        };
        let (hosting, roster) = (&self.hosting[entry], &self.rosters[held]);
        let rank = self.rank(roster, now) as u32;
        let listed = |request: &Request| roster.player(&request.applicant.identity).is_some();
        let coming = |request: &&Request| request.accepted && !listed(request);
        let coming = hosting.requests.iter().filter(coming).count();
        let free = roster.players().len() + coming < NETWORK_LIMIT;
        let open = free && !roster.locked();
        let ready = |request: &Request| {
            !request.accepted
                && (listed(request) || request.member || open)
                && now.duration_since(request.since) >= TURN * rank
                && (rank == 0 || !listed(request) || !self.reaches(&request.applicant.identity))
        };
        if let Some(place) = hosting.requests.iter().position(ready) {
            self.grant(entry, place, now);
        }
    }

    fn grant(&mut self, entry: usize, place: usize, now: Instant) {
        let network = self.hosting[entry].door.network;
        let request = &mut self.hosting[entry].requests[place];
        request.accepted = true;
        let (guest, door, addresses) = (request.guest, request.door, request.addresses.clone());
        self.events
            .push(Event::Reply(guest, door, Verdict::Accepted));
        self.accept(network, addresses, now);
    }

    pub fn approach(&mut self, guest: [u8; 32], addresses: &[SocketAddr]) {
        let current = |joining: &&mut Joining| joining.guest == guest;
        if let Some(joining) = self.joining.as_mut().filter(current) {
            merge(&mut joining.candidates, addresses);
        }
    }

    pub fn refused(&mut self, guest: [u8; 32], refusal: Refusal) {
        let ended = self.joining.take_if(|joining| joining.guest == guest);
        if ended.is_some_and(|joining| !joining.returning) {
            self.events.push(Event::Refused(refusal));
        }
    }

    pub fn decide(&mut self, network: &Key, applicant: &Key, accept: bool, now: Instant) {
        let Some(entry) = self.hosted(network) else {
            return;
        };
        let hosting = &mut self.hosting[entry];
        if hosting.own.is_none() {
            return;
        }
        let open =
            |request: &Request| request.applicant.identity == *applicant && !request.accepted;
        let Some(place) = hosting.requests.iter().position(open) else {
            return;
        };
        if accept {
            return self.grant(entry, place, now);
        }
        let request = hosting.requests.remove(place);
        let declined = Verdict::Refused(Refusal::Declined);
        self.events
            .push(Event::Reply(request.guest, request.door, declined));
        hosting.declined.push(*applicant);
        let excess = hosting.declined.len().saturating_sub(DECLINED_LIMIT);
        hosting.declined.drain(..excess);
    }

    pub fn remove(&mut self, network: &Key, player: &Key, now: Instant, wire: &mut impl Wire) {
        let Some((entry, held)) = self.active(network) else {
            return;
        };
        let Some(identity) = self.hosting[entry].signer() else {
            return;
        };
        if self.rosters[held].remove(player, self.serial, identity) {
            self.spread(network, now, wire);
            let gone = |request: &mut Request| request.applicant.identity == *player;
            for request in self.hosting[entry].requests.extract_if(.., gone) {
                let declined = Verdict::Refused(Refusal::Declined);
                self.events
                    .push(Event::Reply(request.guest, request.door, declined));
            }
        }
    }

    pub fn lock(&mut self, network: &Key, locked: bool, now: Instant, wire: &mut impl Wire) {
        let Some((entry, held)) = self.active(network) else {
            return;
        };
        let Some(identity) = self.hosting[entry].signer() else {
            return;
        };
        if self.rosters[held].lock(locked, self.serial, identity) {
            self.spread(network, now, wire);
        }
    }

    pub fn delete(&mut self, network: &Key, now: Instant, wire: &mut impl Wire) -> Option<Roster> {
        if !self.mine(network) {
            return None;
        }
        self.wake(network, now);
        let (entry, held) = self.active(network)?;
        let identity = self.hosting[entry].signer()?;
        if self.rosters[held].clear(self.serial, identity) {
            self.spread(network, now, wire);
        }
        self.retire(network);
        let list = self.rosters.remove(held);
        self.reconcile(now);
        Some(list)
    }

    pub fn leave(&mut self, network: &Key, now: Instant, wire: &mut impl Wire) -> Option<Key> {
        if self.mine(network) {
            return None;
        }
        let named = |roster: &Roster| roster.network() == *network;
        let mut held = self.rosters.iter().chain(&self.resting);
        let left = held.find(|roster| named(roster))?;
        let (host, fellows) = (left.host(), self.fellows(left));
        if let Some(joining) = &mut self.joining {
            joining.left.push(*network);
        }
        self.inform(fellows, &Message::Leave(*network), wire);
        self.rosters.retain(|roster| !named(roster));
        self.resting.retain(|roster| !named(roster));
        self.reconcile(now);
        Some(host)
    }

    fn slot(&self, address: Ipv4Addr) -> Option<usize> {
        let held = |peer: &Option<Peer>| peer.as_ref().is_some_and(|peer| peer.address == address);
        self.peers.iter().position(held)
    }

    fn route(&self, slot: usize) -> Option<Path> {
        let peer = self.peers[slot].as_ref()?;
        let direct = peer.direct.map(Path::Direct);
        direct.or(peer.relay.map(Path::Via))
    }

    fn emit(&mut self, slot: usize, sealed: &[u8], path: Path, wire: &mut impl Wire) {
        let relay = match path {
            Path::Direct(to) => return wire.send(to, sealed),
            Path::Via(relay) => relay,
        };
        let own = self.address;
        let target = self.peers[slot].as_ref().map(|peer| peer.address);
        let carrier = self.slot(relay).and_then(|slot| self.peers[slot].as_mut());
        let (Some(target), Some(carrier)) = (target, carrier) else {
            return;
        };
        let Some(direct) = carrier.direct else {
            return;
        };
        let wrapped = message::build(&Message::Relay(target, sealed), own, carrier.address);
        let mut buffer = [0; BUFFER];
        if let Some(sealed) = seal(&mut carrier.tunnel, &wrapped, &mut buffer) {
            wire.send(direct, sealed);
        }
    }

    fn send(&mut self, slot: usize, message: &Message<'_>, path: Path, wire: &mut impl Wire) {
        let own = self.address;
        let Some(peer) = &mut self.peers[slot] else {
            return;
        };
        let packet = message::build(message, own, peer.address);
        let mut buffer = [0; BUFFER];
        if let Some(sealed) = seal(&mut peer.tunnel, &packet, &mut buffer) {
            self.emit(slot, sealed, path, wire);
        }
    }

    fn tell(&mut self, slot: usize, message: &Message<'_>, wire: &mut impl Wire) {
        if let Some(path) = self.route(slot) {
            self.send(slot, message, path, wire);
        }
    }

    fn carry(&mut self, slot: usize, packet: &[u8], now: Instant, wire: &mut impl Wire) {
        let (Some(path), Some(peer)) = (self.route(slot), &mut self.peers[slot]) else {
            return;
        };
        if peer.tunnel.time_since_last_handshake().is_none() {
            return;
        }
        peer.played = Some(now);
        let mut buffer = [0; BUFFER];
        if let Some(sealed) = seal(&mut peer.tunnel, packet, &mut buffer) {
            self.emit(slot, sealed, path, wire);
        }
    }

    fn knock(&mut self, slot: usize, now: Instant, wire: &mut impl Wire) {
        let Some(peer) = &mut self.peers[slot] else {
            return;
        };
        peer.knocked = Some(now);
        let mut buffer = [0; BUFFER];
        let opening = peer.tunnel.format_handshake_initiation(&mut buffer, true);
        let TunnResult::WriteToNetwork(opening) = opening else {
            return;
        };
        let relay = peer.relay;
        for target in &peer.candidates {
            wire.send(*target, opening);
        }
        if let Some(relay) = relay {
            self.emit(slot, opening, Path::Via(relay), wire);
        }
    }

    pub fn locate(&mut self, player: &Key, addresses: &[SocketAddr], now: Instant) {
        if let Some(slot) = self.place(player) {
            self.hint(slot, addresses, now);
        }
    }

    fn hint(&mut self, slot: usize, addresses: &[SocketAddr], now: Instant) {
        if let Some(peer) = &mut self.peers[slot] {
            let known = |address: &SocketAddr| peer.candidates.contains(address);
            if !addresses.iter().all(known) {
                peer.eager = now + EAGER;
            }
            merge(&mut peer.candidates, addresses);
        }
    }

    fn reconcile(&mut self, now: Instant) {
        let own = self.identity.key();
        let mut players: Vec<Player> = Vec::new();
        for player in self.rosters.iter().flat_map(Roster::players) {
            let fresh = !players.iter().any(|listed| listed.key == player.key);
            if fresh && player.key != own && !self.clash(player) {
                players.push(player.clone());
            }
        }
        let listed = |key: &Key| players.iter().any(|player| player.key == *key);
        for slot in &mut self.peers {
            let Some(peer) = slot.take_if(|peer| !listed(&peer.player)) else {
                continue;
            };
            let mut candidates = peer.candidates;
            merge(&mut candidates, peer.direct.as_slice());
            self.known.retain(|(player, _)| *player != peer.player);
            self.known.push((peer.player, candidates));
        }
        self.known.retain(|(player, _)| {
            let mut held = self.rosters.iter().chain(&self.resting);
            held.any(|roster| roster.player(player).is_some())
        });
        self.seen.retain(|(witness, _)| listed(witness));
        self.hosting.retain(|entry| {
            let mut held = self.rosters.iter().chain(&self.resting);
            held.any(|roster| roster.network() == entry.door.network)
        });
        for peer in self.peers.iter_mut().flatten() {
            peer.backoffs.retain(|backoff| {
                let mut held = self.rosters.iter();
                let held = held.find(|roster| roster.network() == backoff.network);
                held.is_some_and(|roster| roster.player(&peer.player).is_some())
            });
        }
        for player in players {
            let mut peers = self.peers.iter().flatten();
            if peers.any(|peer| peer.player == player.key) {
                continue;
            }
            let free = self.peers.iter().position(Option::is_none);
            let slot = free.unwrap_or_else(|| {
                self.peers.push(None);
                self.peers.len() - 1
            });
            let known = self.known.iter().find(|(key, _)| *key == player.key);
            self.peers[slot] = Some(Peer {
                player: player.key,
                address: player.address,
                public: player.public,
                tunnel: Tunn::new(
                    self.secret.clone(),
                    PublicKey::from(player.public.0),
                    None,
                    None,
                    slot as u32 ^ self.mask,
                    Some(self.guard.clone()),
                ),
                candidates: known.map(|(_, known)| known.clone()).unwrap_or_default(),
                shared: Vec::new(),
                direct: None,
                answered: Vec::new(),
                asked: None,
                relay: None,
                relayed: false,
                trial: now,
                eager: now + EAGER,
                knocked: None,
                probed: None,
                searched: None,
                played: None,
                apart: false,
                told: false,
                gone: false,
                ping: 0,
                links: Vec::new(),
                reported: Vec::new(),
                backoffs: Vec::new(),
                relays: (now, 0),
                lists: (now, 0),
                names: (now, 0),
                letters: (now, 0),
            });
        }
    }

    fn spread(&mut self, network: &Key, now: Instant, wire: &mut impl Wire) {
        let mut held = self.rosters.iter();
        let Some(held) = held.position(|roster| roster.network() == *network) else {
            return;
        };
        self.events.push(Event::Roster(*network));
        let roster = &self.rosters[held];
        let told = (0..self.peers.len()).filter(|slot| {
            let peer = self.peers[*slot].as_ref();
            peer.is_some_and(|peer| knows(roster, peer))
        });
        let (told, list) = (told.collect(), roster.bytes().to_vec());
        self.inform(told, &Message::List(&list), wire);
        self.reconcile(now);
    }

    fn learn(&mut self, bytes: &[u8], now: Instant, wire: &mut impl Wire) {
        let claimed = players::network(bytes);
        let mut held = self.rosters.iter();
        let Some(held) = held.position(|roster| Some(roster.network()) == claimed) else {
            return;
        };
        let before = self.rosters[held].clone();
        if !self.rosters[held].take(bytes) {
            return;
        }
        let (network, list) = (before.network(), &self.rosters[held]);
        let out = |request: &mut Request| {
            let player = &request.applicant.identity;
            before.player(player).is_some() && list.player(player).is_none()
        };
        let mut hosting = self.hosting.iter_mut();
        if let Some(entry) = hosting.find(|entry| entry.door.network == network) {
            entry.requests.extract_if(.., out).for_each(drop);
        }
        if list.player(&self.identity.key()).is_some() {
            self.introduce_unlisted(held, now, wire);
        } else {
            self.rosters.remove(held);
            self.events.push(Event::Removed(network));
            self.reconcile(now);
        }
    }

    fn introduce_unlisted(&mut self, held: usize, now: Instant, wire: &mut impl Wire) {
        let roster = &self.rosters[held];
        let fellows = self.fellows(roster);
        let (network, digest, entries) = (roster.network(), roster.digest(), roster.unlisted());
        self.events.push(Event::Roster(network));
        if !entries.is_empty() {
            let unlisted = Message::Unlisted(network, digest, &entries);
            self.inform(fellows, &unlisted, wire);
        }
        self.reconcile(now);
    }

    fn enlist(&mut self, held: usize, entries: &[u8], now: Instant, wire: &mut impl Wire) {
        if !self.rosters[held].attach(entries) {
            return;
        }
        let network = self.rosters[held].network();
        let entry = self.hosted(&network).map(|entry| &self.hosting[entry]);
        if let Some(identity) = entry.and_then(Hosting::signer) {
            self.rosters[held].sign(self.serial, identity);
        }
        self.settle(&network, now, wire);
    }

    fn settle(&mut self, network: &Key, now: Instant, wire: &mut impl Wire) {
        if self.mine(network) {
            return self.spread(network, now, wire);
        }
        self.events.push(Event::Roster(*network));
        self.reconcile(now);
    }

    fn fit(&mut self, network: &Key, bytes: &[u8], now: Instant) -> bool {
        let mut held = self.rosters.iter();
        let Some(roster) = held.find(|roster| roster.network() == *network) else {
            return false;
        };
        let entry = self.hosted(network);
        if let Some(entry) = entry.map(|entry| &self.hosting[entry]) {
            let known = entry.bytes();
            if entry.own.is_some() || known[32..] >= *bytes.get(32..).unwrap_or_default() {
                return known == bytes;
            }
        }
        let fits = |door: &Door| door.network == *network;
        let door = Door::unlock(bytes, &roster.host()).filter(|(_, door)| fits(door));
        let Some((secret, door)) = door else {
            return false;
        };
        match entry.map(|entry| &mut self.hosting[entry]) {
            Some(entry) if entry.door.token == door.token => entry.door = door,
            Some(entry) => *entry = Hosting::new(None, door, secret, now),
            None => self.hosting.push(Hosting::new(None, door, secret, now)),
        }
        self.events.push(Event::Door(*network));
        true
    }

    fn greet(&mut self, slot: usize, wire: &mut impl Wire) {
        let Some(player) = self.peers[slot].as_ref().map(|peer| peer.player) else {
            return;
        };
        let shares = |peer: &&Peer| {
            let both = [peer.player, player];
            let listed = |roster: &Roster| both.iter().all(|key| roster.player(key).is_some());
            let mut held = self.rosters.iter();
            held.any(|roster| peer.holds(&roster.network()) && listed(roster))
        };
        let direct = self.peers.iter().flatten();
        let direct = direct.filter(|peer| peer.direct.is_some());
        let links: Vec<Ipv4Addr> = direct.filter(shares).map(|peer| peer.address).collect();
        self.tell(slot, &Message::Hello(self.shared.clone()), wire);
        self.share(slot, true, wire);
        self.report(slot, links, wire);
    }

    fn share(&mut self, slot: usize, doors: bool, wire: &mut impl Wire) {
        let Some(player) = self.peers[slot].as_ref().map(|peer| peer.player) else {
            return;
        };
        let listed = |roster: &&Roster| roster.player(&player).is_some();
        let shared = self.rosters.iter().filter(listed).map(|roster| {
            let (network, digest) = (roster.network(), roster.digest());
            let door = self.door_bytes(&network).filter(|_| doors);
            (network, digest, door, roster.unlisted())
        });
        let shared: Vec<_> = shared.collect();
        for (network, digest, door, unlisted) in &shared {
            self.tell(slot, &Message::Digest(*network, *digest), wire);
            if let Some(door) = door {
                self.tell(slot, &Message::Door(door), wire);
            }
            if doors && !unlisted.is_empty() {
                self.tell(slot, &Message::Unlisted(*network, *digest, unlisted), wire);
            }
        }
    }

    fn hand(&mut self, slot: usize, roster: &Roster, wire: &mut impl Wire) {
        self.tell(slot, &Message::List(roster.bytes()), wire);
        let unlisted = roster.unlisted();
        if !unlisted.is_empty() {
            let unlisted = Message::Unlisted(roster.network(), roster.digest(), &unlisted);
            self.tell(slot, &unlisted, wire);
        }
    }

    fn report(&mut self, slot: usize, links: Vec<Ipv4Addr>, wire: &mut impl Wire) {
        if let Some(peer) = &mut self.peers[slot] {
            peer.reported = links.clone();
        }
        self.tell(slot, &Message::Links(links), wire);
    }

    pub fn frame(&mut self, frame: &[u8], now: Instant, wire: &mut impl Wire) {
        let address = self.address;
        match packet::payload(frame) {
            Some(Payload::Arp(arp)) => {
                let ours = |query: &packet::Query| {
                    query.origin == address && packet::neighbor(address, query.wanted)
                };
                if let Some(query) = packet::query(arp).filter(ours) {
                    wire.deliver(&packet::answer(&query));
                }
            }
            Some(Payload::Ip(packet)) => {
                let Some(udp) = packet::udp(packet) else {
                    return;
                };
                let sound = udp.source == address && udp.packet.len() <= PACKET_LIMIT;
                if !sound || !self.filter.outbound(udp.from, udp.to, now) {
                    return;
                }
                let everyone = packet::everyone(address, udp.destination);
                for slot in 0..self.peers.len() {
                    let wanted = self.peers[slot].as_ref().is_some_and(|peer| {
                        (everyone || peer.address == udp.destination) && self.playable(peer)
                    });
                    if wanted {
                        self.carry(slot, udp.packet, now, wire);
                    }
                }
            }
            None => {}
        }
    }

    pub fn datagram(
        &mut self,
        from: SocketAddr,
        datagram: &[u8],
        now: Instant,
        wire: &mut impl Wire,
    ) {
        if datagram.len() > BUFFER {
            return;
        }
        let index = match Tunn::parse_incoming_packet(datagram) {
            Ok(Packet::HandshakeInit(opening)) => {
                return self.opening(&opening, datagram, from, now, wire);
            }
            Ok(Packet::HandshakeResponse(response)) => response.receiver_idx,
            Ok(Packet::PacketCookieReply(cookie)) => cookie.receiver_idx,
            Ok(Packet::PacketData(data)) => data.receiver_idx,
            Err(_) => return self.knocked(from, datagram),
        };
        match (index >> 8) ^ self.mask {
            JOINING => self.welcome(datagram, from, now, wire),
            index if index >= GUESTS => {
                self.usher((index - GUESTS) as usize, datagram, from, now, wire);
            }
            index => {
                if self.peers.get(index as usize).is_some_and(Option::is_some) {
                    self.receive(index as usize, datagram, Path::Direct(from), now, wire);
                }
            }
        }
    }

    fn knocked(&mut self, from: SocketAddr, datagram: &[u8]) {
        let near = |known: &SocketAddr| known.ip() == from.ip();
        if let Some(joining) = &mut self.joining
            && datagram == PUNCH
            && joining.candidates.iter().any(near)
        {
            joining.knocked = Some(from);
        }
    }

    fn afford(&mut self, own: bool, from: IpAddr) -> bool {
        let source = (own, source(from));
        if self.sources.len() >= SOURCES && !self.sources.contains_key(&source) {
            return false;
        }
        let spent = self.sources.entry(source).or_default();
        *spent += 1;
        *spent <= SOURCE_LIMIT
    }

    fn opening(
        &mut self,
        opening: &HandshakeInit<'_>,
        datagram: &[u8],
        from: SocketAddr,
        now: Instant,
        wire: &mut impl Wire,
    ) {
        let mut room = [0; BUFFER];
        let load = |guard: &RateLimiter, room: &mut [u8]| match guard
            .verify_packet(None, datagram, room)
        {
            Ok(_) => Some(false),
            Err(TunnResult::Err(WireGuardError::UnderLoad)) => Some(true),
            Err(_) => None,
        };
        let ours = load(&self.guard, &mut room).map(|busy| (None, busy));
        let guest = || match self.awaits(from) {
            true => self
                .hosting
                .iter()
                .enumerate()
                .find_map(|(entry, hosting)| {
                    Some((Some(entry), load(&hosting.boot_guard, &mut room)?))
                }),
            false => None,
        };
        let Some((network, busy)) = ours.or_else(guest) else {
            return;
        };
        if busy {
            let guard = match network {
                Some(entry) => &self.hosting[entry].boot_guard,
                None => &self.guard,
            };
            match guard.verify_packet(Some(from.ip()), datagram, &mut room) {
                Ok(_) => {}
                Err(TunnResult::WriteToNetwork(cookie)) => return wire.send(from, cookie),
                Err(_) => return,
            }
            if !self.afford(network.is_none(), from.ip()) {
                return;
            }
        }
        let seat = if let Some(entry) = network {
            let hosting = &self.hosting[entry];
            let guest = parse_handshake_anon(&hosting.boot, &hosting.boot_public, opening).ok();
            guest.and_then(|half| self.seat(half.peer_static_public, from, datagram, network, now))
        } else {
            let Ok(half) = parse_handshake_anon(&self.secret, &self.public, opening) else {
                return;
            };
            let stranger = half.peer_static_public;
            let theirs =
                |peer: &Option<Peer>| peer.as_ref().is_some_and(|peer| peer.public.0 == stranger);
            if let Some(slot) = self.peers.iter().position(theirs) {
                return self.receive(slot, datagram, Path::Direct(from), now, wire);
            }
            let key = Bytes(stranger);
            let mut held = self.rosters.iter().chain(&self.buried);
            let marked = held.any(|roster| roster.gone(&key));
            let noticed = marked || self.farewell(&key).next().is_some();
            noticed
                .then(|| self.seat(stranger, from, datagram, None, now))
                .flatten()
        };
        if let Some(seat) = seat {
            self.usher(seat, datagram, from, now, wire);
        }
    }

    fn receive(
        &mut self,
        slot: usize,
        sealed: &[u8],
        path: Path,
        now: Instant,
        wire: &mut impl Wire,
    ) {
        let mut buffer = [0; BUFFER];
        let mut replies = Vec::new();
        let Some(peer) = &mut self.peers[slot] else {
            return;
        };
        let origin = match path {
            Path::Direct(from) => from.ip(),
            Path::Via(relay) => IpAddr::V4(relay),
        };
        let (opened, answered) = drain(&mut peer.tunnel, origin, sealed, &mut buffer, |reply| {
            replies.push(reply.to_vec());
        });
        let heard = opened.is_some() || answered;
        peer.gone &= !heard;
        if let Path::Direct(from) = path
            && heard
            && peer.direct != Some(from)
            && !peer.candidates.contains(&from)
        {
            merge(&mut peer.candidates, &[from]);
            peer.eager = now + EAGER;
            peer.searched = None;
        }
        for reply in replies {
            self.emit(slot, &reply, path, wire);
        }
        let Some(length) = opened else {
            return;
        };
        let packet = &buffer[..length];
        match message::parse(packet) {
            Some(message) => self.control(slot, message, path, now, wire),
            None => self.game(slot, packet, now, wire),
        }
    }

    fn game(&mut self, slot: usize, packet: &[u8], now: Instant, wire: &mut impl Wire) {
        let own = self.address;
        let (Some(peer), Some(udp)) = (&self.peers[slot], packet::udp(packet)) else {
            return;
        };
        let everyone = packet::everyone(own, udp.destination);
        let sound = udp.source == peer.address
            && (everyone || udp.destination == own)
            && udp.packet.len() <= PACKET_LIMIT
            && self.playable(peer);
        if !sound || !self.filter.inbound(udp.from, udp.to, now) {
            return;
        }
        let to = if everyone { EVERYONE } else { self.hardware };
        let mut room = [0; ETHERNET + PACKET_LIMIT];
        let from = packet::hardware(peer.address);
        wire.deliver(packet::frame(to, from, udp.packet, &mut room));
        if let Some(peer) = &mut self.peers[slot] {
            peer.played = Some(now);
        }
    }

    fn control(
        &mut self,
        slot: usize,
        message: Message<'_>,
        path: Path,
        now: Instant,
        wire: &mut impl Wire,
    ) {
        let Some(peer) = &mut self.peers[slot] else {
            return;
        };
        match message {
            Message::Ping(nonce, apart) => {
                peer.apart = apart;
                let player = peer.player;
                let seen = match path {
                    Path::Direct(from) => Some(from),
                    Path::Via(_) => None,
                };
                let stance = !self.admits(&player);
                self.send(slot, &Message::Pong(nonce, stance, seen), path, wire);
            }
            Message::Pong(answer, apart, seen) if answer == nonce(&self.seed, peer.ping, path) => {
                peer.apart = apart;
                match path {
                    Path::Direct(from) => {
                        let first = peer.direct.is_none();
                        let fresh = peer.direct != Some(from);
                        let player = peer.player;
                        if first {
                            peer.direct = Some(from);
                            peer.answered.clear();
                        }
                        merge(&mut peer.answered, &[from]);
                        peer.asked = None;
                        merge(&mut peer.candidates, &[from]);
                        if let Some(seen) = seen {
                            witness(&mut self.seen, player, seen);
                        }
                        if fresh {
                            self.punches.retain(|punch| !punch.targets.contains(&from));
                            self.events.push(Event::Path(player, from));
                        }
                        if first {
                            self.greet(slot, wire);
                        }
                    }
                    Path::Via(relay) => {
                        let fresh = !peer.relayed;
                        peer.relay = Some(relay);
                        peer.relayed = true;
                        peer.asked = None;
                        if fresh {
                            self.share(slot, true, wire);
                        }
                    }
                }
            }
            Message::Hello(mut addresses) => {
                addresses.truncate(CANDIDATE_LIMIT);
                merge(&mut peer.candidates, &addresses);
                peer.shared = addresses;
            }
            Message::Digest(network, digest) => {
                let (asking, mut rosters) = (peer.public, self.rosters.iter().chain(&self.buried));
                let held = rosters.find(|roster| roster.network() == network);
                let Some(roster) = held.filter(|roster| knows(roster, peer)) else {
                    if held.is_none() && self.farewell(&asking).any(|left| left == network) {
                        self.tell(slot, &Message::Leave(network), wire);
                    }
                    return;
                };
                let backoff = peer.backoff(network);
                if digest == roster.digest() {
                    backoff.stale = 0;
                    return;
                }
                if backoff.shown != Some(digest) {
                    backoff.shown = Some(digest);
                    backoff.stale = 0;
                }
                let pause = SYNC_PAUSE * (1 << backoff.stale.min(SYNC_PATIENCE));
                let due = backoff
                    .synced
                    .is_none_or(|at| now.duration_since(at) >= pause);
                if due {
                    backoff.synced = Some(now);
                    backoff.stale += 1;
                    let roster = roster.clone();
                    self.hand(slot, &roster, wire);
                }
            }
            Message::List(bytes) if spend(&mut peer.lists, LIST_BUDGET, now) => {
                let claimed = players::network(bytes);
                let held = self
                    .rosters
                    .iter()
                    .find(|roster| Some(roster.network()) == claimed);
                let ahead = held.filter(|roster| bytes < roster.bytes() && knows(roster, peer));
                match ahead.cloned() {
                    Some(roster) => self.hand(slot, &roster, wire),
                    None => self.learn(bytes, now, wire),
                }
            }
            Message::Door(bytes) if spend(&mut peer.lists, LIST_BUDGET, now) => {
                let (player, claimed) = (peer.player, bytes.get(32..).and_then(players::network));
                let listed = |network: &Key| {
                    let mut rosters = self.rosters.iter();
                    let held = rosters.find(|roster| roster.network() == *network);
                    held.is_some_and(|roster| roster.player(&player).is_some())
                };
                if let Some(network) = claimed.filter(listed)
                    && self.fit(&network, bytes, now)
                    && let Some(peer) = &mut self.peers[slot]
                {
                    peer.backoff(network).serving = Some(now);
                }
            }
            Message::Unlisted(network, digest, entries)
                if spend(&mut peer.lists, LIST_BUDGET, now) =>
            {
                let player = peer.player;
                let same = |roster: &Roster| {
                    roster.network() == network
                        && roster.digest() == digest
                        && roster.player(&player).is_some()
                };
                if let Some(held) = self.rosters.iter().position(same) {
                    self.enlist(held, entries, now, wire);
                }
            }
            Message::Letter(network, bytes) if spend(&mut peer.letters, LETTER_BUDGET, now) => {
                let player = peer.player;
                let Some((entry, held)) = self.active(&network) else {
                    return;
                };
                let secret = self.hosting[entry].secret;
                let letter = bytes
                    .split_first_chunk()
                    .and_then(|(guest, plain)| Letter::parse(*guest, plain, Some(secret)));
                if self.rosters[held].player(&player).is_some()
                    && let Some(letter) = letter
                {
                    self.ask(&network, letter, now);
                }
            }
            Message::Name(name) if spend(&mut peer.names, NAME_BUDGET, now) => {
                let player = peer.player;
                let renamed = self.relabel(&player, name);
                self.events.extend(renamed.into_iter().map(Event::Roster));
            }
            Message::Leave(network) => {
                let (player, serial) = (peer.player, self.serial);
                let Some((entry, held)) = self.active(&network) else {
                    return;
                };
                let (hosting, roster) = (&mut self.hosting[entry], &mut self.rosters[held]);
                let listed = roster.player(&player).is_some();
                if !listed || !spend(&mut hosting.leaves, LEAVE_BUDGET, now) {
                    return;
                }
                let left = match hosting.signer() {
                    Some(identity) => roster.remove(&player, serial, identity),
                    None => roster.detach(&player),
                };
                if left {
                    let requests = &mut hosting.requests;
                    requests.retain(|request| request.applicant.identity != player);
                    self.settle(&network, now, wire);
                }
            }
            Message::Links(links) => peer.links = links,
            Message::Meet(address, addresses) => {
                let player = peer.player;
                let other = self.slot(address).filter(|other| *other != slot);
                let lonely = |other: &usize| {
                    let peer = self.peers[*other].as_ref();
                    peer.is_some_and(|peer| {
                        peer.direct.is_none() && self.together(&player, &peer.player)
                    })
                };
                let peer = other
                    .filter(lonely)
                    .and_then(|other| self.peers[other].as_mut());
                if let Some(peer) = peer
                    && offer(&mut peer.candidates, &addresses)
                {
                    peer.eager = now + EAGER;
                }
            }
            Message::Relay(to, payload) => {
                let (origin, player) = (peer.address, peer.player);
                let allowed =
                    matches!(path, Path::Direct(_)) && spend(&mut peer.relays, RELAY_BUDGET, now);
                let fellow = |target: &usize| {
                    let peer = self.peers[*target].as_ref();
                    peer.is_some_and(|peer| self.together(&player, &peer.player))
                };
                let target = self.slot(to);
                let target = target.filter(|target| allowed && *target != slot && fellow(target));
                let direct = target.and_then(|target| self.peers[target].as_ref()?.direct);
                if let (Some(target), Some(direct)) = (target, direct) {
                    let forwarded = Message::Relayed(origin, payload);
                    self.send(target, &forwarded, Path::Direct(direct), wire);
                }
            }
            Message::Relayed(from, payload) => {
                let relay = peer.address;
                let origin = self.slot(from).filter(|origin| *origin != slot);
                if let (Some(origin), Path::Direct(_)) = (origin, path) {
                    self.receive(origin, payload, Path::Via(relay), now, wire);
                }
            }
            Message::Bye => {
                peer.tunnel = Tunn::new(
                    self.secret.clone(),
                    PublicKey::from(peer.public.0),
                    None,
                    None,
                    slot as u32 ^ self.mask,
                    Some(self.guard.clone()),
                );
                (peer.direct, peer.asked, peer.relay, peer.relayed) = (None, None, None, false);
                (peer.played, peer.apart, peer.gone) = (None, false, true);
                (peer.eager, peer.knocked) = (now, Some(now));
            }
            _ => {}
        }
    }

    fn farewell(&self, tunnel: &Key) -> impl Iterator<Item = Key> {
        let open = self.entered().is_none();
        let parted = self
            .farewells
            .iter()
            .filter(move |(_, host)| open && host == tunnel);
        parted.map(|(network, _)| *network)
    }

    fn seat(
        &mut self,
        public: [u8; 32],
        from: SocketAddr,
        opening: &[u8],
        network: Option<usize>,
        now: Instant,
    ) -> Option<usize> {
        let held =
            |guest: &Option<Guest>| guest.as_ref().is_some_and(|guest| guest.public == public);
        let known = self.guests.iter().position(held);
        if let Some(guest) = known.and_then(|seat| self.guests[seat].as_mut()) {
            if guest.from == from {
                guest.opening = opening.to_vec();
                return known;
            }
            let told = guest.notice && guest.served.is_some();
            if guest.opening == opening || told {
                return None;
            }
        }
        let near = |guest: &Guest| source(guest.from.ip()) == source(from.ip());
        let seated = |seat: &usize| self.guests[*seat].as_ref();
        let theirs = (0..GUEST_LIMIT).filter(|seat| seated(seat).is_some_and(near));
        let home = known.filter(|seat| seated(seat).is_some_and(near));
        let crowded = home.is_none() && theirs.clone().count() >= SOURCE_SEATS;
        let lease = |seat: &usize| seated(seat).map(|guest| guest.lease);
        let seat = if crowded {
            theirs.min_by_key(lease)?
        } else {
            let free = self.guests.iter().position(Option::is_none);
            let oldest = || (0..GUEST_LIMIT).min_by_key(lease);
            known.or(free).or_else(oldest)?
        };
        if let Some(left) = known.filter(|left| *left != seat) {
            self.guests[left] = None;
        }
        let theirs = PublicKey::from(public);
        let index = (GUESTS + seat as u32) ^ self.mask;
        let hosting = network.map(|entry| &self.hosting[entry]);
        let door = hosting.filter(|entry| entry.own.is_none());
        let door = door.map(|entry| entry.secret);
        let (own, guard, token, boot) = match hosting {
            Some(entry) => (
                entry.boot.clone(),
                entry.boot_guard.clone(),
                entry.door.token,
                *entry.boot_public.as_bytes(),
            ),
            None => (self.secret.clone(), self.guard.clone(), [0; 32], [0; 32]),
        };
        self.guests[seat] = Some(Guest {
            public,
            tunnel: Tunn::new(own, theirs, None, None, index, Some(guard)),
            from,
            opening: opening.to_vec(),
            notice: network.is_none(),
            lease: now,
            served: None,
            token,
            boot,
            door,
            list: Vec::new(),
        });
        Some(seat)
    }

    fn show(&mut self, seat: usize, message: &Message<'_>, wire: &mut impl Wire) {
        let Some(guest) = &mut self.guests[seat] else {
            return;
        };
        let packet = message::build(message, Ipv4Addr::UNSPECIFIED, Ipv4Addr::UNSPECIFIED);
        let mut buffer = [0; BUFFER];
        if let Some(sealed) = seal(&mut guest.tunnel, &packet, &mut buffer) {
            wire.send(guest.from, sealed);
        }
    }

    fn usher(
        &mut self,
        seat: usize,
        datagram: &[u8],
        from: SocketAddr,
        now: Instant,
        wire: &mut impl Wire,
    ) {
        let Some(guest) = self.guests.get_mut(seat).and_then(Option::as_mut) else {
            return;
        };
        if guest.from != from {
            return;
        }
        let mut buffer = [0; BUFFER];
        let (opened, _) = drain(
            &mut guest.tunnel,
            from.ip(),
            datagram,
            &mut buffer,
            |reply| {
                wire.send(from, reply);
            },
        );
        if guest.notice {
            if guest.served.is_none() && opened.is_some() {
                guest.served = Some(now);
                let stranger = Bytes(guest.public);
                let held = self.rosters.iter().chain(&self.buried);
                let marked = held.filter(|roster| roster.gone(&stranger));
                let lists: Vec<Vec<u8>> = marked.map(|roster| roster.bytes().to_vec()).collect();
                for list in &lists {
                    self.show(seat, &Message::List(list), wire);
                }
                let left: Vec<Key> = self.farewell(&stranger).collect();
                for network in left {
                    self.show(seat, &Message::Leave(network), wire);
                }
            }
            return;
        }
        let Some(length) = opened else {
            return;
        };
        let message = message::parse(&buffer[..length]);
        if let Some(Message::List(list)) = message {
            guest.list = list.to_vec();
            return;
        }
        let Some(Message::Join(proof, player, name)) = message else {
            return;
        };
        let rested = |at: Instant| now.duration_since(at) >= GUEST_PAUSE;
        if !guest.served.is_none_or(rested) {
            return;
        }
        guest.served = Some(now);
        let list = std::mem::take(&mut guest.list);
        let (public, boot) = (guest.public, guest.boot);
        let Some(applicant) = self.verified(&public, &boot, &proof, player, name) else {
            return;
        };
        let Some(network) = self.issued(&boot).map(|entry| entry.door.network) else {
            return self.refuse(seat, Refusal::Declined, wire);
        };
        let Some((entry, held)) = self.active(&network) else {
            return;
        };
        let identity = applicant.identity;
        let accepted =
            |request: &Request| request.accepted && request.applicant.identity == identity;
        let own = &self.rosters[held];
        if own.player(&identity).is_some() || self.hosting[entry].requests.iter().any(accepted) {
            let brought = Roster::parse(&list).filter(|list| list.network() == network);
            self.learn(&list, now, wire);
            self.admit(seat, &network, applicant, brought.as_ref(), now, wire);
        }
    }

    fn verified(
        &self,
        guest: &[u8; 32],
        boot: &[u8; 32],
        proof: &Signature,
        player: Key,
        name: &str,
    ) -> Option<Applicant> {
        let said = transcript(guest, boot);
        let sound = player != self.identity.key()
            && named(name)
            && key::tunnel(&player).is_some()
            && verify(&player, &said, proof);
        sound.then(|| Applicant {
            identity: player,
            name: name.to_owned(),
        })
    }

    fn sender(&self, entry: usize, letter: &Letter) -> Option<Applicant> {
        let boot = self.hosting[entry].boot_public.as_bytes();
        self.verified(&letter.guest, boot, &letter.proof, letter.key, &letter.name)
    }

    fn vouch(&self, seat: usize, decision: &[u8]) -> Option<([u8; 32], Signature)> {
        let guest = self.guests[seat].as_ref()?;
        let said = ruling(&guest.public, &guest.boot, decision);
        Some((guest.token, self.identity.sign(&said)))
    }

    fn refuse(&mut self, seat: usize, refusal: Refusal, wire: &mut impl Wire) {
        let guest = self.guests[seat].as_ref();
        if let Some(guest) = guest.filter(|guest| guest.door.is_some()) {
            let refused = Verdict::Refused(refusal);
            let refused = Event::Reply(guest.public, guest.door, refused);
            return self.events.push(refused);
        }
        let code = refusal_code(refusal);
        if let Some((token, signature)) = self.vouch(seat, &[code]) {
            let refusal = Message::Refuse(code, self.identity.key(), token, signature);
            self.show(seat, &refusal, wire);
        }
    }

    fn punched(&self, from: SocketAddr) -> Option<usize> {
        let exact = self
            .punches
            .iter()
            .position(|punch| punch.targets.contains(&from));
        let near = || {
            let mut punches = self.punches.iter();
            punches.position(|punch| punch.targets.iter().any(|target| target.ip() == from.ip()))
        };
        exact.or_else(near)
    }

    fn awaits(&self, from: SocketAddr) -> bool {
        let near = |address: &SocketAddr| address.ip() == from.ip();
        let accepted = |request: &Request| request.accepted && request.addresses.iter().any(near);
        let mut requests = self.hosting.iter().flat_map(|entry| &entry.requests);
        requests.any(accepted) || self.punched(from).is_some()
    }

    fn admit(
        &mut self,
        seat: usize,
        network: &Key,
        applicant: Applicant,
        brought: Option<&Roster>,
        now: Instant,
        wire: &mut impl Wire,
    ) {
        let Some(from) = self.guests[seat].as_ref().map(|guest| guest.from) else {
            return;
        };
        let Some((entry, held)) = self.active(network) else {
            return;
        };
        let (player, serial) = (applicant.identity, self.serial);
        let (own, hosting) = (&mut self.rosters[held], &self.hosting[entry]);
        let signer = hosting.signer();
        let known = own.player(&player).is_some();
        let mut requests = hosting.requests.iter();
        let member = requests.any(|request| request.member && request.applicant.identity == player);
        let gone = |list: &Roster| key::tunnel(&player).is_some_and(|public| list.gone(&public));
        let listed = |list: &Roster| list.player(&player).is_some();
        let full = own.players().len() >= NETWORK_LIMIT;
        let parted = gone(own) || brought.is_some_and(listed);
        let out = !known && member && (full || parted && !brought.is_some_and(gone));
        let admitted = match signer {
            _ if out => Ok(()),
            Some(identity) => own.admit(player, &applicant.name, serial, identity),
            None => own.add(player, &applicant.name),
        };
        if let Err(refusal) = admitted {
            return self.refuse(seat, refusal, wire);
        }
        let (list, digest, unlisted) = (own.bytes().to_vec(), own.digest(), own.unlisted());
        let (door, signs) = (hosting.bytes(), signer.is_some());
        self.show(seat, &Message::List(&list), wire);
        if !unlisted.is_empty() {
            self.show(seat, &Message::Unlisted(*network, digest, &unlisted), wire);
        }
        self.show(seat, &Message::Door(&door), wire);
        let requests = &mut self.hosting[entry].requests;
        requests.retain(|request| request.applicant.identity != player);
        if out {
            return;
        }
        if signs && let Some((token, signature)) = self.vouch(seat, &digest) {
            let welcome = Message::Admit(self.identity.key(), token, signature, digest);
            self.show(seat, &welcome, wire);
        }
        if let Some(guest) = self.guests[seat].as_mut() {
            guest.lease = now;
        }
        match (known, signs) {
            (true, _) => {}
            (false, true) => self.spread(network, now, wire),
            (false, false) => self.introduce_unlisted(held, now, wire),
        }
        if let Some(awaited) = self.punched(from) {
            self.punches.remove(awaited);
        }
        if let Some(slot) = self.place(&player) {
            self.hint(slot, &[from], now);
        }
        self.events.push(Event::Path(player, from));
    }

    fn welcome(&mut self, datagram: &[u8], from: SocketAddr, now: Instant, wire: &mut impl Wire) {
        let Some(joining) = &mut self.joining else {
            return;
        };
        let response = matches!(
            Tunn::parse_incoming_packet(datagram),
            Ok(Packet::HandshakeResponse(_))
        );
        let mut buffer = [0; BUFFER];
        let (opened, answered) = drain(
            &mut joining.tunnel,
            from.ip(),
            datagram,
            &mut buffer,
            |reply| {
                wire.send(from, reply);
            },
        );
        if response && answered && joining.from != Some(from) {
            joining.asked = None;
            joining.heard = Some(now);
            joining.from = Some(from);
        }
        let Some(length) = opened.filter(|_| joining.from == Some(from)) else {
            return;
        };
        match message::parse(&buffer[..length]) {
            Some(Message::List(list)) => joining.list = list.to_vec(),
            Some(Message::Unlisted(_, digest, entries)) => {
                joining.unlisted = (digest, entries.to_vec());
            }
            Some(Message::Door(door)) => self.arrive(door, from, now, wire),
            Some(Message::Admit(inviter, token, signature, digest)) => {
                if !joining.vouched(&inviter, &token, &signature, &digest) {
                    return joining.doubt(true);
                }
                let own = self.identity.key();
                let list = std::mem::take(&mut joining.list);
                let named = players::digest(&list) == digest;
                let fits =
                    |roster: &Roster| roster.host() == inviter && roster.player(&own).is_some();
                let offered = named.then(|| Roster::parse(&list)).flatten();
                let Some(offered) = offered.filter(fits) else {
                    return;
                };
                if !self.enter(offered, now) {
                    return;
                }
                if let Some(slot) = self.place(&inviter) {
                    self.hint(slot, &[from], now);
                }
                self.events.push(Event::Path(inviter, from));
            }
            Some(Message::Refuse(code, inviter, token, signature)) => {
                if !joining.vouched(&inviter, &token, &signature, &[code]) {
                    return joining.doubt(true);
                }
                let guest = joining.guest;
                self.refused(guest, refusal(code));
            }
            _ => {}
        }
    }

    fn enter(&mut self, offered: Roster, now: Instant) -> bool {
        let network = offered.network();
        let joining = self.joining.take();
        if joining.is_none_or(|joining| joining.left.contains(&network)) {
            return false;
        }
        self.farewells.retain(|(left, _)| *left != network);
        self.wake(&network, now);
        let mut rosters = self.rosters.iter_mut();
        match rosters.find(|roster| roster.network() == network) {
            Some(held) => {
                held.take(offered.bytes());
                if held.digest() == offered.digest() {
                    held.attach(&offered.unlisted());
                }
            }
            None => self.rosters.push(offered),
        }
        self.events.push(Event::Roster(network));
        self.reconcile(now);
        true
    }

    fn arrive(&mut self, bytes: &[u8], from: SocketAddr, now: Instant, wire: &mut impl Wire) {
        let own = self.key();
        let Some(joining) = &mut self.joining else {
            return;
        };
        let list = std::mem::take(&mut joining.list);
        let (digest, unlisted) = std::mem::take(&mut joining.unlisted);
        let Some(mut offered) = Roster::parse(&list) else {
            return;
        };
        let (network, host, secret) = (offered.network(), offered.host(), joining.secret);
        let fits = |door: &Door| door.network == network && door.invite == secret;
        let door = Door::unlock(bytes, &host);
        if !door.is_some_and(|(_, door)| fits(&door)) {
            return joining.doubt(true);
        }
        if digest == offered.digest() {
            offered.attach(&unlisted);
        }
        let mut held = self.rosters.iter();
        let held = held.find(|roster| roster.network() == network);
        if held.is_some_and(|held| held.bytes() > offered.bytes()) {
            return;
        }
        if offered.player(&own).is_none() {
            return self.learn(&list, now, wire);
        }
        if self.enter(offered, now) {
            self.fit(&network, bytes, now);
            if let Some(slot) = self.place(&host) {
                self.hint(slot, &[from], now);
            }
        }
    }

    fn pursue(&mut self, now: Instant, wire: &mut impl Wire) {
        let Some(joining) = &mut self.joining else {
            return;
        };
        let patience = match joining.returning {
            true => RETURN_PATIENCE,
            false => JOIN_PATIENCE,
        };
        if now.duration_since(joining.started) > patience {
            self.events
                .extend((!joining.returning).then_some(Event::TimedOut));
            self.joining = None;
            return;
        }
        if joining
            .heard
            .is_some_and(|at| now.duration_since(at) > JOIN_REPLY)
        {
            joining.doubt(false);
        }
        let mut buffer = [0; BUFFER];
        if let (TunnResult::WriteToNetwork(sealed), Some(from)) =
            (joining.tunnel.update_timers(&mut buffer), joining.from)
        {
            wire.send(from, sealed);
        }
        let session = joining.tunnel.time_since_last_handshake().is_some();
        let host = joining.from.filter(|_| session);
        let early = joining
            .asked
            .is_some_and(|at| now.duration_since(at) < BEAT);
        let nowhere = host.is_none() && joining.candidates.is_empty();
        if early || nowhere {
            return;
        }
        joining.asked = Some(now);
        match host {
            Some(from) => {
                let mut held = self.hosting.iter();
                let held = held.find(|entry| entry.door.invite == joining.secret);
                let held = held.and_then(|entry| {
                    let mut held = self.rosters.iter();
                    held.find(|roster| roster.network() == entry.door.network)
                });
                let list = held.map(|roster| {
                    let list = Message::List(roster.bytes());
                    message::build(&list, Ipv4Addr::UNSPECIFIED, Ipv4Addr::UNSPECIFIED)
                });
                for packet in list.iter().chain([&joining.request]) {
                    if let Some(sealed) = seal(&mut joining.tunnel, packet, &mut buffer) {
                        wire.send(from, sealed);
                    }
                }
            }
            None => {
                let opening = joining
                    .tunnel
                    .format_handshake_initiation(&mut buffer, true);
                if let TunnResult::WriteToNetwork(opening) = opening {
                    let known = &joining.candidates;
                    let knocked = joining.knocked.iter().filter(|from| !known.contains(from));
                    for target in known.iter().chain(knocked) {
                        wire.send(*target, opening);
                    }
                }
            }
        }
    }

    fn come_back(&mut self, now: Instant) {
        let first = |entry: &Hosting| {
            let held = self.active(&entry.door.network);
            let first = |(_, held): (usize, usize)| self.rank(&self.rosters[held], now) == 0;
            entry.own.is_none() && held.is_some_and(first)
        };
        let mut hosting = self.hosting.iter();
        if let Some(joining) = &self.joining {
            let to = |entry: &Hosting| entry.door.invite == joining.secret && first(entry);
            if joining.returning && !hosting.any(to) {
                self.joining = None;
            }
            return;
        }
        let due = |entry: &Hosting| match entry.returned {
            Some(at) => now.duration_since(at) >= RETURN_EVERY,
            None => now.duration_since(entry.since) >= ARRIVAL,
        };
        let waiting = hosting
            .enumerate()
            .filter(|(_, entry)| due(entry) && first(entry));
        let Some((entry, _)) = waiting.min_by_key(|(_, entry)| entry.returned) else {
            return;
        };
        self.hosting[entry].returned = Some(now);
        self.round += 1;
        let salt = u64::from_be_bytes(key::derive(&self.seed, &self.round.to_be_bytes()));
        let secret = self.hosting[entry].door.invite;
        self.join(&secret, salt, now);
        if let Some(joining) = &mut self.joining {
            joining.returning = true;
        }
    }

    fn carrier(&self, slot: usize, now: Instant) -> Option<Ipv4Addr> {
        let peer = self.peers[slot].as_ref()?;
        let able = |other: &&Peer| {
            other.direct.is_some()
                && other.links.contains(&peer.address)
                && self.together(&other.player, &peer.player)
        };
        let able = self.peers.iter().flatten().filter(able);
        let mut able = able.map(|other| other.address);
        let current = peer
            .relay
            .filter(|current| able.clone().any(|other| other == *current));
        let proven = peer.relayed || now.duration_since(peer.trial) <= PATH_SILENCE;
        match current {
            Some(current) if proven => Some(current),
            Some(current) => {
                let mut after = able.clone().skip_while(|other| *other != current).skip(1);
                after.next().or_else(|| able.next())
            }
            None => able.next(),
        }
    }

    fn attend(&mut self, slot: usize, now: Instant, wire: &mut impl Wire) {
        let Some(peer) = &mut self.peers[slot] else {
            return;
        };
        let mut buffer = [0; BUFFER];
        let timed = match peer.tunnel.update_timers(&mut buffer) {
            TunnResult::WriteToNetwork(sealed) => Some(sealed),
            _ => None,
        };
        if peer
            .asked
            .is_some_and(|at| now.duration_since(at) > PATH_SILENCE)
        {
            if peer.direct.take().is_some() {
                peer.eager = now + EAGER;
            }
            peer.relayed = false;
        }
        let player = peer.player;
        let relay = match peer.direct {
            Some(_) => None,
            None => self.carrier(slot, now),
        };
        let apart = !self.admits(&player);
        let Some(peer) = &mut self.peers[slot] else {
            return;
        };
        if peer.relay != relay {
            (peer.relay, peer.relayed, peer.trial) = (relay, false, now);
        }
        let reached = reached(peer);
        let eager = now < peer.eager;
        let pause = if eager { BEAT } else { KNOCK_IDLE };
        let knock = !reached
            && peer
                .knocked
                .is_none_or(|at| now.duration_since(at) >= pause);
        let settled = !eager && peer.asked.is_none() && peer.told == apart;
        let quiet = reached && settled && idle(peer, now);
        let every = if quiet { IDLE } else { BEAT };
        let ready = peer.tunnel.time_since_last_handshake().is_some()
            && peer.probed.is_none_or(|at| now.duration_since(at) >= every);
        let targets = match (ready, peer.direct) {
            (false, _) => Vec::new(),
            (true, Some(direct)) => vec![direct],
            (true, None) => {
                let search = eager
                    || peer
                        .searched
                        .is_none_or(|at| now.duration_since(at) >= SEARCH_EVERY);
                if search {
                    peer.searched = Some(now);
                    peer.candidates.clone()
                } else {
                    Vec::new()
                }
            }
        };
        let paths: Vec<Path> = match ready {
            true => targets
                .into_iter()
                .map(Path::Direct)
                .chain(relay.map(Path::Via))
                .collect(),
            false => Vec::new(),
        };
        if ready {
            self.round += 1;
            peer.ping = self.round;
            peer.probed = Some(now);
        }
        if !paths.is_empty() {
            peer.asked.get_or_insert(now);
            peer.told = apart;
        }
        if let (Some(sealed), Some(path)) = (timed, self.route(slot)) {
            self.emit(slot, sealed, path, wire);
        }
        if knock {
            self.knock(slot, now, wire);
        }
        for path in paths {
            let ping = Message::Ping(nonce(&self.seed, self.round, path), apart);
            self.send(slot, &ping, path, wire);
        }
    }

    fn pulse(&mut self, now: Instant, wire: &mut impl Wire) {
        let beats = self.beats;
        self.beats += 1;
        let direct: Vec<(usize, Ipv4Addr, Vec<bool>, bool)> = (0..self.peers.len())
            .filter_map(|slot| {
                let peer = self.peers[slot].as_ref()?;
                let held = self.rosters.iter();
                let listed = held.map(|roster| {
                    peer.holds(&roster.network()) && roster.player(&peer.player).is_some()
                });
                let quiet = idle(peer, now);
                peer.direct
                    .map(|_| (slot, peer.address, listed.collect(), quiet))
            })
            .collect();
        let together = |first: &[bool], second: &[bool]| {
            let mut both = first.iter().zip(second);
            both.any(|(first, second)| *first && *second)
        };
        let due = |every: u64, quiet: bool| match quiet {
            true => beats.is_multiple_of(IDLE_BEATS),
            false => beats.is_multiple_of(every),
        };
        if beats.is_multiple_of(HELLO_BEATS) {
            for (slot, ..) in &direct {
                self.tell(*slot, &Message::Hello(self.shared.clone()), wire);
            }
        }
        if beats.is_multiple_of(DIGEST_BEATS) {
            for slot in 0..self.peers.len() {
                let peer = self.peers[slot].as_ref();
                let reached = peer.filter(|peer| reached(peer));
                if reached.is_some_and(|peer| due(DIGEST_BEATS, idle(peer, now))) {
                    self.share(slot, beats.is_multiple_of(IDLE_BEATS), wire);
                }
            }
            self.introduce(now, wire);
        }
        if !beats.is_multiple_of(LINKS_BEATS) && !beats.is_multiple_of(IDLE_BEATS) {
            return;
        }
        for (first, _, listed, quiet) in &direct {
            let Some(asked) = self.peers[*first].as_ref() else {
                continue;
            };
            let fellows = direct
                .iter()
                .filter(|(_, _, other, _)| together(listed, other));
            let links: Vec<Ipv4Addr> = fellows.clone().map(|(_, address, ..)| *address).collect();
            let strangers = fellows
                .filter(|(second, address, ..)| first != second && !asked.links.contains(address));
            let meetings: Vec<(Ipv4Addr, Vec<SocketAddr>)> = strangers
                .filter_map(|(second, address, ..)| {
                    let wanted = self.peers[*second].as_ref()?;
                    let mut addresses = wanted.shared.clone();
                    merge(&mut addresses, &wanted.answered);
                    Some((*address, addresses))
                })
                .collect();
            let settled = meetings.is_empty() && asked.reported == links;
            if !due(LINKS_BEATS, *quiet && settled) {
                continue;
            }
            self.report(*first, links, wire);
            for (address, addresses) in meetings {
                self.tell(*first, &Message::Meet(address, addresses), wire);
            }
        }
    }

    pub fn depart(&mut self, wire: &mut impl Wire) {
        self.inform((0..self.peers.len()).collect(), &Message::Bye, wire);
    }

    fn inform(&mut self, mut slots: Vec<usize>, message: &Message<'_>, wire: &mut impl Wire) {
        slots.sort_by_key(|slot| {
            let peer = self.peers[*slot].as_ref();
            peer.is_some_and(|peer| peer.direct.is_some())
        });
        for slot in slots {
            self.tell(slot, message, wire);
        }
    }

    pub fn tick(&mut self, now: Instant, wire: &mut impl Wire) {
        self.guard.reset_count();
        for entry in 0..self.hosting.len() {
            let hosting = &mut self.hosting[entry];
            hosting.boot_guard.reset_count();
            hosting
                .requests
                .retain(|request| now.duration_since(request.since) < JOIN_PATIENCE);
            self.approve(entry, now);
        }
        self.punches.retain(|punch| punch.until > now);
        for punch in self.punches.iter_mut().filter(|punch| now >= punch.next) {
            punch.next = now + BEAT;
            let early = punch.until.duration_since(now) > PUNCH_LIFE / 2;
            for target in &punch.targets {
                match early {
                    true => wire.open(*target, &PUNCH),
                    false => wire.send(*target, &PUNCH),
                }
            }
        }
        for seat in &mut self.guests {
            let Some(guest) = seat else {
                continue;
            };
            let mut buffer = [0; BUFFER];
            if let TunnResult::WriteToNetwork(sealed) = guest.tunnel.update_timers(&mut buffer) {
                wire.send(guest.from, sealed);
            }
            if now.duration_since(guest.lease) > GUEST_LIFE {
                *seat = None;
            }
        }
        self.pursue(now, wire);
        for slot in 0..self.peers.len() {
            self.attend(slot, now, wire);
        }
        self.come_back(now);
        if self.beat.is_none_or(|at| now.duration_since(at) >= BEAT) {
            self.beat = Some(now);
            self.sources.clear();
            self.pulse(now, wire);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;
    use crate::filter::{DISCOVERY, MATCH};
    use crate::key::tests::secret;
    use crate::packet::tests::{datagram, request};
    use crate::players::tests::{fresh, twins};

    const SEARCH: u16 = 50000;
    const LAST: Ipv4Addr = Ipv4Addr::new(10, 186, 255, 255);

    #[derive(Default)]
    struct Out {
        sent: VecDeque<(SocketAddr, Vec<u8>)>,
        opened: Vec<SocketAddr>,
        frames: Vec<Vec<u8>>,
    }

    impl Wire for Out {
        fn send(&mut self, to: SocketAddr, datagram: &[u8]) {
            self.sent.push_back((to, datagram.to_vec()));
        }

        fn open(&mut self, to: SocketAddr, datagram: &[u8]) {
            self.opened.push(to);
            self.send(to, datagram);
        }

        fn deliver(&mut self, frame: &[u8]) {
            self.frames.push(frame.to_vec());
        }
    }

    struct Node {
        core: Core,
        out: Out,
        secret: Vec<u8>,
        networks: Vec<Vec<u8>>,
        buried: Vec<Roster>,
        public: SocketAddr,
        open: bool,
        off: bool,
        old: bool,
        approving: bool,
        reached: Vec<SocketAddr>,
        events: Vec<Event>,
        posted: Option<([u8; 32], Instant)>,
        heard: Option<[u8; 32]>,
        read: Vec<(Secret, Option<Instant>)>,
    }

    struct Net {
        nodes: Vec<Node>,
        mail: Vec<Mail>,
        records: Option<HashMap<(Key, Key), SocketAddr>>,
        now: Instant,
        start: Instant,
        epoch: i64,
        cut: Vec<(usize, usize)>,
    }

    fn station(node: usize) -> Mac {
        [2, 0, 0, 0, 0, node as u8 + 1]
    }

    fn name(node: usize) -> String {
        format!("Player{node}")
    }

    impl Core {
        fn first(&self) -> Key {
            self.hosting[0].door.network
        }

        fn joining(&self) -> bool {
            self.entered().is_some()
        }

        fn invite(&self, network: &Key) -> Option<&Secret> {
            self.door(network).map(|door| &door.invite)
        }

        fn tokens(&self) -> Vec<[u8; 32]> {
            let own = self.hosting.iter().filter(|entry| entry.own.is_some());
            let active = own.filter(|entry| self.active(&entry.door.network).is_some());
            active.map(|entry| entry.door.token).collect()
        }

        fn own(&self) -> Vec<Key> {
            let own = self.hosting.iter().filter(|entry| entry.own.is_some());
            own.map(|entry| entry.door.network).collect()
        }

        fn age(&mut self, now: Instant) {
            self.hosting.retain(|entry| entry.own.is_some());
            for roster in self.rosters.iter_mut().chain(&mut self.resting) {
                *roster = Roster::parse(roster.bytes()).unwrap();
            }
            self.reconcile(now);
        }
    }

    struct Mail {
        code: Secret,
        letter: Letter,
        at: Instant,
        old: bool,
    }

    fn fill(core: &mut Core, name: &str) {
        let (entry, held) = core.active(&core.first()).unwrap();
        let identity = core.hosting[entry].signer().unwrap();
        let roster = &mut core.rosters[held];
        while roster.players().len() < NETWORK_LIMIT {
            let guest = fresh(roster);
            roster.admit(guest.key(), name, 1, identity).unwrap();
        }
    }

    fn founding(secret: &[u8]) -> Vec<u8> {
        key::derive::<32>(secret, b"network").to_vec()
    }

    fn hosted(secret: &[u8]) -> Identity {
        Identity::new(&founding(secret)).unwrap()
    }

    fn core(secret: &[u8], node: usize, now: Instant) -> Core {
        let (identity, network) = (Identity::new(secret).unwrap(), hosted(secret));
        let roster = Roster::found(&network, identity.key(), &name(node), 1).unwrap();
        let seed = [node as u8 + 1; 32];
        let mut core = Core::new(
            identity,
            vec![network],
            &[],
            &[],
            &name(node),
            vec![roster],
            &[],
            Vec::new(),
            seed,
            1,
            now,
        );
        core.attach(station(node));
        core.events();
        core
    }

    fn bare(secret: &[u8], node: usize, now: Instant) -> Core {
        let identity = Identity::new(secret).unwrap();
        let seed = [node as u8 + 1; 32];
        let mut core = Core::new(
            identity,
            Vec::new(),
            &[],
            &[],
            &name(node),
            Vec::new(),
            &[],
            Vec::new(),
            seed,
            1,
            now,
        );
        core.attach(station(node));
        core
    }

    fn distinct(count: usize) -> Vec<Vec<u8>> {
        let mut secrets: Vec<(Ipv4Addr, Vec<u8>)> = Vec::new();
        while secrets.len() < count {
            let secret = secret();
            let address = players::home(&Identity::new(&secret).unwrap().key());
            if secrets.iter().all(|(held, _)| *held != address) {
                secrets.push((address, secret));
            }
        }
        secrets.into_iter().map(|(_, secret)| secret).collect()
    }

    fn digest(roster: &Roster) -> Message<'static> {
        Message::Digest(roster.network(), roster.digest())
    }

    fn wrap(packet: &[u8]) -> Vec<u8> {
        let mut room = [0; ETHERNET + PACKET_LIMIT];
        packet::frame(EVERYONE, Mac::default(), packet, &mut room).to_vec()
    }

    impl Net {
        fn new(open: &[bool]) -> Self {
            let now = Instant::now();
            let node = |(index, (open, secret)): (usize, (&bool, Vec<u8>))| Node {
                core: core(&secret, index, now),
                out: Out::default(),
                networks: vec![founding(&secret)],
                buried: Vec::new(),
                secret,
                public: format!("203.0.113.{}:4000", index + 1).parse().unwrap(),
                open: *open,
                off: false,
                old: false,
                approving: true,
                reached: Vec::new(),
                events: Vec::new(),
                posted: None,
                heard: None,
                read: Vec::new(),
            };
            let nodes = open.iter().zip(distinct(open.len())).enumerate();
            Self {
                nodes: nodes.map(node).collect(),
                mail: Vec::new(),
                records: None,
                now,
                start: now,
                epoch: crate::meeting::unix(),
                cut: Vec::new(),
            }
        }

        fn rebirth(&mut self, node: usize, secret: Vec<u8>) {
            self.nodes[node].core = core(&secret, node, self.now);
            self.nodes[node].networks = vec![founding(&secret)];
            self.nodes[node].secret = secret;
        }

        fn strip(&mut self, node: usize) {
            let held = &mut self.nodes[node];
            held.core = bare(&held.secret, node, self.now);
            held.networks.clear();
        }

        fn create(&mut self, node: usize) -> Key {
            let seed = secret();
            let network = Identity::new(&seed).unwrap();
            let (key, mut created) = (network.key(), false);
            self.act(node, |core, now, out| {
                created = core.create(network, now, out)
            });
            assert!(created);
            self.nodes[node].networks.push(seed);
            key
        }

        fn delete(&mut self, node: usize, network: &Key) -> Option<Roster> {
            self.meet();
            let mut list = None;
            self.act(node, |core, now, out| list = core.delete(network, now, out));
            let held = &mut self.nodes[node];
            held.networks
                .retain(|seed| Identity::new(seed).unwrap().key() != *network);
            if let Some(list) = list.as_ref().filter(|list| list.marked()) {
                held.buried.push(list.clone());
                let excess = held.buried.len().saturating_sub(BURIED);
                held.buried.drain(..excess);
                held.core.set_buried(&held.buried);
            }
            list
        }

        fn network(size: usize) -> Self {
            let mut net = Self::new(&vec![true; size]);
            for guest in 1..size {
                net.join(guest, 0);
                net.tick(5);
            }
            net.tick(5);
            net
        }

        fn pump(&mut self) {
            self.deliver(|_, _, _| false);
        }

        fn deliver(&mut self, mut lost: impl FnMut(usize, usize, &[u8]) -> bool) {
            while let Some(sender) = self.nodes.iter().position(|node| !node.out.sent.is_empty()) {
                let (to, datagram) = self.nodes[sender].out.sent.pop_front().unwrap();
                let from = self.nodes[sender].public;
                if !self.nodes[sender].reached.contains(&to) {
                    self.nodes[sender].reached.push(to);
                }
                let Some(receiver) = self.nodes.iter().position(|node| node.public == to) else {
                    continue;
                };
                let node = &mut self.nodes[receiver];
                let passes = !node.off && (node.open || node.reached.contains(&from));
                let cut = self.cut.contains(&(sender, receiver));
                if passes && !cut && !lost(sender, receiver, &datagram) {
                    node.core.datagram(from, &datagram, self.now, &mut node.out);
                    node.events.extend(node.core.events());
                }
            }
        }

        fn tick(&mut self, seconds: u64) {
            for _ in 0..seconds {
                let now = self.now;
                let approving = |node: &&mut Node| node.approving && !node.off;
                for node in self.nodes.iter_mut().filter(approving) {
                    let core = &mut node.core;
                    for network in core.own() {
                        for applicant in core.applicants(&network) {
                            core.decide(&network, &applicant.identity, true, now);
                        }
                    }
                }
                self.round(|_, _, _| false);
            }
        }

        fn round(&mut self, lost: impl FnMut(usize, usize, &[u8]) -> bool) {
            self.now += BEAT;
            for node in self.nodes.iter_mut().filter(|node| node.old) {
                node.core.age(self.now);
            }
            self.post();
            self.meet();
            for node in self.nodes.iter_mut().filter(|node| !node.off) {
                node.core.tick(self.now, &mut node.out);
                node.events.extend(node.core.events());
            }
            self.deliver(lost);
            self.answer();
        }

        fn letter(&self, node: usize) -> Option<Letter> {
            let node = &self.nodes[node];
            let (joining, caller) = (node.core.joining.as_ref()?, node.core.caller()?);
            let created = joining.started.duration_since(self.start).as_millis() as i64;
            Some(Letter {
                guest: joining.guest,
                key: node.core.key(),
                proof: joining.proof,
                name: node.core.name.clone(),
                addresses: vec![node.public],
                created: self.epoch + created,
                member: caller.member,
                door: None,
            })
        }

        fn close(&mut self, node: usize) {
            self.act(node, |core, _, out| core.depart(out));
            self.nodes[node].off = true;
        }

        fn reopen(&mut self, node: usize) {
            self.nodes[node].off = false;
            self.restart(node);
        }

        fn served(&self, network: &Key) -> Vec<usize> {
            let serves = |node: &usize| {
                let node = &self.nodes[*node];
                let entrances = node.core.entrances(self.now).into_iter();
                !node.off
                    && entrances
                        .map(|entrance| entrance.door.network)
                        .any(|held| held == *network)
            };
            (0..self.nodes.len()).filter(serves).collect()
        }

        fn lock(&mut self, host: usize, locked: bool) {
            self.lock_in(host, &self.id(host), locked);
        }

        fn lock_in(&mut self, host: usize, network: &Key, locked: bool) {
            self.act(host, |core, now, out| core.lock(network, locked, now, out));
        }

        fn doors(&self, network: &Key) -> Vec<Option<Vec<u8>>> {
            let nodes = self.nodes.iter();
            nodes.map(|node| node.core.door_bytes(network)).collect()
        }

        fn unlisted(&self, node: usize, network: &Key) -> usize {
            let list = self.list(node, network).unwrap();
            let signed = Roster::parse(list.bytes()).unwrap();
            list.players().len() - signed.players().len()
        }

        fn says(&mut self, from: usize, to: usize, message: &Message<'_>) {
            let to = self.address(to);
            self.act(from, |core, _, out| {
                let slot = core.slot(to).unwrap();
                core.tell(slot, message, out);
            });
        }

        fn meet(&mut self) {
            let Some(records) = &mut self.records else {
                return;
            };
            let searching = self
                .now
                .duration_since(self.start)
                .as_secs()
                .is_multiple_of(30);
            for node in self.nodes.iter_mut().filter(|node| !node.off) {
                let own = node.core.key();
                let others = node.core.rosters().iter().flat_map(Roster::players);
                let others = others.map(|player| player.key).filter(|key| *key != own);
                for other in others.collect::<Vec<Key>>() {
                    records.insert((own, other), node.public);
                    let found = records.get(&(other, own)).filter(|_| searching);
                    if let Some(address) = found.filter(|_| !node.core.reaches(&other)) {
                        node.core.locate(&other, &[*address], self.now);
                    }
                }
            }
        }

        fn post(&mut self) {
            for guest in 0..self.nodes.len() {
                let letter = self.letter(guest).filter(|_| !self.nodes[guest].off);
                let Some(letter) = letter else {
                    let node = &mut self.nodes[guest];
                    (node.posted, node.heard) = (None, None);
                    continue;
                };
                let (now, node) = (self.now, &mut self.nodes[guest]);
                let joining = node.core.joining.as_ref().unwrap();
                let seldom = node.old || joining.returning;
                let pause = Duration::from_secs(if seldom { 60 } else { 15 });
                let quiet = node.posted.is_some_and(|(posted, at)| {
                    let heard = node.heard == Some(posted) || now.duration_since(at) < pause;
                    posted == letter.guest && heard
                });
                if !quiet {
                    node.posted = Some((letter.guest, now));
                    let code = joining.secret;
                    self.mail.retain(|mail| mail.code != code);
                    self.mail.push(Mail {
                        code,
                        letter,
                        at: now,
                        old: node.old,
                    });
                }
            }
            for node in self.nodes.iter_mut().filter(|node| !node.off) {
                let own = node.core.key();
                let entrances = node.core.entrances(self.now).into_iter();
                let entrances = entrances.map(|entrance| {
                    let (network, code) = (entrance.door.network, entrance.door.invite);
                    (network, code, entrance.secret, entrance.host == own)
                });
                let entrances: Vec<_> = entrances.collect();
                let serves = |code: &Secret| entrances.iter().any(|(_, held, ..)| held == code);
                node.read.retain(|(code, _)| serves(code));
                for (network, code, door, host) in entrances {
                    let mail = self.mail.iter().find(|mail| mail.code == code);
                    let last = mail.map(|mail| mail.at);
                    let mut read = node.read.iter_mut();
                    let late = match read.find(|(held, _)| *held == code) {
                        Some((_, held)) if *held == last => continue,
                        Some((_, held)) => {
                            *held = last;
                            false
                        }
                        None => {
                            node.read.push((code, last));
                            last.is_some_and(|at| {
                                self.now.duration_since(at) > Duration::from_secs(3 * 60)
                            })
                        }
                    };
                    let Some(mail) = mail.filter(|mail| !late && (host || !mail.old)) else {
                        continue;
                    };
                    let letter = Letter {
                        door: (!mail.old).then_some(door),
                        ..mail.letter.clone()
                    };
                    node.core.letter(&network, letter, self.now, &mut node.out);
                    node.events.extend(node.core.events());
                }
            }
        }

        fn ask(&mut self, seed: u8) -> Key {
            let identity = Identity::new(&secret()).unwrap();
            let guest = [seed; 32];
            let boot = self.nodes[0].core.hosting[0].boot_public;
            let said = transcript(&guest, boot.as_bytes());
            self.hand(Letter {
                guest,
                key: identity.key(),
                proof: identity.sign(&said),
                name: name(usize::from(seed)),
                addresses: Vec::new(),
                created: 0,
                member: [0; MEMBER],
                door: None,
            });
            identity.key()
        }

        fn hand(&mut self, letter: Letter) {
            let core = &mut self.nodes[0].core;
            core.ask(&core.first(), letter, self.now);
        }

        fn accept(&mut self, host: usize, addresses: Vec<SocketAddr>) {
            let network = self.id(host);
            self.nodes[host].core.accept(network, addresses, self.now);
        }

        fn renew(&mut self, host: usize) {
            let (network, now) = (self.id(host), self.now);
            let node = &mut self.nodes[host];
            node.core.renew(&network, now, &mut node.out);
        }

        fn answer(&mut self) {
            let mut replies = Vec::new();
            for node in &mut self.nodes {
                node.events.extend(node.core.events());
                let reply = |event: &mut Event| matches!(event, Event::Reply(..));
                let from = node.public;
                replies.extend(node.events.extract_if(.., reply).map(|event| (from, event)));
            }
            for (host, event) in replies {
                let Event::Reply(guest, _, verdict) = event else {
                    continue;
                };
                let asking = |node: &&mut Node| {
                    let joining = node.core.joining.as_ref();
                    !node.off && joining.is_some_and(|joining| joining.guest == guest)
                };
                let Some(node) = self.nodes.iter_mut().find(asking) else {
                    continue;
                };
                node.heard = Some(guest);
                match verdict {
                    Verdict::Seen => {}
                    Verdict::Accepted => node.core.approach(guest, &[host]),
                    Verdict::Refused(refusal) => node.core.refused(guest, refusal),
                }
                node.events.extend(node.core.events());
            }
        }

        fn decide(&mut self, host: usize, guest: usize, accept: bool) {
            let network = self.id(host);
            self.decide_in(host, &network, guest, accept);
        }

        fn decide_in(&mut self, host: usize, network: &Key, guest: usize, accept: bool) {
            let (applicant, now) = (self.key(guest), self.now);
            self.nodes[host]
                .core
                .decide(network, &applicant, accept, now);
        }

        fn knock(&mut self, seed: u8, target: PublicKey, from: SocketAddr) {
            let secret = StaticSecret::from([seed; 32]);
            let mut tunnel = Tunn::new(secret, target, None, None, 1, None);
            let mut buffer = [0; BUFFER];
            let opening = tunnel.format_handshake_initiation(&mut buffer, true);
            if let TunnResult::WriteToNetwork(opening) = opening {
                let node = &mut self.nodes[0];
                node.core.datagram(from, opening, self.now, &mut node.out);
            }
        }

        fn join(&mut self, guest: usize, host: usize) {
            let network = self.id(host);
            self.join_to(guest, host, &network);
        }

        fn join_to(&mut self, guest: usize, host: usize, network: &Key) {
            let secret = *self.nodes[host].core.invite(network).unwrap();
            let node = &mut self.nodes[guest];
            node.core.join(&secret, 7, self.now);
        }

        fn act(&mut self, node: usize, act: impl FnOnce(&mut Core, Instant, &mut Out)) {
            let node = &mut self.nodes[node];
            act(&mut node.core, self.now, &mut node.out);
            node.events.extend(node.core.events());
            self.pump();
        }

        fn restart(&mut self, node: usize) {
            let core = &self.nodes[node].core;
            let rosters = [core.rosters(), core.resting()].concat();
            let off: Vec<Key> = core.resting().iter().map(Roster::network).collect();
            self.resume(node, rosters, &off);
        }

        fn resume(&mut self, node: usize, rosters: Vec<Roster>, off: &[Key]) {
            let mut known = Vec::new();
            for event in self.events(node) {
                if let Event::Path(player, address) = event {
                    known.push((player, vec![address]));
                }
            }
            self.reboot(node, rosters, off, known);
        }

        fn reboot(&mut self, node: usize, rosters: Vec<Roster>, off: &[Key], known: Known) {
            let held = &mut self.nodes[node];
            let identity = Identity::new(&held.secret).unwrap();
            let hosted = held
                .networks
                .iter()
                .map(|seed| Identity::new(seed).unwrap());
            let (name, seed) = (held.core.name.clone(), [node as u8 + 101; 32]);
            let hosted = hosted.collect();
            let hosting = held.core.hosting.iter();
            let doors = hosting.map(|entry| (entry.door.network, entry.bytes()));
            let doors: Vec<(Key, Vec<u8>)> = doors.collect();
            let chains = doors.iter().map(|(network, _)| *network);
            let chains = chains.filter_map(|key| Some((key, held.core.chain(&key)?)));
            let chains: Vec<(Key, [u8; 32])> = chains.collect();
            held.read.clear();
            held.core = Core::new(
                identity, hosted, &chains, &doors, &name, rosters, off, known, seed, 1, self.now,
            );
            held.core.set_buried(&held.buried);
            held.core.attach(station(node));
            held.out = Out::default();
        }

        fn events(&mut self, node: usize) -> Vec<Event> {
            std::mem::take(&mut self.nodes[node].events)
        }

        fn address(&self, node: usize) -> Ipv4Addr {
            self.nodes[node].core.address()
        }

        fn key(&self, node: usize) -> Key {
            self.nodes[node].core.key()
        }

        fn id(&self, host: usize) -> Key {
            self.nodes[host].core.first()
        }

        fn ids(&self, host: usize) -> Vec<Key> {
            self.nodes[host].core.own()
        }

        fn code(&self, host: usize) -> Secret {
            *self.nodes[host].core.invite(&self.id(host)).unwrap()
        }

        fn list(&self, node: usize, network: &Key) -> Option<&Roster> {
            let mut held = self.nodes[node].core.rosters().iter();
            held.find(|roster| roster.network() == *network)
        }

        fn roster(&self, node: usize, host: usize) -> Option<&Roster> {
            self.list(node, &self.id(host))
        }

        fn holds(&self, node: usize, host: usize) -> bool {
            self.roster(node, host).is_some()
        }

        fn listed(&self, node: usize, network: &Key) -> Vec<String> {
            let players = self.nodes[node].core.players(network);
            let mut names: Vec<String> =
                players.into_iter().map(|(player, _)| player.name).collect();
            names.sort();
            names
        }

        fn names(&self, node: usize, host: usize) -> Vec<String> {
            self.listed(node, &self.id(host))
        }

        fn player(&self, node: usize, other: usize) -> &Player {
            let (core, wanted) = (&self.nodes[node].core, self.key(other));
            let mut listed = core.rosters().iter().flat_map(Roster::players);
            listed.find(|player| player.key == wanted).unwrap()
        }

        fn peer(&self, node: usize, other: usize) -> &Peer {
            let core = &self.nodes[node].core;
            core.peers[core.slot(self.address(other)).unwrap()]
                .as_ref()
                .unwrap()
        }

        fn link(&self, node: usize, other: usize) -> Link {
            self.nodes[node].core.link(self.player(node, other))
        }

        fn shown(&self, node: usize, other: usize) -> Link {
            self.nodes[node].core.status(self.player(node, other))
        }

        fn emitted(&mut self, from: usize) -> usize {
            let search = datagram(self.address(from), LAST, SEARCH, DISCOVERY, b"search");
            let (now, mut out) = (self.now, Out::default());
            self.nodes[from].core.frame(&wrap(&search), now, &mut out);
            out.sent.len()
        }

        fn reached(&mut self, from: usize) -> Vec<usize> {
            for node in 0..self.nodes.len() {
                self.frames(node);
            }
            self.send(from, LAST, (SEARCH, DISCOVERY), b"search");
            let nodes = 0..self.nodes.len();
            nodes
                .filter(|node| !self.frames(*node).is_empty())
                .collect()
        }

        fn sent(
            &mut self,
            rounds: u64,
            (from, to): (usize, usize),
            play: Option<usize>,
            messages: &[Message<'_>],
        ) -> Vec<usize> {
            let sealed = |message| message::build(message, LAST, LAST).len() + TUNNEL_OVERHEAD;
            let sizes: Vec<usize> = messages.iter().map(sealed).collect();
            let mut sent = vec![0; sizes.len()];
            for _ in 0..rounds {
                if let Some(player) = play {
                    let other = if player == from { to } else { from };
                    let target = self.address(other);
                    self.send(player, target, (MATCH, MATCH), b"game");
                }
                self.round(|sender, receiver, datagram| {
                    for (size, sent) in sizes.iter().zip(&mut sent) {
                        let found = (sender, receiver) == (from, to) && datagram.len() == *size;
                        *sent += usize::from(found);
                    }
                    false
                });
            }
            sent
        }

        fn send(&mut self, from: usize, to: Ipv4Addr, ports: (u16, u16), body: &[u8]) -> Vec<u8> {
            let packet = datagram(self.address(from), to, ports.0, ports.1, body);
            self.act(from, |core, now, out| core.frame(&wrap(&packet), now, out));
            packet
        }

        fn inject(&mut self, from: usize, to: usize, packet: &[u8]) {
            let target = self.address(to);
            self.act(from, |core, now, out| {
                let slot = core.slot(target).unwrap();
                core.carry(slot, packet, now, out);
            });
        }

        fn frames(&mut self, node: usize) -> Vec<Vec<u8>> {
            std::mem::take(&mut self.nodes[node].out.frames)
        }

        fn named(&self, node: usize, host: usize, name: &str) -> bool {
            self.names(node, host).iter().any(|listed| listed == name)
        }

        fn part(&mut self, node: usize, host: usize) -> (Key, Key) {
            let (network, mut left) = (self.id(host), None);
            self.act(node, |core, now, out| left = core.leave(&network, now, out));
            let farewell = (network, left.unwrap());
            self.nodes[node].core.set_farewells(&[farewell]);
            farewell
        }
    }

    const HISTORIES: u64 = 40;

    struct Desk {
        known: Vec<Known>,
        farewells: Vec<Vec<(Key, Key)>>,
        names: Vec<String>,
    }

    impl Desk {
        fn settle(&mut self, net: &mut Net) {
            for node in 0..net.nodes.len() {
                for event in net.events(node) {
                    match event {
                        Event::Path(player, address) => {
                            self.known[node].retain(|(known, _)| *known != player);
                            self.known[node].push((player, vec![address]));
                        }
                        Event::Roster(network) => {
                            self.farewells[node].retain(|(left, _)| *left != network);
                        }
                        _ => {}
                    }
                }
            }
        }

        fn part(&mut self, net: &mut Net, node: usize, network: Key) {
            let farewells = &mut self.farewells[node];
            net.act(node, |core, now, out| {
                if let Some(left) = core.leave(&network, now, out) {
                    farewells.push((network, left));
                    core.set_farewells(farewells);
                }
            });
        }

        fn restart(&mut self, net: &mut Net, node: usize) {
            let core = &net.nodes[node].core;
            let rosters = [core.rosters(), core.resting()].concat();
            let off: Vec<Key> = core.resting().iter().map(Roster::network).collect();
            net.reboot(node, rosters, &off, self.known[node].clone());
            net.nodes[node].core.set_farewells(&self.farewells[node]);
            net.nodes[node].off = false;
        }

        fn wait(&mut self, net: &mut Net, seconds: u64) {
            for _ in 0..seconds {
                net.tick(1);
                self.settle(net);
            }
        }
    }

    fn agree(net: &Net, hosts: usize, context: &str) {
        for host in 0..hosts {
            for network in net.ids(host) {
                let here = |node: &usize| {
                    let held = net.list(*node, &network).is_some();
                    held && !net.nodes[*node].off && !net.nodes[*node].old
                };
                let nodes: Vec<usize> = (0..net.nodes.len()).filter(here).collect();
                let door = |node: usize| net.nodes[node].core.door(&network);
                for (first, second) in nodes.iter().flat_map(|first| {
                    let after = nodes.iter().filter(move |second| *second > first);
                    after.map(move |second| (*first, *second))
                }) {
                    let context = format!("{context}, host {host}, nodes {first} and {second}");
                    let lists = [first, second].map(|node| net.list(node, &network).unwrap());
                    let listed = |player: usize| {
                        let player = net.key(player);
                        lists.iter().all(|list| list.player(&player).is_some())
                    };
                    let known = listed(first) && listed(second);
                    let codes = [first, second].map(|node| door(node).map(|door| door.token));
                    let linked = net.nodes[first].core.reaches(&net.key(second));
                    let keys = |list: &Roster| -> Vec<Key> {
                        list.players().iter().map(|player| player.key).collect()
                    };
                    if linked && known || codes[0] == codes[1] {
                        assert!(known, "{context}");
                        assert_eq!(door(first), door(second), "{context}");
                        assert_eq!(lists[0].bytes(), lists[1].bytes(), "{context}");
                        assert_eq!(keys(lists[0]), keys(lists[1]), "{context}");
                    }
                }
            }
        }
    }

    #[test]
    fn random_histories_end_with_one_list_for_everyone_who_is_in() {
        const NODES: usize = 6;
        const HOSTS: usize = 2;
        const DELETES: usize = 8;
        let admits = |net: &Net, node: usize, other: usize| {
            let mut rosters = net.nodes[node].core.rosters().iter();
            rosters.all(|roster| {
                let closed = roster.locked() && roster.players().len() > 1;
                !closed || roster.player(&net.key(other)).is_some()
            })
        };
        let mut together = 0;
        for seed in 0..HISTORIES {
            let mut state = (seed + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
            let mut draw = |limit: usize| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state % limit as u64) as usize
            };
            let mut net = Net::new(&[true; NODES]);
            net.records = Some(HashMap::new());
            for host in 0..HOSTS {
                net.create(host);
            }
            for node in HOSTS..NODES {
                net.strip(node);
            }
            let mut desk = Desk {
                known: vec![Vec::new(); NODES],
                farewells: vec![Vec::new(); NODES],
                names: (0..NODES).map(name).collect(),
            };
            let mut deletes = [0; HOSTS];
            net.nodes[NODES - 1].old = draw(3) == 0;
            for host in &mut net.nodes[..HOSTS] {
                host.approving = draw(3) != 0;
            }
            for _ in 0..50 {
                let (node, host) = (draw(NODES), draw(HOSTS));
                let (away, absent) = (net.nodes[node].off, net.nodes[host].off);
                let live = net.ids(host);
                let network = (!live.is_empty()).then(|| live[draw(live.len())]);
                let held = |network: &Key| net.list(node, network).is_some();
                let inside = node != host && network.as_ref().is_some_and(held);
                let key = net.key(node);
                match (draw(20), network) {
                    (13, _) if away => desk.restart(&mut net, node),
                    (13, _) if draw(2) == 0 => {
                        if draw(2) == 0 {
                            net.act(node, |core, _, out| core.depart(out));
                        }
                        desk.settle(&mut net);
                        net.nodes[node].off = true;
                    }
                    (14, _) => desk.wait(&mut net, ARRIVAL.as_secs()),
                    (0 | 1 | 17.., Some(network)) if node != host && !inside && !away => {
                        net.join_to(node, host, &network);
                    }
                    (3, Some(network)) if inside && !away => desk.part(&mut net, node, network),
                    (4, _) => {
                        let renamed = draw(NODES);
                        if !net.nodes[renamed].off {
                            desk.names[renamed] = format!("Name{}", draw(1000));
                            let name = desk.names[renamed].clone();
                            net.act(renamed, |core, now, out| core.rename(&name, now, out));
                        }
                    }
                    (5, _) if draw(3) == 0 => net.cut.clear(),
                    (5, _) => {
                        let far = draw(NODES);
                        net.cut.extend([(node, far), (far, node)]);
                    }
                    (6, _) if !away => {
                        if draw(2) == 0 {
                            net.act(node, |core, _, out| core.depart(out));
                        }
                        desk.settle(&mut net);
                        desk.restart(&mut net, node);
                    }
                    (10, _) if !away => {
                        let core = &net.nodes[node].core;
                        let resting: Vec<Key> =
                            core.resting().iter().map(Roster::network).collect();
                        let active: Vec<Key> = core.rosters().iter().map(Roster::network).collect();
                        if !resting.is_empty() && (active.is_empty() || draw(2) == 0) {
                            let network = resting[draw(resting.len())];
                            net.act(node, |core, now, _| core.wake(&network, now));
                        } else if !active.is_empty() {
                            let network = active[draw(active.len())];
                            net.act(node, |core, now, out| core.rest(&network, now, out));
                        }
                    }
                    _ if absent => {}
                    (15 | 16, Some(network)) => {
                        let applicants = net.nodes[host].core.applicants(&network);
                        for applicant in applicants {
                            net.act(host, |core, now, _| {
                                core.decide(&network, &applicant.identity, true, now);
                            });
                        }
                    }
                    (2, Some(network)) => {
                        net.act(host, |core, now, out| core.remove(&network, &key, now, out));
                    }
                    (7 | 11, Some(network)) => {
                        let locked = draw(2) == 0;
                        net.act(host, |core, now, out| core.lock(&network, locked, now, out));
                    }
                    (8, _) if live.len() < 2 => {
                        net.create(host);
                    }
                    (9, Some(network)) if deletes[host] < DELETES => {
                        deletes[host] += 1;
                        net.delete(host, &network);
                    }
                    (12, Some(network)) => {
                        net.act(host, |core, now, out| core.renew(&network, now, out));
                    }
                    _ => {}
                }
                desk.wait(&mut net, 1 + draw(3) as u64);
            }
            net.cut.clear();
            for node in 0..NODES {
                if net.nodes[node].off {
                    desk.restart(&mut net, node);
                }
                let core = &mut net.nodes[node].core;
                core.cancel();
                let resting: Vec<Key> = core.resting().iter().map(Roster::network).collect();
                for network in resting {
                    core.wake(&network, net.now);
                }
            }
            if draw(2) == 0 {
                for host in &mut net.nodes[..HOSTS] {
                    host.off = true;
                }
                desk.wait(&mut net, 2 * RETURN_EVERY.as_secs() + 60);
                if !net.nodes[NODES - 1].old {
                    agree(&net, HOSTS, &format!("history {seed} without hosts"));
                }
                for host in 0..HOSTS {
                    desk.restart(&mut net, host);
                }
            }
            desk.wait(&mut net, 2 * RETURN_EVERY.as_secs() + 60);
            agree(&net, HOSTS, &format!("history {seed}"));
            for host in 0..HOSTS {
                for network in net.ids(host) {
                    let list = net.list(host, &network).unwrap().clone();
                    let named = (&list.players()[0].name, &desk.names[host]);
                    assert_eq!(named.0, named.1, "history {seed}, host {host}");
                    for node in (0..NODES).filter(|node| *node != host) {
                        let listed = list.player(&net.key(node));
                        let held = net.list(node, &network);
                        let context = format!("history {seed}, host {host}, node {node}");
                        let code = |node: usize| net.nodes[node].core.invite(&network);
                        let public = key::tunnel(&net.key(node)).unwrap();
                        let again = held.is_some_and(|held| held.gone(&public));
                        let unheard = !list.gone(&public) || again;
                        let outdated = code(node).is_some_and(|held| Some(held) != code(host));
                        if listed.is_none() && unheard && outdated {
                            continue;
                        }
                        let place = net.nodes[node].public;
                        let met = || net.peer(host, node).candidates.contains(&place);
                        if listed.is_some() && held.is_none() && !met() {
                            continue;
                        }
                        assert_eq!(listed.is_some(), held.is_some(), "{context}");
                        if let Some(listed) = listed {
                            together += 1;
                            assert_eq!(listed.name, desk.names[node], "{context}");
                            assert_eq!(held, Some(&list), "{context}");
                            let links = (net.link(host, node), net.link(node, host));
                            assert_eq!(links, (Link::Direct, Link::Direct), "{context}");
                            let playable = admits(&net, host, node) && admits(&net, node, host);
                            let shown = [Link::Apart, Link::Direct][usize::from(playable)];
                            let status = (net.shown(host, node), net.shown(node, host));
                            assert_eq!(status, (shown, shown), "{context}");
                        }
                    }
                }
            }
            let hosts = net.nodes[..HOSTS].iter();
            for (place, list) in
                hosts.flat_map(|host| host.buried.iter().map(|list| (host.public, list)))
            {
                for node in 0..NODES {
                    let core = &net.nodes[node].core;
                    let marked = list.gone(&key::tunnel(&core.key()).unwrap());
                    let host = core
                        .place(&list.host())
                        .and_then(|slot| core.peers[slot].as_ref());
                    let known = host.is_some_and(|host| host.candidates.contains(&place));
                    let kept = net.list(node, &list.network());
                    let kept = kept.is_some_and(|held| held.digest() != list.digest());
                    assert!(!(marked && known && kept), "history {seed}, node {node}");
                }
            }
        }
        assert!(together > 0);
    }

    #[test]
    fn a_newcomer_joins_through_a_reachable_host() {
        let mut net = Net::new(&[true, false]);
        net.join(1, 0);
        assert!(net.nodes[1].core.joining());
        net.tick(7);
        assert!(!net.nodes[1].core.joining());
        assert_eq!(net.names(0, 0), [name(0), name(1)]);
        assert_eq!(net.names(1, 0), [name(0), name(1)]);
        assert_eq!(net.names(1, 1), [name(1)]);
        assert_eq!(
            (net.link(0, 1), net.link(1, 0)),
            (Link::Direct, Link::Direct)
        );
        assert!(net.events(1).contains(&Event::Roster(net.id(0))));
        assert!(net.events(0).contains(&Event::Roster(net.id(0))));
        let (host, guest) = (net.address(0), net.address(1));
        let there = net.send(1, host, (MATCH, MATCH), b"there");
        assert_eq!(net.frames(0)[0][ETHERNET..], there);
        let back = net.send(0, guest, (MATCH, MATCH), b"back");
        assert_eq!(net.frames(1)[0][ETHERNET..], back);
    }

    #[test]
    fn a_stored_chain_brings_back_its_code_and_only_new_codes_are_reported() {
        let (secret, now) = (&distinct(1)[0], Instant::now());
        let network = hosted(secret).key();
        let start = |chains: &[(Key, [u8; 32])], seed: u8| {
            let identity = Identity::new(secret).unwrap();
            let roster = Roster::found(&hosted(secret), identity.key(), &name(0), 1).unwrap();
            let (rosters, hosted) = (vec![roster], vec![hosted(secret)]);
            let seed = [seed; 32];
            Core::new(
                identity,
                hosted,
                chains,
                &[],
                &name(0),
                rosters,
                &[],
                Vec::new(),
                seed,
                1,
                now,
            )
        };
        let mut first = start(&[], 1);
        assert_eq!(first.events(), [Event::Door(network)]);
        let (code, chain) = (
            *first.invite(&network).unwrap(),
            first.chain(&network).unwrap(),
        );
        let mut again = start(&[(network, chain)], 2);
        assert_eq!(again.events(), [Event::Door(network)]);
        assert_eq!(*again.invite(&network).unwrap(), code);
        assert_ne!(*start(&[], 2).invite(&network).unwrap(), code);
    }

    #[test]
    fn an_accepted_newcomer_and_its_host_behind_routers_knock_toward_each_other() {
        let mut net = Net::new(&[false, false]);
        net.nodes[0].approving = false;
        net.lock(0, true);
        net.join(1, 0);
        net.tick(10);
        assert!(net.nodes[1].core.joining());
        assert!(net.nodes[0].reached.is_empty() && net.nodes[1].reached.is_empty());
        net.decide(0, 1, true);
        assert!(!net.nodes[0].core.punches.is_empty());
        net.tick(6);
        assert_eq!(net.names(0, 0), [name(0), name(1)]);
        assert_eq!(
            (net.link(0, 1), net.link(1, 0)),
            (Link::Direct, Link::Direct)
        );
        assert!(net.nodes[0].core.punches.is_empty());
    }

    #[test]
    fn a_knock_back_takes_three_different_addresses_at_most() {
        let mut net = Net::new(&[false]);
        let many: Vec<SocketAddr> = (1..=140)
            .map(|index| {
                format!("198.51.100.{}:{}", index % 7 + 1, 4000 + index % 3)
                    .parse()
                    .unwrap()
            })
            .collect();
        let doubled = [many[0], many[0], many[1]];
        net.accept(0, doubled.to_vec());
        assert_eq!(net.nodes[0].core.punches[0].targets, [many[0], many[1]]);
        net.accept(0, many.clone());
        let targets = &net.nodes[0].core.punches[1].targets;
        assert_eq!(targets.len(), PUNCH_TARGETS);
        assert_eq!(targets[..], many[..PUNCH_TARGETS]);
    }

    #[test]
    fn knocking_back_goes_to_as_many_newcomers_as_there_are_places_and_once_a_second() {
        let mut net = Net::new(&[false]);
        let sets: Vec<Vec<SocketAddr>> = (0..=PUNCHES)
            .map(|index| vec![format!("198.51.100.{index}:4000").parse().unwrap()])
            .collect();
        let now = net.now;
        for set in &sets {
            net.accept(0, set.clone());
        }
        let punches = &net.nodes[0].core.punches;
        assert_eq!(punches.len(), PUNCHES);
        assert!(punches.iter().all(|punch| punch.targets != sets[0]));
        let node = &mut net.nodes[0];
        node.out.sent.clear();
        for step in 0..8 {
            node.core
                .tick(now + Duration::from_millis(250 * step), &mut node.out);
        }
        let sent = node
            .out
            .sent
            .iter()
            .filter(|(_, datagram)| *datagram == PUNCH);
        assert_eq!(sent.count(), 2 * PUNCHES);
    }

    #[test]
    fn a_knock_back_only_opens_the_own_router_until_the_newcomer_had_time_to_knock() {
        let mut net = Net::new(&[false]);
        let absent = "198.51.100.7:4000".parse().unwrap();
        net.accept(0, vec![absent]);
        let (now, node) = (net.now, &mut net.nodes[0]);
        node.out.sent.clear();
        for second in 0..PUNCH_LIFE.as_secs() {
            node.core
                .tick(now + Duration::from_secs(second), &mut node.out);
        }
        let life = PUNCH_LIFE.as_secs() as usize;
        assert_eq!(node.out.opened, vec![absent; life / 2]);
        assert_eq!(node.out.sent.len(), life);
    }

    #[test]
    fn a_knock_back_toward_a_player_who_never_comes_ends_with_its_life() {
        let mut net = Net::new(&[false]);
        let absent = "198.51.100.7:4000".parse().unwrap();
        net.accept(0, vec![absent]);
        net.tick(PUNCH_LIFE.as_secs() - 1);
        assert!(!net.nodes[0].core.punches.is_empty());
        net.tick(1);
        assert!(net.nodes[0].core.punches.is_empty());
    }

    #[test]
    fn a_pong_counts_only_from_the_address_its_ping_went_to() {
        let mut net = Net::network(2);
        let (host, guest) = (net.address(0), net.address(1));
        let elsewhere: SocketAddr = "198.51.100.7:4000".parse().unwrap();
        let slot = net.nodes[0].core.slot(guest).unwrap();
        let round = net.nodes[0].core.peers[slot].as_ref().unwrap().ping;
        let real = Path::Direct(net.nodes[1].public);
        let echoed = nonce(&net.nodes[0].core.seed, round, real);
        for nonce in [round, echoed] {
            let mut out = Out::default();
            let back = net.nodes[1].core.slot(host).unwrap();
            let target = Path::Direct(net.nodes[0].public);
            net.nodes[1]
                .core
                .send(back, &Message::Pong(nonce, false, None), target, &mut out);
            let (_, sealed) = out.sent.pop_front().unwrap();
            let now = net.now;
            let node = &mut net.nodes[0];
            node.core.datagram(elsewhere, &sealed, now, &mut node.out);
        }
        let peer = net.nodes[0].core.peers[slot].as_ref().unwrap();
        assert_eq!(peer.direct, Some(net.nodes[1].public));
    }

    #[test]
    fn the_address_that_answers_first_becomes_the_path_and_others_learn_every_one() {
        let mut net = Net::network(3);
        let (host, guest) = (net.nodes[0].public, net.address(1));
        let slot = net.nodes[0].core.slot(guest).unwrap();
        let addresses: [SocketAddr; 3] = [
            "192.168.1.20:4000".parse().unwrap(),
            net.nodes[1].public,
            "[2001:db8::20]:4000".parse().unwrap(),
        ];
        for turn in 0..addresses.len() {
            net.now += BEAT;
            let now = net.now;
            let [near, far, _] = net.nodes.as_mut_slice() else {
                unreachable!();
            };
            let peer = near.core.peers[slot].as_mut().unwrap();
            (peer.direct, peer.searched, peer.knocked) = (None, None, Some(now));
            peer.candidates = addresses.to_vec();
            near.core.tick(now, &mut near.out);
            let mut answers = Vec::new();
            while let Some((to, sealed)) = near.out.sent.pop_front() {
                far.core.datagram(host, &sealed, now, &mut far.out);
                let back = far.out.sent.drain(..).map(|(_, sealed)| (to, sealed));
                answers.extend(back);
            }
            let fastest = addresses[turn];
            let (first, later): (Vec<_>, Vec<_>) =
                answers.into_iter().partition(|(from, _)| *from == fastest);
            let mut hear = |answers: Vec<(SocketAddr, Vec<u8>)>| {
                for (from, sealed) in answers {
                    near.core.datagram(from, &sealed, now, &mut near.out);
                }
                near.out.sent.len()
            };
            let greeted = hear(first);
            assert_eq!((later.len(), greeted > 0), (2, true));
            assert_eq!(hear(later), greeted);
            near.out.sent.clear();
            let peer = near.core.peers[slot].as_ref().unwrap();
            assert_eq!(peer.direct, Some(fastest));
        }
        let third = net.address(2);
        for (node, met) in [(0, third), (2, guest)] {
            let core = &mut net.nodes[node].core;
            let slot = core.slot(met).unwrap();
            let peer = core.peers[slot].as_mut().unwrap();
            peer.links.clear();
            if node == 2 {
                (peer.direct, peer.candidates) = (None, Vec::new());
            }
        }
        net.cut = vec![(1, 2), (2, 1)];
        net.tick(LINKS_BEATS);
        let known = &net.peer(2, 1).candidates;
        assert!(addresses.iter().all(|address| known.contains(address)));
    }

    #[test]
    fn a_join_completes_when_the_lost_list_arrives_with_the_next_round() {
        let mut net = Net::new(&[true, false]);
        net.nodes[0].approving = false;
        net.lock(0, true);
        net.join(1, 0);
        net.tick(2);
        net.decide(0, 1, true);
        net.tick(2);
        let mut dropped = false;
        net.round(|sender, receiver, datagram| {
            let parsed = Tunn::parse_incoming_packet(datagram);
            let data = matches!(parsed, Ok(Packet::PacketData(_)));
            (sender, receiver) == (0, 1) && data && !std::mem::replace(&mut dropped, true)
        });
        let joining = net.nodes[1].core.joining.as_ref().unwrap();
        assert!(dropped && joining.list.is_empty());
        net.tick(2);
        assert!(!net.nodes[1].core.joining());
        assert_eq!(net.names(1, 0), [name(0), name(1)]);
    }

    fn opens(datagram: &[u8]) -> bool {
        matches!(
            Tunn::parse_incoming_packet(datagram),
            Ok(Packet::HandshakeInit(_))
        )
    }

    #[test]
    fn hints_never_make_a_player_knock_more_than_once_a_second() {
        let mut net = Net::network(2);
        let guest = net.address(1);
        net.cut = vec![(0, 1), (1, 0)];
        net.tick(PATH_SILENCE.as_secs() + 2);
        let slot = net.nodes[0].core.slot(guest).unwrap();
        let target: SocketAddr = "198.51.100.7:4000".parse().unwrap();
        let mut knocks = 0;
        for _ in 0..8 {
            net.now += Duration::from_millis(250);
            let now = net.now;
            let node = &mut net.nodes[0];
            node.core.hint(slot, &[target], now);
            node.core.tick(now, &mut node.out);
            let sent = node.out.sent.drain(..);
            knocks += sent
                .filter(|(to, sent)| *to == target && opens(sent))
                .count();
        }
        assert!(knocks <= 3, "{knocks} openings in two seconds");
    }

    #[test]
    fn a_direct_join_leaves_a_pending_knock_back_alone() {
        let mut net = Net::new(&[true, false, false]);
        let target = net.nodes[1].public;
        net.accept(0, vec![target]);
        net.join(2, 0);
        net.tick(4);
        assert_eq!(net.names(0, 0), [name(0), name(2)]);
        assert!(!net.nodes[0].core.punches.is_empty());
    }

    #[test]
    fn a_newcomer_waits_until_the_host_accepts() {
        let mut net = Net::new(&[true, false]);
        net.nodes[0].approving = false;
        net.lock(0, true);
        net.join(1, 0);
        net.tick(5);
        assert!(net.nodes[1].core.joining());
        assert_eq!(net.names(0, 0), [name(0)]);
        let (host, guest) = (net.nodes[0].public, net.letter(1).unwrap().guest);
        net.nodes[1].core.approach(guest, &[host]);
        let applicant = Applicant {
            identity: net.key(1),
            name: name(1),
        };
        let applicants = [applicant];
        for _ in 0..JOIN_PATIENCE.as_secs() - 20 {
            assert_eq!(net.nodes[0].core.applicants(&net.id(0)), applicants);
            net.tick(1);
        }
        assert_eq!(net.names(0, 0), [name(0)]);
        net.decide(0, 1, true);
        assert!(net.nodes[0].core.applicants(&net.id(0)).is_empty());
        net.tick(3);
        assert!(!net.nodes[1].core.joining());
        assert_eq!(net.names(0, 0), [name(0), name(1)]);
        assert!(net.events(1).contains(&Event::Roster(net.id(0))));
        net.tick(3);
        net.part(1, 0);
        assert_eq!(net.names(0, 0), [name(0)]);
        net.join(1, 0);
        net.tick(2);
        assert_eq!(net.nodes[0].core.applicants(&net.id(0)), applicants);
    }

    #[test]
    fn a_declined_newcomer_hears_it_and_stays_declined_until_a_new_code() {
        let mut net = Net::new(&[true, false]);
        net.nodes[0].approving = false;
        net.lock(0, true);
        net.join(1, 0);
        net.tick(3);
        net.decide(0, 1, false);
        net.tick(2);
        assert!(!net.nodes[1].core.joining());
        assert!(net.events(1).contains(&Event::Refused(Refusal::Declined)));
        assert_eq!(net.names(0, 0), [name(0)]);
        assert!(net.nodes[0].core.applicants(&net.id(0)).is_empty());
        let (secret, now) = (net.code(0), net.now);
        net.nodes[1].core.join(&secret, 8, now);
        net.tick(3);
        assert!(net.nodes[0].core.applicants(&net.id(0)).is_empty());
        assert!(net.events(1).contains(&Event::Refused(Refusal::Declined)));
        net.renew(0);
        let (secret, now) = (net.code(0), net.now);
        net.nodes[1].core.join(&secret, 9, now);
        net.tick(3);
        assert_eq!(net.nodes[0].core.applicants(&net.id(0)).len(), 1);
    }

    #[test]
    fn a_locked_network_lets_its_players_back_in_and_only_newcomers_have_to_ask() {
        let mut net = Net::new(&[true, true, true]);
        net.nodes[0].approving = false;
        net.join(1, 0);
        net.tick(5);
        assert_eq!(net.names(0, 0), [name(0), name(1)]);
        net.lock(0, true);
        net.join(2, 0);
        net.tick(3);
        assert_eq!(asking(&net, 0, &net.id(0)), [net.key(2)]);
        let (secret, now) = (net.code(0), net.now);
        net.nodes[1].core.join(&secret, 9, now);
        net.tick(5);
        assert!(!net.nodes[1].core.joining() && net.nodes[2].core.joining());
        assert_eq!(asking(&net, 0, &net.id(0)), [net.key(2)]);
        assert_eq!(net.names(0, 0), [name(0), name(1)]);
        net.lock(0, false);
        net.tick(5);
        assert_eq!(net.names(0, 0), [name(0), name(1), name(2)]);
    }

    #[test]
    fn an_accepted_newcomer_shows_as_accepted_until_it_is_listed() {
        let mut net = Net::new(&[true, false]);
        net.nodes[0].approving = false;
        net.lock(0, true);
        net.join(1, 0);
        net.tick(3);
        assert!(net.nodes[0].core.accepted(&net.id(0)).is_empty());
        net.decide(0, 1, true);
        let accepted = net.nodes[0].core.accepted(&net.id(0)).into_iter();
        let accepted: Vec<Key> = accepted.map(|applicant| applicant.identity).collect();
        assert_eq!(accepted, [net.key(1)]);
        assert!(net.nodes[0].core.applicants(&net.id(0)).is_empty());
        net.tick(5);
        assert_eq!(net.names(0, 0), [name(0), name(1)]);
        assert!(net.nodes[0].core.accepted(&net.id(0)).is_empty());
        let (secret, now) = (net.code(0), net.now);
        net.nodes[1].core.join(&secret, 8, now);
        let letter = net.letter(1).unwrap();
        net.hand(letter);
        assert!(
            net.nodes[0].core.hosting[0]
                .requests
                .iter()
                .any(|request| request.accepted)
        );
        assert!(net.nodes[0].core.accepted(&net.id(0)).is_empty());
    }

    #[test]
    fn a_lock_stays_once_the_last_other_player_is_gone() {
        let mut net = Net::network(3);
        let (network, first) = (net.id(0), net.key(1));
        net.nodes[0].approving = false;
        net.lock(0, true);
        net.act(0, |core, now, out| core.remove(&network, &first, now, out));
        assert!(net.roster(2, 0).unwrap().locked());
        net.act(2, |core, now, out| {
            core.leave(&network, now, out);
        });
        net.tick(3);
        assert_eq!(net.names(0, 0), [name(0)]);
        assert!(net.list(0, &network).unwrap().locked());
        net.join(1, 0);
        net.tick(3);
        assert_eq!(asking(&net, 0, &network), [first]);
    }

    #[test]
    fn a_locked_network_keeps_its_host_apart_only_once_somebody_else_is_in_it() {
        let mut net = Net::new(&[true; 3]);
        let (first, second, guest) = (net.id(0), net.create(0), net.key(2));
        net.join_to(1, 0, &first);
        net.tick(5);
        net.lock_in(0, &second, true);
        net.tick(5);
        let shown = |net: &Net| (net.shown(0, 1), net.shown(1, 0));
        assert_eq!(shown(&net), (Link::Direct, Link::Direct));
        assert_eq!((net.reached(0), net.reached(1)), (vec![1], vec![0]));
        net.join_to(2, 0, &second);
        net.tick(8);
        assert_eq!(net.listed(0, &second), [name(0), name(2)]);
        assert_eq!(shown(&net), (Link::Apart, Link::Apart));
        assert_eq!((net.reached(0), net.reached(1)), (vec![2], vec![]));
        net.act(0, |core, now, out| core.remove(&second, &guest, now, out));
        net.tick(2);
        assert!(net.list(0, &second).unwrap().locked());
        assert_eq!(shown(&net), (Link::Direct, Link::Direct));
    }

    #[test]
    fn a_lock_keeps_the_newcomers_who_are_already_accepted() {
        let mut net = Net::new(&[true, true, false]);
        net.nodes[0].approving = false;
        net.join(1, 0);
        net.tick(5);
        net.join(2, 0);
        net.tick(1);
        assert_eq!(net.nodes[0].core.accepted(&net.id(0)).len(), 1);
        assert_eq!(net.names(0, 0), [name(0), name(1)]);
        net.lock(0, true);
        net.tick(5);
        assert_eq!(net.names(0, 0), [name(0), name(1), name(2)]);
    }

    #[test]
    fn a_locked_network_keeps_its_players_among_themselves() {
        let mut net = Net::new(&[true; 4]);
        for (guest, host) in [(1, 0), (2, 0), (1, 3)] {
            net.join(guest, host);
            net.tick(5);
        }
        net.tick(5);
        assert_eq!(net.reached(1), [0, 2, 3]);
        net.act(0, |core, now, out| core.lock(&core.first(), true, now, out));
        net.tick(2);
        assert!(net.roster(1, 0).unwrap().locked() && net.roster(2, 0).unwrap().locked());
        assert_eq!(net.reached(1), [0, 2]);
        assert_eq!(net.reached(0), [1, 2]);
        assert!(net.reached(3).is_empty());
        assert_eq!((net.emitted(1), net.emitted(3)), (2, 0));
        let packet = datagram(net.address(3), net.address(1), MATCH, MATCH, b"apart");
        net.inject(3, 1, &packet);
        assert!(net.frames(1).is_empty());
        assert_eq!(
            (net.shown(1, 3), net.shown(3, 1)),
            (Link::Apart, Link::Apart)
        );
        assert_eq!(
            (net.link(1, 3), net.link(3, 1)),
            (Link::Direct, Link::Direct)
        );
        assert_eq!(
            (net.shown(1, 0), net.shown(2, 1)),
            (Link::Direct, Link::Direct)
        );
        net.tick(IDLE_BEATS);
        let ping = [Message::Ping(0, true)];
        assert_eq!(net.sent(2 * IDLE_BEATS, (1, 3), None, &ping), [2]);
        assert_eq!(net.shown(3, 1), Link::Apart);
        net.act(0, |core, now, out| {
            core.lock(&core.first(), false, now, out)
        });
        net.tick(2);
        assert_eq!(
            (net.shown(1, 3), net.shown(3, 1)),
            (Link::Direct, Link::Direct)
        );
        assert_eq!(net.reached(3), [1]);
        assert_eq!(net.reached(1), [0, 2, 3]);
    }

    #[test]
    fn a_player_back_from_a_crash_hears_in_the_first_answer_that_a_locked_player_stays_apart() {
        let mut net = Net::new(&[true; 3]);
        for (guest, host) in [(1, 0), (1, 2)] {
            net.join(guest, host);
            net.tick(5);
        }
        net.act(0, |core, now, out| core.lock(&core.first(), true, now, out));
        net.tick(EAGER.as_secs() + IDLE_BEATS);
        assert_eq!(
            (net.shown(1, 2), net.shown(2, 1)),
            (Link::Apart, Link::Apart)
        );
        net.restart(2);
        net.tick(3);
        assert_eq!(
            (net.shown(1, 2), net.shown(2, 1)),
            (Link::Apart, Link::Apart)
        );
        assert!(net.reached(2).is_empty());
    }

    #[test]
    fn a_player_in_two_locked_networks_plays_only_with_those_in_both() {
        let mut net = Net::new(&[true; 4]);
        for (guest, host) in [(1, 0), (2, 0), (3, 0), (2, 1)] {
            net.join(guest, host);
            net.tick(5);
        }
        net.tick(5);
        assert_eq!(net.reached(2), [0, 1, 3]);
        for host in [0, 1] {
            net.act(host, |core, now, out| {
                core.lock(&core.first(), true, now, out)
            });
        }
        net.tick(2);
        assert_eq!(net.reached(0), [3]);
        assert_eq!(net.reached(1), [2]);
        assert_eq!(net.reached(2), [1]);
        assert_eq!(net.reached(3), [0]);
        assert_eq!(
            (net.shown(0, 1), net.shown(1, 0)),
            (Link::Apart, Link::Apart)
        );
        assert_eq!(
            (net.shown(3, 2), net.shown(2, 3)),
            (Link::Apart, Link::Apart)
        );
        assert_eq!(
            (net.shown(0, 3), net.shown(2, 1)),
            (Link::Direct, Link::Direct)
        );
        net.cut = vec![(0, 1), (1, 0)];
        net.tick(IDLE_BEATS + PATH_SILENCE.as_secs() + 6);
        assert_eq!(
            (net.link(0, 1), net.shown(0, 1)),
            (Link::Relayed, Link::Apart)
        );
    }

    #[test]
    fn deleting_a_network_removes_everyone_and_leaves_the_other_network_alone() {
        let mut net = Net::network(3);
        let first = net.id(0);
        let second = net.create(0);
        net.join_to(1, 0, &second);
        net.tick(5);
        let code = *net.nodes[0].core.invite(&second).unwrap();
        assert_eq!(net.listed(1, &second), [name(0), name(1)]);
        net.act(0, |core, now, out| {
            core.lock(&first, true, now, out);
        });
        net.events(0);
        let list = net.delete(0, &first).unwrap();
        assert!(list.marked());
        assert_eq!(list.players().len(), 1);
        net.tick(5);
        let host = &net.nodes[0].core;
        assert!(host.invite(&first).is_none() && net.list(0, &first).is_none());
        assert_eq!(host.tokens().len(), 1);
        assert!(!net.events(0).contains(&Event::Removed(first)));
        for guest in [1, 2] {
            assert!(net.events(guest).contains(&Event::Removed(first)));
            assert!(net.list(guest, &first).is_none());
        }
        assert_eq!(*net.nodes[0].core.invite(&second).unwrap(), code);
        assert_eq!(net.listed(0, &second), [name(0), name(1)]);
        assert_eq!(net.listed(1, &second), [name(0), name(1)]);
        let links = (net.link(0, 1), net.link(1, 0));
        assert_eq!(links, (Link::Direct, Link::Direct));
    }

    #[test]
    fn a_resting_network_says_goodbye_only_to_players_it_alone_shares() {
        let mut net = Net::new(&[true; 3]);
        for (guest, host) in [(1, 0), (2, 0), (2, 1)] {
            net.join(guest, host);
            net.tick(5);
        }
        net.tick(5);
        let first = net.id(0);
        assert_eq!(net.reached(1), [0, 2]);
        net.act(1, |core, now, out| core.rest(&first, now, out));
        assert!(net.peer(0, 1).gone);
        assert_eq!(
            (net.link(0, 1), net.link(2, 1)),
            (Link::Offline, Link::Direct)
        );
        assert_eq!(net.reached(1), [2]);
        let still = net.send(1, net.address(2), (MATCH, MATCH), b"still");
        assert_eq!(net.frames(2)[0][ETHERNET..], still);
        let own = net.key(1);
        let shown = net.nodes[1].core.players(&first);
        let offline = |(player, link): &(Player, Option<Link>)| {
            player.key == own || *link == Some(Link::Offline)
        };
        assert!(shown.len() == 3 && shown.iter().all(offline));
        net.tick(2 * IDLE_BEATS);
        assert_eq!(net.shown(0, 1), Link::Offline);
        net.act(1, |core, now, _| core.wake(&first, now));
        net.tick(SEARCH_EVERY.as_secs() + 2);
        assert_eq!(
            (net.link(0, 1), net.link(1, 0)),
            (Link::Direct, Link::Direct)
        );
        assert_eq!(net.reached(1), [0, 2]);
    }

    #[test]
    fn a_resting_own_network_keeps_its_code_and_drops_its_requests_quietly() {
        let mut net = Net::new(&[true, true]);
        net.nodes[0].approving = false;
        net.lock(0, true);
        let (first, code) = (net.id(0), net.code(0));
        net.join(1, 0);
        net.tick(3);
        assert_eq!(net.nodes[0].core.applicants(&first).len(), 1);
        net.events(0);
        net.act(0, |core, now, out| core.rest(&first, now, out));
        let replied = |event: &Event| matches!(event, Event::Reply(..));
        assert!(!net.events(0).iter().any(replied));
        let host = &net.nodes[0].core;
        assert!(host.tokens().is_empty() && host.applicants(&first).is_empty());
        assert_eq!(*host.invite(&first).unwrap(), code);
        net.tick(5);
        let refused = |event: &Event| matches!(event, Event::Refused(_));
        assert!(net.nodes[1].core.joining() && !net.events(1).iter().any(refused));
        net.act(0, |core, now, _| core.wake(&first, now));
        let host = &net.nodes[0].core;
        assert_eq!(host.tokens().len(), 1);
        assert_eq!(*host.invite(&first).unwrap(), code);
    }

    #[test]
    fn a_resting_player_catches_up_with_changes_and_removals_once_it_wakes() {
        let mut net = Net::network(3);
        let first = net.id(0);
        for node in [1, 2] {
            net.act(node, |core, now, out| core.rest(&first, now, out));
        }
        net.act(0, |core, now, out| core.lock(&first, true, now, out));
        let removed = net.key(2);
        net.act(0, |core, now, out| core.remove(&first, &removed, now, out));
        net.tick(5);
        assert!(!net.nodes[1].core.resting()[0].locked());
        for node in [1, 2] {
            net.events(node);
            net.act(node, |core, now, _| core.wake(&first, now));
        }
        net.tick(SEARCH_EVERY.as_secs() + 2);
        assert!(net.list(1, &first).unwrap().locked());
        assert_eq!(net.listed(1, &first), [name(0), name(1)]);
        assert!(net.events(2).contains(&Event::Removed(first)));
        assert!(net.list(2, &first).is_none());
    }

    #[test]
    fn a_resting_player_learns_on_waking_that_its_network_was_deleted() {
        let mut net = Net::network(2);
        let first = net.id(0);
        net.act(1, |core, now, out| core.rest(&first, now, out));
        assert!(net.delete(0, &first).unwrap().marked());
        net.tick(5);
        assert_eq!(net.nodes[1].core.resting().len(), 1);
        net.events(1);
        net.act(1, |core, now, _| core.wake(&first, now));
        net.tick(SEARCH_EVERY.as_secs() + 2);
        assert!(net.events(1).contains(&Event::Removed(first)));
        let core = &net.nodes[1].core;
        assert!(net.list(1, &first).is_none() && core.resting().is_empty());
    }

    #[test]
    fn resting_a_locked_network_lets_its_player_play_with_the_others_again() {
        let mut net = Net::new(&[true; 4]);
        for (guest, host) in [(1, 0), (2, 0), (1, 3)] {
            net.join(guest, host);
            net.tick(5);
        }
        net.tick(5);
        let first = net.id(0);
        net.act(0, |core, now, out| core.lock(&first, true, now, out));
        net.tick(2);
        assert_eq!(net.shown(3, 1), Link::Apart);
        net.act(1, |core, now, out| core.rest(&first, now, out));
        net.tick(2);
        assert_eq!(
            (net.shown(1, 3), net.shown(3, 1)),
            (Link::Direct, Link::Direct)
        );
        assert_eq!(net.reached(1), [3]);
        net.act(1, |core, now, _| core.wake(&first, now));
        net.tick(SEARCH_EVERY.as_secs() + 2);
        assert_eq!(
            (net.shown(1, 3), net.shown(3, 1)),
            (Link::Apart, Link::Apart)
        );
        assert_eq!(net.reached(1), [0, 2]);
    }

    #[test]
    fn entering_the_code_of_a_resting_network_wakes_it_without_a_second_copy() {
        let mut net = Net::network(2);
        let first = net.id(0);
        net.act(1, |core, now, out| core.rest(&first, now, out));
        assert_eq!(net.nodes[1].core.resting().len(), 1);
        net.join(1, 0);
        net.tick(7);
        let core = &net.nodes[1].core;
        assert!(!core.joining() && core.resting().is_empty());
        let held = core
            .rosters()
            .iter()
            .filter(|roster| roster.network() == first);
        assert_eq!(held.count(), 1);
        assert_eq!(
            (net.link(0, 1), net.link(1, 0)),
            (Link::Direct, Link::Direct)
        );
    }

    #[test]
    fn a_resting_network_can_still_be_left_or_deleted() {
        let mut net = Net::network(3);
        let first = net.id(0);
        net.act(1, |core, now, out| core.rest(&first, now, out));
        assert_eq!(net.nodes[1].core.resting().len(), 1);
        net.part(1, 0);
        assert!(net.nodes[1].core.resting().is_empty());
        net.tick(KNOCK_IDLE.as_secs() + 5);
        assert_eq!(net.listed(0, &first), [name(0), name(2)]);
        net.act(0, |core, now, out| core.rest(&first, now, out));
        assert_eq!(net.nodes[0].core.resting().len(), 1);
        assert!(net.delete(0, &first).unwrap().marked());
        let host = &net.nodes[0].core;
        assert!(host.resting().is_empty() && host.invite(&first).is_none());
        net.tick(KNOCK_IDLE.as_secs() + 5);
        assert!(net.events(2).contains(&Event::Removed(first)));
        assert!(net.list(2, &first).is_none());
    }

    #[test]
    fn a_resting_network_counts_toward_the_limit_and_keeps_its_code_own() {
        let mut net = Net::network(2);
        let (first, code) = (net.id(0), net.code(0));
        for node in [0, 1] {
            net.act(node, |core, now, out| core.rest(&first, now, out));
        }
        let (host, guest) = (&net.nodes[0].core, &net.nodes[1].core);
        assert_eq!((host.held(), host.rosters().len()), (1, 0));
        assert_eq!((guest.held(), guest.rosters().len()), (2, 1));
        assert!(host.owns(&code) && !guest.owns(&code));
        net.restart(1);
        let guest = &net.nodes[1].core;
        assert_eq!((guest.held(), guest.resting()[0].network()), (2, first));
    }

    #[test]
    fn a_joiner_seated_before_its_network_rests_waits_instead_of_hearing_declined() {
        let mut net = Net::new(&[true, true]);
        let first = net.id(0);
        net.join(1, 0);
        let seated = |net: &Net| {
            let mut guests = net.nodes[0].core.guests.iter().flatten();
            guests.any(|guest| !guest.notice)
        };
        for _ in 0..20 {
            if seated(&net) {
                break;
            }
            net.tick(1);
        }
        assert!(seated(&net) && net.nodes[1].core.joining());
        net.events(1);
        net.act(0, |core, now, out| core.rest(&first, now, out));
        net.tick(5);
        assert!(!net.events(1).contains(&Event::Refused(Refusal::Declined)));
        assert!(net.nodes[1].core.joining());
    }

    #[test]
    fn a_host_rotating_players_through_its_lists_cannot_grow_the_address_memory() {
        let now = Instant::now();
        let (host, network) = (crate::key::tests::identity(), crate::key::tests::identity());
        let member = crate::key::tests::identity();
        let mut roster = Roster::found(&network, host.key(), "Host", 1).unwrap();
        roster.admit(member.key(), "Member", 1, &network).unwrap();
        let rosters = vec![roster];
        let mut core = Core::new(
            member,
            Vec::new(),
            &[],
            &[],
            "Member",
            rosters,
            &[],
            Vec::new(),
            [9; 32],
            1,
            now,
        );
        for round in 1..=100 {
            let serial = round * 1000;
            let mut list = Roster::found(&network, host.key(), "Host", serial).unwrap();
            list.admit(core.key(), "Member", serial, &network).unwrap();
            for _ in 0..20 {
                let fake = fresh(&list);
                list.admit(fake.key(), "Fake", serial, &network).unwrap();
            }
            core.learn(list.bytes(), now, &mut Out::default());
        }
        let held = core.rosters()[0].players();
        let listed = |key: &Key| held.iter().any(|player| player.key == *key);
        assert!(core.known.iter().all(|(player, _)| listed(player)));
    }

    #[test]
    fn every_refusal_keeps_its_meaning_through_its_code() {
        let all = [
            Refusal::Full,
            Refusal::Address,
            Refusal::Declined,
            Refusal::Locked,
        ];
        for kind in all {
            assert_eq!(refusal(refusal_code(kind)), kind);
        }
    }

    #[test]
    fn one_source_holds_at_most_half_the_seats_and_never_pushes_out_others() {
        let mut net = Net::new(&[true]);
        let target = net.nodes[0].core.hosting[0].boot_public;
        net.nodes[0].core.hosting[0].boot_guard =
            Arc::new(RateLimiter::new(&target, HANDSHAKE_LIMIT));
        let apart = SocketAddr::from(([198, 51, 100, 10], 4000));
        let crowd = |port: u16| SocketAddr::from(([198, 51, 100, 9], port));
        net.accept(0, vec![apart, crowd(4000)]);
        for stranger in 0..=GUEST_LIMIT as u8 * 2 {
            let from = if stranger == 0 {
                apart
            } else {
                crowd(4000 + u16::from(stranger))
            };
            net.knock(stranger + 1, target, from);
        }
        let seated = |address: [u8; 4]| {
            let seats = net.nodes[0].core.guests.iter().flatten();
            seats
                .filter(|guest| guest.from.ip() == IpAddr::from(address))
                .count()
        };
        assert_eq!(seated([198, 51, 100, 9]), SOURCE_SEATS);
        assert_eq!(seated([198, 51, 100, 10]), 1);
    }

    #[test]
    fn a_seat_that_moves_to_a_crowded_address_takes_one_of_its_seats() {
        let mut net = Net::new(&[true]);
        let target = net.nodes[0].core.hosting[0].boot_public;
        net.nodes[0].core.hosting[0].boot_guard =
            Arc::new(RateLimiter::new(&target, HANDSHAKE_LIMIT));
        let crowd = |port: u16| SocketAddr::from(([198, 51, 100, 9], port));
        let apart = SocketAddr::from(([198, 51, 100, 10], 4000));
        net.accept(0, vec![crowd(4000), apart]);
        for stranger in 1..=SOURCE_SEATS as u8 {
            net.knock(stranger, target, crowd(4000 + u16::from(stranger)));
        }
        net.knock(100, target, apart);
        net.knock(100, target, crowd(5000));
        let seated = |address: [u8; 4]| {
            let seats = net.nodes[0].core.guests.iter().flatten();
            seats
                .filter(|guest| guest.from.ip() == IpAddr::from(address))
                .count()
        };
        assert_eq!(seated([198, 51, 100, 9]), SOURCE_SEATS);
        assert_eq!(seated([198, 51, 100, 10]), 0);
    }

    #[test]
    fn a_join_handshake_is_answered_only_from_an_address_the_host_accepted() {
        let mut net = Net::new(&[true]);
        let target = net.nodes[0].core.hosting[0].boot_public;
        let [stranger, accepted]: [SocketAddr; 2] =
            ["198.51.100.9:4000", "198.51.100.10:4000"].map(|text| text.parse().unwrap());
        for seed in 1..=GUEST_HANDSHAKES as u8 {
            net.knock(seed, target, stranger);
        }
        assert!(net.nodes[0].out.sent.is_empty());
        assert!(net.nodes[0].core.guests.iter().all(Option::is_none));
        net.accept(0, vec![accepted]);
        let behind = SocketAddr::new(accepted.ip(), 5000);
        net.knock(1, target, behind);
        let (to, sent) = net.nodes[0].out.sent.pop_front().unwrap();
        let answer = matches!(
            Tunn::parse_incoming_packet(&sent),
            Ok(Packet::HandshakeResponse(_))
        );
        assert!(answer && to == behind);
    }

    #[test]
    fn an_accepted_player_who_asks_again_with_a_new_letter_comes_in() {
        let mut net = Net::new(&[false, false]);
        net.nodes[0].approving = false;
        net.lock(0, true);
        net.join(1, 0);
        net.tick(3);
        net.decide(0, 1, true);
        net.nodes[1].public = "203.0.113.77:4000".parse().unwrap();
        let (secret, now) = (net.code(0), net.now);
        net.nodes[1].core.join(&secret, 8, now);
        net.tick(4);
        assert_eq!(net.names(0, 0), [name(0), name(1)]);
        assert!(!net.nodes[1].core.joining());
    }

    #[test]
    fn a_declined_newcomer_hears_it_without_a_datagram_from_the_host() {
        let mut net = Net::new(&[false, false]);
        net.nodes[0].approving = false;
        net.lock(0, true);
        net.join(1, 0);
        net.tick(3);
        net.decide(0, 1, false);
        net.tick(PUNCH_LIFE.as_secs());
        assert!(net.events(1).contains(&Event::Refused(Refusal::Declined)));
        assert!(net.nodes[0].reached.is_empty() && net.nodes[1].reached.is_empty());
    }

    #[test]
    fn a_newcomer_who_asks_again_is_listed_once_until_its_letter_is_too_old() {
        let mut net = Net::new(&[true, false]);
        net.nodes[0].approving = false;
        net.lock(0, true);
        net.join(1, 0);
        net.tick(3);
        let (secret, now) = (net.code(0), net.now);
        net.nodes[1].core.join(&secret, 8, now);
        net.tick(1);
        assert_eq!(asking(&net, 0, &net.id(0)), [net.key(1)]);
        net.nodes[1].core.cancel();
        net.tick(JOIN_PATIENCE.as_secs() - 1);
        assert_eq!(net.nodes[0].core.applicants(&net.id(0)).len(), 1);
        net.tick(1);
        assert!(net.nodes[0].core.applicants(&net.id(0)).is_empty());
    }

    #[test]
    fn a_request_lasts_the_patience_of_a_join_from_the_first_letter_whatever_its_clock_says() {
        let mut net = Net::new(&[true, false]);
        net.nodes[0].approving = false;
        net.lock(0, true);
        net.join(1, 0);
        let mut behind = net.letter(1).unwrap();
        behind.created -= 60 * 60 * 1000;
        net.hand(behind);
        assert_eq!(net.nodes[0].core.applicants(&net.id(0)).len(), 1);
        net.tick(JOIN_PATIENCE.as_secs() - 1);
        assert_eq!(net.nodes[0].core.applicants(&net.id(0)).len(), 1);
        net.tick(1);
        assert!(net.nodes[0].core.applicants(&net.id(0)).is_empty());
    }

    #[test]
    fn at_most_ten_requests_wait_and_the_oldest_unanswered_goes_first() {
        let mut net = Net::new(&[true]);
        net.lock(0, true);
        let first = net.ask(1);
        let accepted = net.ask(2);
        let (network, now) = (net.id(0), net.now);
        net.nodes[0].core.decide(&network, &accepted, true, now);
        let mut asked = vec![first];
        for seed in 3..=REQUESTS as u8 + 2 {
            asked.push(net.ask(seed));
        }
        assert_eq!(asking(&net, 0, &net.id(0)), asked[1..]);
        let requests = net.nodes[0].core.hosting[0].requests.iter();
        let held: Vec<(Key, bool)> = requests
            .map(|request| (request.applicant.identity, request.accepted))
            .collect();
        assert_eq!(held.len(), REQUESTS + 1);
        assert!(held.contains(&(accepted, true)));
        let full = Event::Reply([1; 32], None, Verdict::Refused(Refusal::Full));
        assert!(net.nodes[0].core.events().contains(&full));
    }

    #[test]
    fn a_waiting_newcomer_hears_that_the_host_holds_its_request() {
        let mut net = Net::new(&[true]);
        net.lock(0, true);
        let waiting = net.ask(1);
        let (network, now) = (net.id(0), net.now);
        let heard = |verdict: Verdict| [Event::Reply([1; 32], None, verdict)];
        assert_eq!(net.nodes[0].core.events(), heard(Verdict::Seen));
        net.nodes[0].core.decide(&network, &waiting, true, now);
        assert_eq!(net.nodes[0].core.events(), heard(Verdict::Accepted));
    }

    #[test]
    fn an_older_letter_of_the_same_newcomer_changes_nothing() {
        let mut net = Net::new(&[true, false]);
        net.nodes[0].approving = false;
        net.lock(0, true);
        let (secret, now) = (net.code(0), net.now);
        net.nodes[1].core.join(&secret, 1, now);
        let older = net.letter(1).unwrap();
        net.tick(5);
        let now = net.now;
        net.nodes[1].core.join(&secret, 2, now);
        net.tick(1);
        net.hand(older);
        assert!(net.nodes[0].core.events().is_empty());
        net.decide(0, 1, true);
        net.tick(5);
        assert!(net.holds(1, 0));
    }

    #[test]
    fn a_new_code_turns_waiting_newcomers_away_and_ends_the_old_one() {
        let mut net = Net::new(&[true, false]);
        net.nodes[0].approving = false;
        net.lock(0, true);
        net.join(1, 0);
        net.tick(3);
        let home: SocketAddr = "192.168.1.5:4000".parse().unwrap();
        let before = net.code(0);
        net.accept(0, vec![home]);
        net.events(0);
        net.act(0, |core, now, out| core.renew(&core.first(), now, out));
        assert_ne!(net.code(0), before);
        assert!(net.nodes[0].core.applicants(&net.id(0)).is_empty());
        assert!(net.nodes[0].core.punches.is_empty());
        net.tick(2);
        assert!(!net.nodes[1].core.joining());
        assert!(net.events(1).contains(&Event::Refused(Refusal::Declined)));
        let now = net.now;
        net.nodes[1].core.join(&before, 8, now);
        let old = net.letter(1).unwrap();
        net.hand(old);
        assert!(net.nodes[0].core.events().is_empty());
        assert!(net.nodes[0].core.applicants(&net.id(0)).is_empty());
        net.nodes[0].approving = true;
        net.join(1, 0);
        net.tick(5);
        assert_eq!(net.names(0, 0), [name(0), name(1)]);
    }

    #[test]
    fn a_removal_keeps_the_code_and_the_waiting_newcomers() {
        let mut net = Net::new(&[true; 3]);
        net.join(1, 0);
        net.tick(5);
        net.nodes[0].approving = false;
        net.lock(0, true);
        net.join(2, 0);
        net.tick(3);
        let (network, code, removed) = (net.id(0), net.code(0), net.key(1));
        net.act(0, |core, now, out| {
            core.remove(&network, &removed, now, out)
        });
        net.tick(2);
        assert_eq!(net.code(0), code);
        assert_eq!(asking(&net, 0, &network), [net.key(2)]);
        assert!(net.nodes[2].core.joining());
        assert!(!net.events(2).contains(&Event::Refused(Refusal::Declined)));
        assert_eq!(net.names(0, 0), [name(0)]);
    }

    #[test]
    fn a_new_code_turns_away_an_accepted_newcomer_before_it_is_in() {
        let mut net = Net::new(&[true, false]);
        net.nodes[0].approving = false;
        net.lock(0, true);
        net.join(1, 0);
        net.tick(1);
        net.decide(0, 1, true);
        net.tick(2);
        let joining = net.nodes[1].core.joining.as_ref().unwrap();
        let (guest, tunnel) = (joining.guest, joining.from);
        assert_eq!(tunnel, Some(net.nodes[0].public));
        let door = Some(net.nodes[0].core.hosting[0].secret);
        net.renew(0);
        let lost = Event::Reply(guest, door, Verdict::Refused(Refusal::Declined));
        let renewed = [Event::Door(net.id(0))];
        let events = net.nodes[0].core.events();
        assert_eq!((&events[0], &events[1..]), (&lost, &renewed[..]));
        net.tick(2);
        assert!(net.events(1).contains(&Event::Refused(Refusal::Declined)));
        assert!(!net.nodes[1].core.joining());
        assert_eq!(net.names(0, 0), [name(0)]);
    }

    #[test]
    fn a_late_admission_that_got_lost_is_sent_again() {
        let mut net = Net::new(&[true, false]);
        net.nodes[0].approving = false;
        net.lock(0, true);
        net.join(1, 0);
        net.tick(JOIN_PATIENCE.as_secs() / 2);
        net.decide(0, 1, true);
        net.tick(2);
        net.round(|sender, receiver, datagram| {
            let parsed = Tunn::parse_incoming_packet(datagram);
            (sender, receiver) == (0, 1) && matches!(parsed, Ok(Packet::PacketData(_)))
        });
        assert!(net.nodes[1].core.joining());
        assert_eq!(net.names(0, 0), [name(0), name(1)]);
        net.tick(2);
        assert!(!net.nodes[1].core.joining());
        assert!(net.events(1).contains(&Event::Roster(net.id(0))));
    }

    #[test]
    fn a_guest_is_answered_at_most_twice_a_second() {
        let mut net = Net::new(&[true, false]);
        net.join(1, 0);
        net.tick(2);
        let from = net.nodes[1].public;
        let answers = |net: &mut Net, later: Duration, asked: usize| {
            net.now += later;
            let now = net.now;
            let joining = net.nodes[1].core.joining.as_mut().unwrap();
            let mut requests = Vec::new();
            for _ in 0..asked {
                let mut buffer = [0; BUFFER];
                let sealed = seal(&mut joining.tunnel, &joining.request, &mut buffer);
                requests.push(sealed.unwrap().to_vec());
            }
            let node = &mut net.nodes[0];
            node.out.sent.clear();
            for request in requests {
                node.core.datagram(from, &request, now, &mut node.out);
            }
            node.out.sent.len()
        };
        assert_eq!(answers(&mut net, BEAT, 5), 3);
        assert_eq!(
            answers(&mut net, GUEST_PAUSE - Duration::from_millis(1), 1),
            0
        );
        assert_eq!(answers(&mut net, Duration::from_millis(1), 1), 3);
    }

    #[test]
    fn a_newcomer_joins_through_a_cookie_while_forged_openings_flood_the_host() {
        let mut net = Net::new(&[true, false]);
        let target = net.nodes[0].core.hosting[0].boot_public;
        net.join(1, 0);
        for second in 0..10u8 {
            net.now += Duration::from_secs(1);
            let now = net.now;
            net.post();
            for node in &mut net.nodes {
                node.core.tick(now, &mut node.out);
            }
            for stranger in 0..GUEST_HANDSHAKES as u8 {
                let from = SocketAddr::new(net.nodes[1].public.ip(), 5000 + u16::from(stranger));
                net.knock(second * 16 + stranger + 1, target, from);
            }
            net.pump();
            net.answer();
        }
        assert_eq!(net.names(0, 0), [name(0), name(1)]);
        assert!(!net.nodes[1].core.joining());
    }

    #[test]
    fn a_source_that_proved_its_address_gets_only_its_share_of_openings_each_second() {
        let mut net = Net::new(&[true]);
        let target = net.nodes[0].core.hosting[0].boot_public;
        let stranger = |seed: u8| {
            let secret = StaticSecret::from([seed; 32]);
            Tunn::new(secret, target, None, None, 1, None)
        };
        let opening = |tunnel: &mut Tunn| {
            let mut buffer = [0; BUFFER];
            match tunnel.format_handshake_initiation(&mut buffer, true) {
                TunnResult::WriteToNetwork(opening) => opening.to_vec(),
                _ => Vec::new(),
            }
        };
        let answers = |node: &Node, to: SocketAddr| {
            let answer = |sent: &[u8]| {
                matches!(
                    Tunn::parse_incoming_packet(sent),
                    Ok(Packet::HandshakeResponse(_))
                )
            };
            let sent = node.out.sent.iter();
            sent.filter(|(target, sent)| *target == to && answer(sent))
                .count()
        };
        let crowd: SocketAddr = "[2001:db8:1:2::9]:4000".parse().unwrap();
        let neighbor: SocketAddr = "[2001:db8:1:2:ffff::1]:5000".parse().unwrap();
        let other: SocketAddr = "[2001:db8:1:3::9]:4000".parse().unwrap();
        let share = SOURCE_LIMIT as usize;
        let now = net.now;
        let node = &mut net.nodes[0];
        node.core
            .accept(node.core.first(), vec![crowd, neighbor, other], now);
        for seed in 1..=GUEST_HANDSHAKES as u8 {
            let from = SocketAddr::new(other.ip(), 5000 + u16::from(seed));
            node.core
                .datagram(from, &opening(&mut stranger(seed)), now, &mut node.out);
        }
        let mut proven = |seed: u8, from: SocketAddr| {
            let mut tunnel = stranger(seed);
            node.core
                .datagram(from, &opening(&mut tunnel), now, &mut node.out);
            let (_, cookie) = node.out.sent.pop_back().unwrap();
            tunnel.decapsulate(None, &cookie, &mut [0; BUFFER]);
            tunnel
        };
        let mut first = proven(100, crowd);
        let (mut second, mut third) = (proven(101, neighbor), proven(102, other));
        assert_eq!(answers(node, crowd), 0);
        for _ in 0..=share {
            node.core
                .datagram(crowd, &opening(&mut first), now, &mut node.out);
        }
        node.core
            .datagram(neighbor, &opening(&mut second), now, &mut node.out);
        node.core
            .datagram(other, &opening(&mut third), now, &mut node.out);
        assert_eq!(answers(node, crowd), share);
        assert_eq!(answers(node, neighbor), 0);
        assert_eq!(answers(node, other), 1);
        let later = now + BEAT;
        node.core.tick(later, &mut node.out);
        node.core
            .datagram(crowd, &opening(&mut first), later, &mut node.out);
        assert_eq!(answers(node, crowd), share + 1);
    }

    #[test]
    fn guests_and_players_behind_one_address_have_separate_shares() {
        let mut net = Net::network(2);
        let (host, player, now) = (net.address(0), net.nodes[1].public, net.now);
        let (target, core) = (net.nodes[0].public, &mut net.nodes[0].core);
        let boot = core.hosting[0].boot_public;
        core.guard = Arc::new(RateLimiter::new(&core.public, 0));
        core.hosting[0].boot_guard = Arc::new(RateLimiter::new(&boot, 0));
        let neighbor = SocketAddr::new(player.ip(), 5000);
        core.accept(core.first(), vec![neighbor], now);
        let answers = |node: &Node, to: SocketAddr| {
            let answer = |sent: &&(SocketAddr, Vec<u8>)| {
                let parsed = Tunn::parse_incoming_packet(&sent.1);
                sent.0 == to && matches!(parsed, Ok(Packet::HandshakeResponse(_)))
            };
            node.out.sent.iter().filter(answer).count()
        };
        let mut guest = Tunn::new(StaticSecret::from([7; 32]), boot, None, None, 1, None);
        let mut ask = |node: &mut Node| {
            let mut buffer = [0; BUFFER];
            let opening = guest.format_handshake_initiation(&mut buffer, true);
            if let TunnResult::WriteToNetwork(opening) = opening {
                node.core.datagram(neighbor, opening, now, &mut node.out);
            }
            let cookie = node.out.sent.back().map(|sent| sent.1.clone());
            guest.decapsulate(None, &cookie.unwrap_or_default(), &mut [0; BUFFER]);
        };
        for _ in 0..SOURCE_LIMIT + 2 {
            ask(&mut net.nodes[0]);
        }
        assert_eq!(answers(&net.nodes[0], neighbor), SOURCE_LIMIT as usize);
        let slot = net.nodes[1].core.slot(host).unwrap();
        let knock = |net: &mut Net| {
            let node = &mut net.nodes[1];
            node.core.knock(slot, now, &mut node.out);
            let (_, knock) = node.out.sent.pop_front().unwrap();
            node.out.sent.clear();
            let node = &mut net.nodes[0];
            node.core.datagram(player, &knock, now, &mut node.out);
        };
        knock(&mut net);
        let (_, cookie) = net.nodes[0].out.sent.pop_back().unwrap();
        let node = &mut net.nodes[1];
        node.core.datagram(target, &cookie, now, &mut node.out);
        for _ in 0..=SOURCE_LIMIT {
            knock(&mut net);
        }
        assert_eq!(answers(&net.nodes[0], player), SOURCE_LIMIT as usize);
    }

    #[test]
    fn forged_openings_below_the_cookie_threshold_do_not_spend_a_players_share() {
        let mut net = Net::network(2);
        let (host, player, now) = (net.address(0), net.nodes[1].public, net.now);
        let target = net.nodes[0].core.public;
        for seed in 1..=SOURCE_LIMIT as u8 + 5 {
            net.knock(seed, target, player);
        }
        let node = &mut net.nodes[1];
        let slot = node.core.slot(host).unwrap();
        node.core.knock(slot, now, &mut node.out);
        let (_, knock) = node.out.sent.pop_front().unwrap();
        let node = &mut net.nodes[0];
        node.out.sent.clear();
        node.core.datagram(player, &knock, now, &mut node.out);
        let answer = |sent: &(SocketAddr, Vec<u8>)| {
            let answer = Tunn::parse_incoming_packet(&sent.1);
            sent.0 == player && matches!(answer, Ok(Packet::HandshakeResponse(_)))
        };
        assert_eq!(node.out.sent.iter().filter(|sent| answer(sent)).count(), 1);
    }

    #[test]
    fn a_player_comes_back_through_a_code_without_being_asked() {
        let mut net = Net::network(2);
        net.nodes[0].approving = false;
        net.lock(0, true);
        net.events(0);
        net.events(1);
        net.join(1, 0);
        net.tick(5);
        assert!(!net.nodes[1].core.joining());
        assert!(net.events(1).contains(&Event::Roster(net.id(0))));
        assert!(net.holds(1, 0));
        assert!(net.nodes[0].core.applicants(&net.id(0)).is_empty());
        assert!(!net.events(0).contains(&Event::Roster(net.id(0))));
    }

    #[test]
    fn an_admission_counts_only_with_the_list_it_names() {
        let mut net = Net::new(&[true, false, true]);
        net.nodes[0].approving = false;
        net.lock(0, true);
        let round = |net: &mut Net, lost: &[usize]| {
            let mut seen = 0;
            net.round(|sender, receiver, datagram| {
                let parsed = Tunn::parse_incoming_packet(datagram);
                let shown =
                    (sender, receiver) == (0, 1) && matches!(parsed, Ok(Packet::PacketData(_)));
                seen += usize::from(shown);
                shown && lost.contains(&seen)
            });
        };
        for guest in [1, 2] {
            net.join(guest, 0);
            net.tick(1);
        }
        for guest in [1, 2] {
            net.decide(0, guest, true);
        }
        net.tick(2);
        let (list, door, admission) = (1, 2, 3);
        round(&mut net, &[door, admission]);
        let joining = net.nodes[1].core.joining.as_ref().unwrap();
        let held = Roster::parse(&joining.list).unwrap();
        assert_eq!((held.players().len(), net.names(0, 0).len()), (2, 3));
        for missed in [door, admission] {
            round(&mut net, &[list, missed]);
            assert!(net.nodes[1].core.joining());
        }
        round(&mut net, &[door]);
        assert_eq!(net.names(1, 0), [name(0), name(1), name(2)]);
    }

    #[test]
    fn a_joiner_takes_only_a_list_that_names_it_and_its_inviter() {
        let mut net = Net::new(&[true, false, true]);
        net.nodes[0].approving = false;
        net.lock(0, true);
        net.join(1, 0);
        net.tick(1);
        net.decide(0, 1, true);
        net.tick(2);
        let foreign = {
            let (host, guest) = (&net.nodes[2].core, net.nodes[1].core.key());
            let mut roster = host.rosters[0].clone();
            roster
                .admit(guest, "Guest", 9, host.hosting[0].signer().unwrap())
                .unwrap();
            roster
        };
        let own = net.nodes[0].core.rosters[0].clone();
        for roster in [own, foreign] {
            let node = &mut net.nodes[0];
            let seat = node.core.guests.iter().position(Option::is_some);
            let (seat, digest) = (seat.unwrap(), roster.digest());
            let list = Message::List(roster.bytes());
            node.core.show(seat, &list, &mut node.out);
            let (token, signature) = node.core.vouch(seat, &digest).unwrap();
            let welcome = Message::Admit(node.core.key(), token, signature, digest);
            node.core.show(seat, &welcome, &mut node.out);
            net.pump();
            assert!(net.nodes[1].core.joining());
            assert!(!net.holds(1, 0) && !net.holds(1, 2));
        }
    }

    #[test]
    fn a_join_that_names_a_player_without_its_signature_gets_no_answer() {
        let mut net = Net::network(2);
        net.nodes
            .extend(Net::new(&[true, true, true]).nodes.split_off(2));
        let player = net.nodes[1].core.key();
        net.join(2, 0);
        let mut letter = net.letter(2).unwrap();
        letter.key = player;
        net.hand(letter);
        assert!(net.nodes[0].core.events().is_empty());
        net.nodes[0].approving = false;
        net.tick(1);
        net.decide(0, 2, true);
        let joining = net.nodes[2].core.joining.as_mut().unwrap();
        let request = joining.request.clone();
        let Some(Message::Join(proof, _, name)) = message::parse(&request) else {
            panic!("no join request");
        };
        let forged = Message::Join(proof, player, name);
        joining.request = message::build(&forged, Ipv4Addr::UNSPECIFIED, Ipv4Addr::UNSPECIFIED);
        let mut answers = 0;
        for _ in 0..6 {
            net.round(|sender, receiver, datagram| {
                let parsed = Tunn::parse_incoming_packet(datagram);
                let shown =
                    (sender, receiver) == (0, 2) && matches!(parsed, Ok(Packet::PacketData(_)));
                answers += usize::from(shown);
                false
            });
        }
        assert_eq!(answers, 0);
        assert!(net.nodes[2].core.joining());
        assert!(net.nodes[2].core.joining.as_ref().unwrap().from.is_some());
    }

    #[test]
    fn a_join_under_a_name_the_launcher_would_not_write_gets_no_answer() {
        for odd in ["", "A b", "seventeen-letters"] {
            let mut net = Net::new(&[true, false]);
            net.nodes[0].approving = false;
            net.nodes[1].core.name = odd.to_owned();
            net.join(1, 0);
            net.tick(5);
            assert!(
                net.nodes[0].core.applicants(&net.id(0)).is_empty(),
                "{odd:?}"
            );
            assert!(net.nodes[1].core.joining(), "{odd:?}");
            assert!(net.events(1).is_empty(), "{odd:?}");
        }
    }

    #[test]
    fn a_host_that_starts_or_is_renamed_under_a_new_name_lists_it() {
        let mut net = Net::network(2);
        let listed =
            |net: &Net, node: usize| net.roster(node, node).unwrap().players()[0].name.clone();
        let secret = &net.nodes[0].secret;
        let (identity, network) = (Identity::new(secret).unwrap(), hosted(secret));
        let rosters = net.nodes[0].core.rosters().to_vec();
        net.nodes[0].core = Core::new(
            identity,
            vec![network],
            &[],
            &[],
            "Started",
            rosters,
            &[],
            Vec::new(),
            [9; 32],
            1,
            net.now,
        );
        net.tick(1);
        assert_eq!(listed(&net, 0), "Started");
        net.events(1);
        net.act(1, |core, now, out| core.rename("Renamed", now, out));
        assert_eq!(listed(&net, 1), "Renamed");
        assert!(net.events(1).contains(&Event::Roster(net.id(1))));
    }

    #[test]
    fn a_marked_stranger_is_shown_the_list_once_a_seat_and_only_for_a_packet_it_sealed() {
        let mut net = Net::network(2);
        net.cut = vec![(0, 1), (1, 0)];
        let removed = net.nodes[1].core.key();
        net.act(0, |core, now, out| {
            core.remove(&core.first(), &removed, now, out)
        });
        net.cut.clear();
        net.nodes[1].core.hosting.truncate(1);
        let (mut shown, mut probed) = (0, false);
        let round = |net: &mut Net, shown: &mut usize| {
            net.round(|sender, receiver, datagram| {
                let list = (sender, receiver) == (0, 1) && datagram.len() > 150;
                *shown += usize::from(list);
                list
            });
        };
        for _ in 0..PATH_SILENCE.as_secs() + 6 {
            round(&mut net, &mut shown);
            let noticed = |seat: &Option<Guest>| seat.as_ref().is_some_and(|guest| guest.notice);
            let seat = net.nodes[0].core.guests.iter().position(noticed);
            if let Some(seat) = seat.filter(|_| !probed) {
                probed = true;
                assert_eq!(shown, 0);
                let mut junk = [0; 32];
                junk[0] = 4;
                let index = (GUESTS + seat as u32) ^ net.nodes[0].core.mask;
                junk[4..8].copy_from_slice(&(index << 8).to_le_bytes());
                let (from, now) = (net.nodes[1].public, net.now);
                let node = &mut net.nodes[0];
                node.core.datagram(from, &junk, now, &mut node.out);
                assert!(node.out.sent.is_empty());
            }
        }
        assert!(probed);
        assert_eq!(shown, 1);
        net.nodes[1].public = "203.0.113.77:4000".parse().unwrap();
        for _ in 0..KNOCK_IDLE.as_secs() + 2 {
            round(&mut net, &mut shown);
        }
        let to = net.nodes[1].public;
        let moved = |seat: &Option<Guest>| seat.as_ref().is_some_and(|guest| guest.from == to);
        assert!(!net.nodes[0].core.guests.iter().any(moved));
        assert_eq!(shown, 1);
        for _ in 0..GUEST_LIFE.as_secs() + KNOCK_IDLE.as_secs() {
            round(&mut net, &mut shown);
        }
        assert_eq!(shown, 2);
        assert_eq!(net.names(1, 0).len(), 2);
    }

    #[test]
    fn an_admission_reaches_every_player_at_once() {
        let mut net = Net::new(&[true; 3]);
        net.join(1, 0);
        net.tick(5);
        net.nodes[0].approving = false;
        net.lock(0, true);
        net.join(2, 0);
        net.tick(2);
        net.decide(0, 2, true);
        net.tick(2);
        net.events(0);
        net.events(2);
        net.tick(1);
        assert_eq!(net.names(1, 0), [name(0), name(1), name(2)]);
        net.tick(2);
        let (host, inviter, guest) = (net.key(0), net.nodes[0].public, net.key(2));
        let events = net.events(2);
        let place = |event: Event| events.iter().position(|other| *other == event);
        let joined = place(Event::Roster(net.id(0)));
        assert!(joined.is_some() && joined < place(Event::Path(host, inviter)));
        let admitted = Event::Path(guest, net.nodes[2].public);
        assert!(net.events(0).contains(&admitted));
    }

    #[test]
    fn a_notice_seat_moves_only_until_its_notice_was_shown() {
        let mut net = Net::new(&[true]);
        let (now, core) = (net.now, &mut net.nodes[0].core);
        let first: SocketAddr = "198.51.100.7:4000".parse().unwrap();
        let second: SocketAddr = "198.51.100.8:4000".parse().unwrap();
        core.seat([7; 32], first, b"one", None, now).unwrap();
        let moved = core.seat([7; 32], second, b"two", None, now).unwrap();
        assert_eq!(core.guests[moved].as_ref().unwrap().from, second);
        core.guests[moved].as_mut().unwrap().served = Some(now);
        assert_eq!(core.seat([7; 32], first, b"three", None, now), None);
        assert_eq!(core.seat([7; 32], second, b"four", None, now), Some(moved));
        let guest = core.seat([8; 32], first, b"five", Some(0), now).unwrap();
        core.guests[guest].as_mut().unwrap().served = Some(now);
        let away = core.seat([8; 32], second, b"six", Some(0), now).unwrap();
        assert_eq!(core.guests[away].as_ref().unwrap().from, second);
    }

    #[test]
    fn a_host_who_lets_a_removed_player_back_during_its_join_has_it_back() {
        let mut net = Net::network(3);
        net.cut = vec![(0, 2), (2, 0), (1, 2), (2, 1)];
        net.tick(PATH_SILENCE.as_secs() + 2);
        let (network, removed) = (net.id(0), net.nodes[2].core.key());
        net.act(0, |core, now, out| {
            core.remove(&core.first(), &removed, now, out)
        });
        net.join(2, 0);
        net.cut = vec![(0, 2), (2, 0)];
        net.events(2);
        net.tick(DIGEST_BEATS + 2);
        assert!(net.events(2).contains(&Event::Removed(network)));
        assert!(!net.holds(2, 0));
        net.cut.clear();
        net.events(2);
        net.tick(5);
        assert!(net.events(2).contains(&Event::Roster(network)));
        assert!(net.holds(2, 0));
        assert_eq!(net.names(0, 0).len(), 3);
    }

    #[test]
    fn a_network_left_during_a_join_through_the_host_code_stays_left() {
        let mut net = Net::network(2);
        net.cut = vec![(0, 1), (1, 0)];
        net.tick(PATH_SILENCE.as_secs() + 2);
        net.join(1, 0);
        net.part(1, 0);
        net.cut.clear();
        net.events(1);
        net.tick(5);
        assert!(!net.nodes[1].core.joining());
        assert!(!net.events(1).contains(&Event::Roster(net.id(0))));
        assert!(!net.holds(1, 0));
        net.tick(KNOCK_IDLE.as_secs() + 5);
        assert_eq!(net.names(0, 0), [name(0)]);
    }

    #[test]
    fn a_marked_host_of_a_farewell_gets_the_list_and_the_leave() {
        let mut net = Net::new(&[true, true]);
        net.join(0, 1);
        net.tick(5);
        net.join(1, 0);
        net.tick(5);
        net.cut = vec![(0, 1), (1, 0)];
        let second = net.key(1);
        net.act(0, |core, now, out| {
            core.remove(&core.first(), &second, now, out)
        });
        net.part(0, 1);
        assert!(net.holds(1, 0));
        assert_eq!(net.names(1, 1), [name(0), name(1)]);
        net.cut.clear();
        net.events(1);
        net.tick(KNOCK_IDLE.as_secs() + 5);
        assert!(net.events(1).contains(&Event::Removed(net.id(0))));
        assert!(!net.holds(1, 0));
        assert_eq!(net.names(1, 1), [name(1)]);
    }

    #[test]
    fn a_differing_digest_is_answered_with_the_list_at_a_growing_pause() {
        let mut net = Net::network(2);
        let own = net.nodes[0].core.rosters[0].digest();
        let lists = |net: &mut Net, later: u64, digest: [u8; 32]| {
            net.now += Duration::from_secs(later);
            let (host, network) = (net.address(0), net.id(0));
            let node = &mut net.nodes[1];
            let slot = node.core.slot(host).unwrap();
            node.core
                .tell(slot, &Message::Digest(network, digest), &mut node.out);
            let mut lists = 0;
            net.deliver(|sender, receiver, datagram| {
                lists += usize::from((sender, receiver) == (0, 1) && datagram.len() > 150);
                false
            });
            lists
        };
        assert_eq!(lists(&mut net, 0, [1; 32]), 1);
        assert_eq!(lists(&mut net, 0, [1; 32]), 0);
        assert_eq!(lists(&mut net, 3, [1; 32]), 0);
        assert_eq!(lists(&mut net, 1, [1; 32]), 1);
        assert_eq!(lists(&mut net, 1, [2; 32]), 0);
        assert_eq!(lists(&mut net, 1, [2; 32]), 1);
        assert_eq!(lists(&mut net, 2, own), 0);
        assert_eq!(lists(&mut net, 0, [2; 32]), 1);
    }

    #[test]
    fn a_change_gets_at_least_the_start_serial_of_the_session() {
        let mut net = Net::network(2);
        let serial = |net: &Net| {
            let bytes = net.nodes[0].core.rosters[0].bytes();
            u64::from_be_bytes(std::array::from_fn(|index| bytes[index]))
        };
        assert!(serial(&net) < 100);
        let secret = &net.nodes[0].secret;
        let (identity, network) = (Identity::new(secret).unwrap(), hosted(secret));
        let rosters = net.nodes[0].core.rosters().to_vec();
        net.nodes[0].core = Core::new(
            identity,
            vec![network],
            &[],
            &[],
            &name(0),
            rosters,
            &[],
            Vec::new(),
            [9; 32],
            5000,
            net.now,
        );
        let player = net.nodes[1].core.key();
        net.act(0, |core, now, out| {
            core.remove(&core.first(), &player, now, out)
        });
        assert_eq!(serial(&net), 5000);
    }

    #[test]
    fn an_applicant_accepted_after_the_network_filled_up_reads_that_it_is_full() {
        let mut net = Net::new(&[true, false]);
        net.nodes[0].approving = false;
        net.lock(0, true);
        net.join(1, 0);
        net.tick(3);
        fill(&mut net.nodes[0].core, "Guest");
        net.decide(0, 1, true);
        net.events(1);
        net.tick(3);
        assert_eq!(net.events(1), [Event::Refused(Refusal::Full)]);
    }

    #[test]
    fn a_join_under_the_own_key_or_a_key_without_a_tunnel_key_gets_no_answer() {
        let mut net = Net::new(&[true, false]);
        net.nodes[0].approving = false;
        net.join(0, 0);
        net.tick(5);
        assert!(net.nodes[0].core.joining());
        assert!(net.nodes[0].core.applicants(&net.id(0)).is_empty());
        net.nodes[0].core.cancel();
        net.join(1, 0);
        let mut neutral = [0; 32];
        neutral[0] = 1;
        let mut proof = [0; 64];
        proof[0] = 1;
        let mut letter = net.letter(1).unwrap();
        let joining = net.nodes[1].core.joining.as_ref().unwrap();
        let said = transcript(&joining.guest, &joining.boot);
        assert!(verify(&Bytes(neutral), &said, &Bytes(proof)));
        (letter.key, letter.proof) = (Bytes(neutral), Bytes(proof));
        net.hand(letter);
        assert!(net.nodes[0].core.applicants(&net.id(0)).is_empty());
        assert!(net.nodes[0].core.events().is_empty());
    }

    #[test]
    fn a_player_is_heard_with_a_few_lists_a_second() {
        let mut net = Net::network(3);
        let (older, guest) = (
            net.nodes[0].core.rosters[0].bytes().to_vec(),
            net.address(1),
        );
        let removed = net.nodes[2].core.key();
        net.cut = vec![(0, 1)];
        net.act(0, |core, now, out| {
            core.remove(&core.first(), &removed, now, out)
        });
        net.cut.clear();
        let newer = net.nodes[0].core.rosters[0].bytes().to_vec();
        assert_eq!(net.names(1, 0).len(), 3);
        net.act(0, |core, _, out| {
            let slot = core.slot(guest).unwrap();
            for _ in 0..LIST_BUDGET {
                core.tell(slot, &Message::List(&older), out);
            }
            core.tell(slot, &Message::List(&newer), out);
        });
        assert_eq!(net.names(1, 0).len(), 3);
        net.now += BEAT;
        net.act(0, |core, _, out| {
            let slot = core.slot(guest).unwrap();
            core.tell(slot, &Message::List(&newer), out);
        });
        assert_eq!(net.names(1, 0).len(), 2);
    }

    #[test]
    fn a_declined_player_who_shares_another_network_with_the_host_reads_it_at_once() {
        let mut net = Net::new(&[true; 3]);
        for guest in [0, 1] {
            net.join(guest, 2);
            net.tick(5);
        }
        net.tick(10);
        assert_eq!(net.link(1, 0), Link::Direct);
        net.nodes[0].approving = false;
        net.lock(0, true);
        net.join(1, 0);
        net.tick(3);
        net.decide(0, 1, false);
        net.events(1);
        net.tick(2);
        assert_eq!(net.events(1), [Event::Refused(Refusal::Declined)]);
    }

    #[test]
    fn a_code_stays_the_same_in_every_network_and_always_adds_to_the_network_of_the_code() {
        let mut net = Net::new(&[true, true, true]);
        let code = net.code(1);
        net.join(1, 0);
        net.tick(5);
        assert_eq!(net.code(1), code);
        net.nodes[1].approving = false;
        net.lock(1, true);
        net.join(2, 1);
        net.tick(3);
        assert_eq!(asking(&net, 1, &net.id(1)), [net.key(2)]);
        net.nodes[1].approving = true;
        net.tick(5);
        assert!(!net.nodes[2].core.joining());
        assert_eq!(net.names(1, 1), [name(1), name(2)]);
        assert_eq!(net.names(2, 1), [name(1), name(2)]);
        assert_eq!(net.names(1, 0), [name(0), name(1)]);
        assert!(!net.holds(2, 0));
    }

    #[test]
    fn a_flood_of_openings_is_answered_with_cookies_instead_of_shutting_players_out() {
        let mut net = Net::network(2);
        let host = net.address(0);
        let slot = net.nodes[1].core.slot(host).unwrap();
        let (from, now) = (net.nodes[1].public, net.now);
        let mut openings = Vec::new();
        for _ in 0..HANDSHAKE_LIMIT + 20 {
            let mut buffer = [0; BUFFER];
            let peer = net.nodes[1].core.peers[slot].as_mut().unwrap();
            let opening = peer.tunnel.format_handshake_initiation(&mut buffer, true);
            if let TunnResult::WriteToNetwork(opening) = opening {
                openings.push(opening.to_vec());
            }
        }
        let node = &mut net.nodes[0];
        for opening in &openings {
            node.core.datagram(from, opening, now, &mut node.out);
        }
        let cookie = |sent: &[u8]| {
            matches!(
                Tunn::parse_incoming_packet(sent),
                Ok(Packet::PacketCookieReply(_))
            )
        };
        let sent = node.out.sent.iter();
        assert!(
            sent.filter(|(to, sent)| *to == from && cookie(sent))
                .count()
                > 0
        );
    }

    #[test]
    fn only_the_inviter_can_take_in_or_turn_away_a_joiner() {
        let mut net = Net::new(&[true, true, true]);
        net.join(1, 0);
        let joining = net.nodes[1].core.joining.as_ref().unwrap();
        let (host, forger) = (&net.nodes[0].core, &net.nodes[2].core);
        for decision in [
            vec![refusal_code(Refusal::Full)],
            host.rosters[0].digest().to_vec(),
            Vec::new(),
        ] {
            let said = ruling(&joining.guest, &joining.boot, &decision);
            let (real, forged) = (host.identity.sign(&said), forger.identity.sign(&said));
            assert!(joining.vouched(&host.key(), &host.hosting[0].door.token, &real, &decision));
            assert!(!joining.vouched(
                &forger.key(),
                &forger.hosting[0].door.token,
                &forged,
                &decision
            ));
            assert!(!joining.vouched(
                &forger.key(),
                &host.hosting[0].door.token,
                &forged,
                &decision
            ));
            assert!(!joining.vouched(&host.key(), &host.hosting[0].door.token, &forged, &decision));
        }
    }

    #[test]
    fn whoever_holds_a_code_cannot_pass_for_its_host() {
        for full in [false, true] {
            let mut net = Net::new(&[true, true, true]);
            net.nodes[0].approving = false;
            net.lock(0, true);
            let secret = net.code(0);
            net.join(1, 0);
            let letter = net.letter(1).unwrap();
            let (joiner, forger, now) = (net.nodes[1].public, net.nodes[2].public, net.now);
            let core = &mut net.nodes[2].core;
            (core.hosting[0].door.invite, core.hosting[0].boot) = (secret, boot(&secret));
            core.hosting[0].boot_public = PublicKey::from(&core.hosting[0].boot);
            core.hosting[0].boot_guard = Arc::new(RateLimiter::new(
                &core.hosting[0].boot_public,
                GUEST_HANDSHAKES,
            ));
            core.hosting[0].requests.push(Request {
                applicant: Applicant {
                    identity: letter.key,
                    name: letter.name,
                },
                guest: letter.guest,
                door: None,
                member: false,
                addresses: vec![joiner],
                created: letter.created,
                since: now,
                accepted: true,
            });
            if full {
                fill(core, "Guest");
            }
            net.nodes[1].core.approach(letter.guest, &[forger]);
            net.tick(3);
            let joining = net.nodes[1].core.joining.as_ref();
            assert!(joining.is_some_and(|joining| joining.candidates.is_empty()));
            assert!(!net.holds(1, 2));
            net.decide(0, 1, true);
            net.tick(5);
            assert!(net.holds(1, 0) && !net.holds(1, 2));
        }
    }

    #[test]
    fn a_silent_answer_keeps_the_hosts_addresses_and_a_forged_one_drops_its_sender() {
        let mut net = Net::new(&[true, true]);
        let [own, other]: [SocketAddr; 2] =
            ["198.51.100.1:4000", "198.51.100.2:4000"].map(|text| text.parse().unwrap());
        net.join(1, 0);
        let guest = net.letter(1).unwrap().guest;
        net.nodes[1].core.approach(guest, &[own, other]);
        let joining = net.nodes[1].core.joining.as_mut().unwrap();
        assert_eq!(joining.candidates, [own, other]);
        joining.from = Some(own);
        joining.doubt(false);
        assert_eq!(joining.candidates, [own, other]);
        assert_eq!(joining.from, None);
        joining.from = Some(other);
        joining.doubt(true);
        assert_eq!(joining.candidates, [own]);
        assert_eq!(joining.from, None);
    }

    #[test]
    fn a_verdict_for_an_earlier_join_leaves_the_current_one_alone() {
        let mut net = Net::new(&[true, true, true]);
        net.join(2, 0);
        let (earlier, host) = (net.letter(2).unwrap().guest, net.nodes[0].public);
        net.join(2, 1);
        let core = &mut net.nodes[2].core;
        core.approach(earlier, &[host]);
        core.refused(earlier, Refusal::Declined);
        let joining = core.joining.as_ref();
        assert!(joining.is_some_and(|joining| joining.candidates.is_empty()));
        assert!(core.events().is_empty());
    }

    #[test]
    fn a_joiner_learns_the_host_only_from_its_reply_and_never_from_a_punch() {
        let mut net = Net::new(&[false, true]);
        net.nodes[0].approving = false;
        net.lock(0, true);
        net.join(1, 0);
        net.tick(2);
        let (from, now) = (net.nodes[0].public, net.now);
        let node = &mut net.nodes[1];
        node.core.datagram(from, &PUNCH, now, &mut node.out);
        assert!(node.core.joining.as_ref().unwrap().candidates.is_empty());
        net.tick(5);
        assert!(net.nodes[1].reached.is_empty());
        net.decide(0, 1, true);
        net.tick(5);
        assert!(net.holds(1, 0));
        assert_eq!(net.names(0, 0), [name(0), name(1)]);
    }

    #[test]
    fn a_joiner_knocks_at_the_host_at_once_and_then_once_a_second() {
        let mut net = Net::new(&[true, true]);
        net.join(1, 0);
        let (host, start) = (net.nodes[0].public, net.now);
        let node = &mut net.nodes[1];
        node.core.tick(start, &mut node.out);
        let guest = node.core.joining.as_ref().unwrap().guest;
        node.core.approach(guest, &[host]);
        let mut knocks = Vec::new();
        for step in 0..17 {
            node.core
                .tick(start + Duration::from_millis(250) * step, &mut node.out);
            if node
                .out
                .sent
                .drain(..)
                .any(|(to, sent)| to == host && opens(&sent))
            {
                knocks.push(step);
            }
        }
        assert_eq!(knocks, [0, 4, 8, 12, 16]);
    }

    #[test]
    fn a_joiner_answers_a_punch_from_another_port_of_an_address_in_the_reply() {
        let mut net = Net::new(&[true, true]);
        net.join(1, 0);
        let (host, now) = (net.nodes[0].public, net.now);
        let other = SocketAddr::new(host.ip(), host.port() ^ 1);
        let stranger: SocketAddr = "198.51.100.99:4000".parse().unwrap();
        let node = &mut net.nodes[1];
        let guest = node.core.joining.as_ref().unwrap().guest;
        node.core.approach(guest, &[host]);
        for from in [stranger, other, stranger] {
            node.core.datagram(from, &PUNCH, now, &mut node.out);
        }
        node.core.datagram(host, &[0x80; 8], now, &mut node.out);
        node.core.tick(now, &mut node.out);
        let knocks = node.out.sent.drain(..).filter(|(_, sent)| opens(sent));
        let knocks: Vec<SocketAddr> = knocks.map(|(to, _)| to).collect();
        assert_eq!(knocks, [host, other]);
        assert_eq!(node.core.joining.as_ref().unwrap().candidates, [host]);
    }

    #[test]
    fn a_player_links_while_a_flood_of_openings_goes_on() {
        let mut net = Net::network(2);
        net.restart(1);
        let attacker: SocketAddr = "198.51.100.9:4000".parse().unwrap();
        let target = net.nodes[0].core.public;
        let mut flood = Tunn::new(StaticSecret::from([7; 32]), target, None, None, 1, None);
        for _ in 0..8 {
            net.now += Duration::from_secs(1);
            let now = net.now;
            let node = &mut net.nodes[0];
            node.core.tick(now, &mut node.out);
            for _ in 0..HANDSHAKE_LIMIT + 50 {
                let mut buffer = [0; BUFFER];
                let opening = flood.format_handshake_initiation(&mut buffer, true);
                if let TunnResult::WriteToNetwork(opening) = opening {
                    node.core.datagram(attacker, opening, now, &mut node.out);
                }
            }
            let node = &mut net.nodes[1];
            node.core.tick(now, &mut node.out);
            net.pump();
        }
        assert_eq!(net.link(0, 1), Link::Direct);
        assert_eq!(net.link(1, 0), Link::Direct);
    }

    #[test]
    fn a_knock_back_toward_a_player_already_in_the_network_is_ignored() {
        let mut net = Net::new(&[true, true]);
        net.join(1, 0);
        net.tick(7);
        assert_eq!(net.link(0, 1), Link::Direct);
        let stray: SocketAddr = "192.168.1.5:4000".parse().unwrap();
        let addresses = vec![net.nodes[1].public, stray];
        net.accept(0, addresses);
        assert!(net.nodes[0].core.punches.is_empty());
    }

    #[test]
    fn an_admission_ends_the_knock_back_with_its_exact_address_first() {
        let mut net = Net::new(&[true, false]);
        let guest = net.nodes[1].public;
        let neighbor = SocketAddr::new(guest.ip(), guest.port() - 1);
        net.accept(0, vec![neighbor]);
        net.accept(0, vec![guest]);
        net.join(1, 0);
        net.tick(5);
        assert_eq!(net.names(0, 0), [name(0), name(1)]);
        let pending: Vec<&Vec<SocketAddr>> = net.nodes[0]
            .core
            .punches
            .iter()
            .map(|punch| &punch.targets)
            .collect();
        assert_eq!(pending, [&vec![neighbor]]);
    }

    #[test]
    fn players_who_enter_each_others_codes_join_each_others_networks() {
        for open in [[false, false], [true, true], [true, false], [false, true]] {
            let mut net = Net::new(&open);
            net.join(1, 0);
            net.join(0, 1);
            net.tick(12);
            assert!(!net.nodes[0].core.joining() && !net.nodes[1].core.joining());
            for (node, other) in [(0, 1), (1, 0)] {
                assert_eq!(net.names(node, node), [name(0), name(1)]);
                assert_eq!(net.names(node, other), [name(0), name(1)]);
                assert!(net.events(node).contains(&Event::Roster(net.id(other))));
            }
            assert_eq!(
                (net.link(0, 1), net.link(1, 0)),
                (Link::Direct, Link::Direct)
            );
            assert_eq!(net.nodes[0].core.peers.iter().flatten().count(), 1);
        }
    }

    #[test]
    fn a_mutual_join_waits_for_both_approvals() {
        let mut net = Net::new(&[true, true]);
        for node in [0, 1] {
            net.nodes[node].approving = false;
            net.lock(node, true);
        }
        net.join(1, 0);
        net.join(0, 1);
        net.tick(6);
        assert!(net.nodes[0].core.joining() && net.nodes[1].core.joining());
        for (node, other) in [(0, 1), (1, 0)] {
            assert_eq!(asking(&net, node, &net.id(node)), [net.key(other)]);
        }
        net.decide(0, 1, true);
        net.tick(3);
        assert!(net.nodes[0].core.joining() && !net.nodes[1].core.joining());
        assert!(net.holds(1, 0) && !net.holds(0, 1));
        net.decide(1, 0, true);
        net.tick(3);
        assert!(!net.nodes[0].core.joining() && net.holds(0, 1));
    }

    #[test]
    fn a_host_who_is_joining_elsewhere_still_admits_other_players() {
        let mut net = Net::new(&[true, false, false]);
        net.nodes[2].approving = false;
        net.lock(2, true);
        net.join(0, 2);
        net.join(1, 0);
        net.tick(8);
        assert!(net.nodes[0].core.joining());
        assert_eq!(net.names(0, 0), [name(0), name(1)]);
        assert!(net.holds(1, 0));
    }

    #[test]
    fn a_player_with_a_new_address_is_followed() {
        let mut net = Net::new(&[true, false]);
        net.join(1, 0);
        net.tick(5);
        net.events(0);
        let moved: SocketAddr = "203.0.113.77:4000".parse().unwrap();
        net.nodes[1].public = moved;
        net.nodes[1].reached.clear();
        net.tick(20);
        assert_eq!(
            (net.link(0, 1), net.link(1, 0)),
            (Link::Direct, Link::Direct)
        );
        let guest = net.nodes[1].core.key();
        assert!(net.events(0).contains(&Event::Path(guest, moved)));
        let sent = net.send(0, net.address(1), (MATCH, MATCH), b"followed");
        assert_eq!(net.frames(1)[0][ETHERNET..], sent);
    }

    #[test]
    fn a_host_that_starts_with_an_older_list_takes_the_newer_one_from_a_player() {
        let mut net = Net::new(&[true; 3]);
        net.join(1, 0);
        net.tick(5);
        let older = net.nodes[0].core.rosters().to_vec();
        net.join(2, 0);
        net.tick(8);
        net.resume(0, older, &[]);
        assert_eq!(net.names(0, 0), [name(0), name(1)]);
        net.tick(KNOCK_IDLE.as_secs() + 2 * DIGEST_BEATS);
        assert_eq!(net.names(0, 0), [name(0), name(1), name(2)]);
        assert_eq!(net.link(0, 2), Link::Direct);
    }

    #[test]
    fn an_older_list_and_the_list_of_another_network_change_nothing() {
        let mut net = Net::network(3);
        let older = net.roster(1, 0).unwrap().bytes().to_vec();
        let removed = net.nodes[2].core.key();
        net.act(0, |core, now, out| {
            core.remove(&core.first(), &removed, now, out)
        });
        assert_eq!(net.names(1, 0), [name(0), name(1)]);
        let (player, stranger) = (net.key(1), Identity::new(&secret()).unwrap());
        let other = Roster::found(&stranger, player, "Other", u64::MAX / 2).unwrap();
        let host = net.address(0);
        assert_eq!(net.link(1, 0), Link::Direct);
        for list in [older.as_slice(), other.bytes(), &older[..older.len() - 1]] {
            net.events(0);
            net.act(1, |core, _, out| {
                let slot = core.slot(host).unwrap();
                core.tell(slot, &Message::List(list), out);
            });
            assert_eq!(net.names(0, 0), [name(0), name(1)]);
            assert!(net.events(0).is_empty());
        }
    }

    #[test]
    fn a_full_list_fits_the_common_mtu_even_through_a_relay_over_ipv6() {
        let mut net = Net::network(3);
        net.cut = vec![(0, 2), (2, 0)];
        net.tick(PATH_SILENCE.as_secs() + 6);
        assert_eq!(net.link(0, 2), Link::Relayed);
        let (now, node) = (net.now, &mut net.nodes[0]);
        fill(&mut node.core, "Sixteen-letters.");
        for player in node.core.rosters[0].players().to_vec() {
            let network = node.core.hosting[0].signer().unwrap();
            let roster = &mut node.core.rosters[0];
            roster.rename(&player.key, "Sixteen-letters.", 1, network);
        }
        node.out.sent.clear();
        node.core.spread(&node.core.first(), now, &mut node.out);
        let list = node.core.rosters[0].bytes().len();
        let direct = list + message::WRAP - 4 + TUNNEL_OVERHEAD;
        let relayed = direct + message::WRAP + TUNNEL_OVERHEAD;
        let sizes = node.out.sent.iter().map(|(_, sealed)| sealed.len());
        let mut sent: Vec<usize> = sizes.collect();
        sent.sort_unstable();
        assert_eq!(sent, [direct, relayed]);
        assert!(relayed + 48 <= 1500, "{relayed} bytes");
        assert_eq!(relayed + 48, 1489);
        let network = node.core.hosting[0].signer().unwrap();
        let full = &node.core.rosters[0];
        let mut fresh = Roster::found(network, full.host(), "Sixteen-letters.", 1).unwrap();
        for player in full.players() {
            fresh.add(player.key, &player.name).unwrap();
        }
        assert_eq!(fresh.players().len(), NETWORK_LIMIT);
        assert!(2 * 32 + fresh.unlisted().len() < list);
        net.pump();
        assert_eq!(net.roster(2, 0), net.roster(0, 0));
    }

    #[test]
    fn a_repeated_hint_without_a_new_address_does_not_renew_the_search() {
        let mut net = Net::network(2);
        let guest = net.address(1);
        let slot = net.nodes[0].core.slot(guest).unwrap();
        let first: SocketAddr = "198.51.100.7:4000".parse().unwrap();
        let second: SocketAddr = "198.51.100.8:4000".parse().unwrap();
        let eager = |net: &Net| net.nodes[0].core.peers[slot].as_ref().unwrap().eager;
        let start = net.now;
        net.nodes[0].core.hint(slot, &[first], start);
        assert_eq!(eager(&net), start + EAGER);
        let later = start + Duration::from_secs(3);
        net.nodes[0].core.hint(slot, &[first], later);
        assert_eq!(eager(&net), start + EAGER);
        net.nodes[0].core.hint(slot, &[first, second], later);
        assert_eq!(eager(&net), later + EAGER);
    }

    #[test]
    fn players_introduce_players_behind_routers_to_each_other() {
        let mut net = Net::new(&[true, false, false]);
        net.join(1, 0);
        net.tick(5);
        net.join(2, 0);
        net.tick(12);
        assert_eq!(net.names(1, 0), [name(0), name(1), name(2)]);
        assert_eq!(
            (net.link(1, 2), net.link(2, 1)),
            (Link::Direct, Link::Direct)
        );
        let target = net.address(2);
        let sent = net.send(1, target, (MATCH, MATCH), b"direct");
        assert_eq!(net.frames(2)[0][ETHERNET..], sent);
    }

    #[test]
    fn a_pair_without_a_direct_path_plays_through_a_player() {
        let mut net = Net::new(&[true, false, false]);
        net.cut = vec![(1, 2), (2, 1)];
        net.join(1, 0);
        net.tick(5);
        net.join(2, 0);
        net.tick(12);
        assert_eq!(
            (net.link(1, 2), net.link(2, 1)),
            (Link::Relayed, Link::Relayed)
        );
        let (first, second) = (net.address(1), net.address(2));
        let large = vec![7; 1254];
        let there = net.send(1, second, (MATCH, MATCH), &large);
        assert_eq!(there.len(), 1282);
        assert_eq!(net.frames(2)[0][ETHERNET..], there);
        let back = net.send(2, first, (MATCH, MATCH), b"back");
        assert_eq!(net.frames(1)[0][ETHERNET..], back);
        assert!(net.frames(0).is_empty());
        net.send(1, LAST, (SEARCH, DISCOVERY), b"search");
        assert_eq!((net.frames(0).len(), net.frames(2).len()), (1, 1));
        net.cut.clear();
        net.tick(20);
        assert_eq!(
            (net.link(1, 2), net.link(2, 1)),
            (Link::Direct, Link::Direct)
        );
    }

    #[test]
    fn a_player_relays_at_most_its_budget_per_second() {
        let mut net = Net::new(&[true, false, false]);
        net.cut = vec![(1, 2), (2, 1)];
        net.join(1, 0);
        net.tick(5);
        net.join(2, 0);
        net.tick(12);
        let second = net.address(2);
        for _ in 0..RELAY_BUDGET + 100 {
            net.send(1, second, (MATCH, MATCH), b"x");
        }
        let carried = net.frames(2).len();
        assert!(carried > 0 && carried <= RELAY_BUDGET as usize, "{carried}");
        net.tick(1);
        net.frames(2);
        net.send(1, second, (MATCH, MATCH), b"x");
        assert_eq!(net.frames(2).len(), 1);
    }

    #[test]
    fn the_largest_packet_and_an_oversized_request_do_not_stop_a_relay() {
        let mut net = Net::new(&[true, false, false]);
        net.cut = vec![(1, 2), (2, 1)];
        net.join(1, 0);
        net.tick(5);
        net.join(2, 0);
        net.tick(12);
        assert_eq!(net.link(1, 2), Link::Relayed);
        let target = net.address(2);
        let full = net.send(1, target, (MATCH, MATCH), &vec![7; PACKET_LIMIT - 28]);
        assert_eq!(full.len(), PACKET_LIMIT);
        assert_eq!(net.frames(2)[0][ETHERNET..], full);

        let (own, relay) = (net.address(1), net.address(0));
        let to = net.nodes[0].public;
        let node = &mut net.nodes[1];
        let slot = node.core.slot(relay).unwrap();
        let peer = node.core.peers[slot].as_mut().unwrap();
        let huge = message::build(&Message::Relay(target, &[9; 1540]), own, relay);
        let mut room = [0; 2048];
        let TunnResult::WriteToNetwork(sealed) = peer.tunnel.encapsulate(&huge, &mut room) else {
            panic!("no session");
        };
        node.out.send(to, sealed);
        net.pump();
        let sent = net.send(1, target, (MATCH, MATCH), b"still relayed");
        assert_eq!(net.frames(2)[0][ETHERNET..], sent);
    }

    #[test]
    fn a_dead_direct_path_falls_back_to_a_player_and_recovers() {
        let mut net = Net::network(3);
        assert_eq!(
            (net.link(1, 2), net.link(2, 1)),
            (Link::Direct, Link::Direct)
        );
        net.cut = vec![(1, 2), (2, 1)];
        net.tick(PATH_SILENCE.as_secs() + 6);
        assert_eq!(
            (net.link(1, 2), net.link(2, 1)),
            (Link::Relayed, Link::Relayed)
        );
        let target = net.address(2);
        let sent = net.send(1, target, (MATCH, MATCH), b"relayed");
        assert_eq!(net.frames(2)[0][ETHERNET..], sent);
        net.cut.clear();
        net.tick(3);
        assert_eq!(
            (net.link(1, 2), net.link(2, 1)),
            (Link::Direct, Link::Direct)
        );
    }

    #[test]
    fn an_idle_player_is_asked_every_twenty_five_seconds_and_a_playing_one_every_second() {
        let mut net = Net::network(2);
        net.tick(2 * EAGER.as_secs());
        let watched = [
            Message::Ping(0, false),
            Message::Links(vec![LAST]),
            digest(&net.nodes[0].core.rosters[0]),
        ];
        let fast = IDLE_BEATS - 2;
        assert_eq!(net.sent(2 * IDLE_BEATS, (0, 1), None, &watched), [2, 2, 2]);
        assert_eq!(net.sent(10, (0, 1), Some(1), &watched)[0], 10);
        let sent = net.sent(fast, (0, 1), None, &watched);
        let least = [fast, fast / LINKS_BEATS, fast / DIGEST_BEATS].map(|least| least as usize);
        assert!(sent[0] == least[0] && sent[1] >= least[1] && sent[2] >= least[2]);
        assert_eq!(net.sent(2 * IDLE_BEATS, (0, 1), None, &watched), [2, 2, 2]);
        assert_eq!(net.sent(10, (0, 1), Some(0), &watched)[0], 10);
        assert_eq!(net.link(0, 1), Link::Direct);
    }

    #[test]
    fn a_lost_idle_ping_is_asked_again_within_a_second_and_a_dead_path_still_ends() {
        let mut net = Net::network(2);
        net.tick(2 * EAGER.as_secs());
        net.events(0);
        let size = message::build(&Message::Ping(0, false), LAST, LAST).len() + TUNNEL_OVERHEAD;
        let mut pinged = Vec::new();
        for round in 0..=2 * IDLE_BEATS {
            net.round(|sender, receiver, datagram| {
                let ping = (sender, receiver) == (0, 1) && datagram.len() == size;
                if ping {
                    pinged.push(round);
                }
                ping && pinged.len() == 1
            });
            assert_eq!(net.link(0, 1), Link::Direct);
        }
        let first = pinged[0];
        assert_eq!(pinged, [first, first + 1, first + 1 + IDLE_BEATS]);
        let path = |event: &Event| matches!(event, Event::Path(..));
        assert!(!net.events(0).iter().any(path));
        net.cut = vec![(0, 1), (1, 0)];
        net.tick(IDLE_BEATS + PATH_SILENCE.as_secs() + 2);
        assert_eq!(
            (net.link(0, 1), net.link(1, 0)),
            (Link::Offline, Link::Offline)
        );
    }

    #[test]
    fn a_player_who_says_goodbye_shows_offline_at_once_and_is_found_again_on_its_return() {
        let mut net = Net::network(3);
        net.tick(EAGER.as_secs());
        net.act(2, |core, _, out| core.depart(out));
        assert_eq!(
            (net.link(0, 2), net.link(1, 2)),
            (Link::Offline, Link::Offline)
        );
        let tunnel = &net.peer(0, 2).tunnel;
        assert!(tunnel.time_since_last_handshake().is_none() && net.peer(0, 2).gone);
        assert_eq!(net.link(0, 1), Link::Direct);
        net.cut = vec![(0, 2), (2, 0), (1, 2), (2, 1)];
        net.tick(2 * IDLE_BEATS);
        assert_eq!(
            (net.shown(0, 2), net.shown(1, 2)),
            (Link::Offline, Link::Offline)
        );
        net.restart(2);
        net.cut.clear();
        net.tick(SEARCH_EVERY.as_secs() + 2);
        assert_eq!(
            (net.link(0, 2), net.link(2, 0)),
            (Link::Direct, Link::Direct)
        );
        assert_eq!(
            (net.link(1, 2), net.link(2, 1)),
            (Link::Direct, Link::Direct)
        );
        assert!(!net.peer(0, 2).gone);
    }

    #[test]
    fn a_goodbye_reaches_players_behind_a_relay_before_the_relay_hears_its_own() {
        let mut net = Net::network(3);
        net.cut = vec![(1, 2), (2, 1)];
        net.tick(EAGER.as_secs() + PATH_SILENCE.as_secs());
        assert_eq!(
            (net.link(1, 2), net.link(2, 1)),
            (Link::Relayed, Link::Relayed)
        );
        net.act(1, |core, _, out| core.depart(out));
        assert_eq!(
            (net.link(0, 1), net.link(2, 1)),
            (Link::Offline, Link::Offline)
        );
    }

    #[test]
    fn a_member_who_reaches_the_host_only_through_a_relay_learns_a_lock_it_missed() {
        let mut net = Net::new(&[true; 4]);
        for guest in 1..4 {
            net.join(guest, 0);
            net.tick(5);
        }
        net.join(2, 1);
        net.tick(10);
        let around = [(1, 2), (2, 1)];
        net.cut = around.to_vec();
        net.tick(EAGER.as_secs() + PATH_SILENCE.as_secs());
        assert_eq!(
            (net.link(1, 2), net.link(2, 1)),
            (Link::Relayed, Link::Relayed)
        );
        net.cut.extend([(0, 2), (2, 0), (3, 2), (2, 3)]);
        net.tick(IDLE_BEATS + PATH_SILENCE.as_secs() + 2);
        assert_eq!(net.link(1, 2), Link::Offline);
        net.act(1, |core, now, out| core.lock(&core.first(), true, now, out));
        net.cut = around.to_vec();
        let relayed = (Link::Relayed, Link::Relayed);
        for _ in 0..EAGER.as_secs() {
            if (net.link(1, 2), net.link(2, 1)) == relayed {
                break;
            }
            net.tick(1);
        }
        assert_eq!((net.link(1, 2), net.link(2, 1)), relayed);
        net.tick(1);
        let lock = |net: &Net| net.roster(2, 1).map(Roster::locked);
        assert_eq!(lock(&net), Some(true));
        assert_eq!(net.shown(2, 3), Link::Apart);
        net.cut.extend([(1, 0), (1, 3)]);
        net.act(1, |core, now, out| {
            core.lock(&core.first(), false, now, out)
        });
        net.cut = around.to_vec();
        assert_eq!(lock(&net), Some(true));
        net.tick(IDLE_BEATS + 1);
        assert_eq!(lock(&net), Some(false));
        assert_eq!(net.shown(2, 3), Link::Direct);
    }

    #[test]
    fn a_crashed_idle_player_shows_offline_everywhere_within_one_idle_ping_and_its_silence() {
        let mut net = Net::network(3);
        net.tick(2 * IDLE_BEATS);
        let size = message::build(&Message::Ping(0, false), LAST, LAST).len() + TUNNEL_OVERHEAD;
        let mut pinged = false;
        while !pinged {
            net.round(|sender, receiver, datagram| {
                pinged |= (sender, receiver) == (0, 2) && datagram.len() == size;
                false
            });
        }
        net.cut = vec![(0, 2), (2, 0), (1, 2), (2, 1)];
        net.tick(IDLE_BEATS + PATH_SILENCE.as_secs() + LINKS_BEATS + 1);
        assert_eq!(
            (net.shown(0, 2), net.shown(1, 2)),
            (Link::Offline, Link::Offline)
        );
    }

    #[test]
    fn a_list_changed_while_a_player_was_away_reaches_them_once_the_host_finds_them_again() {
        let mut net = Net::network(3);
        net.tick(EAGER.as_secs() + IDLE_BEATS);
        net.cut = vec![(0, 2), (2, 0), (1, 2), (2, 1)];
        net.tick(IDLE_BEATS + PATH_SILENCE.as_secs() + EAGER.as_secs());
        let searched = |net: &Net| {
            let core = &net.nodes[0].core;
            let slot = core.slot(net.address(2)).unwrap();
            core.peers[slot].as_ref().unwrap().searched
        };
        let before = searched(&net);
        while searched(&net) == before {
            net.tick(1);
        }
        net.restart(2);
        net.cut.clear();
        net.tick(2);
        assert_eq!(
            (net.link(0, 2), net.link(2, 0)),
            (Link::Offline, Link::Direct)
        );
        let removed = net.nodes[1].core.key();
        net.act(0, |core, now, out| {
            core.remove(&core.first(), &removed, now, out)
        });
        assert_eq!(net.names(2, 0).len(), 3);
        net.tick(SEARCH_EVERY.as_secs() + 1);
        assert_eq!(net.link(0, 2), Link::Direct);
        assert_eq!(net.names(2, 0).len(), 2);
    }

    #[test]
    fn an_older_list_is_answered_once_with_the_newer_one_and_only_to_players_it_lists() {
        let mut net = Net::new(&[true; 3]);
        net.join(1, 0);
        net.tick(5);
        net.join(0, 2);
        net.tick(10);
        assert_eq!(net.link(0, 2), Link::Direct);
        let older = net.nodes[0].core.rosters[0].bytes().to_vec();
        net.act(0, |core, now, out| core.lock(&core.first(), true, now, out));
        let newer = net.nodes[0].core.rosters[0].bytes().to_vec();
        let size = message::build(&Message::List(&newer), LAST, LAST).len() + TUNNEL_OVERHEAD;
        let host = net.address(0);
        let mut answered = Vec::new();
        for asker in [1, 2] {
            let node = &mut net.nodes[asker];
            let slot = node.core.slot(host).unwrap();
            node.core.tell(slot, &Message::List(&older), &mut node.out);
            let mut lists = 0;
            net.deliver(|sender, receiver, datagram| {
                let list = datagram.len() == size && (sender, receiver) == (0, asker);
                lists += usize::from(list);
                false
            });
            answered.push(lists);
        }
        assert_eq!(answered, [1, 0]);
    }

    #[test]
    fn a_one_way_path_is_never_used() {
        let mut net = Net::network(2);
        net.cut.push((0, 1));
        net.tick(PATH_SILENCE.as_secs() + 2);
        assert_eq!(
            (net.link(0, 1), net.link(1, 0)),
            (Link::Offline, Link::Offline)
        );
        let (first, second) = (net.address(0), net.address(1));
        net.send(0, second, (MATCH, MATCH), b"there");
        net.send(1, first, (MATCH, MATCH), b"back");
        assert!(net.frames(0).is_empty() && net.frames(1).is_empty());
        net.cut.clear();
        net.tick(3);
        assert_eq!(
            (net.link(0, 1), net.link(1, 0)),
            (Link::Direct, Link::Direct)
        );
    }

    #[test]
    fn the_host_removes_a_player_for_everyone() {
        let mut net = Net::network(3);
        let (removed, network) = (net.nodes[2].core.key(), net.id(0));
        net.events(2);
        net.act(1, |core, now, out| {
            core.remove(&network, &removed, now, out)
        });
        assert_eq!(net.names(1, 0), [name(0), name(1), name(2)]);
        net.act(0, |core, now, out| {
            core.remove(&core.first(), &removed, now, out)
        });
        assert_eq!(net.names(0, 0), [name(0), name(1)]);
        assert_eq!(net.names(1, 0), [name(0), name(1)]);
        assert!(net.events(2).contains(&Event::Removed(net.id(0))));
        assert!(!net.holds(2, 0));
        assert!(net.nodes[2].core.peers.iter().flatten().next().is_none());
        net.tick(3);
        let target = net.address(1);
        net.send(0, target, (MATCH, MATCH), b"still playing");
        assert_eq!(net.frames(1).len(), 1);
        assert!(net.frames(2).is_empty());
    }

    #[test]
    fn a_removed_player_stays_out_until_the_host_lets_it_in_again() {
        let mut net = Net::network(3);
        let old = net.code(0);
        let removed = net.nodes[1].core.key();
        net.act(0, |core, now, out| {
            core.remove(&core.first(), &removed, now, out)
        });
        net.tick(3);
        assert_eq!(net.code(0), old);
        assert!(!net.holds(1, 0));
        net.nodes[0].approving = false;
        net.lock(0, true);
        net.join(1, 0);
        net.tick(5);
        assert_eq!(net.nodes[0].core.applicants(&net.id(0)).len(), 1);
        net.nodes[0].approving = true;
        net.tick(5);
        assert_eq!(net.names(0, 0), [name(0), name(1), name(2)]);
        assert_eq!(net.names(2, 0), [name(0), name(1), name(2)]);
    }

    #[test]
    fn a_player_removed_while_away_learns_it_on_return() {
        for restarted in [false, true] {
            let mut net = Net::network(3);
            net.cut = vec![(0, 1), (1, 0), (1, 2), (2, 1)];
            let removed = net.nodes[1].core.key();
            net.act(0, |core, now, out| {
                core.remove(&core.first(), &removed, now, out)
            });
            net.tick(10);
            assert_eq!(net.names(2, 0), [name(0), name(2)]);
            assert_eq!(net.names(1, 0).len(), 3);
            if restarted {
                net.restart(0);
                net.restart(2);
            }
            net.events(1);
            net.cut.clear();
            net.tick(40);
            assert!(net.events(1).contains(&Event::Removed(net.id(0))));
            assert!(!net.holds(1, 0));
        }
    }

    #[test]
    fn a_leave_that_did_not_reach_the_host_is_told_when_the_host_knocks() {
        let mut net = Net::network(3);
        net.cut = vec![(0, 1), (1, 0), (1, 2), (2, 1)];
        net.tick(PATH_SILENCE.as_secs() + 2);
        net.part(1, 0);
        net.act(1, |core, now, _| core.join(&[9; 8], 7, now));
        net.cut.clear();
        net.tick(40);
        assert_eq!(net.names(0, 0).len(), 3);
        net.nodes[1].core.cancel();
        net.tick(40);
        assert_eq!(net.names(0, 0), [name(0), name(2)]);
        assert_eq!(net.names(2, 0), [name(0), name(2)]);
        let left = key::tunnel(&net.nodes[1].core.key()).unwrap();
        assert!(net.nodes[0].core.rosters[0].gone(&left));
    }

    #[test]
    fn a_leave_is_told_to_a_host_who_is_a_fellow_in_the_own_network() {
        let mut net = Net::new(&[true, true]);
        net.join(0, 1);
        net.tick(5);
        net.join(1, 0);
        net.tick(5);
        assert_eq!(net.names(0, 0), [name(0), name(1)]);
        net.cut = vec![(0, 1), (1, 0)];
        net.tick(PATH_SILENCE.as_secs() + 2);
        net.part(1, 0);
        net.cut.clear();
        net.tick(40);
        assert_eq!(net.names(0, 0), [name(0)]);
        assert_eq!(net.names(1, 1), [name(0), name(1)]);
        assert_eq!(
            (net.link(0, 1), net.link(1, 0)),
            (Link::Direct, Link::Direct)
        );
    }

    #[test]
    fn joining_again_ends_only_the_farewell_to_that_network() {
        let mut net = Net::new(&[true, true, true]);
        net.join(2, 0);
        net.tick(5);
        net.join(2, 1);
        net.tick(5);
        assert_eq!((net.names(0, 0).len(), net.names(1, 1).len()), (2, 2));
        net.cut = vec![(2, 0), (0, 2), (2, 1), (1, 2)];
        net.tick(PATH_SILENCE.as_secs() + 2);
        let farewells = [net.part(2, 0), net.part(2, 1)];
        net.nodes[2].core.set_farewells(&farewells);
        net.cut.clear();
        net.join(2, 0);
        net.tick(40);
        assert_eq!(net.names(0, 0), [name(0), name(2)]);
        assert_eq!(net.names(1, 1), [name(1)]);
    }

    #[test]
    fn a_player_who_left_unheard_and_enters_the_code_again_stays_in() {
        let mut net = Net::network(2);
        net.cut = vec![(0, 1), (1, 0)];
        net.tick(PATH_SILENCE.as_secs() + 2);
        net.part(1, 0);
        net.cut.clear();
        net.join(1, 0);
        net.tick(8);
        assert!(!net.nodes[1].core.joining());
        assert!(net.holds(1, 0));
        let (guest, network) = (net.address(1), net.id(0));
        assert_eq!(net.link(0, 1), Link::Direct);
        net.act(0, |core, _, out| {
            let slot = core.slot(guest).unwrap();
            core.tell(slot, &Message::Digest(network, [9; 32]), out);
        });
        assert_eq!(net.names(0, 0), [name(0), name(1)]);
    }

    #[test]
    fn joining_a_network_that_is_already_known_keeps_what_was_known() {
        let mut net = Net::network(3);
        net.events(0);
        net.nodes[0].public = "203.0.113.50:4000".parse().unwrap();
        net.restart(0);
        let removed = net.nodes[2].core.key();
        net.act(0, |core, now, out| {
            core.remove(&core.first(), &removed, now, out)
        });
        net.tick(10);
        assert_eq!(net.names(1, 0).len(), 3);
        net.join(0, 1);
        net.tick(10);
        assert!(net.events(0).contains(&Event::Roster(net.id(1))));
        assert_eq!(net.names(0, 1), [name(0), name(1)]);
        assert_eq!(net.names(0, 0), [name(0), name(1)]);
        assert_eq!(net.names(1, 0), [name(0), name(1)]);
        assert_eq!(net.link(0, 1), Link::Direct);
    }

    #[test]
    fn a_request_from_another_address_than_its_handshake_gets_no_answer() {
        let mut net = Net::new(&[true, true, true]);
        net.join(1, 0);
        net.tick(5);
        net.join(2, 0);
        net.tick(2);
        assert!(net.nodes[2].core.joining.as_ref().unwrap().from.is_some());
        let forged: SocketAddr = "203.0.113.200:4000".parse().unwrap();
        net.nodes[2].public = forged;
        net.tick(2);
        assert!(!net.nodes[0].reached.contains(&forged));
        assert_eq!(net.names(0, 0), [name(0), name(1)]);
    }

    #[test]
    fn only_players_with_a_working_path_say_how_the_node_is_seen() {
        let mut net = Net::network(3);
        assert!(net.nodes[1].core.reflexive().is_some());
        net.cut = vec![(0, 1), (1, 0), (2, 1), (1, 2)];
        net.tick(10);
        assert_eq!(net.nodes[1].core.reflexive(), None);
    }

    #[test]
    fn a_stranger_whose_key_is_not_marked_gets_no_seat() {
        let mut net = Net::new(&[true, true]);
        let (secret, target) = (net.nodes[1].core.secret.clone(), net.nodes[0].core.public);
        let mut stranger = Tunn::new(secret, target, None, None, 1, None);
        let mut buffer = [0; BUFFER];
        let opening = stranger.format_handshake_initiation(&mut buffer, true);
        let TunnResult::WriteToNetwork(opening) = opening else {
            panic!("no opening");
        };
        let (from, now) = (net.nodes[1].public, net.now);
        let node = &mut net.nodes[0];
        node.core.datagram(from, opening, now, &mut node.out);
        assert!(node.core.guests.iter().all(Option::is_none));
        assert!(node.out.sent.is_empty());
    }

    #[test]
    fn a_player_who_leaves_disappears_for_everyone_and_the_code_stays() {
        let mut net = Net::network(3);
        let (code, network, host) = (net.code(0), net.id(0), net.key(0));
        net.act(1, |core, now, out| {
            assert_eq!(core.leave(&network, now, out), Some(host));
        });
        assert!(!net.holds(1, 0));
        assert_eq!(net.names(0, 0), [name(0), name(2)]);
        assert_eq!(net.names(2, 0), [name(0), name(2)]);
        assert_eq!(net.code(0), code);
        net.act(0, |core, now, out| {
            assert!(core.leave(&network, now, out).is_none())
        });
        assert_eq!(net.names(2, 0), [name(0), name(2)]);
    }

    #[test]
    fn a_player_who_leaves_before_the_host_has_heard_of_it_is_gone_for_everyone() {
        let mut net = Net::network(4);
        net.nodes.extend(Net::new(&[true; 5]).nodes.split_off(4));
        let network = net.id(0);
        net.tick(ARRIVAL.as_secs());
        net.close(0);
        for _ in 0..2 {
            net.join(4, 0);
            net.tick(2);
            net.decide_in(1, &network, 4, true);
            net.tick(6);
            assert!((1..5).all(|player| net.unlisted(player, &network) == 1));
            net.events(2);
            net.part(4, 0);
            assert!((1..4).all(|player| net.unlisted(player, &network) == 0));
            assert!(net.events(2).contains(&Event::Roster(network)));
            assert!(net.nodes[2].core.place(&net.key(4)).is_none());
        }
        net.part(3, 0);
        assert_eq!(net.names(1, 0).len(), 4);
        net.reopen(0);
        net.tick(40);
        for player in 0..3 {
            assert_eq!(net.names(player, 0), [name(0), name(1), name(2)]);
        }
    }

    #[test]
    fn a_player_who_is_removed_or_leaves_must_be_approved_again_despite_an_old_letter() {
        for removed in [true, false] {
            let mut net = Net::new(&[true, false]);
            net.nodes[0].approving = false;
            net.lock(0, true);
            net.join(1, 0);
            net.tick(3);
            let old = net.letter(1).unwrap();
            net.decide(0, 1, true);
            net.tick(5);
            assert_eq!(net.names(0, 0), [name(0), name(1)]);
            let declined = Event::Reply(old.guest, None, Verdict::Refused(Refusal::Declined));
            net.hand(old);
            let (network, player) = (net.id(0), net.key(1));
            net.events(0);
            if removed {
                net.act(0, |core, now, out| core.remove(&network, &player, now, out));
                assert!(net.events(0).contains(&declined));
            } else {
                net.act(1, |core, now, out| {
                    core.leave(&network, now, out);
                });
            }
            net.tick(3);
            assert_eq!(net.names(0, 0), [name(0)]);
            assert!(net.nodes[0].core.accepted(&network).is_empty());
            let (secret, now) = (net.code(0), net.now);
            net.nodes[1].core.join(&secret, 8, now);
            net.tick(5);
            assert_eq!(asking(&net, 0, &network), [net.key(1)]);
            assert_eq!(net.names(0, 0), [name(0)]);
        }
    }

    #[test]
    fn a_leave_counts_only_for_the_network_it_names() {
        let mut net = Net::network(2);
        let host = net.address(0);
        let leave = |net: &mut Net, network: Key| {
            net.act(1, |core, _, out| {
                let slot = core.slot(host).unwrap();
                core.tell(slot, &Message::Leave(network), out);
            });
        };
        let stranger = Identity::new(&secret()).unwrap().key();
        for network in [stranger, net.key(0), net.id(1)] {
            leave(&mut net, network);
            assert_eq!(net.names(0, 0), [name(0), name(1)]);
        }
        let own = net.id(0);
        leave(&mut net, own);
        assert_eq!(net.names(0, 0), [name(0)]);
    }

    #[test]
    fn a_player_holds_two_lists_of_one_host_apart_and_leaves_the_one_it_names() {
        let mut net = Net::new(&[true, true]);
        net.join(1, 0);
        net.tick(5);
        let first = net.id(0);
        let second = net.create(0);
        net.join_to(1, 0, &second);
        net.tick(5);
        assert!(!net.nodes[1].core.joining());
        let held = |net: &Net, node: usize| -> Vec<(Key, Key)> {
            let rosters = net.nodes[node].core.rosters().iter();
            rosters
                .map(|roster| (roster.network(), roster.host()))
                .collect()
        };
        let (host, own) = (net.key(0), (net.id(1), net.key(1)));
        assert_eq!(held(&net, 1), [own, (first, host), (second, host)]);
        let both = [name(0), name(1)];
        for network in [first, second] {
            assert_eq!(net.listed(1, &network), both);
        }
        net.act(1, |core, now, out| {
            assert_eq!(core.leave(&second, now, out), Some(host));
        });
        assert_eq!(net.listed(0, &second), [name(0)]);
        assert_eq!(net.names(0, 0), both);
        assert_eq!(held(&net, 1), [own, (first, host)]);
        assert_eq!(net.link(0, 1), Link::Direct);
        net.act(1, |core, now, out| {
            assert_eq!(core.leave(&first, now, out), Some(host));
        });
        assert_eq!(net.names(0, 0), [name(0)]);
    }

    #[test]
    fn a_handed_over_network_keeps_its_players_who_then_tell_the_new_host() {
        let mut net = Net::network(3);
        let network = net.id(0);
        let (old, new, guest) = (net.key(0), net.key(1), net.key(2));
        let key = hosted(&net.nodes[0].secret);
        let mut moved = Roster::found(&key, new, &name(1), 1000).unwrap();
        for (player, node) in [(old, 0), (guest, 2)] {
            moved.admit(player, &name(node), 1000, &key).unwrap();
        }
        let (now, core) = (net.now, &mut net.nodes[0].core);
        let fresh = Identity::new(&secret()).unwrap();
        core.rosters
            .insert(0, Roster::found(&fresh, old, &name(0), 1).unwrap());
        let founded = |network: Identity, host: &Identity| {
            let seed = [0; 32];
            vec![Hosting::found(Own { network, seed }, None, 1, host, now)]
        };
        core.hosting = founded(fresh, &core.identity);
        let core = &mut net.nodes[1].core;
        core.hosting = founded(key, &core.identity);
        core.rosters = vec![moved];
        net.act(1, |core, now, out| core.spread(&core.first(), now, out));
        let host = |node| net.list(node, &network).map(Roster::host);
        let hosts: Vec<Option<Key>> = (0..3).map(host).collect();
        assert_eq!(hosts, [Some(new); 3]);
        net.act(2, |core, now, out| core.rename("Renamed", now, out));
        let renamed = [name(0), name(1), "Renamed".to_owned()];
        assert_eq!(net.listed(1, &network), renamed);
        net.act(2, |core, now, out| {
            assert_eq!(core.leave(&network, now, out), Some(new));
        });
        assert_eq!(net.listed(1, &network), [name(0), name(1)]);
        assert_eq!(net.listed(0, &network), [name(0), name(1)]);
        assert!(net.listed(2, &network).is_empty());
    }

    #[test]
    fn a_restarted_player_finds_the_network_through_remembered_addresses() {
        let mut net = Net::new(&[false, false]);
        net.join(1, 0);
        net.tick(8);
        assert_eq!(net.link(0, 1), Link::Direct);
        net.nodes[1].reached.clear();
        net.restart(1);
        assert_eq!(net.link(1, 0), Link::Offline);
        net.tick(4);
        assert_eq!(
            (net.link(0, 1), net.link(1, 0)),
            (Link::Direct, Link::Direct)
        );
        net.nodes[0].reached.clear();
        net.nodes[1].reached.clear();
        net.restart(0);
        net.restart(1);
        net.tick(KNOCK_IDLE.as_secs() + 4);
        assert_eq!(
            (net.link(0, 1), net.link(1, 0)),
            (Link::Direct, Link::Direct)
        );
    }

    #[test]
    fn a_player_who_was_away_catches_up_on_the_network() {
        let mut net = Net::network(2);
        net.nodes
            .extend(Net::new(&[true, true, true]).nodes.split_off(2));
        net.cut = vec![(0, 1), (1, 0)];
        net.tick(PATH_SILENCE.as_secs() + 2);
        net.join(2, 0);
        net.tick(5);
        assert_eq!(net.names(0, 0), [name(0), name(1), name(2)]);
        assert_eq!(net.names(1, 0), [name(0), name(1)]);
        net.cut.clear();
        net.tick(KNOCK_IDLE.as_secs() + 8);
        assert_eq!(net.names(1, 0), [name(0), name(1), name(2)]);
        assert_eq!(net.link(1, 2), Link::Direct);
    }

    #[test]
    fn a_wrong_code_leads_nowhere_and_a_full_network_turns_newcomers_away() {
        let mut net = Net::new(&[true, true]);
        net.act(1, |core, now, _| core.join(&[9; 8], 7, now));
        net.tick(JOIN_PATIENCE.as_secs());
        assert!(net.nodes[1].core.joining());
        net.tick(1);
        assert!(!net.nodes[1].core.joining());
        assert_eq!(net.events(1), [Event::TimedOut]);
        assert_eq!(net.names(0, 0), [name(0)]);

        fill(&mut net.nodes[0].core, "Guest");
        net.nodes[0].approving = false;
        net.join(1, 0);
        net.tick(3);
        assert_eq!(net.events(1), [Event::Refused(Refusal::Full)]);
        assert!(!net.nodes[1].core.joining());
        assert!(net.nodes[0].core.applicants(&net.id(0)).is_empty());
        net.join(1, 0);
        net.nodes[1].core.cancel();
        net.tick(3);
        assert!(net.events(1).is_empty());
    }

    #[test]
    fn a_search_reaches_every_player_and_the_answer_comes_back() {
        let mut net = Net::network(3);
        let addresses = [net.address(0), net.address(1), net.address(2)];
        for everyone in [LAST, Ipv4Addr::BROADCAST] {
            let search = net.send(0, everyone, (SEARCH, DISCOVERY), b"search");
            for player in [1, 2] {
                let frames = net.frames(player);
                assert_eq!(frames.len(), 1);
                assert_eq!(frames[0][..6], EVERYONE);
                assert_eq!(frames[0][6..12], packet::hardware(addresses[0]));
                assert_eq!(frames[0][ETHERNET..], search);
            }
            assert!(net.frames(0).is_empty());
        }
        let answer = net.send(1, addresses[0], (DISCOVERY, SEARCH), b"host");
        let frames = net.frames(0);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0][..6], station(0));
        assert_eq!(frames[0][6..12], packet::hardware(addresses[1]));
        assert_eq!(frames[0][ETHERNET..], answer);
        assert!(net.frames(2).is_empty());
    }

    #[test]
    fn the_adapter_gets_an_arp_answer_for_neighbors_only() {
        let mut net = Net::network(2);
        let (own, other) = (net.address(0), net.address(1));
        let mut ask = |origin: Ipv4Addr, wanted: Ipv4Addr| {
            let node = &mut net.nodes[0];
            node.core
                .frame(&request(station(0), origin, wanted), net.now, &mut node.out);
            std::mem::take(&mut node.out.frames)
        };
        let answers = ask(own, other);
        assert_eq!(answers.len(), 1);
        assert_eq!(answers[0][..6], station(0));
        assert_eq!(answers[0][6..12], packet::hardware(other));
        assert_eq!(ask(own, Ipv4Addr::new(10, 186, 77, 77)).len(), 1);
        assert!(ask(own, own).is_empty());
        assert!(ask(Ipv4Addr::UNSPECIFIED, other).is_empty());
        assert!(ask(own, LAST).is_empty());
        assert!(ask(own, Ipv4Addr::new(192, 168, 1, 1)).is_empty());
    }

    #[test]
    fn traffic_outside_the_game_never_leaves() {
        let mut net = Net::network(2);
        let other = net.address(1);
        net.send(0, other, (MATCH, 445), b"smb");
        net.send(0, LAST, (5353, 5353), b"mdns");
        net.send(0, Ipv4Addr::new(10, 186, 9, 9), (MATCH, MATCH), b"nobody");
        let spoofed = datagram(other, other, MATCH, MATCH, b"spoofed");
        net.act(0, |core, now, out| core.frame(&wrap(&spoofed), now, out));
        assert!(net.frames(1).is_empty());
        net.send(0, other, (MATCH, MATCH), b"game");
        assert_eq!(net.frames(1).len(), 1);
    }

    #[test]
    fn a_modified_client_cannot_reach_other_ports_or_fake_its_address() {
        let mut net = Net::network(3);
        let (victim, attacker, third) = (net.address(0), net.address(1), net.address(2));
        net.inject(1, 0, &datagram(attacker, victim, MATCH, 445, b"smb"));
        net.inject(
            1,
            0,
            &datagram(attacker, victim, DISCOVERY, SEARCH, b"unasked"),
        );
        net.inject(1, 0, &datagram(third, victim, MATCH, MATCH, b"spoofed"));
        net.inject(1, 0, &datagram(attacker, third, MATCH, MATCH, b"misrouted"));
        assert!(net.frames(0).is_empty());
        net.inject(1, 0, &datagram(attacker, victim, MATCH, MATCH, b"allowed"));
        assert_eq!(net.frames(0).len(), 1);
    }

    #[test]
    fn joiners_do_not_share_a_session_index() {
        let mut net = Net::new(&[true, true, true]);
        net.join(1, 0);
        net.join(2, 0);
        let mut index = |node: usize| {
            let joining = net.nodes[node].core.joining.as_mut().unwrap();
            let mut buffer = [0; 148];
            match joining
                .tunnel
                .format_handshake_initiation(&mut buffer, true)
            {
                TunnResult::WriteToNetwork(packet) => {
                    u32::from_le_bytes(packet[4..8].try_into().unwrap()) >> 8
                }
                _ => panic!("no initiation"),
            }
        };
        let (one, two) = (index(1), index(2));
        assert_ne!(one, two);
        assert!(one != JOINING && two != JOINING);
    }

    #[test]
    fn oversized_datagrams_are_dropped_before_any_tunnel_sees_them() {
        let mut net = Net::new(&[true, true, true]);
        net.join(1, 0);
        net.tick(5);
        net.join(2, 0);
        net.tick(1);
        assert!(net.nodes[2].core.joining());
        let flood = |net: &mut Net, node: usize, base: u32| {
            let (from, base) = (net.nodes[1].public, base ^ net.nodes[node].core.mask);
            for index in 0..=255 {
                let mut datagram = vec![0; 2048];
                datagram[0] = 4;
                datagram[4..8].copy_from_slice(&(base << 8 | index).to_le_bytes());
                let target = &mut net.nodes[node];
                target
                    .core
                    .datagram(from, &datagram, net.now, &mut target.out);
            }
        };
        flood(&mut net, 0, 0);
        flood(&mut net, 0, GUESTS);
        flood(&mut net, 2, JOINING);
        net.tick(5);
        assert_eq!(net.names(2, 0), [name(0), name(1), name(2)]);
        assert_eq!(net.link(0, 1), Link::Direct);
    }

    #[test]
    fn an_oversized_game_packet_is_dropped() {
        let mut net = Net::network(2);
        let (victim, attacker) = (net.address(0), net.address(1));
        let long = datagram(attacker, victim, MATCH, MATCH, &[7; PACKET_LIMIT - 27]);
        assert_eq!(long.len(), PACKET_LIMIT + 1);
        net.inject(1, 0, &long);
        assert!(net.frames(0).is_empty());
        net.inject(1, 0, &datagram(attacker, victim, MATCH, MATCH, b"allowed"));
        assert_eq!(net.frames(0).len(), 1);
    }

    #[test]
    fn players_tell_each_other_how_they_are_seen() {
        let mut net = Net::network(3);
        let SocketAddr::V4(public) = net.nodes[1].public else {
            panic!("the test network is IPv4");
        };
        assert_eq!(net.nodes[1].core.reflexive(), Some(public));
        net.act(1, |core, _, _| core.announce(vec![SocketAddr::V4(public)]));
        assert_eq!(net.nodes[1].core.reflexive(), None);
    }

    #[test]
    fn how_the_node_is_seen_needs_two_witnesses_who_agree() {
        let mut net = Net::network(4);
        let witnesses: Vec<Key> = (0..3).map(|node| net.nodes[node].core.key()).collect();
        let left: SocketAddr = "198.51.100.3:40001".parse().unwrap();
        let right: SocketAddr = "198.51.100.3:40002".parse().unwrap();
        let SocketAddr::V4(shown) = left else {
            panic!("an IPv4 address");
        };
        let core = &mut net.nodes[3].core;
        core.seen.clear();
        witness(&mut core.seen, witnesses[0], left);
        assert_eq!(core.reflexive(), None);
        witness(&mut core.seen, witnesses[1], right);
        assert_eq!(core.reflexive(), None);
        witness(&mut core.seen, witnesses[2], left);
        assert_eq!(core.reflexive(), Some(shown));
    }

    #[test]
    fn the_host_renames_a_player_at_most_once_a_second_and_the_rest_hears_it_later() {
        let mut net = Net::network(3);
        net.events(0);
        net.act(1, |core, now, out| core.rename("Renamed", now, out));
        assert_eq!(net.events(0), [Event::Roster(net.id(0))]);
        assert!(net.named(0, 0, "Renamed") && net.named(1, 0, "Renamed"));
        assert!(!net.named(2, 0, "Renamed"));
        let listed = |net: &Net, node: usize| {
            let roster = net.roster(node, 0).unwrap();
            roster
                .players()
                .iter()
                .any(|player| player.name == "Renamed")
        };
        assert!(listed(&net, 0) && !listed(&net, 1));
        net.act(1, |core, now, out| core.rename("Again", now, out));
        assert!(net.named(0, 0, "Renamed") && net.named(1, 0, "Again"));
        net.tick(3 * DIGEST_BEATS);
        for node in 0..3 {
            assert!(net.named(node, 0, "Again"), "node {node}");
        }
        net.act(1, |core, now, out| core.rename("?!", now, out));
        assert!(net.named(1, 0, "Again"));
        net.act(0, |core, now, out| core.rename("Host", now, out));
        for node in 0..3 {
            assert!(net.named(node, 0, "Host"), "node {node}");
        }
    }

    #[test]
    fn a_rename_while_the_host_is_away_arrives_when_it_is_back() {
        let mut net = Net::network(3);
        net.cut = vec![(0, 1), (1, 0), (0, 2), (2, 0)];
        net.tick(PATH_SILENCE.as_secs() + 2);
        net.act(1, |core, now, out| core.rename("Renamed", now, out));
        net.tick(2 * DIGEST_BEATS);
        assert!(net.named(1, 0, "Renamed") && !net.named(2, 0, "Renamed"));
        net.cut.clear();
        net.tick(KNOCK_IDLE.as_secs() + 3 * DIGEST_BEATS);
        for node in 0..3 {
            assert!(net.named(node, 0, "Renamed"), "node {node}");
        }
    }

    #[test]
    fn a_removal_or_a_leave_keeps_the_tunnel_while_another_network_is_shared() {
        let mut net = Net::new(&[true; 3]);
        for (guest, host) in [(1, 0), (0, 1), (2, 0), (2, 1)] {
            net.join(guest, host);
            net.tick(5);
        }
        net.tick(10);
        let direct = (Link::Direct, Link::Direct);
        assert_eq!((net.link(0, 1), net.link(1, 0)), direct);
        assert_eq!((net.link(0, 2), net.link(2, 0)), direct);
        let slot = net.nodes[0].core.slot(net.address(1));
        let removed = net.key(1);
        net.act(0, |core, now, out| {
            core.remove(&core.first(), &removed, now, out)
        });
        assert!(!net.holds(1, 0) && net.holds(1, 1) && net.holds(0, 1));
        assert_eq!(net.nodes[0].core.slot(net.address(1)), slot);
        assert_eq!((net.link(0, 1), net.link(1, 0)), direct);
        net.part(2, 0);
        assert!(!net.holds(2, 0));
        assert_eq!((net.link(0, 2), net.link(2, 0)), direct);
        let sent = net.send(2, net.address(0), (MATCH, MATCH), b"still playing");
        assert_eq!(net.frames(0)[0][ETHERNET..], sent);
    }

    #[test]
    fn a_newcomer_whose_address_is_taken_is_refused_once_the_host_accepts() {
        let mut net = Net::new(&[true; 3]);
        let (taken, twin) = twins();
        net.rebirth(1, taken);
        net.rebirth(2, twin);
        assert_eq!(net.address(1), net.address(2));
        net.join(1, 0);
        net.tick(5);
        net.nodes[0].approving = false;
        net.lock(0, true);
        net.join(2, 0);
        net.tick(3);
        let guest = net.key(2);
        let applicant = Applicant {
            identity: guest,
            name: name(2),
        };
        assert_eq!(net.nodes[0].core.applicants(&net.id(0)), [applicant]);
        net.decide(0, 2, true);
        net.events(2);
        net.tick(3);
        assert!(!net.nodes[2].core.joining());
        assert_eq!(net.events(2), [Event::Refused(Refusal::Address)]);
        assert_eq!(net.names(0, 0), [name(0), name(1)]);
    }

    #[test]
    fn players_of_two_networks_who_share_an_address_get_no_tunnel_while_both_are_listed() {
        let mut net = Net::new(&[true; 4]);
        let (first, second) = twins();
        net.rebirth(1, first);
        net.rebirth(3, second);
        for (guest, host) in [(1, 0), (0, 2), (3, 2)] {
            net.join(guest, host);
            net.tick(5);
        }
        net.tick(5);
        assert_eq!(net.address(1), net.address(3));
        let blocked = (Link::Blocked, Link::Blocked);
        assert_eq!((net.link(0, 1), net.link(0, 3)), blocked);
        assert_eq!(net.nodes[0].core.slot(net.address(1)), None);
        assert_eq!(
            (net.link(0, 2), net.link(2, 0)),
            (Link::Direct, Link::Direct)
        );
        assert_eq!(
            (net.link(2, 3), net.link(3, 2)),
            (Link::Direct, Link::Direct)
        );
        net.send(0, net.address(1), (MATCH, MATCH), b"nobody");
        assert!(net.frames(1).is_empty() && net.frames(3).is_empty());
        net.part(3, 2);
        net.tick(KNOCK_IDLE.as_secs() + 5);
        assert_eq!(
            (net.link(0, 1), net.link(1, 0)),
            (Link::Direct, Link::Direct)
        );
    }

    #[test]
    fn a_digest_is_answered_per_network_with_its_own_pause() {
        let mut net = Net::new(&[true, true]);
        net.join(1, 0);
        net.tick(5);
        net.join(0, 1);
        net.tick(5);
        let lists = |net: &mut Net, later: u64, asked: &[(Key, [u8; 32])]| {
            net.now += Duration::from_secs(later);
            let host = net.address(0);
            let node = &mut net.nodes[1];
            let slot = node.core.slot(host).unwrap();
            for (network, digest) in asked {
                let digest = Message::Digest(*network, *digest);
                node.core.tell(slot, &digest, &mut node.out);
            }
            let mut lists = 0;
            net.deliver(|sender, receiver, datagram| {
                lists += usize::from((sender, receiver) == (0, 1) && datagram.len() > 150);
                false
            });
            lists
        };
        let both = [(net.id(0), [1; 32]), (net.id(1), [2; 32])];
        assert_eq!(lists(&mut net, 0, &both), 2);
        assert_eq!(lists(&mut net, 3, &both), 0);
        assert_eq!(lists(&mut net, 1, &both), 2);
        assert_eq!(lists(&mut net, 4, &both), 0);
        assert_eq!(lists(&mut net, 4, &both), 2);
        let stranger = Identity::new(&secret()).unwrap().key();
        assert_eq!(lists(&mut net, 60, &[(stranger, [3; 32])]), 0);
    }

    #[test]
    fn a_list_reaches_only_the_players_of_its_network() {
        let mut net = Net::new(&[true; 3]);
        net.join(1, 0);
        net.tick(5);
        net.join(0, 2);
        net.tick(10);
        let (network, host) = (net.id(0), net.address(0));
        let lists = |net: &mut Net, asking: usize| {
            let node = &mut net.nodes[asking];
            let slot = node.core.slot(host).unwrap();
            node.core
                .tell(slot, &Message::Digest(network, [9; 32]), &mut node.out);
            let mut lists = 0;
            net.deliver(|sender, receiver, datagram| {
                lists += usize::from((sender, receiver) == (0, asking) && datagram.len() > 150);
                false
            });
            lists
        };
        assert_eq!(lists(&mut net, 2), 0);
        assert_eq!(lists(&mut net, 1), 1);
        let (now, node) = (net.now, &mut net.nodes[0]);
        node.core.rename("Renamed", now, &mut node.out);
        let mut told = Vec::new();
        net.deliver(|sender, receiver, datagram| {
            if sender == 0 && datagram.len() > 150 {
                told.push(receiver);
            }
            false
        });
        assert_eq!(told, [1]);
    }

    #[test]
    fn links_and_meets_name_only_players_of_a_shared_network() {
        let mut net = Net::new(&[true; 3]);
        for (guest, host) in [(1, 0), (2, 0), (0, 2)] {
            net.join(guest, host);
            net.tick(5);
        }
        net.tick(10);
        net.cut = vec![(1, 2), (2, 1)];
        let lost = |sender: usize, receiver: usize, datagram: &[u8]| {
            (sender, receiver) == (0, 1) && datagram.len() > 150
        };
        let (removed, now) = (net.key(2), net.now);
        let node = &mut net.nodes[0];
        node.core
            .remove(&node.core.first(), &removed, now, &mut node.out);
        net.deliver(lost);
        assert!(net.holds(1, 0) && !net.holds(2, 0) && net.holds(0, 2));
        let moved: SocketAddr = "203.0.113.77:4000".parse().unwrap();
        net.nodes[2].public = moved;
        for _ in 0..PATH_SILENCE.as_secs() + 4 * LINKS_BEATS {
            net.round(lost);
        }
        let found = |node: usize, other: usize| {
            let mut peers = net.nodes[node].core.peers.iter().flatten();
            peers.find(|peer| peer.player == net.key(other)).unwrap()
        };
        assert_eq!(found(0, 2).direct, Some(moved));
        assert!(!found(1, 2).candidates.contains(&moved));
        assert_eq!(net.link(1, 2), Link::Offline);
    }

    #[test]
    fn links_and_meets_name_only_players_who_said_that_they_hold_the_network() {
        let mut net = Net::new(&[true; 3]);
        for (guest, host) in [(1, 0), (0, 2)] {
            net.join(guest, host);
            net.tick(10);
        }
        assert_eq!(net.link(0, 2), Link::Direct);
        let (network, player) = (net.id(0), net.key(2));
        net.act(0, |core, now, out| {
            let identity = core.hosting[0].signer().unwrap();
            let admitted = core.rosters[0].admit(player, "Player2", 1, identity);
            assert_eq!(admitted, Ok(()));
            core.spread(&network, now, out);
        });
        net.tick(2 * IDLE_BEATS);
        assert_eq!(net.link(0, 2), Link::Direct);
        assert!(net.named(1, 0, "Player2") && !net.holds(2, 0));
        let core = &net.nodes[1].core;
        let slot = core.place(&player).unwrap();
        assert!(core.peers[slot].as_ref().unwrap().candidates.is_empty());
        assert_eq!(net.link(1, 2), Link::Offline);
        net.join(2, 0);
        net.tick(15);
        assert_eq!(net.link(1, 2), Link::Direct);
    }

    #[test]
    fn a_player_relays_only_between_players_of_a_shared_network() {
        let mut net = Net::new(&[true; 4]);
        for (guest, host) in [(1, 0), (3, 0), (0, 2), (2, 1)] {
            net.join(guest, host);
            net.tick(5);
        }
        net.tick(10);
        let (relay, to) = (net.address(0), net.nodes[0].public);
        let forwarded = |net: &mut Net, target: usize| {
            let address = net.address(target);
            let node = &mut net.nodes[1];
            let slot = node.core.slot(relay).unwrap();
            let wrapped = Message::Relay(address, b"sealed");
            node.core
                .send(slot, &wrapped, Path::Direct(to), &mut node.out);
            let mut forwarded = 0;
            net.deliver(|sender, receiver, _| {
                forwarded += usize::from((sender, receiver) == (0, target));
                false
            });
            forwarded
        };
        assert_eq!(forwarded(&mut net, 3), 1);
        assert_eq!(forwarded(&mut net, 2), 0);
        net.cut = vec![(1, 2), (2, 1)];
        net.tick(PATH_SILENCE.as_secs() + 2);
        let target = net.address(2);
        let slot = net.nodes[1].core.slot(relay).unwrap();
        net.nodes[1].core.peers[slot].as_mut().unwrap().links = vec![target];
        net.now += BEAT;
        let (now, node) = (net.now, &mut net.nodes[1]);
        node.core.tick(now, &mut node.out);
        let away = node.core.slot(target).unwrap();
        assert_eq!(node.core.peers[away].as_ref().unwrap().relay, None);
    }

    #[test]
    fn a_twin_of_a_player_of_another_network_gets_no_tunnel_and_learns_nothing() {
        let mut net = Net::new(&[true; 3]);
        net.join(2, 1);
        net.tick(5);
        let mut twin = net.key(0);
        twin.0[31] ^= 0x80;
        assert_eq!(key::tunnel(&twin), key::tunnel(&net.key(0)));
        net.act(1, |core, now, out| {
            core.rosters[0]
                .admit(twin, "Twin", 1, core.hosting[0].signer().unwrap())
                .unwrap();
            core.spread(&core.first(), now, out);
        });
        net.join(2, 0);
        net.tick(10);
        assert!(net.holds(2, 0) && net.named(2, 1, "Twin"));
        let mut held = net.nodes[1].core.peers.iter().flatten();
        let decoy = held.find(|peer| peer.player == twin).unwrap();
        assert!(!decoy.candidates.contains(&net.nodes[0].public));
        let core = &net.nodes[2].core;
        let public = key::tunnel(&net.key(0)).unwrap();
        let mut peers = core.peers.iter().flatten();
        assert!(peers.all(|peer| peer.public != public));
        let mut listed = core.rosters().iter().flat_map(Roster::players);
        let listed = listed.find(|player| player.key == twin).unwrap();
        let blocked = (Link::Blocked, Link::Blocked);
        assert_eq!((net.link(2, 0), core.link(listed)), blocked);
    }

    #[test]
    fn hints_from_a_third_player_never_push_out_the_addresses_a_player_gave() {
        let mut net = Net::network(3);
        net.cut = vec![(0, 1), (1, 0)];
        net.tick(PATH_SILENCE.as_secs() + 2);
        let (host, target, now) = (net.address(0), net.address(1), net.now);
        let given: Vec<SocketAddr> = (1..=4)
            .map(|index| SocketAddr::from(([192, 0, 2, index], 4000)))
            .collect();
        let core = &mut net.nodes[0].core;
        let slot = core.slot(target).unwrap();
        core.hint(slot, &given, now);
        let made_up: Vec<SocketAddr> = (1..=8)
            .map(|index| SocketAddr::from(([198, 51, 100, index], 4000)))
            .collect();
        for _ in 0..3 {
            net.act(2, |core, _, out| {
                let slot = core.slot(host).unwrap();
                core.tell(slot, &Message::Meet(target, made_up.clone()), out);
            });
        }
        let peer = net.nodes[0].core.peers[slot].as_ref().unwrap();
        assert_eq!(peer.candidates[..given.len()], given[..]);
        assert!(
            peer.candidates
                .iter()
                .any(|address| made_up.contains(address))
        );
    }

    #[test]
    fn an_offer_fills_only_free_hint_slots_and_settles() {
        let address =
            |net: [u8; 3], index: u8| SocketAddr::from(([net[0], net[1], net[2], index], 4000));
        let given: Vec<SocketAddr> = (1..=6).map(|index| address([192, 0, 2], index)).collect();
        let made_up: Vec<SocketAddr> = (1..=8)
            .map(|index| address([198, 51, 100], index))
            .collect();
        let mut known = given.clone();
        assert!(offer(&mut known, &made_up));
        assert_eq!(known[..CANDIDATE_LIMIT / 2], given[..CANDIDATE_LIMIT / 2]);
        assert_eq!(known.len(), CANDIDATE_LIMIT);
        assert!(!offer(&mut known, &made_up));
        assert!(!offer(&mut known, &given[..2]));
    }

    #[test]
    fn a_relay_that_relays_nothing_makes_way_for_the_next_one() {
        let mut net = Net::network(4);
        let now = net.now;
        let target = net.address(2);
        let core = &mut net.nodes[1].core;
        let slot = core.slot(target).unwrap();
        core.peers[slot].as_mut().unwrap().direct = None;
        for peer in core.peers.iter_mut().flatten() {
            if peer.direct.is_some() && !peer.links.contains(&target) {
                peer.links.push(target);
            }
        }
        let first = core.carrier(slot, now).unwrap();
        let peer = core.peers[slot].as_mut().unwrap();
        (peer.relay, peer.relayed, peer.trial) = (Some(first), false, now);
        assert_eq!(core.carrier(slot, now + PATH_SILENCE), Some(first));
        let later = now + PATH_SILENCE + BEAT;
        let next = core.carrier(slot, later).unwrap();
        assert_ne!(next, first);
        core.peers[slot].as_mut().unwrap().relayed = true;
        assert_eq!(core.carrier(slot, later), Some(first));
        let peer = core.peers[slot].as_mut().unwrap();
        (peer.relay, peer.relayed) = (Some(next), false);
        assert_eq!(core.carrier(slot, later), Some(first));
    }

    #[test]
    fn a_meet_from_a_player_who_shares_no_network_with_its_target_changes_nothing() {
        let mut net = Net::new(&[true; 3]);
        net.join(1, 0);
        net.tick(5);
        net.join(0, 2);
        net.tick(5);
        net.cut = vec![(0, 2), (2, 0)];
        net.tick(PATH_SILENCE.as_secs() + 2);
        assert_eq!(net.link(0, 2), Link::Offline);
        let (host, target) = (net.address(0), net.address(2));
        let candidates = |net: &Net| {
            let core = &net.nodes[0].core;
            let peer = core.peers[core.slot(target).unwrap()].as_ref();
            peer.unwrap().candidates.clone()
        };
        let known = candidates(&net);
        let elsewhere: SocketAddr = "198.51.100.7:4000".parse().unwrap();
        net.act(1, |core, _, out| {
            let slot = core.slot(host).unwrap();
            core.tell(slot, &Message::Meet(target, vec![elsewhere]), out);
        });
        assert_eq!(candidates(&net), known);
    }

    #[test]
    fn a_player_removed_unheard_learns_it_through_its_digest_while_another_network_is_shared() {
        let mut net = Net::new(&[true, true]);
        net.join(1, 0);
        net.tick(5);
        net.join(0, 1);
        net.tick(5);
        net.cut = vec![(0, 1), (1, 0)];
        let removed = net.key(1);
        net.act(0, |core, now, out| {
            core.remove(&core.first(), &removed, now, out)
        });
        assert!(net.holds(1, 0));
        net.cut.clear();
        net.events(1);
        let size = message::build(&digest(&net.nodes[0].core.rosters[0]), LAST, LAST).len();
        let mut digests = 0;
        for _ in 0..2 * IDLE_BEATS {
            net.round(|sender, receiver, datagram| {
                let sealed = datagram.len() == size + TUNNEL_OVERHEAD;
                digests += usize::from((sender, receiver) == (0, 1) && sealed);
                false
            });
        }
        assert_eq!(digests, 2);
        assert!(net.events(1).contains(&Event::Removed(net.id(0))));
        assert!(!net.holds(1, 0));
        assert_eq!(net.link(1, 0), Link::Direct);
    }

    fn asking(net: &Net, host: usize, network: &Key) -> Vec<Key> {
        let applicants = net.nodes[host].core.applicants(network).into_iter();
        applicants.map(|applicant| applicant.identity).collect()
    }

    #[test]
    fn a_host_with_two_networks_takes_each_newcomer_into_the_network_of_its_code() {
        let mut net = Net::new(&[true, true, true]);
        net.nodes[0].approving = false;
        let (first, second) = (net.id(0), net.create(0));
        net.lock_in(0, &first, true);
        net.lock_in(0, &second, true);
        assert_ne!(net.code(0), *net.nodes[0].core.invite(&second).unwrap());
        net.join(1, 0);
        net.join_to(2, 0, &second);
        let guest = net.nodes[2].core.joining.as_ref().unwrap().guest;
        net.tick(3);
        assert_eq!(asking(&net, 0, &first), [net.key(1)]);
        assert_eq!(asking(&net, 0, &second), [net.key(2)]);
        net.decide_in(0, &first, 1, true);
        net.decide_in(0, &second, 2, true);
        net.tick(5);
        let core = &net.nodes[0].core;
        let mut seats = core.guests.iter().flatten();
        let seat = seats.find(|seat| seat.public == guest).unwrap();
        assert_eq!(seat.token, core.hosting[1].door.token);
        assert_eq!(net.listed(0, &first), [name(0), name(1)]);
        assert_eq!(net.listed(0, &second), [name(0), name(2)]);
        assert!(net.list(1, &first).is_some() && net.list(1, &second).is_none());
        assert!(net.list(2, &second).is_some() && net.list(2, &first).is_none());
    }

    #[test]
    fn a_flood_against_one_code_leaves_the_other_code_alone() {
        let mut net = Net::new(&[true]);
        net.create(0);
        let hosting = &net.nodes[0].core.hosting;
        let (first, flooded) = (hosting[0].boot_public, hosting[1].boot_public);
        let token = hosting[0].door.token;
        let awaited: SocketAddr = "198.51.100.10:4000".parse().unwrap();
        net.accept(0, vec![awaited]);
        let answers = |net: &mut Net| -> Vec<u8> {
            let sent = std::mem::take(&mut net.nodes[0].out.sent);
            let kind = |(_, sent): (SocketAddr, Vec<u8>)| match Tunn::parse_incoming_packet(&sent) {
                Ok(Packet::HandshakeResponse(_)) => 1,
                Ok(Packet::PacketCookieReply(_)) => 2,
                _ => 0,
            };
            sent.into_iter().map(kind).collect()
        };
        for seed in 1..=2 * GUEST_HANDSHAKES as u8 {
            let from = SocketAddr::new(awaited.ip(), 5000 + u16::from(seed));
            net.knock(seed, flooded, from);
        }
        let flood = answers(&mut net);
        assert!(flood.contains(&1) && flood.contains(&2));
        net.knock(100, first, SocketAddr::new(awaited.ip(), 6000));
        assert_eq!(answers(&mut net), [1]);
        let mut seats = net.nodes[0].core.guests.iter().flatten();
        let seat = seats.find(|seat| seat.from.port() == 6000).unwrap();
        assert_eq!(seat.token, token);
    }

    #[test]
    fn requests_declines_caps_and_knock_backs_count_per_network() {
        let mut net = Net::new(&[true, true]);
        net.nodes[0].approving = false;
        let (first, second) = (net.id(0), net.create(0));
        net.lock_in(0, &first, true);
        net.lock_in(0, &second, true);
        net.join(1, 0);
        net.tick(2);
        net.decide_in(0, &first, 1, false);
        net.tick(2);
        assert!(net.events(1).contains(&Event::Refused(Refusal::Declined)));
        assert_eq!(net.nodes[0].core.hosting[0].declined, [net.key(1)]);
        net.join_to(1, 0, &second);
        net.tick(2);
        assert!(net.nodes[1].core.joining());
        assert_eq!(asking(&net, 0, &second), [net.key(1)]);
        for seed in 1..=REQUESTS as u8 + 2 {
            net.ask(seed);
        }
        assert_eq!(asking(&net, 0, &first).len(), REQUESTS);
        assert_eq!(asking(&net, 0, &second), [net.key(1)]);
        net.decide_in(0, &second, 1, true);
        net.accept(0, vec!["198.51.100.10:4000".parse().unwrap()]);
        let punched = |net: &Net, network: &Key| {
            let mut punches = net.nodes[0].core.punches.iter();
            punches.any(|punch| punch.network == *network)
        };
        assert!(punched(&net, &first) && punched(&net, &second));
        net.renew(0);
        assert!(asking(&net, 0, &first).is_empty());
        assert!(net.nodes[0].core.hosting[0].declined.is_empty());
        assert!(!punched(&net, &first) && punched(&net, &second));
        assert_eq!(net.nodes[0].core.accepted(&second).len(), 1);
    }

    #[test]
    fn renewing_locking_and_removing_stay_inside_their_network() {
        let mut net = Net::network(3);
        let (first, second, guest) = (net.id(0), net.create(0), net.key(1));
        net.join_to(1, 0, &second);
        net.tick(5);
        let state = |net: &Net| {
            let list = net.list(0, &second).unwrap().clone();
            (*net.nodes[0].core.invite(&second).unwrap(), list)
        };
        let (before, code) = (state(&net), net.code(0));
        net.renew(0);
        assert_ne!(net.code(0), code);
        net.lock(0, true);
        assert!(net.list(0, &first).unwrap().locked());
        net.act(0, |core, now, out| core.remove(&first, &guest, now, out));
        net.tick(5);
        assert_eq!(state(&net), before);
        assert_eq!(net.listed(0, &first), [name(0), name(2)]);
        assert_eq!(net.listed(1, &second), [name(0), name(1)]);
        assert!(net.list(1, &first).is_none());
        assert_eq!(net.link(0, 1), Link::Direct);
        net.nodes[0].approving = false;
        net.lock_in(0, &second, true);
        net.join_to(2, 0, &second);
        net.tick(3);
        let newcomer = net.key(2);
        net.act(0, |core, now, out| core.remove(&first, &newcomer, now, out));
        assert_eq!(asking(&net, 0, &second), [newcomer]);
    }

    #[test]
    fn a_name_and_a_leave_reach_the_right_lists_of_a_host_with_two_networks() {
        let mut net = Net::network(2);
        let (first, second, host) = (net.id(0), net.create(0), net.key(0));
        net.join_to(1, 0, &second);
        net.tick(5);
        net.events(0);
        net.act(1, |core, now, out| core.rename("Renamed", now, out));
        let events = net.events(0).into_iter();
        let renamed: Vec<Event> = events
            .filter(|event| matches!(event, Event::Roster(_)))
            .collect();
        assert_eq!(renamed, [Event::Roster(first), Event::Roster(second)]);
        net.act(1, |core, now, out| {
            assert_eq!(core.leave(&first, now, out), Some(host));
        });
        assert_eq!(net.listed(0, &first), [name(0)]);
        assert_eq!(net.listed(0, &second), [name(0), "Renamed".to_owned()]);
    }

    #[test]
    fn the_host_renames_itself_in_every_own_list_and_a_guest_names_each_host_once() {
        let mut net = Net::network(2);
        let (first, second) = (net.id(0), net.create(0));
        net.join_to(1, 0, &second);
        net.tick(5);
        net.act(0, |core, now, out| core.rename("Boss", now, out));
        for network in [first, second] {
            assert_eq!(net.listed(1, &network), ["Boss".to_owned(), name(1)]);
        }
        let sealed = message::build(&Message::Name("Renamed"), LAST, LAST).len() + TUNNEL_OVERHEAD;
        let now = net.now;
        let node = &mut net.nodes[1];
        node.core.rename("Renamed", now, &mut node.out);
        let mut named = 0;
        net.deliver(|sender, receiver, datagram| {
            named += usize::from((sender, receiver) == (1, 0) && datagram.len() == sealed);
            false
        });
        assert_eq!(named, 1);
        for network in [first, second] {
            let names = ["Boss".to_owned(), "Renamed".to_owned()];
            assert_eq!(net.listed(0, &network), names);
        }
    }

    #[test]
    fn deleting_a_network_declines_its_requests_and_kills_its_code() {
        let mut net = Net::new(&[true, false, true, true]);
        net.nodes[0].approving = false;
        net.lock(0, true);
        let (first, second) = (net.id(0), net.create(0));
        let entry = &net.nodes[0].core.hosting[0];
        let (door, boot) = (Some(entry.secret), entry.boot_public);
        net.join(1, 0);
        net.tick(1);
        net.join(2, 0);
        net.join_to(3, 0, &second);
        net.tick(1);
        net.decide(0, 1, true);
        net.tick(2);
        let joining = net.nodes[1].core.joining.as_ref().unwrap();
        assert_eq!(joining.from, Some(net.nodes[0].public));
        let guests = [1, 2].map(|node| net.nodes[node].core.joining.as_ref().unwrap().guest);
        net.delete(0, &first);
        let events = &net.nodes[0].events;
        for guest in guests {
            let declined = Event::Reply(guest, door, Verdict::Refused(Refusal::Declined));
            assert!(events.contains(&declined));
        }
        net.tick(2);
        for node in [1, 2] {
            assert!(
                net.events(node)
                    .contains(&Event::Refused(Refusal::Declined))
            );
            assert!(!net.nodes[node].core.joining());
        }
        net.decide_in(0, &second, 3, true);
        net.nodes[0].out.sent.clear();
        let awaited = SocketAddr::new(net.nodes[3].public.ip(), 7000);
        net.knock(9, boot, awaited);
        assert!(net.nodes[0].out.sent.is_empty());
        let node = &mut net.nodes[0];
        node.events.extend(node.core.events());
        let identity = Identity::new(&secret()).unwrap();
        let said = transcript(&[9; 32], boot.as_bytes());
        for stale in [first, Bytes([5; 32])] {
            let letter = Letter {
                guest: [9; 32],
                key: identity.key(),
                proof: identity.sign(&said),
                name: name(9),
                addresses: Vec::new(),
                created: 0,
                member: [0; MEMBER],
                door: None,
            };
            let now = net.now;
            net.nodes[0].core.ask(&stale, letter, now);
            assert!(net.nodes[0].core.events().is_empty());
        }
        net.tick(5);
        assert_eq!(net.listed(0, &second), [name(0), name(3)]);
        assert!(net.nodes[0].core.applicants(&first).is_empty());
    }

    #[test]
    fn a_member_away_during_a_delete_learns_it_on_return() {
        for (shared, restarted) in [(false, false), (false, true), (true, false), (true, true)] {
            let mut net = Net::new(&[true, true]);
            let first = net.id(0);
            net.join(1, 0);
            net.tick(5);
            let second = net.create(0);
            if shared {
                net.join_to(1, 0, &second);
                net.tick(5);
            }
            net.cut = vec![(0, 1), (1, 0)];
            net.tick(PATH_SILENCE.as_secs() + 2);
            net.delete(0, &first);
            if restarted {
                net.restart(0);
            }
            net.tick(5);
            let context = format!("shared {shared}, restarted {restarted}");
            assert!(net.list(1, &first).is_some(), "{context}");
            net.events(1);
            net.cut.clear();
            net.tick(40);
            assert!(net.list(1, &first).is_none(), "{context}");
            assert!(net.events(1).contains(&Event::Removed(first)), "{context}");
            assert_eq!(net.list(1, &second).is_some(), shared, "{context}");
        }
    }

    #[test]
    fn a_member_behind_a_relay_learns_of_a_delete() {
        let mut net = Net::network(3);
        net.cut = vec![(0, 2), (2, 0)];
        net.tick(PATH_SILENCE.as_secs() + 6);
        assert_eq!(net.link(0, 2), Link::Relayed);
        let network = net.id(0);
        net.delete(0, &network);
        net.tick(5);
        assert!(net.list(2, &network).is_none());
        assert!(net.events(2).contains(&Event::Removed(network)));
    }

    #[test]
    fn only_buried_lists_tell_and_none_counts_or_shows() {
        let mut net = Net::network(2);
        let first = net.id(0);
        let token = net.nodes[0].core.hosting[0].door.token;
        assert!(net.delete(0, &first).is_some_and(|list| list.marked()));
        let core = &net.nodes[0].core;
        assert!(core.rosters().is_empty() && !core.tokens().contains(&token));
        net.act(0, |core, now, out| {
            assert_eq!(core.leave(&first, now, out), None)
        });
        let public = net.nodes[0].core.public;
        let from: SocketAddr = "198.51.100.9:4000".parse().unwrap();
        net.nodes[0].out.sent.clear();
        net.knock(9, public, from);
        let mut seats = net.nodes[0].core.guests.iter().flatten();
        assert!(seats.all(|seat| seat.from != from));
        assert!(net.nodes[0].out.sent.is_empty());
    }

    #[test]
    fn a_member_marked_in_a_live_list_learns_the_last_of_eight_deletes_on_return() {
        let mut net = Net::new(&[true, true]);
        let first = net.id(0);
        net.join(1, 0);
        net.tick(15);
        net.act(1, |core, now, out| {
            assert!(core.leave(&first, now, out).is_some());
        });
        net.tick(2);
        let mut nights = Vec::new();
        for night in 0..BURIED {
            let network = net.create(0);
            net.join_to(1, 0, &network);
            net.tick(5);
            if night + 1 == BURIED {
                net.cut = vec![(0, 1), (1, 0)];
                net.tick(PATH_SILENCE.as_secs() + 2);
            }
            net.delete(0, &network);
            net.tick(5);
            nights.push(network);
        }
        let last = nights.pop().unwrap();
        assert!(nights.iter().all(|network| net.list(1, network).is_none()));
        assert!(net.list(1, &last).is_some());
        net.cut.clear();
        net.tick(2 * GUEST_LIFE.as_secs());
        assert!(net.list(1, &last).is_none());
    }

    #[test]
    fn a_player_without_a_network_of_its_own_joins_plays_renames_and_leaves() {
        let mut net = Net::new(&[true, true]);
        net.strip(1);
        net.tick(2 * DIGEST_BEATS);
        let stranger = Identity::new(&secret()).unwrap().key();
        net.act(1, |core, now, out| {
            core.renew(&stranger, now, out);
            core.decide(&stranger, &stranger, true, now);
            core.remove(&stranger, &stranger, now, out);
            core.lock(&stranger, true, now, out);
            assert!(core.delete(&stranger, now, out).is_none());
            assert!(core.leave(&stranger, now, out).is_none());
            assert!(core.applicants(&stranger).is_empty() && core.accepted(&stranger).is_empty());
            assert!(core.invite(&stranger).is_none() && core.tokens().is_empty());
        });
        net.join(1, 0);
        net.tick(7);
        assert_eq!(net.names(1, 0), [name(0), name(1)]);
        assert_eq!(net.link(1, 0), Link::Direct);
        let there = net.send(1, net.address(0), (MATCH, MATCH), b"there");
        assert_eq!(net.frames(0)[0][ETHERNET..], there);
        net.act(1, |core, now, out| core.rename("Renamed", now, out));
        assert!(net.named(0, 0, "Renamed"));
        let other = Identity::new(&secret()).unwrap();
        let foreign = Roster::found(&other, net.key(0), &name(0), 9).unwrap();
        let guest = net.key(1);
        net.events(1);
        net.act(0, |core, _, out| {
            let slot = core.place(&guest).unwrap();
            core.tell(slot, &Message::Leave(stranger), out);
            core.tell(slot, &Message::Digest(stranger, [0; 32]), out);
            core.tell(slot, &Message::Name("Other"), out);
            core.tell(slot, &Message::List(foreign.bytes()), out);
        });
        let listed = |event: &Event| matches!(event, Event::Roster(_) | Event::Removed(_));
        assert!(!net.events(1).iter().any(listed));
        assert_eq!(net.nodes[1].core.rosters().len(), 1);
        let network = net.id(0);
        net.act(1, |core, now, out| {
            assert!(core.leave(&network, now, out).is_some())
        });
        net.tick(DIGEST_BEATS);
        assert!(net.nodes[1].core.rosters().is_empty());
        assert_eq!(net.names(0, 0), [name(0)]);
    }

    #[test]
    fn creating_a_network_gives_it_a_code() {
        let mut net = Net::new(&[true]);
        net.strip(0);
        assert!(net.events(0).is_empty());
        let network = net.create(0);
        assert_eq!(
            net.events(0),
            [Event::Door(network), Event::Roster(network)]
        );
        let list = net.list(0, &network).unwrap();
        assert_eq!(list.host(), net.key(0));
        let core = &net.nodes[0].core;
        assert!(core.invite(&network).is_some());
        assert_eq!(core.tokens(), [core.hosting[0].door.token]);
        net.act(0, |core, now, out| {
            assert_eq!(core.leave(&network, now, out), None)
        });
        assert!(net.list(0, &network).is_some());
    }

    #[test]
    fn a_member_or_an_accepted_applicant_of_one_network_still_asks_for_another() {
        let mut net = Net::new(&[true, true, true]);
        net.join(1, 0);
        net.tick(5);
        net.nodes[0].approving = false;
        let (first, second) = (net.id(0), net.create(0));
        net.lock_in(0, &first, true);
        net.lock_in(0, &second, true);
        net.join_to(1, 0, &second);
        net.tick(3);
        assert_eq!(asking(&net, 0, &second), [net.key(1)]);
        assert_eq!(net.listed(0, &second), [name(0)]);
        assert!(net.nodes[1].core.joining());
        net.join_to(2, 0, &second);
        net.tick(2);
        net.join(2, 0);
        net.tick(2);
        net.decide_in(0, &first, 2, true);
        let secret = *net.nodes[0].core.invite(&second).unwrap();
        let now = net.now;
        net.nodes[2].core.join(&secret, 9, now);
        let guest = net.nodes[2].core.joining.as_ref().unwrap().guest;
        let host = net.nodes[0].public;
        net.nodes[2].core.approach(guest, &[host]);
        net.tick(5);
        assert!(net.nodes[2].core.joining());
        assert_eq!(net.listed(0, &second), [name(0)]);
        assert!(asking(&net, 0, &second).contains(&net.key(2)));
        let core = &net.nodes[0].core;
        let mut seats = core.guests.iter().flatten();
        let seat = seats.find(|seat| seat.public == guest).unwrap();
        assert_eq!(seat.token, core.hosting[1].door.token);
    }

    #[test]
    fn every_player_shows_the_code_and_hears_a_new_one_even_after_being_away() {
        let mut net = Net::network(4);
        let (network, code) = (net.id(0), net.code(0));
        let shown = |net: &Net| {
            let shown = |node: usize| net.nodes[node].core.invite(&network).copied();
            [1, 2, 3].map(shown)
        };
        assert_eq!(shown(&net), [Some(code); 3]);
        net.events(1);
        net.close(3);
        net.renew(0);
        net.pump();
        let renewed = net.code(0);
        assert_ne!(renewed, code);
        assert_eq!(shown(&net), [Some(renewed), Some(renewed), Some(code)]);
        assert!(net.events(1).contains(&Event::Door(network)));
        net.close(0);
        net.reopen(3);
        net.tick(5);
        assert_eq!(shown(&net), [Some(renewed); 3]);
    }

    #[test]
    fn only_the_host_changes_the_code_the_lock_and_the_list() {
        let mut net = Net::network(3);
        let (network, other) = (net.id(0), net.key(2));
        let before = net.doors(&network);
        assert!(before[0].is_some() && before[..] == vec![before[0].clone(); 3]);
        let old = before[0].clone().unwrap();
        net.act(1, |core, now, out| {
            core.renew(&network, now, out);
            core.lock(&network, true, now, out);
            core.remove(&network, &other, now, out);
            assert!(core.delete(&network, now, out).is_none());
        });
        let own = &net.nodes[1].core.identity;
        let forged = Door::seal(u64::MAX, network, [9; 32], &[8; 32], own);
        let forged = [&[8; 32][..], forged.bytes()].concat();
        net.says(1, 2, &Message::Door(&forged));
        assert_eq!(net.doors(&network), before);
        assert_eq!(net.names(0, 0), [name(0), name(1), name(2)]);
        net.renew(0);
        net.pump();
        let renewed = net.doors(&network);
        assert_ne!(renewed, before);
        net.says(1, 2, &Message::Door(&old));
        assert_eq!(net.doors(&network), renewed);
    }

    #[test]
    fn a_player_lets_a_newcomer_in_while_the_host_is_away_and_the_host_signs_it_later() {
        let mut net = Net::new(&[true; 4]);
        for guest in [1, 2] {
            net.join(guest, 0);
            net.tick(5);
        }
        net.tick(ARRIVAL.as_secs());
        let network = net.id(0);
        net.close(0);
        net.join(3, 0);
        net.tick(5);
        let everyone: Vec<String> = (0..4).map(name).collect();
        for player in 1..4 {
            assert_eq!(net.names(player, 0), everyone);
            assert_eq!(net.unlisted(player, &network), 1);
        }
        assert!(net.events(3).contains(&Event::Roster(network)));
        net.tick(10);
        assert_eq!(
            (net.link(3, 1), net.link(3, 2)),
            (Link::Direct, Link::Direct)
        );
        assert_eq!(net.names(0, 0), [name(0), name(1), name(2)]);
        net.reopen(0);
        net.tick(5);
        for player in 0..4 {
            assert_eq!(net.names(player, 0), everyone);
            assert_eq!(net.unlisted(player, &network), 0);
            assert_eq!(net.list(player, &network), net.list(0, &network));
        }
    }

    #[test]
    fn an_open_network_takes_everyone_with_the_code_with_and_without_the_host() {
        let mut net = Net::new(&[true; 5]);
        net.nodes[0].approving = false;
        let network = net.id(0);
        net.join(1, 0);
        net.tick(5);
        assert!(net.holds(1, 0));
        net.tick(ARRIVAL.as_secs());
        net.close(0);
        net.join(2, 0);
        net.tick(5);
        assert_eq!(net.names(2, 0), [name(0), name(1), name(2)]);
        net.reopen(0);
        net.tick(5);
        assert_eq!(net.unlisted(1, &network), 0);
        net.lock(0, true);
        net.join(3, 0);
        net.tick(5);
        assert!(net.nodes[3].core.joining());
        assert_eq!(asking(&net, 0, &network), [net.key(3)]);
        net.lock(0, false);
        assert!(asking(&net, 0, &network).is_empty());
        net.tick(5);
        assert!(net.holds(3, 0) && !net.nodes[3].core.joining());
    }

    #[test]
    fn a_locked_network_asks_nobody_but_its_host() {
        let mut net = Net::new(&[true; 3]);
        net.nodes[0].approving = false;
        let (network, newcomer) = (net.id(0), net.key(2));
        net.lock(0, true);
        net.join(1, 0);
        net.tick(5);
        assert_eq!(asking(&net, 0, &network), [net.key(1)]);
        assert!(net.nodes[1].core.joining() && net.names(0, 0).len() == 1);
        net.decide(0, 1, true);
        net.tick(ARRIVAL.as_secs() + 5);
        assert!(net.holds(1, 0) && net.list(1, &network).unwrap().locked());
        let refused = |net: &mut Net| {
            assert!(asking(net, 1, &network).is_empty());
            net.decide_in(1, &network, 2, true);
            net.tick(5);
            assert!(net.nodes[1].core.hosting[1].requests.is_empty());
            assert!(net.nodes[2].core.joining() && net.names(1, 0).len() == 2);
        };
        net.close(0);
        net.join(2, 0);
        net.tick(5);
        refused(&mut net);
        net.reopen(0);
        net.tick(20);
        assert_eq!(asking(&net, 0, &network), [newcomer]);
        refused(&mut net);
        net.decide(0, 2, true);
        net.tick(5);
        assert_eq!(net.names(2, 0), [name(0), name(1), name(2)]);
        assert_eq!(net.unlisted(1, &network), 0);
    }

    #[test]
    fn a_player_cannot_answer_a_request_it_holds_from_before_the_lock() {
        let mut net = Net::network(3);
        net.nodes.extend(Net::new(&[true; 4]).nodes.split_off(3));
        let (network, newcomer) = (net.id(0), net.key(3));
        net.cut = (0..3)
            .flat_map(|player| [(player, 3), (3, player)])
            .collect();
        net.join(3, 0);
        net.tick(2);
        net.lock(0, true);
        net.decide_in(1, &network, 3, true);
        assert!(asking(&net, 1, &network).is_empty());
        let mut held = net.nodes[1].core.hosting[1].requests.iter();
        let held = held.find(|request| request.applicant.identity == newcomer);
        assert!(!held.unwrap().accepted);
    }

    #[test]
    fn the_host_and_one_player_look_for_letters_and_two_players_do_without_the_host() {
        let mut net = Net::network(5);
        let network = net.id(0);
        assert_eq!(net.served(&network), [0]);
        net.tick(ARRIVAL.as_secs());
        assert_eq!(net.served(&network), [0, 1]);
        net.close(0);
        assert_eq!(net.served(&network), [1, 2]);
        net.close(1);
        assert_eq!(net.served(&network), [2, 3]);
        net.reopen(1);
        net.tick(5);
        assert_eq!(net.served(&network), [2]);
        net.tick(ARRIVAL.as_secs());
        assert_eq!(net.served(&network), [1, 2]);
        net.reopen(0);
        assert_eq!(net.served(&network), [0, 1, 2]);
        net.tick(5);
        assert_eq!(net.served(&network), [0, 1]);
        net.act(0, |core, now, out| core.rest(&network, now, out));
        assert_eq!(net.served(&network), [1, 2]);
        net.renew(1);
        assert_eq!(net.served(&network), [1, 2]);
    }

    #[test]
    fn a_player_without_a_door_keeps_nobody_from_looking_for_letters() {
        let mut net = Net::network(4);
        let network = net.id(0);
        net.nodes[1].old = true;
        net.tick(SERVING.as_secs() + ARRIVAL.as_secs());
        net.close(0);
        assert_eq!(net.served(&network), [2, 3]);
        assert_eq!(net.link(2, 1), Link::Direct);
    }

    #[test]
    fn a_letter_for_the_host_alone_is_not_passed_on() {
        for alone in [false, true] {
            let mut net = Net::network(3);
            net.nodes.extend(Net::new(&[true; 4]).nodes.split_off(3));
            net.nodes[3].old = alone;
            let network = net.id(0);
            net.tick(ARRIVAL.as_secs());
            net.join(3, 0);
            net.tick(5);
            assert_eq!(net.listed(3, &network).len(), 4);
            let newcomer = net.key(3);
            for player in [1, 2] {
                let mut held = net.nodes[player].core.hosting[1].requests.iter();
                let passed = held.any(|request| request.applicant.identity == newcomer);
                assert_eq!(passed, !alone);
            }
        }
    }

    #[test]
    fn the_next_player_takes_its_turn_when_the_first_cannot_connect_to_a_newcomer() {
        for acquainted in [false, true] {
            let mut net = Net::network(3);
            net.nodes.extend(Net::new(&[true; 4]).nodes.split_off(3));
            if acquainted {
                net.join(3, 2);
                net.tick(5);
            }
            net.tick(ARRIVAL.as_secs());
            net.close(0);
            net.cut = vec![(1, 3), (3, 1)];
            net.join(3, 0);
            net.tick(TURN.as_secs());
            assert_eq!(net.nodes[2].core.reaches(&net.key(3)), acquainted);
            assert!(net.nodes[3].core.joining());
            assert_eq!(net.nodes[2].core.accepted(&net.id(0)), []);
            net.tick(5);
            assert_eq!(net.names(3, 0).len(), 4);
            net.tick(PATH_SILENCE.as_secs() * 2);
            assert_eq!(net.link(3, 1), Link::Relayed);
        }
    }

    #[test]
    fn a_player_who_comes_back_again_is_left_to_the_first_by_those_it_has_met() {
        let mut net = Net::network(3);
        let (network, secret) = (net.id(0), net.code(0));
        net.tick(ARRIVAL.as_secs());
        net.close(0);
        let lets_in = |net: &mut Net, salt: u64| {
            let now = net.now;
            net.nodes[1].core.join(&secret, salt, now);
            let letter = net.letter(1).unwrap();
            net.nodes[1].core.cancel();
            net.events(2);
            net.act(2, |core, now, _| core.ask(&network, letter, now));
            let accepted = |event: &Event| matches!(event, Event::Reply(.., Verdict::Accepted));
            net.events(2).iter().any(accepted)
        };
        net.close(1);
        net.tick(5);
        assert!(lets_in(&mut net, 7));
        net.reopen(1);
        net.tick(5);
        assert!(net.nodes[2].core.reaches(&net.key(1)));
        assert!(!lets_in(&mut net, 8));
    }

    #[test]
    fn everyone_who_waits_behind_a_router_gets_in_once_the_network_is_unlocked() {
        let mut net = Net::new(&[false; 7]);
        net.nodes[0].approving = false;
        net.lock(0, true);
        for guest in 1..7 {
            net.join(guest, 0);
            net.tick(2);
        }
        assert_eq!(asking(&net, 0, &net.id(0)).len(), 6);
        net.lock(0, false);
        for _ in 0..6 {
            net.act(0, |core, now, out| core.tick(now, out));
        }
        assert_eq!(net.nodes[0].core.punches.len(), 6);
        net.tick(10);
        assert_eq!(net.names(0, 0).len(), 7);
    }

    #[test]
    fn an_open_network_lets_no_more_newcomers_in_than_there_are_places() {
        let mut net = Net::new(&[true]);
        for seed in 0..NETWORK_LIMIT as u8 + 5 {
            net.ask(seed);
        }
        net.tick(5);
        let core = &net.nodes[0].core;
        assert_eq!(core.accepted(&net.id(0)).len(), NETWORK_LIMIT - 1);
    }

    #[test]
    fn a_player_who_is_out_again_leaves_no_request_behind() {
        for leaves in [false, true] {
            let mut net = Net::network(3);
            net.nodes.extend(Net::new(&[true; 4]).nodes.split_off(3));
            let (network, guest) = (net.id(0), net.key(3));
            let held = |net: &Net, player: usize| {
                let core = &net.nodes[player].core;
                let mut requests = core.hosting[core.hosted(&network).unwrap()].requests.iter();
                requests.any(|request| request.applicant.identity == guest)
            };
            net.join(3, 0);
            net.tick(5);
            assert_eq!(net.link(3, 0), Link::Direct);
            assert!(held(&net, 1) && held(&net, 2));
            if leaves {
                net.part(3, 0);
            } else {
                net.act(0, |core, now, out| core.remove(&network, &guest, now, out));
            }
            assert!((0..3).all(|player| !held(&net, player)));
        }
    }

    #[test]
    fn a_player_hands_on_only_real_letters_and_only_a_few_a_second_count() {
        let mut net = Net::network(3);
        net.nodes[0].approving = false;
        net.lock(0, true);
        let network = net.id(0);
        let entry = &net.nodes[1].core.hosting[1];
        let (secret, boot) = (entry.secret, *entry.boot_public.as_bytes());
        let created = net.epoch;
        let letter = |seed: u8, said: &[u8; 32]| {
            let (identity, guest) = (crate::key::tests::identity(), [seed; 32]);
            Letter {
                guest,
                key: identity.key(),
                proof: identity.sign(&transcript(&guest, said)),
                name: name(9),
                addresses: Vec::new(),
                created,
                member: [0; MEMBER],
                door: Some(secret),
            }
        };
        for (said, told) in [(&[0; 32], 0), (&boot, 2)] {
            let node = &mut net.nodes[1];
            node.core
                .letter(&network, letter(1, said), net.now, &mut node.out);
            assert_eq!(node.out.sent.len(), told);
            node.out.sent.clear();
        }
        for second in 1..=2 {
            net.now += BEAT;
            for index in 0..10 {
                let letter = letter(10 * second + index, &boot);
                let passed = [&letter.guest[..], &letter.pack(true)].concat();
                net.says(1, 0, &Message::Letter(network, &passed));
            }
            let budget = LETTER_BUDGET as usize;
            let asked = usize::from(second) * budget;
            assert_eq!(asking(&net, 0, &network).len(), asked);
        }
    }

    #[test]
    fn listing_and_leaving_in_turns_makes_the_host_send_a_few_lists_a_second_at_most() {
        let mut net = Net::network(6);
        let (network, player) = (net.id(0), net.key(5));
        net.join(0, 5);
        net.tick(5);
        let mut lists = 0;
        for _ in 0..20 {
            let mut told = |net: &mut Net, from: usize, message: &Message<'_>| {
                let host = net.address(0);
                let node = &mut net.nodes[from];
                let slot = node.core.slot(host).unwrap();
                node.core.tell(slot, message, &mut node.out);
                net.deliver(|sender, _, datagram| {
                    lists += usize::from(sender == 0 && datagram.len() > 300);
                    false
                });
            };
            told(&mut net, 5, &Message::Leave(network));
            let mut list = net.list(1, &network).unwrap().clone();
            list.add(player, &name(5)).unwrap();
            let entries = list.unlisted();
            told(
                &mut net,
                1,
                &Message::Unlisted(network, list.digest(), &entries),
            );
        }
        assert!(lists > 0 && lists <= 2 * LEAVE_BUDGET as usize * 5);
        net.tick(2);
        net.says(5, 0, &Message::Leave(network));
        assert!(!net.named(0, 0, &name(5)));
    }

    #[test]
    fn a_code_leads_into_its_network_even_when_another_host_copied_its_token() {
        let mut net = Net::new(&[true; 4]);
        for (guest, host) in [(2, 1), (1, 0), (2, 0)] {
            net.join(guest, host);
            net.tick(5);
        }
        let (ours, theirs) = (net.id(0), net.id(1));
        let copier = &net.nodes[1].core;
        let (token, held) = (
            copier.door(&ours).unwrap().token,
            copier.door(&theirs).unwrap(),
        );
        let secret = [8; 32];
        let copied = Door::seal(held.serial + 1, theirs, token, &secret, &copier.identity);
        let copied = [&secret[..], copied.bytes()].concat();
        net.says(1, 2, &Message::Door(&copied));
        let tokens = [ours, theirs].map(|key| net.nodes[2].core.door(&key).unwrap().token);
        assert_eq!(tokens, [token; 2]);
        net.tick(ARRIVAL.as_secs());
        net.close(0);
        net.close(1);
        net.join(3, 0);
        net.tick(5);
        assert!(net.list(3, &ours).is_some() && net.list(3, &theirs).is_none());
    }

    #[test]
    fn the_address_of_a_player_who_left_goes_to_nobody_who_lists_it_again() {
        let mut net = Net::new(&[true; 4]);
        for (guest, host) in [(1, 0), (2, 0), (3, 0), (3, 2)] {
            net.join(guest, host);
            net.tick(5);
        }
        net.part(2, 0);
        net.tick(5);
        assert_eq!(net.link(3, 2), Link::Direct);
        let (network, left) = (net.id(0), net.key(2));
        let moved: SocketAddr = "203.0.113.77:4000".parse().unwrap();
        net.nodes[2].public = moved;
        net.tick(30);
        assert_eq!(net.peer(3, 2).direct, Some(moved));
        net.close(0);
        let mut list = net.list(1, &network).unwrap().clone();
        list.add(left, &name(2)).unwrap();
        let entries = list.unlisted();
        for player in [1, 3] {
            net.act(player, |core, now, out| {
                let mut held = core.rosters.iter();
                let held = held.position(|roster| roster.network() == network);
                core.enlist(held.unwrap(), &entries, now, out);
            });
        }
        for address in ["203.0.113.2:4000", "203.0.113.78:4000"] {
            net.nodes[1].public = address.parse().unwrap();
            for _ in 0..2 * IDLE_BEATS {
                net.tick(1);
                assert!(!net.peer(1, 2).candidates.contains(&moved));
                assert!(!net.peer(1, 3).links.contains(&net.address(2)));
            }
            assert_eq!(net.peer(3, 1).direct, Some(net.nodes[1].public));
        }
    }

    #[test]
    fn unlisted_players_count_only_with_the_same_list_and_from_a_player_of_it() {
        let mut net = Net::network(3);
        net.nodes.extend(Net::new(&[true; 4]).nodes.split_off(3));
        let (network, own) = (net.id(0), net.id(2));
        net.join(3, 2);
        net.tick(5);
        net.close(0);
        let mut list = net.list(1, &network).unwrap().clone();
        list.add(crate::key::tests::identity().key(), "Unlisted")
            .unwrap();
        let (digest, entries) = (list.digest(), list.unlisted());
        net.says(1, 2, &Message::Unlisted(network, [0; 32], &entries));
        net.says(3, 2, &Message::Unlisted(network, digest, &entries));
        net.says(1, 2, &Message::Unlisted(own, digest, &entries));
        assert_eq!(net.unlisted(2, &network) + net.unlisted(2, &own), 0);
        net.events(2);
        net.says(1, 2, &Message::Unlisted(network, digest, &entries));
        assert_eq!(net.unlisted(2, &network), 1);
        assert_eq!(net.events(2), [Event::Roster(network)]);
        net.says(1, 2, &Message::Unlisted(network, digest, &entries));
        assert!(net.events(2).is_empty());
    }

    #[test]
    fn a_player_let_in_without_the_host_and_removed_by_it_is_out_for_everyone() {
        let mut net = Net::new(&[true; 4]);
        for guest in [1, 2] {
            net.join(guest, 0);
            net.tick(5);
        }
        net.tick(ARRIVAL.as_secs());
        net.close(0);
        net.join(3, 0);
        net.tick(5);
        assert!(net.holds(3, 0));
        net.close(2);
        net.reopen(0);
        net.tick(5);
        let (network, removed) = (net.id(0), net.key(3));
        net.act(0, |core, now, out| {
            core.remove(&network, &removed, now, out)
        });
        assert!(!net.holds(3, 0));
        net.close(0);
        net.reopen(2);
        net.tick(5);
        for player in [1, 2] {
            assert_eq!(net.names(player, 0), [name(0), name(1), name(2)]);
        }
    }

    #[test]
    fn players_who_lost_each_other_find_back_through_the_code_without_anyone_noticing() {
        for locked in [false, true] {
            let mut net = Net::network(3);
            let network = net.id(0);
            net.act(0, |core, now, out| core.lock(&network, locked, now, out));
            net.close(0);
            for (node, address) in [(1, "198.51.100.1:4000"), (2, "198.51.100.2:4000")] {
                net.nodes[node].off = true;
                net.nodes[node].public = address.parse().unwrap();
            }
            net.reopen(1);
            net.tick(ARRIVAL.as_secs() * 2);
            assert_eq!(net.link(1, 2), Link::Offline);
            net.reopen(2);
            net.events(1);
            net.events(2);
            let mut seconds = 0;
            while net.link(1, 2) != Link::Direct || net.link(2, 1) != Link::Direct {
                assert!(seconds < ARRIVAL.as_secs() + 10);
                assert!(!net.nodes[2].core.joining());
                assert_eq!(net.nodes[1].core.accepted(&network), []);
                net.tick(1);
                seconds += 1;
            }
            net.tick(2);
            for node in [1, 2] {
                assert!(net.nodes[node].core.joining.is_none());
                let events = net.events(node);
                let told = |event: &Event| matches!(event, Event::Refused(_) | Event::TimedOut);
                assert!(!events.iter().any(told));
            }
        }
    }

    #[test]
    fn two_groups_without_a_common_player_find_each_other_through_the_code() {
        let mut net = Net::network(3);
        net.nodes.extend(Net::new(&[true; 5]).nodes.split_off(3));
        let network = net.id(0);
        net.close(1);
        net.close(2);
        for newcomer in [3, 4] {
            net.join(newcomer, 0);
            net.tick(10);
        }
        net.close(0);
        net.reopen(1);
        net.reopen(2);
        net.tick(ARRIVAL.as_secs() - 1);
        assert_eq!(
            (net.link(1, 2), net.link(3, 4)),
            (Link::Direct, Link::Direct)
        );
        assert_eq!(net.listed(1, &network).len(), 3);
        assert_eq!(net.link(3, 1), Link::Offline);
        let mut looked = Vec::new();
        for _ in 0..10 {
            net.tick(1);
            let returning = |node: &usize| net.nodes[*node].core.joining.is_some();
            looked.extend((1..5).filter(returning));
        }
        assert!(looked.contains(&1) && !looked.contains(&2) && !looked.contains(&4));
        net.tick(IDLE_BEATS + 5);
        for (player, other) in [(1, 3), (1, 4), (2, 3), (2, 4)] {
            assert_eq!(net.link(player, other), Link::Direct);
            assert_eq!(net.list(player, &network), net.list(other, &network));
        }
    }

    #[test]
    fn a_host_hears_of_players_let_in_by_someone_who_is_away() {
        let mut net = Net::network(2);
        net.nodes.extend(Net::new(&[true; 4]).nodes.split_off(2));
        let network = net.id(0);
        net.tick(ARRIVAL.as_secs());
        net.close(0);
        for newcomer in [2, 3] {
            net.join(newcomer, 0);
            net.tick(10);
        }
        net.close(1);
        net.reopen(0);
        net.tick(5);
        assert_eq!(net.link(2, 3), Link::Direct);
        assert_eq!(net.listed(0, &network).len(), 2);
        net.tick(RETURN_EVERY.as_secs());
        for player in [2, 3] {
            assert_eq!(net.link(0, player), Link::Direct);
            assert_eq!(net.unlisted(player, &network), 0);
            assert_eq!(net.list(player, &network), net.list(0, &network));
        }
        assert_eq!(net.listed(0, &network).len(), 4);
    }

    #[test]
    fn a_host_met_through_another_network_hears_of_a_player_let_in_without_it() {
        let mut net = Net::new(&[true; 3]);
        let (first, second) = (net.id(0), net.create(0));
        net.join_to(1, 0, &first);
        net.join_to(2, 0, &second);
        net.tick(ARRIVAL.as_secs() + 5);
        net.close(0);
        net.join_to(2, 0, &first);
        net.tick(5);
        assert_eq!(net.unlisted(2, &first), 1);
        net.close(1);
        net.reopen(0);
        net.tick(5);
        assert_eq!(net.link(0, 2), Link::Direct);
        assert_eq!(net.listed(0, &first).len(), 2);
        net.tick(RETURN_EVERY.as_secs());
        assert_eq!(net.listed(0, &first).len(), 3);
        assert_eq!(net.list(2, &first), net.list(0, &first));
    }

    #[test]
    fn a_player_who_finds_nobody_stops_and_tries_again_later() {
        let mut net = Net::network(2);
        let network = net.id(0);
        net.close(0);
        net.reopen(1);
        let returning = |net: &Net| net.nodes[1].core.joining.is_some();
        net.tick(ARRIVAL.as_secs() - 1);
        assert!(!returning(&net));
        net.tick(2);
        assert!(returning(&net) && !net.nodes[1].core.joining());
        net.tick(RETURN_PATIENCE.as_secs() + 1);
        assert!(!returning(&net));
        net.tick(RETURN_EVERY.as_secs() - RETURN_PATIENCE.as_secs() - 5);
        assert!(!returning(&net));
        net.tick(10);
        assert!(returning(&net));
        net.act(1, |core, now, out| core.rest(&network, now, out));
        assert!(!returning(&net));
        net.tick(2 * RETURN_EVERY.as_secs());
        assert!(!returning(&net));
        let ended = |event: &Event| matches!(event, Event::Refused(_) | Event::TimedOut);
        assert!(!net.events(1).iter().any(ended));
    }

    #[test]
    fn a_player_alone_in_many_networks_looks_into_each_of_them() {
        let now = Instant::now();
        let own = Identity::new(&secret()).unwrap();
        let (mut rosters, mut doors) = (Vec::new(), Vec::new());
        for _ in 0..8 {
            let (network, host) = (
                Identity::new(&secret()).unwrap(),
                Identity::new(&secret()).unwrap(),
            );
            let mut roster = Roster::found(&network, host.key(), "Host", 1).unwrap();
            roster.admit(own.key(), "Player", 1, &network).unwrap();
            let door = Door::seal(1, network.key(), [5; 32], &[6; 32], &host);
            doors.push((network.key(), [&[6; 32][..], door.bytes()].concat()));
            rosters.push(roster);
        }
        let known = Vec::new();
        let mut core = Core::new(
            own,
            Vec::new(),
            &[],
            &doors,
            "Player",
            rosters,
            &[],
            known,
            [9; 32],
            1,
            now,
        );
        let mut looked = Vec::new();
        for second in 0..10 * 60 {
            core.tick(now + BEAT * second, &mut Out::default());
            let code = core.joining.as_ref().map(|joining| joining.secret);
            if let Some(code) = code.filter(|code| !looked.contains(code)) {
                looked.push(code);
            }
        }
        assert_eq!(looked.len(), 8);
    }

    #[test]
    fn a_removed_player_who_comes_back_by_itself_only_learns_that_it_is_out() {
        let mut net = Net::network(3);
        let (network, removed) = (net.id(0), net.key(2));
        net.nodes[2].off = true;
        net.act(0, |core, now, out| {
            core.remove(&network, &removed, now, out)
        });
        net.close(0);
        net.nodes[1].public = "198.51.100.1:4000".parse().unwrap();
        net.tick(ARRIVAL.as_secs() + JOIN_PATIENCE.as_secs());
        net.reopen(2);
        for _ in 0..ARRIVAL.as_secs() + 10 {
            net.tick(1);
            assert_eq!(net.nodes[1].core.accepted(&network), []);
        }
        assert!(net.list(2, &network).is_none());
        assert!(net.events(2).contains(&Event::Removed(network)));
        assert!(net.nodes[2].core.joining.is_none());
        assert_eq!(net.names(1, 0), [name(0), name(1)]);
    }

    #[test]
    fn a_removed_player_stays_out_even_when_its_mark_made_way_for_new_players() {
        let mut net = Net::network(3);
        let (network, removed) = (net.id(0), net.key(2));
        net.nodes[2].off = true;
        net.act(0, |core, now, out| {
            core.remove(&network, &removed, now, out)
        });
        net.act(0, |core, _, _| fill(core, "Guest"));
        let last = net.list(0, &network).unwrap().players()[NETWORK_LIMIT - 1].key;
        net.act(0, |core, now, out| core.remove(&network, &last, now, out));
        net.act(0, |core, now, out| core.lock(&network, true, now, out));
        let tunnel = key::tunnel(&removed).unwrap();
        assert!(!net.list(0, &network).unwrap().gone(&tunnel));
        for (index, node) in net.nodes[..2].iter_mut().enumerate() {
            let public = format!("198.51.100.{}:4000", index + 1);
            node.public = public.parse().unwrap();
        }
        net.reopen(2);
        net.tick(ARRIVAL.as_secs() + 15);
        assert!(net.list(2, &network).is_none());
        assert!(net.events(2).contains(&Event::Removed(network)));
        assert!(!net.named(0, 0, &name(2)));
    }

    #[test]
    fn a_player_who_missed_the_last_place_learns_that_it_is_out() {
        let mut net = Net::network(2);
        net.nodes.extend(Net::new(&[true; 3]).nodes.split_off(2));
        let network = net.id(0);
        net.tick(ARRIVAL.as_secs());
        net.close(0);
        net.join(2, 0);
        net.tick(5);
        assert_eq!(net.unlisted(2, &network), 1);
        net.close(1);
        net.close(2);
        net.reopen(0);
        net.act(0, |core, _, _| fill(core, "Guest"));
        net.reopen(2);
        net.tick(ARRIVAL.as_secs() + 15);
        assert!(net.list(2, &network).is_none());
        assert!(net.events(2).contains(&Event::Removed(network)));
        assert_eq!(net.names(0, 0).len(), NETWORK_LIMIT);
    }

    #[test]
    fn a_removed_player_who_enters_the_code_again_counts_as_a_newcomer() {
        for locked in [false, true] {
            let mut net = Net::network(3);
            net.nodes[0].approving = false;
            net.lock(0, locked);
            let (network, removed) = (net.id(0), net.key(2));
            net.act(0, |core, now, out| {
                core.remove(&network, &removed, now, out)
            });
            net.tick(ARRIVAL.as_secs());
            net.close(0);
            net.join(2, 0);
            net.tick(5);
            assert_eq!(net.holds(2, 0), !locked);
            net.reopen(0);
            net.tick(20);
            assert_eq!(asking(&net, 0, &network).len(), usize::from(locked));
            net.decide(0, 2, true);
            net.tick(5);
            for player in 0..3 {
                assert_eq!(net.names(player, 0), [name(0), name(1), name(2)]);
                assert_eq!(net.unlisted(player, &network), 0);
            }
        }
    }

    #[test]
    fn a_player_let_in_again_after_its_removal_comes_back_by_itself_to_a_host_who_never_heard_of_it()
     {
        let mut net = Net::network(3);
        let (network, removed) = (net.id(0), net.key(2));
        net.act(0, |core, now, out| {
            core.remove(&network, &removed, now, out)
        });
        net.tick(ARRIVAL.as_secs());
        net.close(0);
        net.join(2, 0);
        net.tick(5);
        assert_eq!(net.unlisted(2, &network), 1);
        net.close(1);
        net.reopen(0);
        net.tick(RETURN_EVERY.as_secs());
        assert_eq!(net.names(0, 0), [name(0), name(1), name(2)]);
        assert_eq!(net.list(2, &network), net.list(0, &network));
    }

    #[test]
    fn only_who_holds_the_door_passes_for_a_player_the_others_have_not_heard_of() {
        let mut net = Net::network(2);
        net.nodes.extend(Net::new(&[true; 3]).nodes.split_off(2));
        let network = net.id(0);
        net.lock(0, true);
        net.tick(ARRIVAL.as_secs());
        net.close(0);
        let door = net.nodes[1].core.hosting[1].secret;
        for (secret, sure) in [([9; 32], false), (door, true)] {
            net.join(2, 0);
            let mut letter = net.letter(2).unwrap();
            letter.door = Some(door);
            letter.member = member(&secret, &letter.guest, &letter.key);
            net.act(1, |core, now, out| core.letter(&network, letter, now, out));
            let held = net.nodes[1].core.hosting[1].requests.iter();
            let accepted: Vec<bool> = held.map(|request| request.accepted).collect();
            assert_eq!(accepted, vec![true; usize::from(sure)]);
            assert_eq!(net.nodes[1].core.accepted(&network), []);
        }
        net.tick(3);
        assert!(net.holds(2, 0));
        assert_eq!(net.names(1, 0), [name(0), name(1), name(2)]);
    }

    #[test]
    fn a_returning_player_brings_its_newer_list_to_the_one_who_lets_it_in() {
        let mut net = Net::network(4);
        let (network, removed) = (net.id(0), net.key(3));
        net.nodes[1].off = true;
        net.act(0, |core, now, out| {
            core.remove(&network, &removed, now, out)
        });
        net.close(0);
        net.nodes[2].off = true;
        net.nodes[2].public = "198.51.100.2:4000".parse().unwrap();
        net.nodes[1].public = "198.51.100.1:4000".parse().unwrap();
        net.reopen(1);
        net.tick(ARRIVAL.as_secs());
        assert_eq!(net.names(1, 0).len(), 4);
        net.reopen(2);
        net.tick(ARRIVAL.as_secs() + 10);
        assert_eq!(net.link(2, 1), Link::Direct);
        assert_eq!(net.names(1, 0), [name(0), name(1), name(2)]);
        assert_eq!(net.list(1, &network), net.list(2, &network));
    }

    #[test]
    fn a_player_refuses_through_the_answer_and_the_host_through_the_tunnel() {
        let mut net = Net::network(2);
        net.nodes.extend(Net::new(&[true; 3]).nodes.split_off(2));
        let network = net.id(0);
        net.tick(ARRIVAL.as_secs());
        net.act(0, |core, now, out| {
            fill(core, "Guest");
            core.spread(&network, now, out);
        });
        net.close(0);
        net.join(2, 0);
        let mut letter = net.letter(2).unwrap();
        let door = net.nodes[1].core.hosting[1].secret;
        letter.door = Some(door);
        let guest = letter.guest;
        net.act(1, |core, now, out| core.letter(&network, letter, now, out));
        let full = Event::Reply(guest, Some(door), Verdict::Refused(Refusal::Full));
        assert!(net.nodes[1].events.contains(&full));
    }

    #[test]
    fn a_host_seals_a_newer_door_at_every_start_and_keeps_its_code() {
        let mut net = Net::new(&[true]);
        let (network, code) = (net.id(0), net.code(0));
        let held = net.nodes[0].core.door(&network).unwrap().clone();
        for _ in 0..2 {
            let before = net.nodes[0].core.door(&network).unwrap().serial;
            net.restart(0);
            let door = net.nodes[0].core.door(&network).unwrap();
            assert_eq!((door.serial, door.invite), (before + 1, code));
        }
        let host = Identity::new(&net.nodes[0].secret).unwrap();
        let network = hosted(&net.nodes[0].secret);
        let own = Own {
            network,
            seed: [3; 32],
        };
        let founded = Hosting::found(own, Some(&held), 5000, &host, net.now);
        assert_eq!(founded.door.serial, 5000);
    }

    #[test]
    fn a_host_back_from_an_old_copy_gives_everyone_its_code_again() {
        let mut net = Net::network(3);
        let network = net.id(0);
        let old = net.nodes[0].core.chain(&network).unwrap();
        let (rosters, secret) = (
            net.nodes[0].core.rosters().to_vec(),
            net.nodes[0].secret.clone(),
        );
        net.renew(0);
        net.pump();
        let renewed = net.code(0);
        assert_eq!(net.nodes[1].core.invite(&network), Some(&renewed));
        net.close(0);
        let identity = Identity::new(&secret).unwrap();
        let (chains, known) = ([(network, old)], Vec::new());
        let hosts = vec![hosted(&secret)];
        net.nodes[0].core = Core::new(
            identity,
            hosts,
            &chains,
            &[],
            &name(0),
            rosters,
            &[],
            known,
            [7; 32],
            5000,
            net.now,
        );
        net.nodes[0].off = false;
        net.tick(KNOCK_IDLE.as_secs() + 5);
        let code = net.code(0);
        assert_ne!(code, renewed);
        for player in [1, 2] {
            assert_eq!(net.nodes[player].core.invite(&network), Some(&code));
        }
    }
}
