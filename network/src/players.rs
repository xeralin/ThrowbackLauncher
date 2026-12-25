use std::net::Ipv4Addr;

use ring::digest;

use crate::key::{self, Bytes, Identity, Key, verify};
use crate::pack::take;

pub const NETWORK_LIMIT: usize = 25;
pub const NETWORKS: usize = 25;
pub const BURIED: usize = 8;
pub const NAME_LIMIT: usize = 16;
pub const PREFIX: u8 = 16;
const NETWORK: [u8; 2] = [10, 186];
const CONTEXT: &[u8] = b"throwback network roster";
const MARK: usize = 8;
const SIGNATURE: usize = 64;
const LOCKED: u8 = 1;

type Mark = [u8; MARK];

#[derive(Clone, Debug, PartialEq)]
pub struct Player {
    pub key: Key,
    pub public: Key,
    pub name: String,
    pub address: Ipv4Addr,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Refusal {
    Full,
    Declined,
    Address,
    Locked,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Roster {
    serial: u64,
    network: Key,
    locked: bool,
    players: Vec<Player>,
    signed: usize,
    gone: Vec<Mark>,
    bytes: Vec<u8>,
}

fn host(address: Ipv4Addr) -> bool {
    !matches!(address.octets()[3], 0 | 255)
}

fn derive(player: &Key, attempt: u32) -> Ipv4Addr {
    let seed = [player.0.as_slice(), &attempt.to_be_bytes()].concat();
    let sum = digest::digest(&digest::SHA256, &seed);
    Ipv4Addr::new(NETWORK[0], NETWORK[1], sum.as_ref()[0], sum.as_ref()[1])
}

pub fn home(player: &Key) -> Ipv4Addr {
    let mut tries = (0..).map(|attempt| derive(player, attempt));
    let address = tries.find(|address| host(*address));
    address.expect("the subnet holds host addresses")
}

pub fn network(bytes: &[u8]) -> Option<Key> {
    Some(Bytes(*bytes.get(8..)?.first_chunk()?))
}

fn mark(public: &Key) -> Mark {
    std::array::from_fn(|index| public.0[index])
}

pub fn digest(bytes: &[u8]) -> [u8; 32] {
    let sum = digest::digest(&digest::SHA256, bytes);
    std::array::from_fn(|index| sum.as_ref()[index])
}

fn plain(symbol: &char) -> bool {
    symbol.is_ascii_alphanumeric() || "_.-".contains(*symbol)
}

pub fn clip(name: &str) -> String {
    name.chars().filter(plain).take(NAME_LIMIT).collect()
}

pub fn named(name: &str) -> bool {
    !name.is_empty() && name == clip(name)
}

fn signed(bytes: &[u8]) -> Vec<u8> {
    [CONTEXT, bytes].concat()
}

fn write(bytes: &mut Vec<u8>, text: &str) {
    bytes.push(text.len() as u8);
    bytes.extend_from_slice(text.as_bytes());
}

fn read(rest: &mut &[u8]) -> Option<String> {
    let [length] = take::<1>(rest)?;
    let (text, left) = rest.split_at_checked(usize::from(length))?;
    *rest = left;
    String::from_utf8(text.to_vec()).ok()
}

fn enter(bytes: &mut Vec<u8>, players: &[Player]) {
    for player in players {
        bytes.extend_from_slice(&player.key.0);
        write(bytes, &player.name);
    }
}

fn entry(rest: &mut &[u8]) -> Option<(Key, String)> {
    Some((Bytes(take(rest)?), read(rest)?))
}

fn player(key: Key, name: String) -> Option<Player> {
    Some(Player {
        key,
        public: key::tunnel(&key)?,
        name,
        address: home(&key),
    })
}

fn collide(first: &Player, second: &Player) -> bool {
    first.public == second.public || first.address == second.address
}

fn sound(players: &[Player], gone: &[Mark]) -> bool {
    let distinct = |(index, player): (usize, &Player)| {
        !players[..index].iter().any(|other| collide(other, player))
    };
    !players.is_empty()
        && players.len() + gone.len() <= NETWORK_LIMIT
        && players.iter().all(|player| named(&player.name))
        && players.iter().enumerate().all(distinct)
}

impl Roster {
    fn seal(
        serial: u64,
        locked: bool,
        players: Vec<Player>,
        gone: Vec<Mark>,
        identity: &Identity,
    ) -> Self {
        let network = identity.key();
        let mut bytes = serial.to_be_bytes().to_vec();
        bytes.extend_from_slice(&network.0);
        bytes.push(if locked { LOCKED } else { 0 });
        bytes.push(players.len() as u8);
        enter(&mut bytes, &players);
        bytes.extend(gone.iter().flatten());
        let signature = identity.sign(&signed(&bytes));
        bytes.extend_from_slice(&signature.0);
        Self {
            serial,
            network,
            locked,
            signed: players.len(),
            players,
            gone,
            bytes,
        }
    }

    pub fn found(network: &Identity, host: Key, name: &str, serial: u64) -> Option<Self> {
        let players = vec![player(host, name.to_owned())?];
        sound(&players, &[]).then(|| Self::seal(serial, false, players, Vec::new(), network))
    }

    pub fn parse(bytes: &[u8]) -> Option<Self> {
        let (content, signature) = bytes.split_last_chunk::<SIGNATURE>()?;
        let mut rest = content;
        let rest = &mut rest;
        let serial = u64::from_be_bytes(take(rest)?);
        let network: Key = Bytes(take(rest)?);
        key::tunnel(&network)?;
        let [flags, count] = take::<2>(rest)?;
        let mut listed = Vec::new();
        for _ in 0..count {
            listed.push(entry(rest)?);
        }
        let (gone, odd) = rest.as_chunks::<MARK>();
        if !odd.is_empty() || !verify(&network, &signed(content), &Bytes(*signature)) {
            return None;
        }
        let players = listed.into_iter().map(|(key, name)| player(key, name));
        let players: Option<Vec<Player>> = players.collect();
        let players = players.filter(|players| sound(players, gone))?;
        Some(Self {
            serial,
            network,
            locked: flags & LOCKED != 0,
            signed: players.len(),
            players,
            gone: gone.to_vec(),
            bytes: bytes.to_vec(),
        })
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn network(&self) -> Key {
        self.network
    }

    pub fn host(&self) -> Key {
        self.players[0].key
    }

    pub fn locked(&self) -> bool {
        self.locked
    }

    pub fn players(&self) -> &[Player] {
        &self.players
    }

    pub fn player(&self, key: &Key) -> Option<&Player> {
        self.players.iter().find(|player| player.key == *key)
    }

    pub fn gone(&self, public: &Key) -> bool {
        self.gone.contains(&mark(public))
    }

    pub fn marked(&self) -> bool {
        !self.gone.is_empty()
    }

    pub fn digest(&self) -> [u8; 32] {
        digest(&self.bytes)
    }

    pub fn take(&mut self, bytes: &[u8]) -> bool {
        let higher = bytes > self.bytes.as_slice();
        let list = higher.then(|| Self::parse(bytes)).flatten();
        let Some(list) = list.filter(|list| list.network() == self.network()) else {
            return false;
        };
        let held = std::mem::replace(self, list);
        for player in &held.players[held.signed..] {
            if held.gone(&player.public) || !self.gone(&player.public) {
                let _ = self.add(player.key, &player.name);
            }
        }
        true
    }

    pub fn unlisted(&self) -> Vec<u8> {
        let mut entries = Vec::new();
        enter(&mut entries, &self.players[self.signed..]);
        entries
    }

    pub fn add(&mut self, key: Key, name: &str) -> Result<(), Refusal> {
        if self.player(&key).is_some() {
            return Ok(());
        }
        if self.players.len() >= NETWORK_LIMIT {
            return Err(Refusal::Full);
        }
        let added = player(key, name.to_owned()).filter(|_| named(name));
        let added = added.ok_or(Refusal::Declined)?;
        if self.players.iter().any(|listed| collide(listed, &added)) {
            return Err(Refusal::Address);
        }
        let before = self.players[self.signed..].partition_point(|held| held.key < key);
        self.players.insert(self.signed + before, added);
        Ok(())
    }

    pub fn attach(&mut self, mut entries: &[u8]) -> bool {
        let before = self.players.len();
        while let Some((key, name)) = entry(&mut entries) {
            let _ = self.add(key, &name);
        }
        self.players.len() > before
    }

    pub fn detach(&mut self, key: &Key) -> bool {
        let mut unlisted = self.players[self.signed..].iter();
        let place = unlisted.position(|player| player.key == *key);
        if let Some(place) = place {
            self.players.remove(self.signed + place);
        }
        place.is_some()
    }

    fn renew(
        &mut self,
        locked: bool,
        players: Vec<Player>,
        mut gone: Vec<Mark>,
        serial: u64,
        identity: &Identity,
    ) -> bool {
        let Some(next) = self.serial.checked_add(1) else {
            return false;
        };
        gone.truncate(NETWORK_LIMIT - players.len());
        let owned = identity.key() == self.network() && sound(&players, &gone);
        if owned {
            let locked = locked && players.len() > 1;
            *self = Self::seal(serial.max(next), locked, players, gone, identity);
        }
        owned
    }

    pub fn lock(&mut self, locked: bool, serial: u64, identity: &Identity) -> bool {
        let (players, gone) = (self.players.clone(), self.gone.clone());
        let changed = self.locked != locked && players.len() > 1;
        changed && self.renew(locked, players, gone, serial, identity)
    }

    pub fn rename(&mut self, player: &Key, name: &str, serial: u64, identity: &Identity) -> bool {
        let mut players = self.players.clone();
        let Some(renamed) = players.iter_mut().find(|listed| listed.key == *player) else {
            return false;
        };
        if renamed.name == name {
            return false;
        }
        renamed.name = name.to_owned();
        self.renew(self.locked, players, self.gone.clone(), serial, identity)
    }

    pub fn admit(
        &mut self,
        player: Key,
        name: &str,
        serial: u64,
        identity: &Identity,
    ) -> Result<(), Refusal> {
        let mut next = self.clone();
        next.add(player, name)?;
        if next.signed == next.players.len() {
            return Ok(());
        }
        let signed = next.sign(serial, identity);
        signed.then(|| *self = next).ok_or(Refusal::Declined)
    }

    pub fn sign(&mut self, serial: u64, identity: &Identity) -> bool {
        let (players, mut gone) = (self.players.clone(), self.gone.clone());
        gone.retain(|held| !players.iter().any(|listed| mark(&listed.public) == *held));
        self.renew(self.locked, players, gone, serial, identity)
    }

    pub fn remove(&mut self, player: &Key, serial: u64, identity: &Identity) -> bool {
        let Some(removed) = self.player(player).filter(|_| *player != self.host()) else {
            return false;
        };
        let mut gone = vec![mark(&removed.public)];
        gone.extend(&self.gone);
        let mut players = self.players.clone();
        players.retain(|listed| listed.key != *player);
        self.renew(self.locked, players, gone, serial, identity)
    }

    pub fn clear(&mut self, serial: u64, identity: &Identity) -> bool {
        let [host, guests @ ..] = self.players.as_slice() else {
            return false;
        };
        if guests.is_empty() {
            return false;
        }
        let mut gone: Vec<Mark> = guests.iter().map(|guest| mark(&guest.public)).collect();
        gone.extend(&self.gone);
        self.renew(false, vec![host.clone()], gone, serial, identity)
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::key::tests::{identity, secret};

    fn founded(network: &Identity) -> Roster {
        Roster::found(network, identity().key(), "Owner", 1).unwrap()
    }

    pub fn fresh(roster: &Roster) -> Identity {
        loop {
            let candidate = identity();
            let address = home(&candidate.key());
            let mut listed = roster.players().iter();
            if listed.all(|player| player.address != address) {
                return candidate;
            }
        }
    }

    pub fn twins() -> (Vec<u8>, Vec<u8>) {
        let mut seen: Vec<(Ipv4Addr, Vec<u8>)> = Vec::new();
        loop {
            let secret = secret();
            let address = home(&Identity::new(&secret).unwrap().key());
            if let Some((_, twin)) = seen.iter().find(|(held, _)| *held == address) {
                return (twin.clone(), secret);
            }
            seen.push((address, secret));
        }
    }

    fn names(roster: &Roster) -> Vec<&str> {
        let players = roster.players().iter();
        players.map(|player| player.name.as_str()).collect()
    }

    #[test]
    fn a_list_travels_as_bytes_and_names_its_network_and_its_host_first() {
        let (network, first, guest) = (identity(), identity(), identity());
        let mut roster = Roster::found(&network, first.key(), "Owner", 1).unwrap();
        assert_eq!(roster.admit(guest.key(), "Guest", 2, &network), Ok(()));
        let read = Roster::parse(roster.bytes()).unwrap();
        assert_eq!(read, roster);
        assert_eq!((read.network(), read.host()), (network.key(), first.key()));
        assert_eq!(super::network(read.bytes()), Some(network.key()));
        assert_eq!(names(&read), ["Owner", "Guest"]);
        let player = read.player(&guest.key()).unwrap();
        assert_eq!(Some(player.public), key::tunnel(&guest.key()));
        assert_eq!(player.address, home(&guest.key()));
        assert_eq!(read.players()[0].address, home(&first.key()));
        assert_ne!(player.address, read.players()[0].address);
        assert!(read.players().iter().all(|player| host(player.address)));
    }

    #[test]
    fn damaged_and_forged_lists_are_rejected() {
        let (network, other) = (identity(), identity());
        let mut roster = founded(&network);
        roster.admit(other.key(), "Other", 2, &network).unwrap();
        let bytes = roster.bytes();
        assert_eq!(Roster::parse(&bytes[..bytes.len() - 1]), None);
        assert_eq!(Roster::parse(&[]), None);
        let content = [&bytes[..bytes.len() - SIGNATURE], &[7; 3]].concat();
        let uneven = [content.as_slice(), &network.sign(&signed(&content)).0].concat();
        assert_eq!(Roster::parse(&uneven), None);
        for place in [0, 5, 12, 50, bytes.len() - 1] {
            let mut changed = bytes.to_vec();
            changed[place] ^= 1;
            assert_eq!(Roster::parse(&changed), None, "byte {place}");
        }
        let player = |identity: &Identity, name: &str| Player {
            key: identity.key(),
            public: key::tunnel(&identity.key()).unwrap(),
            name: name.to_owned(),
            address: home(&identity.key()),
        };
        let forged = |players: Vec<Player>, gone: Vec<Mark>, signer: &Identity| {
            Roster::parse(Roster::seal(9, false, players, gone, signer).bytes())
        };
        let (first, second) = (player(&identity(), "Owner"), player(&other, "Other"));
        let pair = || vec![first.clone(), second.clone()];
        assert!(forged(pair(), Vec::new(), &network).is_some());
        let mut claimed = Roster::seal(9, false, pair(), Vec::new(), &other)
            .bytes()
            .to_vec();
        claimed[8..40].copy_from_slice(&network.key().0);
        assert_eq!(Roster::parse(&claimed), None);
        assert_eq!(forged(Vec::new(), Vec::new(), &network), None);
        assert_eq!(
            forged(vec![first.clone(), first.clone()], Vec::new(), &network),
            None
        );
        let (left, right) = twins();
        let same = [left, right].map(|secret| player(&Identity::new(&secret).unwrap(), "Twin"));
        assert_eq!(
            forged(
                [vec![first.clone()], same.to_vec()].concat(),
                Vec::new(),
                &network
            ),
            None
        );
        for name in ["", "A b", "Ünal", "seventeen-letters"] {
            let odd = player(&other, name);
            assert_eq!(forged(vec![first.clone(), odd], Vec::new(), &network), None);
        }
        let mut neutral = second.clone();
        neutral.key = Bytes(std::array::from_fn(|index| u8::from(index == 0)));
        assert_eq!(
            forged(vec![first.clone(), neutral.clone()], Vec::new(), &network),
            None
        );
        let odd = roster.clone().admit(neutral.key, "Neutral", 9, &network);
        assert_eq!(odd, Err(Refusal::Declined));
        let mut twin = player(&other, "Twin");
        twin.key.0[31] ^= 0x80;
        assert_eq!(key::tunnel(&twin.key), Some(second.public));
        assert_eq!(
            forged([pair(), vec![twin]].concat(), Vec::new(), &network),
            None
        );
        let marks = vec![[7; MARK]; NETWORK_LIMIT - 1];
        assert_eq!(forged(pair(), marks.clone(), &network), None);
        assert!(forged(vec![first.clone()], marks, &network).is_some());
    }

    #[test]
    fn the_newest_list_of_the_same_network_replaces_the_held_one() {
        let (network, guest, stranger) = (identity(), identity(), identity());
        let old = founded(&network);
        let mut new = old.clone();
        new.admit(guest.key(), "Guest", 1, &network).unwrap();
        let mut held = old.clone();
        assert!(held.take(new.bytes()));
        assert_eq!(held, new);
        assert!(!held.take(old.bytes()) && !held.take(new.bytes()));
        assert!(!held.take(&[]) && !held.take(&[0xff; 200]));
        assert_eq!(held, new);
        let mut twin = old.clone();
        twin.admit(stranger.key(), "Twin", 1, &network).unwrap();
        let (mut first, mut second) = (new.clone(), twin.clone());
        assert_ne!(first.take(twin.bytes()), second.take(new.bytes()));
        assert_eq!(first, second);
        let other = Roster::found(&stranger, old.host(), "Other", 9).unwrap();
        assert!(!held.take(other.bytes()));
        let mut forged = new.bytes().to_vec();
        forged[7] += 1;
        assert!(!held.take(&forged));
        assert_eq!(held, new);
    }

    #[test]
    fn only_the_network_key_signs_the_list_and_not_its_host() {
        let (network, first, guest) = (identity(), identity(), identity());
        let mut roster = Roster::found(&network, first.key(), "Owner", 1).unwrap();
        let held = roster.clone();
        assert_eq!(
            roster.admit(guest.key(), "Guest", 2, &first),
            Err(Refusal::Declined)
        );
        assert_eq!(roster, held);
        let players = held.players().to_vec();
        let signed = Roster::seal(5, false, players, Vec::new(), &first);
        assert_eq!(signed.network(), first.key());
        assert!(!roster.take(signed.bytes()));
        assert_eq!(roster, held);
    }

    #[test]
    fn a_list_under_a_network_key_of_small_order_is_refused() {
        let mut neutral = [0; 32];
        neutral[0] = 1;
        let mut base = [0x66; 32];
        base[0] = 0x58;
        let mut one = [0; 32];
        one[0] = 1;
        let mut bytes = 1u64.to_be_bytes().to_vec();
        bytes.extend(neutral);
        bytes.push(1);
        bytes.extend(identity().key().0);
        bytes.push(3);
        bytes.extend(b"Eve");
        bytes.push(0);
        bytes.extend(base);
        bytes.extend(one);
        assert!(Roster::parse(&bytes).is_none());
    }

    #[test]
    fn a_newer_list_of_the_network_may_put_another_player_first() {
        let (network, first, second) = (identity(), identity(), identity());
        let mut held = Roster::found(&network, first.key(), "First", 1).unwrap();
        held.admit(second.key(), "Second", 2, &network).unwrap();
        let players = held.players().iter().rev().cloned().collect();
        let moved = Roster::seal(3, false, players, Vec::new(), &network);
        assert!(held.take(moved.bytes()));
        assert_eq!((held.network(), held.host()), (network.key(), second.key()));
        assert_eq!(names(&held), ["Second", "First"]);
        assert!(!held.remove(&second.key(), 4, &network));
        assert!(held.remove(&first.key(), 4, &network));
        assert!(!held.clear(5, &network));
        assert_eq!(names(&held), ["Second"]);
    }

    #[test]
    fn every_change_gets_a_higher_serial_even_when_the_clock_stands_still() {
        let (network, guest) = (identity(), identity());
        let mut roster = Roster::found(&network, identity().key(), "Owner", 500).unwrap();
        roster.admit(guest.key(), "Guest", 1, &network).unwrap();
        assert_eq!(roster.serial, 501);
        assert!(roster.rename(&guest.key(), "Renamed", 900, &network));
        assert_eq!(roster.serial, 900);
        assert!(roster.remove(&guest.key(), 900, &network));
        assert_eq!(roster.serial, 901);
    }

    #[test]
    fn only_the_network_key_changes_the_list() {
        let (network, player, guest) = (identity(), identity(), identity());
        let mut roster = founded(&network);
        roster.admit(player.key(), "Player", 2, &network).unwrap();
        let held = roster.clone();
        let refused = roster.admit(guest.key(), "Guest", 3, &player);
        assert_eq!(refused, Err(Refusal::Declined));
        assert!(!roster.remove(&roster.host(), 3, &player));
        assert!(!roster.remove(&player.key(), 3, &player));
        assert!(!roster.rename(&player.key(), "Other", 3, &player));
        assert!(!roster.remove(&roster.host(), 3, &network));
        assert_eq!(roster, held);
        assert_eq!(roster.admit(player.key(), "Again", 3, &player), Ok(()));
        assert_eq!(roster, held);
    }

    #[test]
    fn the_network_is_full_at_its_limit() {
        let network = identity();
        let mut roster = Roster::found(&network, identity().key(), "Sixteen-letters.", 1).unwrap();
        for _ in 1..NETWORK_LIMIT {
            let admitted = roster.admit(fresh(&roster).key(), "Sixteen-letters.", 2, &network);
            assert_eq!(admitted, Ok(()));
        }
        let held = roster.clone();
        let late = roster.admit(identity().key(), "Late", 3, &network);
        assert_eq!(late, Err(Refusal::Full));
        assert_eq!(roster, held);
        assert_eq!(roster.players().len(), NETWORK_LIMIT);
        let head = 8 + 32 + 1 + 1;
        assert_eq!(roster.bytes().len(), head + NETWORK_LIMIT * 49 + SIGNATURE);
        assert_eq!(Roster::parse(roster.bytes()), Some(held));
    }

    #[test]
    fn a_player_has_one_address_in_every_list_and_a_taken_address_is_refused() {
        let (network, other, player) = (identity(), identity(), identity());
        let (mut first, mut second) = (founded(&network), founded(&other));
        first.admit(player.key(), "Player", 2, &network).unwrap();
        second.admit(player.key(), "Player", 2, &other).unwrap();
        let address = |roster: &Roster| roster.player(&player.key()).unwrap().address;
        assert_eq!(address(&first), home(&player.key()));
        assert_eq!(address(&first), address(&second));
        assert_eq!(first.players()[0].address, home(&first.host()));
        let (left, right) = twins();
        let [left, right] = [left, right].map(|secret| Identity::new(&secret).unwrap().key());
        first.admit(left, "Left", 3, &network).unwrap();
        let held = first.clone();
        assert_eq!(
            first.admit(right, "Right", 4, &network),
            Err(Refusal::Address)
        );
        assert_eq!(first, held);
        assert!(first.remove(&left, 5, &network));
        assert_eq!(first.admit(right, "Right", 6, &network), Ok(()));
    }

    #[test]
    fn a_removed_player_is_marked_until_it_comes_back_or_the_lines_are_needed() {
        let (network, gone) = (identity(), identity());
        let public = key::tunnel(&gone.key()).unwrap();
        let mut roster = founded(&network);
        roster.admit(gone.key(), "Gone", 2, &network).unwrap();
        assert!(!roster.gone(&public));
        assert!(roster.remove(&gone.key(), 3, &network));
        assert!(roster.gone(&public));
        assert!(Roster::parse(roster.bytes()).unwrap().gone(&public));
        roster.admit(gone.key(), "Gone", 4, &network).unwrap();
        assert!(!roster.gone(&public));
        assert!(roster.remove(&gone.key(), 5, &network));
        for _ in 1..NETWORK_LIMIT - 1 {
            roster
                .admit(fresh(&roster).key(), "Player", 6, &network)
                .unwrap();
        }
        assert!(roster.gone(&public));
        roster
            .admit(fresh(&roster).key(), "Last", 7, &network)
            .unwrap();
        assert!(!roster.gone(&public));
        assert_eq!(Roster::parse(roster.bytes()), Some(roster.clone()));
        let marked = |roster: &Roster, key: Key| roster.gone(&key::tunnel(&key).unwrap());
        let (older, newer) = (roster.players()[1].key, roster.players()[2].key);
        assert!(roster.remove(&older, 8, &network) && roster.remove(&newer, 8, &network));
        assert!(marked(&roster, older) && marked(&roster, newer));
        roster
            .admit(fresh(&roster).key(), "Next", 9, &network)
            .unwrap();
        assert!(!marked(&roster, older) && marked(&roster, newer));
    }

    #[test]
    fn a_rename_changes_one_name_and_only_to_a_name_the_launcher_writes() {
        let (network, player) = (identity(), identity());
        let mut roster = founded(&network);
        roster.admit(player.key(), "Player", 2, &network).unwrap();
        assert!(roster.rename(&player.key(), "Ash", 3, &network));
        assert_eq!(names(&roster), ["Owner", "Ash"]);
        let held = roster.clone();
        for refused in ["Ash", "", "A sh!", "seventeen-letters"] {
            assert!(
                !roster.rename(&player.key(), refused, 4, &network),
                "{refused}"
            );
        }
        assert!(!roster.rename(&identity().key(), "Nobody", 4, &network));
        let odd = roster.admit(identity().key(), "A b", 4, &network);
        assert_eq!(odd, Err(Refusal::Declined));
        assert_eq!(roster, held);
        assert_eq!(Roster::found(&network, player.key(), "?!", 1), None);
    }

    #[test]
    fn clearing_marks_every_player_in_one_list() {
        let network = identity();
        let mut roster = founded(&network);
        assert!(!roster.clear(2, &network) && !roster.marked());
        for _ in 1..NETWORK_LIMIT {
            roster
                .admit(fresh(&roster).key(), "Player", 3, &network)
                .unwrap();
        }
        let guests: Vec<Key> = roster.players()[1..]
            .iter()
            .map(|guest| guest.public)
            .collect();
        let held = roster.clone();
        assert!(!roster.clear(4, &identity()));
        assert_eq!(roster, held);
        assert!(roster.clear(4, &network));
        assert_eq!(roster.serial, held.serial + 1);
        assert_eq!(names(&roster), vec!["Owner"]);
        assert!(guests.iter().all(|public| roster.gone(public)) && roster.marked());
        assert_eq!(Roster::parse(roster.bytes()), Some(roster.clone()));
        assert!(!roster.clear(5, &network));
    }

    #[test]
    fn names_keep_only_what_the_launcher_writes() {
        assert_eq!(clip("Xera_1.b-c"), "Xera_1.b-c");
        assert_eq!(clip("a\nb\u{7} c!ä"), "abc");
        assert_eq!(clip(&"x".repeat(40)).len(), NAME_LIMIT);
        assert!(named("Xera_1.b-c") && named(&"x".repeat(NAME_LIMIT)));
        assert!(!named("") && !named("a b") && !named(&"x".repeat(NAME_LIMIT + 1)));
    }

    #[test]
    fn a_lock_travels_in_the_signed_list_and_holds_only_while_others_are_listed() {
        let (network, guest, other) = (identity(), identity(), identity());
        let mut roster = founded(&network);
        assert!(!roster.lock(true, 2, &network) && !roster.locked());
        roster.admit(guest.key(), "Guest", 2, &network).unwrap();
        let mut held = roster.clone();
        assert!(!roster.lock(true, 3, &guest) && !roster.locked());
        assert!(roster.lock(true, 3, &network) && roster.locked());
        assert!(!roster.lock(true, 4, &network));
        assert_eq!(roster.serial, 3);
        assert_eq!(Roster::parse(roster.bytes()), Some(roster.clone()));
        assert!(held.take(roster.bytes()) && held.locked());
        let mut flipped = roster.bytes().to_vec();
        flipped[40] ^= LOCKED;
        assert_eq!(Roster::parse(&flipped), None);
        let content = &roster.bytes()[..roster.bytes().len() - SIGNATURE];
        for (flags, locked) in [(0xfe, false), (0xff, true), (0, false)] {
            let mut content = content.to_vec();
            content[40] = flags;
            let bytes = [content.as_slice(), &network.sign(&signed(&content)).0].concat();
            let read = Roster::parse(&bytes).unwrap();
            assert_eq!((read.locked(), read.players()), (locked, roster.players()));
        }
        assert!(roster.rename(&guest.key(), "Renamed", 5, &network) && roster.locked());
        roster.admit(other.key(), "Other", 6, &network).unwrap();
        assert!(roster.remove(&other.key(), 7, &network) && roster.locked());
        assert!(roster.lock(false, 8, &network) && !roster.locked());
        assert!(roster.lock(true, 9, &network));
        assert!(roster.remove(&guest.key(), 10, &network) && !roster.locked());
        roster.admit(other.key(), "Other", 11, &network).unwrap();
        assert!(!roster.locked() && roster.lock(true, 12, &network));
        assert!(roster.clear(13, &network) && !roster.locked());
    }

    #[test]
    fn a_digest_tells_two_lists_apart() {
        let (network, guest) = (identity(), identity());
        let old = founded(&network);
        let mut new = old.clone();
        new.admit(guest.key(), "Guest", 2, &network).unwrap();
        assert_ne!(old.digest(), new.digest());
        assert_eq!(old.digest(), Roster::parse(old.bytes()).unwrap().digest());
    }

    #[test]
    fn unlisted_players_stand_behind_the_signed_ones_in_an_order_everyone_shares() {
        let (network, guests) = (identity(), [identity(), identity(), identity()]);
        let mut roster = founded(&network);
        let signed = roster.clone();
        let [first, second, third] = &guests;
        roster.admit(first.key(), "First", 2, &network).unwrap();
        let listed = roster.clone();
        for (guest, name) in [(second, "Second"), (third, "Third")] {
            assert_eq!(roster.add(guest.key(), name), Ok(()));
            assert_eq!(roster.add(guest.key(), "Again"), Ok(()));
        }
        let mut other = listed.clone();
        other.add(third.key(), "Third").unwrap();
        assert!(other.attach(&roster.unlisted()));
        assert!(!other.attach(&roster.unlisted()));
        assert_eq!(other, roster);
        assert_eq!(names(&roster)[..2], ["Owner", "First"]);
        let tail: Vec<Key> = roster.players()[2..].iter().map(|held| held.key).collect();
        assert!(tail.is_sorted() && tail.len() == 2);
        assert_eq!(roster.bytes(), listed.bytes());
        assert_eq!(roster.digest(), listed.digest());
        assert!(listed.unlisted().is_empty() && signed.unlisted().is_empty());
        assert!(!other.detach(&first.key()) && other.detach(&second.key()));
        assert!(!other.detach(&second.key()));
        assert_eq!(names(&other), ["Owner", "First", "Third"]);
        assert_eq!(
            roster.add(identity().key(), "two words"),
            Err(Refusal::Declined)
        );
        let damaged = &roster.unlisted()[..36];
        assert!(!listed.clone().attach(damaged));
        while roster.players().len() < NETWORK_LIMIT {
            let guest = fresh(&roster);
            roster.add(guest.key(), "Guest").unwrap();
        }
        assert_eq!(roster.add(fresh(&roster).key(), "Late"), Err(Refusal::Full));
        assert_eq!(roster.add(first.key(), "First"), Ok(()));
        let (twin, held) = twins();
        let [twin, held] = [twin, held].map(|secret| Identity::new(&secret).unwrap().key());
        let mut roster = listed.clone();
        roster.add(twin, "Twin").unwrap();
        assert_eq!(roster.add(held, "Taken"), Err(Refusal::Address));
    }

    #[test]
    fn an_unlisted_player_stays_until_a_newer_list_names_or_newly_marks_it() {
        let (network, guest, unlisted) = (identity(), identity(), identity());
        let mut listed = founded(&network);
        listed.admit(guest.key(), "Guest", 2, &network).unwrap();
        let mut held = listed.clone();
        held.add(unlisted.key(), "Unlisted").unwrap();
        let after = |held: &Roster, list: &Roster| {
            let mut held = held.clone();
            assert!(held.take(list.bytes()));
            (names(&held).join(" "), held.unlisted().is_empty())
        };
        let mut locked = listed.clone();
        assert!(locked.lock(true, 3, &network));
        assert_eq!(
            after(&held, &locked),
            ("Owner Guest Unlisted".to_owned(), false)
        );
        let mut signed = held.clone();
        assert!(signed.sign(3, &network));
        assert_eq!(
            after(&held, &signed),
            ("Owner Guest Unlisted".to_owned(), true)
        );
        let mut removed = signed.clone();
        assert!(removed.remove(&unlisted.key(), 4, &network));
        assert_eq!(after(&held, &removed), ("Owner Guest".to_owned(), true));
        let mut again = removed.clone();
        again.add(unlisted.key(), "Unlisted").unwrap();
        let mut later = removed.clone();
        assert!(later.lock(true, 5, &network));
        assert_eq!(
            after(&again, &later),
            ("Owner Guest Unlisted".to_owned(), false)
        );
        let mut full = listed.clone();
        while full.players().len() < NETWORK_LIMIT {
            let player = fresh(&full);
            let collides = home(&player.key()) == home(&unlisted.key());
            if !collides {
                full.admit(player.key(), "Player", 6, &network).unwrap();
            }
        }
        let mut crowded = held.clone();
        assert!(crowded.take(full.bytes()));
        assert!(crowded.player(&unlisted.key()).is_none());
        assert!(!held.take(listed.bytes()));
        assert_eq!(names(&held), ["Owner", "Guest", "Unlisted"]);
    }

    #[test]
    fn the_host_signs_all_unlisted_players_at_once_and_forgets_their_marks() {
        let (network, back, fresh) = (identity(), identity(), identity());
        let mut roster = founded(&network);
        roster.admit(back.key(), "Back", 2, &network).unwrap();
        assert!(roster.remove(&back.key(), 3, &network));
        let marked = key::tunnel(&back.key()).unwrap();
        assert!(roster.gone(&marked));
        for guest in [&back, &fresh] {
            roster.add(guest.key(), "Guest").unwrap();
        }
        assert!(!roster.clone().sign(4, &identity()));
        assert!(roster.sign(4, &network));
        assert!(roster.unlisted().is_empty() && !roster.gone(&marked));
        assert_eq!(names(&roster), ["Owner", "Guest", "Guest"]);
        assert_eq!(Roster::parse(roster.bytes()).unwrap(), roster);
        roster.add(identity().key(), "Unlisted").unwrap();
        assert!(roster.remove(&fresh.key(), 5, &network));
        assert_eq!(names(&roster), ["Owner", "Guest", "Unlisted"]);
        assert!(roster.unlisted().is_empty());
    }
}
