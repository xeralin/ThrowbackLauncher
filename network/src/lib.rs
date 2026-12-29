pub mod adapter;
mod book;
mod core;
mod dht;
mod door;
mod filter;
mod invite;
mod key;
mod meeting;
mod message;
mod pack;
mod packet;
mod players;
mod source;

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, ToSocketAddrs, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ring::rand::{SecureRandom, SystemRandom};

pub use crate::adapter::Adapter;
use crate::book::Book;
pub use crate::core::{Applicant, Link};
use crate::core::{Core, Event, Wire, token};
pub use crate::dht::BOOTSTRAP;
use crate::door::Door;
pub use crate::filter::DISCOVERY;
pub use crate::invite::CODE_LIMIT;
pub use crate::key::Key;
use crate::key::{Identity, generate};
use crate::meeting::{Found, Meeting};
pub use crate::packet::hardware;
use crate::players::Roster;
pub use crate::players::{NETWORKS, PREFIX, Refusal, clip};

const POLL: Duration = Duration::from_millis(100);
const TICK: Duration = Duration::from_millis(250);
const BIND_TRIES: u32 = 20;
const BIND_PAUSE: Duration = Duration::from_millis(20);
const SURVEY_TICKS: u32 = 40;
const RESOLVE: Duration = Duration::from_secs(60);
const BOOT_POLL: Duration = Duration::from_secs(1);
const DATAGRAM_LIMIT: usize = 2048;
const FRAME_LIMIT: usize = 2048;
const HOPS: u32 = 5;
const FIRST_PORT: u16 = 49152;
const PORT_SPAN: u16 = 16384;

pub struct Config {
    pub book: PathBuf,
    pub name: String,
    pub bootstrap: Vec<String>,
}

#[derive(Default)]
struct Routes {
    port: u16,
    origin: Option<(Ipv6Addr, u32)>,
    local: Option<Ipv4Addr>,
}

impl Routes {
    fn addresses(&self) -> Vec<SocketAddr> {
        let global = self
            .origin
            .map(|(address, _)| SocketAddr::from((address, self.port)));
        let local = self
            .local
            .map(|address| SocketAddr::from((address, self.port)));
        global.into_iter().chain(local).collect()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Network {
    pub key: Key,
    pub own: bool,
    pub code: Option<String>,
    pub locked: bool,
    pub on: bool,
    pub players: Vec<Player>,
    pub applicants: Vec<Applicant>,
    pub accepted: Vec<Applicant>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Player {
    pub identity: Key,
    pub name: String,
    pub link: Option<Link>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct View {
    pub online: bool,
    pub joining: Option<String>,
    pub networks: Vec<Network>,
}

#[derive(Debug, PartialEq)]
pub enum Update {
    View(View),
    Refused(Refusal),
    TimedOut,
    Removed,
    Detached(String),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Fault {
    Code,
    Own,
    Limit,
}

pub struct Client {
    shared: Arc<Shared>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

struct Shared {
    v4: UdpSocket,
    v6: Option<UdpSocket>,
    engine: Mutex<Engine>,
    saving: Mutex<()>,
    running: AtomicBool,
    notify: Box<dyn Fn(Update) + Send + Sync>,
}

struct Engine {
    core: Core,
    book: Book,
    meeting: Meeting,
    adapter: Option<Arc<dyn Adapter>>,
    routes: Routes,
    shown: Option<View>,
    ticks: u32,
}

struct Watch<'a>(&'a Shared);

impl Drop for Watch<'_> {
    fn drop(&mut self) {
        if thread::panicking() {
            self.0.running.store(false, Ordering::Relaxed);
            (self.0.notify)(Update::Detached("thread stopped".to_owned()));
        }
    }
}

struct Io<'a> {
    v4: &'a UdpSocket,
    v6: Option<&'a UdpSocket>,
    origin: Option<(Ipv6Addr, u32)>,
    adapter: Option<&'a dyn Adapter>,
}

impl Wire for Io<'_> {
    fn send(&mut self, to: SocketAddr, datagram: &[u8]) {
        match (to, self.v6) {
            (SocketAddr::V4(_), _) => _ = self.v4.send_to(datagram, to),
            (SocketAddr::V6(to), Some(socket)) => source::send(socket, to, datagram, self.origin),
            (SocketAddr::V6(_), None) => {}
        }
    }

    fn open(&mut self, to: SocketAddr, datagram: &[u8]) {
        let usual = self.v4.ttl();
        let _ = self.v4.set_ttl(HOPS);
        self.send(to, datagram);
        let _ = usual.and_then(|usual| self.v4.set_ttl(usual));
    }

    fn deliver(&mut self, frame: &[u8]) {
        if let Some(adapter) = self.adapter {
            let _ = adapter.write(frame);
        }
    }
}

fn serial() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |since| since.as_secs())
}

fn salt() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |since| since.as_nanos() as u64)
}

fn boot(shared: &Weak<Shared>, names: &[String]) {
    let mut resolved: Option<Instant> = None;
    loop {
        let starving = match shared.upgrade() {
            Some(shared) if shared.running() => {
                let due = resolved.is_none_or(|at| at.elapsed() >= RESOLVE);
                due && shared.engine().meeting.dht.quiet(Instant::now())
            }
            _ => return,
        };
        if starving {
            resolved = Some(Instant::now());
            let nodes = resolve(names);
            let Some(shared) = shared.upgrade() else {
                return;
            };
            if !nodes.is_empty() {
                shared.engine().meeting.dht.boot(nodes);
            }
        }
        thread::park_timeout(BOOT_POLL);
    }
}

fn resolve(names: &[String]) -> Vec<SocketAddrV4> {
    let found = names.iter().filter_map(|name| name.to_socket_addrs().ok());
    let four = |address: SocketAddr| match address {
        SocketAddr::V4(address) => Some(address),
        SocketAddr::V6(_) => None,
    };
    found.flatten().filter_map(four).collect()
}

#[cfg(target_os = "linux")]
fn six(port: u16) -> io::Result<UdpSocket> {
    use std::os::fd::{AsRawFd, FromRawFd};
    let descriptor =
        unsafe { libc::socket(libc::AF_INET6, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
    if descriptor == -1 {
        return Err(io::Error::last_os_error());
    }
    let socket = unsafe { UdpSocket::from_raw_fd(descriptor) };
    let only: libc::c_int = 1;
    let mut address: libc::sockaddr_in6 = unsafe { std::mem::zeroed() };
    address.sin6_family = libc::AF_INET6 as libc::sa_family_t;
    address.sin6_port = port.to_be();
    let bound = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::IPPROTO_IPV6,
            libc::IPV6_V6ONLY,
            (&raw const only).cast(),
            size_of_val(&only) as libc::socklen_t,
        ) == 0
            && libc::bind(
                socket.as_raw_fd(),
                (&raw const address).cast(),
                size_of_val(&address) as libc::socklen_t,
            ) == 0
    };
    if !bound {
        return Err(io::Error::last_os_error());
    }
    Ok(socket)
}

#[cfg(not(target_os = "linux"))]
fn six(port: u16) -> io::Result<UdpSocket> {
    UdpSocket::bind((Ipv6Addr::UNSPECIFIED, port))
}

fn sockets(key: &Key) -> io::Result<(UdpSocket, Option<UdpSocket>)> {
    let wanted = FIRST_PORT + u16::from_be_bytes([key.0[0], key.0[1]]) % PORT_SPAN;
    let bind = |port: u16| UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port));
    let busy = |tried: &io::Result<UdpSocket>| {
        let kind = tried.as_ref().err().map(io::Error::kind);
        kind == Some(io::ErrorKind::AddrInUse)
    };
    let mut bound = bind(wanted);
    for _ in 0..BIND_TRIES {
        if !busy(&bound) {
            break;
        }
        thread::sleep(BIND_PAUSE);
        bound = bind(wanted);
    }
    let v4 = bound.or_else(|_| bind(0))?;
    v4.set_read_timeout(Some(POLL))?;
    let ready = |socket: UdpSocket| {
        source::stable(&socket);
        socket.set_read_timeout(Some(POLL)).map(|()| socket)
    };
    let v6 = six(v4.local_addr()?.port()).and_then(ready).ok();
    Ok((v4, v6))
}

fn local() -> Option<Ipv4Addr> {
    let probe = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    probe.connect((Ipv4Addr::new(192, 0, 2, 1), 9)).ok()?;
    match probe.local_addr().ok()?.ip() {
        IpAddr::V4(address) if !address.is_loopback() && !address.is_unspecified() => Some(address),
        _ => None,
    }
}

fn arrange(networks: &mut [Network], order: &[Roster]) {
    let place = |key: &Key| order.iter().position(|roster| roster.network() == *key);
    networks.sort_by_key(|network| (!network.own, place(&network.key)));
}

pub fn stored(file: PathBuf, name: &str) -> Vec<Network> {
    let Ok((identity, hosted, book)) = Book::open(file) else {
        return Vec::new();
    };
    let own = identity.key();
    let network = |roster: &Roster| {
        let key = roster.network();
        let chain = book.chains().iter().find(|(held, _)| *held == key);
        let chain = chain.map(|(_, chain)| invite::invite(&token(chain, &own), &own));
        let door = book.doors().iter().find(|(held, _)| *held == key);
        let door = door.and_then(|(_, door)| Door::unlock(door, &roster.host()));
        let secret = chain.or(door.map(|(_, door)| door.invite));
        let player = |player: &players::Player| Player {
            identity: player.key,
            name: match player.key == own {
                true => name.to_owned(),
                false => player.name.clone(),
            },
            link: (player.key != own).then_some(Link::Offline),
        };
        Network {
            key,
            own: hosted.iter().any(|held| held.key() == key),
            code: secret.as_ref().map(invite::code),
            locked: roster.locked(),
            on: !book.off().contains(&key),
            players: roster.players().iter().map(player).collect(),
            applicants: Vec::new(),
            accepted: Vec::new(),
        }
    };
    let mut networks: Vec<Network> = book.networks().iter().map(network).collect();
    arrange(&mut networks, book.networks());
    networks
}

pub fn readable(code: &str) -> bool {
    invite::parse(code).is_some()
}

fn founding() -> Option<(Vec<u8>, Identity)> {
    let seed = generate().ok()?;
    let network = Identity::new(&seed).ok()?;
    Some((seed, network))
}

impl Engine {
    fn survey(&mut self, six: bool) {
        self.routes.origin = source::global().filter(|_| six);
        self.routes.local = local();
        self.core.announce(self.routes.addresses());
    }

    fn reach(&self) -> Vec<SocketAddr> {
        let mut addresses = self.routes.addresses();
        let dht = &self.meeting.dht;
        let outside = || Some(SocketAddrV4::new(dht.outside()?, self.routes.port));
        let public = self.core.reflexive().or_else(|| dht.reflexive());
        let public = public.or_else(outside).map(SocketAddr::V4);
        addresses.extend(public.filter(|public| !addresses.contains(public)));
        addresses
    }

    fn meet(&mut self, now: Instant, io: &mut Io<'_>) {
        let (core, own) = (&self.core, self.core.key());
        let up =
            |player: &players::Player| matches!(core.link(player), Link::Direct | Link::Relayed);
        let mut listed: Vec<&players::Player> =
            core.rosters().iter().flat_map(Roster::players).collect();
        listed.retain(|player| player.key != own);
        listed.sort_by_key(|player| player.key);
        listed.dedup_by_key(|player| player.key);
        let players: Vec<(Key, bool)> = listed
            .into_iter()
            .map(|player| (player.key, up(player)))
            .collect();
        let addresses = self.reach();
        let (entrances, caller) = (self.core.entrances(now), self.core.caller());
        self.meeting
            .steer(&players, addresses, &entrances, caller, now);
        self.pump(now, io);
    }

    fn pump(&mut self, now: Instant, io: &mut Io<'_>) {
        let found = self.meeting.tick(now, &mut |to, datagram| {
            let _ = io.v4.send_to(datagram, to);
        });
        for found in found {
            match found {
                Found::Partner(player, addresses) => self.core.locate(&player, &addresses, now),
                Found::Joiner(network, letter) => self.core.letter(&network, *letter, now, io),
                Found::Accepted(guest, addresses) => self.core.approach(guest, &addresses),
                Found::Refused(guest, refusal) => self.core.refused(guest, refusal),
            }
        }
    }

    fn view(&self) -> View {
        let player = |(player, link): (players::Player, Option<Link>)| Player {
            identity: player.key,
            name: player.name,
            link,
        };
        let network = |roster: &Roster, on: bool| {
            let key = roster.network();
            let door = self.core.door(&key);
            Network {
                key,
                own: self.core.mine(&key),
                code: door.map(|door| invite::code(&door.invite)),
                locked: roster.locked(),
                on,
                players: self.core.players(&key).into_iter().map(player).collect(),
                applicants: self.core.applicants(&key),
                accepted: self.core.accepted(&key),
            }
        };
        let active = self
            .core
            .rosters()
            .iter()
            .map(|roster| network(roster, true));
        let resting = self
            .core
            .resting()
            .iter()
            .map(|roster| network(roster, false));
        let mut networks: Vec<Network> = active.chain(resting).collect();
        arrange(&mut networks, self.book.networks());
        View {
            online: !self.reach().is_empty(),
            joining: self.core.entered().map(invite::code),
            networks,
        }
    }
}

impl Shared {
    fn running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    fn engine(&self) -> MutexGuard<'_, Engine> {
        self.engine.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn drive<R>(
        &self,
        refresh: bool,
        act: impl FnOnce(&mut Engine, Instant, &mut Io<'_>) -> R,
    ) -> R {
        let mut engine = self.engine();
        let adapter = engine.adapter.clone();
        let mut io = Io {
            v4: &self.v4,
            v6: self.v6.as_ref(),
            origin: engine.routes.origin,
            adapter: adapter.as_deref(),
        };
        let now = Instant::now();
        let outcome = act(&mut engine, now, &mut io);
        self.settle(&mut engine, refresh, now);
        outcome
    }

    fn settle(&self, engine: &mut Engine, refresh: bool, now: Instant) {
        let events = engine.core.events();
        for event in &events {
            match event {
                Event::Roster(network) => {
                    let mut held = engine.core.rosters().iter();
                    if let Some(roster) = held.find(|roster| roster.network() == *network) {
                        engine.book.store(roster.clone());
                    }
                }
                Event::Path(player, address) => engine.book.remember(*player, *address),
                Event::Refused(refusal) => (self.notify)(Update::Refused(*refusal)),
                Event::TimedOut => (self.notify)(Update::TimedOut),
                Event::Removed(network) => {
                    engine.book.forget(network);
                    (self.notify)(Update::Removed);
                }
                Event::Reply(guest, door, verdict) => {
                    engine.meeting.reply(*guest, *door, *verdict, now);
                }
                Event::Door(network) => {
                    if let Some(chain) = engine.core.chain(network) {
                        engine.book.chain(*network, chain);
                    }
                    if let Some(door) = engine.core.door_bytes(network) {
                        engine.book.door(*network, door);
                    }
                }
            }
        }
        if refresh || !events.is_empty() {
            let off = engine.core.resting().iter().map(Roster::network).collect();
            engine.book.set_off(off);
            let view = engine.view();
            if engine.shown.as_ref() != Some(&view) {
                engine.shown = Some(view.clone());
                (self.notify)(Update::View(view));
            }
        }
    }

    fn receive(&self, socket: &UdpSocket) {
        let mut datagram = [0; DATAGRAM_LIMIT];
        while self.running() {
            let Ok((length, from)) = socket.recv_from(&mut datagram) else {
                continue;
            };
            let datagram = &datagram[..length];
            match from {
                SocketAddr::V4(from) if datagram.first() == Some(&b'd') => {
                    self.drive(false, |engine, now, io| {
                        if engine.meeting.dht.datagram(from, datagram, now) {
                            engine.pump(now, io);
                        }
                    });
                }
                _ => self.drive(false, |engine, now, io| {
                    engine.core.datagram(from, datagram, now, io);
                }),
            }
        }
    }

    fn save(&self) {
        let _saving = self.saving.lock().unwrap_or_else(PoisonError::into_inner);
        let draft = self.engine().book.draft();
        if draft.is_some_and(|draft| draft.write().is_err()) {
            self.engine().book.retry();
        }
    }

    fn tick(&self) {
        while self.running() {
            self.drive(true, |engine, now, io| {
                if engine.ticks.is_multiple_of(SURVEY_TICKS) {
                    engine.survey(self.v6.is_some());
                }
                engine.ticks += 1;
                engine.core.tick(now, io);
                engine.meet(now, io);
            });
            self.save();
            thread::park_timeout(TICK);
        }
    }

    fn pump(&self, adapter: &Arc<dyn Adapter>) {
        let mut frame = [0; FRAME_LIMIT];
        while self.running() {
            match adapter.read(&mut frame) {
                Ok(0) => {}
                Ok(length) => self.drive(false, |engine, now, io| {
                    engine.core.frame(&frame[..length], now, io);
                }),
                Err(error) => {
                    self.engine().adapter = None;
                    return (self.notify)(Update::Detached(error.to_string()));
                }
            }
        }
    }
}

impl Client {
    pub fn start(
        config: Config,
        notify: impl Fn(Update) + Send + Sync + 'static,
    ) -> io::Result<Self> {
        let (identity, hosted, book) = Book::open(config.book)?;
        let (v4, v6) = sockets(&identity.key())?;
        let (mut seed, mut id, mut draw) = ([0; 32], [0; 20], [0; 32]);
        let random = SystemRandom::new();
        random.fill(&mut seed).map_err(io::Error::other)?;
        random.fill(&mut id).map_err(io::Error::other)?;
        random.fill(&mut draw).map_err(io::Error::other)?;
        let meeting = Meeting::new(identity.tunnel_secret(), identity.key(), id, draw);
        let mut core = Core::new(
            identity,
            hosted,
            book.chains(),
            book.doors(),
            &config.name,
            book.networks().to_vec(),
            book.off(),
            book.known().clone(),
            seed,
            serial(),
            Instant::now(),
        );
        core.set_farewells(book.farewells());
        core.set_buried(book.buried());
        let mut engine = Engine {
            core,
            book,
            meeting,
            adapter: None,
            routes: Routes {
                port: v4.local_addr()?.port(),
                ..Routes::default()
            },
            shown: None,
            ticks: 1,
        };
        engine.survey(v6.is_some());
        let shared = Arc::new(Shared {
            v4,
            v6,
            engine: Mutex::new(engine),
            saving: Mutex::default(),
            running: AtomicBool::new(true),
            notify: Box::new(notify),
        });
        let mut threads = Vec::new();
        let spawn = |work: fn(&Shared)| {
            let shared = shared.clone();
            thread::spawn(move || {
                let _watch = Watch(&shared);
                work(&shared);
            })
        };
        threads.push(spawn(|shared| shared.receive(&shared.v4)));
        if shared.v6.is_some() {
            threads.push(spawn(|shared| {
                if let Some(socket) = &shared.v6 {
                    shared.receive(socket);
                }
            }));
        }
        let (waiting, names) = (Arc::downgrade(&shared), config.bootstrap);
        threads.push(thread::spawn(move || boot(&waiting, &names)));
        threads.push(spawn(Shared::tick));
        Ok(Self {
            shared,
            threads: Mutex::new(threads),
        })
    }

    #[cfg(test)]
    pub fn identity(&self) -> Key {
        self.shared.engine().core.key()
    }

    #[cfg(test)]
    pub fn view(&self) -> View {
        self.shared.engine().view()
    }

    pub fn enter(&self, text: &str) -> Result<(), Fault> {
        let secret = invite::parse(text).ok_or(Fault::Code)?;
        self.shared.drive(true, |engine, now, _| {
            if engine.core.owns(&secret) {
                return Err(Fault::Own);
            }
            if engine.core.held() >= NETWORKS {
                return Err(Fault::Limit);
            }
            engine.core.join(&secret, salt(), now);
            Ok(())
        })
    }

    pub fn address(&self) -> Ipv4Addr {
        self.shared.engine().core.address()
    }

    pub fn cancel(&self) {
        self.shared.drive(true, |engine, _, _| engine.core.cancel());
    }

    pub fn leave(&self, network: &Key) {
        self.shared.drive(true, |engine, now, io| {
            if let Some(host) = engine.core.leave(network, now, io) {
                engine.book.part(*network, host);
                engine.book.forget(network);
                engine.core.set_farewells(engine.book.farewells());
            }
        });
    }

    pub fn decide(&self, network: &Key, applicant: &Key, accept: bool) {
        self.shared.drive(true, |engine, now, _| {
            engine.core.decide(network, applicant, accept, now);
        });
    }

    pub fn renew(&self, network: &Key) {
        self.shared
            .drive(true, |engine, now, io| engine.core.renew(network, now, io));
    }

    pub fn remove(&self, network: &Key, player: &Key) {
        self.shared.drive(true, |engine, now, io| {
            engine.core.remove(network, player, now, io);
        });
    }

    pub fn rename(&self, name: &str) {
        self.shared
            .drive(true, |engine, now, io| engine.core.rename(name, now, io));
    }

    pub fn lock(&self, network: &Key, locked: bool) {
        self.shared.drive(true, |engine, now, io| {
            engine.core.lock(network, locked, now, io);
        });
    }

    pub fn create(&self) {
        self.shared.drive(true, |engine, now, io| {
            let held = engine.core.held() + usize::from(engine.core.entered().is_some());
            let founded = (held < NETWORKS).then(founding).flatten();
            let Some((seed, network)) = founded else {
                return;
            };
            if engine.core.create(network, now, io) {
                engine.book.create(&seed);
            }
        });
    }

    pub fn switch(&self, network: &Key, on: bool) {
        self.shared.drive(true, |engine, now, io| match on {
            true => engine.core.wake(network, now),
            false => engine.core.rest(network, now, io),
        });
    }

    pub fn delete(&self, network: &Key) {
        self.shared.drive(true, |engine, now, io| {
            if let Some(list) = engine.core.delete(network, now, io) {
                engine.book.delete(list);
                engine.core.set_buried(engine.book.buried());
            }
        });
    }

    pub fn attach(&self, adapter: Arc<dyn Adapter>) {
        {
            let mut engine = self.shared.engine();
            engine.core.attach(adapter.hardware());
            engine.adapter = Some(adapter.clone());
        }
        let shared = self.shared.clone();
        let pump = thread::spawn(move || {
            let _watch = Watch(&shared);
            shared.pump(&adapter);
        });
        let mut threads = self.threads.lock().unwrap_or_else(PoisonError::into_inner);
        threads.push(pump);
    }

    fn stop(&self) -> Vec<JoinHandle<()>> {
        if self.shared.running() {
            self.shared
                .drive(false, |engine, _, io| engine.core.depart(io));
        }
        self.shared.running.store(false, Ordering::Relaxed);
        let port = self
            .shared
            .v4
            .local_addr()
            .map_or(0, |address| address.port());
        let _ = self.shared.v4.send_to(&[], (Ipv4Addr::LOCALHOST, port));
        if let Some(socket) = &self.shared.v6 {
            let _ = socket.send_to(&[], (Ipv6Addr::LOCALHOST, port));
        }
        let mut threads = self.threads.lock().unwrap_or_else(PoisonError::into_inner);
        for thread in threads.iter() {
            thread.thread().unpark();
        }
        self.shared.save();
        std::mem::take(&mut *threads)
    }

    #[cfg(test)]
    pub fn close(self) {
        for thread in self.stop() {
            let _ = thread.join();
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
    use std::path::{Path, PathBuf};
    use std::sync::mpsc::{self, Receiver};
    use std::sync::{Arc, OnceLock};
    use std::thread;
    use std::time::{Duration, Instant};

    use crate::adapter::memory::Memory;
    use crate::book::Book;
    use crate::core::Wire;
    use crate::dht::tests::Swarm;
    use crate::filter::DISCOVERY;
    use crate::invite;
    use crate::key::tests::identity;
    use crate::packet::tests::datagram;
    use crate::packet::{self, ETHERNET, EVERYONE};
    use crate::players::{NETWORKS, Roster};
    use crate::{
        Client, Config, DATAGRAM_LIMIT, Fault, HOPS, Io, Key, Link, Network, Player, Refusal,
        Routes, Update, View,
    };

    const PATIENCE: Duration = Duration::from_secs(20);

    struct Instance {
        client: Client,
        updates: Receiver<Update>,
        folder: PathBuf,
    }

    fn folder(name: &str) -> PathBuf {
        let folder = std::env::temp_dir().join(format!("network-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        fs::create_dir_all(&folder).unwrap();
        folder
    }

    fn node() -> String {
        static NODE: OnceLock<String> = OnceLock::new();
        let node = NODE.get_or_init(|| {
            let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let SocketAddr::V4(address) = socket.local_addr().unwrap() else {
                panic!("the node is IPv4");
            };
            let mut swarm = Swarm::new(1);
            swarm.nodes[0].address = address;
            thread::spawn(move || {
                let mut datagram = [0; DATAGRAM_LIMIT];
                loop {
                    let Ok((length, from)) = socket.recv_from(&mut datagram) else {
                        continue;
                    };
                    if let Some(answer) = swarm.answer(address, &datagram[..length]) {
                        let _ = socket.send_to(&answer, from);
                    }
                }
            });
            address.to_string()
        });
        node.clone()
    }

    fn start(folder: &Path, name: &str) -> Instance {
        let (sender, updates) = mpsc::channel();
        let config = Config {
            book: folder.join("multiplayer.toml"),
            name: name.to_owned(),
            bootstrap: vec![node()],
        };
        let client = Client::start(config, move |update| {
            let _ = sender.send(update);
        });
        Instance {
            client: client.unwrap(),
            updates,
            folder: folder.to_owned(),
        }
    }

    fn instance(test: &str, name: &str) -> Instance {
        start(&folder(&format!("{test}-{name}")), name)
    }

    fn trio(test: &str) -> (Instance, Instance, Instance) {
        let host = instance(test, "Host");
        let (first, second) = (instance(test, "First"), instance(test, "Second"));
        let network = host.create();
        first.joins(&host);
        second.joins(&host);
        wait("everyone to meet", || {
            let view = first.client.view();
            direct(&view, network) && names(&view, network).len() == 3
        });
        (host, first, second)
    }

    fn wait(what: &str, mut met: impl FnMut() -> bool) {
        let limit = Instant::now() + PATIENCE;
        while !met() {
            assert!(Instant::now() < limit, "timed out waiting for {what}");
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn held(view: &View, network: Key) -> Option<&Network> {
        view.networks.iter().find(|held| held.key == network)
    }

    fn players(view: &View, network: Key) -> &[Player] {
        held(view, network).map_or(&[], |held| &held.players)
    }

    fn link(view: &View, network: Key, player: Key) -> Option<Link> {
        let mut listed = players(view, network).iter();
        listed.find(|listed| listed.identity == player)?.link
    }

    fn names(view: &View, network: Key) -> Vec<&str> {
        let listed = players(view, network).iter();
        let mut names: Vec<&str> = listed.map(|player| player.name.as_str()).collect();
        names.sort_unstable();
        names
    }

    fn direct(view: &View, network: Key) -> bool {
        let listed = players(view, network);
        let mut others = listed.iter().filter_map(|player| player.link);
        listed.len() > 1 && others.all(|link| link == Link::Direct)
    }

    fn keys(view: &View) -> Vec<Key> {
        view.networks.iter().map(|network| network.key).collect()
    }

    impl Instance {
        fn port(&self) -> u16 {
            self.client.shared.v4.local_addr().unwrap().port()
        }

        fn create(&self) -> Key {
            let before = keys(&self.client.view());
            self.client.create();
            let after = keys(&self.client.view()).into_iter();
            let mut created = after.filter(|key| !before.contains(key));
            created.next().unwrap()
        }

        fn network(&self) -> Key {
            let view = self.client.view();
            let mut own = view.networks.iter().filter(|held| held.own);
            own.next().unwrap().key
        }

        fn secret(&self, network: &Key) -> invite::Secret {
            let engine = self.client.shared.engine();
            engine.core.door(network).unwrap().invite
        }

        fn invite(&self) -> String {
            invite::code(&self.secret(&self.network()))
        }

        fn applicants(&self, network: &Key) -> Vec<Key> {
            let view = self.client.view();
            let applicants = held(&view, *network).map(|held| held.applicants.iter());
            let applicants = applicants.into_iter().flatten();
            applicants.map(|applicant| applicant.identity).collect()
        }

        fn asks(&self, host: &Instance) {
            assert_eq!(self.client.enter(&host.invite()), Ok(()));
            let (identity, network) = (self.client.identity(), host.network());
            wait("the join request", || {
                host.applicants(&network).contains(&identity)
            });
        }

        fn joins(&self, host: &Instance) {
            let network = host.network();
            assert_eq!(self.client.enter(&host.invite()), Ok(()));
            wait("the network to form", || {
                direct(&self.client.view(), network) && direct(&host.client.view(), network)
            });
        }

        fn hears(&self, wanted: Update) {
            wait(&format!("{wanted:?}"), || {
                self.updates.try_iter().any(|update| update == wanted)
            });
        }

        fn close(self) {
            self.client.close();
            fs::remove_dir_all(self.folder).unwrap();
        }
    }

    #[test]
    fn a_short_range_datagram_leaves_the_usual_range_of_the_socket_as_it_was() {
        let bound = || UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let (v4, near) = (bound(), bound());
        near.set_read_timeout(Some(PATIENCE)).unwrap();
        let usual = v4.ttl().unwrap();
        assert!(usual > HOPS);
        let mut io = Io {
            v4: &v4,
            v6: None,
            origin: None,
            adapter: None,
        };
        io.open(near.local_addr().unwrap(), b"open");
        let mut datagram = [0; DATAGRAM_LIMIT];
        let (length, from) = near.recv_from(&mut datagram).unwrap();
        assert_eq!(
            (&datagram[..length], from),
            (&b"open"[..], v4.local_addr().unwrap())
        );
        assert_eq!(v4.ttl().unwrap(), usual);
    }

    #[test]
    fn two_clients_form_a_network_and_exchange_game_frames() {
        let (host, guest) = (instance("frames", "Host"), instance("frames", "Guest"));
        assert!(host.client.view().networks.is_empty());
        let network = host.create();
        assert_ne!(network, host.client.identity());
        assert_eq!(names(&host.client.view(), network), ["Host"]);
        let list = host.client.shared.engine().core.rosters()[0]
            .bytes()
            .to_vec();
        let serial = u64::from_be_bytes(std::array::from_fn(|index| list[index]));
        assert!(serial > 1_700_000_000);
        assert!(guest.client.view().networks.is_empty());
        guest.joins(&host);
        let (hosted, joined) = (host.client.view(), guest.client.view());
        assert_eq!(names(&hosted, network), ["Guest", "Host"]);
        assert_eq!(names(&joined, network), ["Guest", "Host"]);
        assert_eq!(keys(&joined), [network]);
        assert!(hosted.networks[0].own && !joined.networks[0].own);
        let (hosted_at, joined_at) = (host.client.address(), guest.client.address());
        assert_ne!(hosted_at, joined_at);
        let first = host.client.identity();
        let listed = |view: &View| -> Vec<(String, bool)> {
            let players = players(view, network).iter();
            players
                .map(|player| (player.name.clone(), player.identity == first))
                .collect()
        };
        let order = [("Host".to_owned(), true), ("Guest".to_owned(), false)];
        assert_eq!(
            (listed(&hosted), listed(&joined)),
            (order.to_vec(), order.to_vec())
        );

        let adapters =
            [hosted_at, joined_at].map(|address| Arc::new(Memory::new(packet::hardware(address))));
        host.client.attach(adapters[0].clone());
        guest.client.attach(adapters[1].clone());
        let last = Ipv4Addr::new(10, 186, 255, 255);
        let search = datagram(hosted_at, last, 50000, DISCOVERY, b"search");
        let mut room = [0; 1600];
        let from = packet::hardware(hosted_at);
        adapters[0].emit(packet::frame(EVERYONE, from, &search, &mut room).to_vec());
        let frames = adapters[1].take(PATIENCE);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0][ETHERNET..], search);
        wait("the network to be stored", || {
            let stored = fs::read_to_string(guest.folder.join("multiplayer.toml"));
            let table: toml::Table =
                toml::from_str(&stored.unwrap_or_default()).unwrap_or_default();
            let networks = table.get("networks").and_then(toml::Value::as_array);
            networks.is_some_and(|networks| networks.len() == 1)
        });
        host.close();
        guest.close();
    }

    #[test]
    fn an_invite_code_survives_a_restart_until_it_is_renewed() {
        let host = instance("chain", "Host");
        let network = host.create();
        let first = host.invite();
        let folder = host.folder.clone();
        host.client.close();
        let host = start(&folder, "Host");
        assert_eq!(host.invite(), first);
        host.client.renew(&network);
        let renewed = host.invite();
        assert_ne!(renewed, first);
        host.client.close();
        let host = start(&folder, "Host");
        assert_eq!(host.invite(), renewed);
        host.close();
    }

    #[test]
    fn only_fitting_codes_are_taken() {
        let guest = instance("codes", "Guest");
        assert_eq!(guest.client.enter("nonsense"), Err(Fault::Code));
        for network in [guest.create(), guest.create()] {
            let own = invite::code(&guest.secret(&network));
            assert_eq!(guest.client.enter(&own), Err(Fault::Own));
        }
        let foreign = invite::code(&[9; invite::SECRET]);
        assert_eq!(guest.client.enter(&foreign), Ok(()));
        assert_eq!(guest.client.view().joining, Some(foreign));
        guest.client.cancel();
        assert_eq!(guest.client.view().joining, None);
        guest.close();
    }

    #[test]
    fn only_a_created_network_takes_join_requests_until_it_is_deleted() {
        let (host, guest) = (instance("create", "Host"), instance("create", "Guest"));
        assert!(host.client.view().networks.is_empty());
        let alpha = host.create();
        host.client.lock(&alpha, true);
        guest.asks(&host);
        let view = host.client.view();
        assert_eq!(keys(&view), [alpha]);
        host.client.delete(&alpha);
        assert!(host.client.view().networks.is_empty());
        guest.hears(Update::Refused(Refusal::Declined));
        let beta = host.create();
        let folder = host.folder.clone();
        host.client.close();
        let host = start(&folder, "Host");
        let view = host.client.view();
        assert_eq!(keys(&view), [beta]);
        assert!(view.networks[0].own);
        host.client.delete(&beta);
        host.client.close();
        let host = start(&folder, "Host");
        assert!(host.client.view().networks.is_empty());
        host.close();
        guest.close();
    }

    #[test]
    fn a_host_keeps_two_networks_apart_across_a_restart() {
        let host = instance("apart", "Host");
        let (first, second) = (instance("apart", "First"), instance("apart", "Second"));
        let (one, two) = (host.create(), host.create());
        let code = invite::code(&host.secret(&two));
        assert_ne!(host.invite(), code);
        first.joins(&host);
        host.client.lock(&two, true);
        assert_eq!(second.client.enter(&code), Ok(()));
        let identity = second.client.identity();
        wait("the request for the second network", || {
            host.applicants(&two) == [identity]
        });
        assert!(host.applicants(&one).is_empty());
        host.client.decide(&two, &identity, true);
        wait("the second network to form", || {
            direct(&second.client.view(), two)
        });
        host.client.lock(&two, false);
        host.client.lock(&one, true);
        let shown = |view: &View| -> Vec<(Key, bool)> {
            let networks = view.networks.iter();
            networks.map(|held| (held.key, held.locked)).collect()
        };
        let before = shown(&host.client.view());
        let expected = [(one, true), (two, false)];
        assert_eq!(before, expected);
        assert_eq!(keys(&first.client.view()), [one]);
        assert_eq!(keys(&second.client.view()), [two]);
        let folder = host.folder.clone();
        host.client.close();
        let host = start(&folder, "Host");
        let view = host.client.view();
        assert_eq!(shown(&view), before);
        assert_eq!(names(&view, one), ["First", "Host"]);
        assert_eq!(names(&view, two), ["Host", "Second"]);
        let codes: Vec<&Option<String>> = view.networks.iter().map(|held| &held.code).collect();
        assert!(codes[0].is_some() && codes[1].is_some() && codes[0] != codes[1]);
        for instance in [host, first, second] {
            instance.close();
        }
    }

    #[test]
    fn deleting_a_network_tells_its_members_even_one_that_was_off() {
        let (host, first, second) = trio("buried");
        let network = host.network();
        let (home, away) = (host.folder.clone(), second.folder.clone());
        second.client.close();
        host.client.delete(&network);
        assert!(host.client.view().networks.is_empty());
        first.hears(Update::Removed);
        assert!(keys(&first.client.view()).is_empty());
        host.client.close();
        let (host, second) = (start(&home, "Host"), start(&away, "Second"));
        assert_eq!(keys(&second.client.view()), [network]);
        second.hears(Update::Removed);
        assert!(keys(&second.client.view()).is_empty());
        for instance in [host, first, second] {
            instance.close();
        }
    }

    #[test]
    fn a_new_code_turns_a_waiting_player_away() {
        let (host, guest) = (instance("renew", "Host"), instance("renew", "Guest"));
        let network = host.create();
        host.client.lock(&network, true);
        guest.asks(&host);
        let before = host.secret(&network);
        host.client.renew(&network);
        assert_ne!(host.secret(&network), before);
        assert!(host.applicants(&network).is_empty());
        guest.hears(Update::Refused(Refusal::Declined));
        assert!(guest.client.view().joining.is_none());
        host.close();
        guest.close();
    }

    #[test]
    fn a_locked_network_is_asked_an_open_one_takes_everyone_and_the_lock_outlasts_a_restart() {
        let host = instance("lock", "Host");
        let (member, guest) = (instance("lock", "Member"), instance("lock", "Guest"));
        let network = host.create();
        let locked = |instance: &Instance| {
            held(&instance.client.view(), network).is_some_and(|held| held.locked)
        };
        assert!(!locked(&host));
        host.client.lock(&network, true);
        assert!(locked(&host));
        host.client.lock(&network, false);
        member.joins(&host);
        host.client.lock(&network, true);
        wait("the lock to reach the member", || locked(&member));
        member.client.lock(&network, false);
        assert!(locked(&member));
        let folder = host.folder.clone();
        host.client.close();
        assert!(super::stored(folder.join("multiplayer.toml"), "Host")[0].locked);
        let host = start(&folder, "Host");
        assert!(locked(&host));
        guest.asks(&host);
        assert!(guest.client.view().joining.is_some());
        host.client.lock(&network, false);
        assert!(host.applicants(&network).is_empty());
        wait("the waiting player to get in", || {
            direct(&guest.client.view(), network)
                && names(&host.client.view(), network) == ["Guest", "Host", "Member"]
        });
        wait("the member to hear it", || !locked(&member));
        host.client.delete(&network);
        assert!(host.client.view().networks.is_empty());
        host.close();
        member.close();
        guest.close();
    }

    #[test]
    fn a_network_switched_off_stays_off_across_a_restart_and_comes_back_once_switched_on() {
        let (host, guest) = (instance("off", "Host"), instance("off", "Guest"));
        let network = host.create();
        let code = host.invite();
        guest.joins(&host);
        let on = |instance: &Instance| held(&instance.client.view(), network).map(|held| held.on);
        let identity = guest.client.identity();
        guest.client.switch(&network, false);
        assert_eq!(on(&guest), Some(false));
        assert_eq!(names(&guest.client.view(), network), ["Guest", "Host"]);
        assert!(!direct(&guest.client.view(), network));
        wait("the goodbye", || {
            link(&host.client.view(), network, identity) == Some(Link::Offline)
        });
        host.client.switch(&network, false);
        assert_eq!(host.client.enter(&code), Err(Fault::Own));
        let folder = guest.folder.clone();
        guest.client.close();
        let shown = super::stored(folder.join("multiplayer.toml"), "Guest");
        let [held] = shown.as_slice() else {
            panic!("the guest keeps one network");
        };
        assert!(held.key == network && !held.on && !held.own);
        assert_eq!(held.code.as_ref(), Some(&code));
        let links: Vec<Option<Link>> = held.players.iter().map(|player| player.link).collect();
        assert_eq!(links, [Some(Link::Offline), None]);
        let guest = start(&folder, "Guest");
        assert_eq!(on(&guest), Some(false));
        host.client.switch(&network, true);
        guest.client.switch(&network, true);
        wait("the network to come back", || {
            direct(&guest.client.view(), network) && direct(&host.client.view(), network)
        });
        let folder = host.folder.clone();
        host.client.close();
        let shown = super::stored(folder.join("multiplayer.toml"), "Host");
        assert!(shown[0].on && shown[0].own);
        assert_eq!(shown[0].code.as_ref(), Some(&code));
        assert!(super::readable(&code) && !super::readable("nonsense"));
        fs::remove_dir_all(folder).unwrap();
        guest.close();
    }

    #[test]
    fn a_stopped_client_says_goodbye_and_shows_offline_at_once() {
        let (host, guest) = (instance("bye", "Host"), instance("bye", "Guest"));
        let network = host.create();
        guest.joins(&host);
        let identity = guest.client.identity();
        assert_eq!(
            link(&host.client.view(), network, identity),
            Some(Link::Direct)
        );
        let stopped = Instant::now();
        guest.close();
        wait("the goodbye", || {
            link(&host.client.view(), network, identity) == Some(Link::Offline)
        });
        assert!(stopped.elapsed() < Duration::from_secs(3));
        host.close();
    }

    #[test]
    fn a_restarted_client_keeps_its_network_and_finds_it_again() {
        let (host, guest) = (instance("restart", "Host"), instance("restart", "Guest"));
        let network = host.create();
        guest.joins(&host);
        let (folder, identity) = (guest.folder.clone(), guest.client.identity());
        guest.client.close();
        wait("the host to miss the guest", || {
            let view = host.client.view();
            let mut listed = players(&view, network).iter();
            listed.any(|player| player.link == Some(Link::Offline))
        });
        let guest = start(&folder, "Renamed");
        assert_eq!(guest.client.identity(), identity);
        assert_eq!(keys(&guest.client.view()), [network]);
        wait("the network to form again", || {
            let named = names(&host.client.view(), network) == ["Host", "Renamed"];
            direct(&guest.client.view(), network) && named
        });
        host.close();
        guest.close();
    }

    #[test]
    fn removed_and_leaving_players_keep_only_their_other_networks() {
        let (host, first, second) = trio("exit");
        let network = host.network();

        host.client.remove(&network, &first.client.identity());
        wait("the removal", || {
            names(&host.client.view(), network) == ["Host", "Second"]
        });
        first.hears(Update::Removed);
        assert!(keys(&first.client.view()).is_empty());

        let own = second.create();
        second.client.leave(&own);
        assert_eq!(keys(&second.client.view()), [own, network]);
        second.client.leave(&network);
        assert_eq!(keys(&second.client.view()), [own]);
        wait("the host to be alone", || {
            names(&host.client.view(), network) == ["Host"]
        });
        host.client.leave(&network);
        assert_eq!(keys(&host.client.view()), [network]);
        for instance in [host, first, second] {
            instance.close();
        }
    }

    #[test]
    fn a_leave_while_the_host_is_off_is_told_on_its_return() {
        let (host, guest) = (instance("farewell", "Host"), instance("farewell", "Guest"));
        let network = host.create();
        guest.joins(&host);
        let (home, away) = (host.folder.clone(), guest.folder.clone());
        host.client.close();
        guest.client.leave(&network);
        let host = start(&home, "Host");
        assert_eq!(names(&host.client.view(), network), ["Guest", "Host"]);
        wait("the host to hear the leave", || {
            names(&host.client.view(), network) == ["Host"]
        });

        guest.joins(&host);
        host.client.close();
        guest.client.leave(&network);
        guest.client.close();
        let (host, guest) = (start(&home, "Host"), start(&away, "Guest"));
        assert_eq!(names(&host.client.view(), network), ["Guest", "Host"]);
        wait("the host to hear the stored leave", || {
            names(&host.client.view(), network) == ["Host"]
        });
        host.close();
        guest.close();
    }

    #[test]
    fn the_code_of_a_player_adds_players_to_its_own_network() {
        let host = instance("adds", "Host");
        let (guest, third) = (instance("adds", "Guest"), instance("adds", "Third"));
        let network = host.create();
        guest.joins(&host);
        let own = guest.create();
        third.joins(&guest);
        assert_eq!(keys(&guest.client.view()), [own, network]);
        assert_eq!(names(&guest.client.view(), own), ["Guest", "Third"]);
        assert_eq!(names(&third.client.view(), own), ["Guest", "Third"]);
        assert_eq!(names(&host.client.view(), network), ["Guest", "Host"]);
        assert_eq!(keys(&third.client.view()), [own]);
        for instance in [host, guest, third] {
            instance.close();
        }
    }

    #[test]
    fn a_player_in_two_networks_plays_with_both_until_it_leaves_one() {
        let (first, second) = (instance("both", "First"), instance("both", "Second"));
        let guest = instance("both", "Guest");
        let (one, two) = (first.create(), second.create());
        guest.joins(&first);
        guest.joins(&second);
        let view = guest.client.view();
        assert_eq!(keys(&view), [one, two]);
        let hosts = [first.client.identity(), second.client.identity()];
        wait("the meeting to look for both hosts", || {
            guest.client.shared.engine().meeting.partners() == hosts
        });
        let shown: Vec<(&str, usize)> = view
            .networks
            .iter()
            .map(|network| (network.players[0].name.as_str(), network.players.len()))
            .collect();
        assert_eq!(shown, [("First", 2), ("Second", 2)]);
        assert!(direct(&view, one) && direct(&view, two));
        assert_eq!(keys(&first.client.view()), [one]);
        guest.client.rename("Renamed");
        wait("the new name", || {
            names(&first.client.view(), one).contains(&"Renamed")
        });

        let adapters = [&first, &second, &guest].map(|instance| {
            let address = instance.client.address();
            let adapter = Arc::new(Memory::new(packet::hardware(address)));
            instance.client.attach(adapter.clone());
            (address, adapter)
        });
        let search = |(address, adapter): &(Ipv4Addr, Arc<Memory>)| {
            let last = Ipv4Addr::new(10, 186, 255, 255);
            let search = datagram(*address, last, 50000, DISCOVERY, b"search");
            let mut room = [0; 1600];
            let from = packet::hardware(*address);
            adapter.emit(packet::frame(EVERYONE, from, &search, &mut room).to_vec());
            search
        };
        let sent = search(&adapters[2]);
        for (_, adapter) in &adapters[..2] {
            let frames = adapter.take(PATIENCE);
            assert_eq!(frames.len(), 1);
            assert_eq!(frames[0][ETHERNET..], sent);
        }
        let silence = Duration::from_millis(500);
        let sent = search(&adapters[0]);
        assert_eq!(adapters[2].1.take(PATIENCE)[0][ETHERNET..], sent);
        assert!(adapters[1].1.take(silence).is_empty());

        guest.client.leave(&one);
        assert_eq!(keys(&guest.client.view()), [two]);
        assert!(direct(&guest.client.view(), two));
        let sent = search(&adapters[2]);
        assert_eq!(adapters[1].1.take(PATIENCE)[0][ETHERNET..], sent);
        assert!(adapters[0].1.take(silence).is_empty());
        for instance in [first, second, guest] {
            instance.close();
        }
    }

    #[test]
    fn own_and_joined_networks_count_toward_the_limit_and_a_deleted_one_does_not() {
        let folder = folder("limit-Guest");
        let file = folder.join("multiplayer.toml");
        let (own, _, mut book) = Book::open(file).unwrap();
        while book.networks().len() < NETWORKS - 1 {
            let other = identity();
            let mut roster = Roster::found(&other, identity().key(), "Host", 1).unwrap();
            if roster.admit(own.key(), "Guest", 2, &other).is_ok() {
                book.store(roster);
            }
        }
        book.draft().unwrap().write().unwrap();
        let (guest, host) = (start(&folder, "Guest"), instance("limit", "Host"));
        host.create();
        let count = || guest.client.view().networks.len();
        assert_eq!(guest.client.enter(&host.invite()), Ok(()));
        guest.client.create();
        assert_eq!(count(), NETWORKS - 1);
        guest.client.cancel();
        let mine = guest.create();
        assert_eq!(count(), NETWORKS);
        assert_eq!(guest.client.enter(&host.invite()), Err(Fault::Limit));
        assert!(guest.client.view().joining.is_none());
        guest.client.create();
        assert_eq!(count(), NETWORKS);
        guest.client.delete(&mine);
        assert_eq!(count(), NETWORKS - 1);
        assert_eq!(guest.client.enter(&host.invite()), Ok(()));
        assert!(guest.client.view().joining.is_some());
        host.close();
        guest.close();
    }

    #[test]
    fn a_rename_leaves_the_player_order_alone() {
        let host = instance("order", "Host");
        let (first, second) = (instance("order", "Bbb"), instance("order", "Ccc"));
        let network = host.create();
        first.joins(&host);
        second.joins(&host);
        let order = |view: &View| -> Vec<Key> {
            let listed = players(view, network).iter();
            listed.map(|player| player.identity).collect()
        };
        let before = order(&host.client.view());
        let last = if before.last() == Some(&first.client.identity()) {
            &first
        } else {
            &second
        };
        last.client.rename("Aaa");
        wait("the new name", || {
            names(&host.client.view(), network).contains(&"Aaa")
        });
        assert_eq!(order(&host.client.view()), before);
        for instance in [host, first, second] {
            instance.close();
        }
    }

    #[test]
    fn the_routes_list_every_address_with_its_port() {
        let routes = Routes {
            port: 51234,
            origin: Some(("2a02:908:1234:5678:9abc:def0:1234:5678".parse().unwrap(), 0)),
            local: Some(Ipv4Addr::new(192, 168, 178, 20)),
        };
        let expected: Vec<SocketAddr> = [
            "[2a02:908:1234:5678:9abc:def0:1234:5678]:51234",
            "192.168.178.20:51234",
        ]
        .map(|address| address.parse().unwrap())
        .to_vec();
        assert_eq!(routes.addresses(), expected);
        assert!(Routes::default().addresses().is_empty());
    }

    #[test]
    fn a_client_started_right_after_a_dropped_one_keeps_its_port() {
        let folder = folder("port-Host");
        let first = start(&folder, "Host");
        let held = first.port();
        drop(first.client);
        let second = start(&folder, "Host");
        assert_eq!(second.port(), held);
        second.close();
    }

    #[test]
    fn every_player_shows_the_code_and_only_the_host_the_request_of_a_newcomer() {
        let (host, first, second) = trio("code");
        let newcomer = instance("code", "Third");
        let (network, code) = (host.network(), host.invite());
        let shown = |instance: &Instance| {
            let view = instance.client.view();
            held(&view, network).and_then(|held| held.code.clone())
        };
        for player in [&host, &first, &second] {
            assert_eq!(shown(player).as_ref(), Some(&code));
        }
        host.client.lock(&network, true);
        for player in [&host, &first, &second] {
            wait("the lock", || {
                held(&player.client.view(), network).is_some_and(|held| held.locked)
            });
        }
        newcomer.asks(&host);
        let identity = newcomer.client.identity();
        first.client.decide(&network, &identity, true);
        for player in [&first, &second] {
            assert!(player.applicants(&network).is_empty());
        }
        assert!(newcomer.client.view().joining.is_some());
        host.client.decide(&network, &identity, true);
        wait("the newcomer to meet everyone", || {
            let view = newcomer.client.view();
            direct(&view, network) && names(&view, network).len() == 4
        });
        assert_eq!(shown(&newcomer).as_ref(), Some(&code));
        for player in [&host, &first, &second] {
            wait("everyone to list the newcomer", || {
                names(&player.client.view(), network).len() == 4
            });
        }
        host.client.renew(&network);
        let renewed = host.invite();
        assert_ne!(renewed, code);
        for player in [&first, &second, &newcomer] {
            wait("the new code", || shown(player).as_ref() == Some(&renewed));
        }
        for instance in [host, first, second, newcomer] {
            instance.close();
        }
    }
}
