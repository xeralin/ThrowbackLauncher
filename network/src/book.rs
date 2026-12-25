use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::net::SocketAddr;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::core::Known;
use crate::key::{self, Identity, Key};
use crate::pack::{hex, unhex};
use crate::players::{BURIED, Roster};

const REMEMBERED: usize = 4;
const FAREWELLS: usize = 8;

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Stored {
    key: String,
    networks: Vec<String>,
    known: Known,
    parted: Vec<(Key, Key)>,
    founded: Vec<String>,
    buried: Vec<String>,
    chains: Vec<(Key, String)>,
    doors: Vec<(Key, String)>,
    unlisted: Vec<(Key, String)>,
    off: Vec<Key>,
}

pub struct Book {
    file: PathBuf,
    key: String,
    founded: Vec<String>,
    chains: Vec<(Key, [u8; 32])>,
    doors: Vec<(Key, Vec<u8>)>,
    networks: Vec<Roster>,
    off: Vec<Key>,
    buried: Vec<Roster>,
    known: Known,
    farewells: Vec<(Key, Key)>,
    unsaved: bool,
}

pub struct Draft {
    file: PathBuf,
    bytes: Vec<u8>,
}

impl Draft {
    pub fn write(&self) -> io::Result<()> {
        let draft = self
            .file
            .with_extension(format!("new{}", std::process::id()));
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut written = options.open(&draft)?;
        written.write_all(&self.bytes)?;
        written.sync_all()?;
        fs::rename(draft, &self.file)
    }
}

impl Book {
    pub fn open(file: PathBuf) -> io::Result<(Identity, Vec<Identity>, Self)> {
        let stored = match fs::read(&file) {
            Ok(stored) => String::from_utf8(stored)
                .ok()
                .and_then(|text| toml::from_str::<Stored>(&text).ok()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        let held = stored.and_then(|stored| {
            let identity = Identity::new(&unhex(&stored.key)?).ok()?;
            Some((identity, stored))
        });
        let (identity, stored, generated) = match held {
            Some((identity, stored)) => (identity, stored, false),
            None => {
                let secret = key::generate()?;
                let identity = Identity::new(&secret)?;
                let stored = Stored {
                    key: hex(&secret),
                    ..Stored::default()
                };
                (identity, stored, true)
            }
        };
        let player = identity.key();
        let seeded = |seed: &String| Some((seed.clone(), Identity::new(&unhex(seed)?).ok()?));
        let mut founded: Vec<(String, Identity)> =
            stored.founded.iter().filter_map(seeded).collect();
        let own = |network: &Key| founded.iter().any(|(_, held)| held.key() == *network);
        let listed = |list: &String| {
            let mut roster = Roster::parse(&unhex(list)?)?;
            let mut unlisted = stored.unlisted.iter();
            let unlisted = unlisted.find(|(network, _)| *network == roster.network());
            if let Some(entries) = unlisted.and_then(|(_, entries)| unhex(entries)) {
                roster.attach(&entries);
            }
            let kept = roster.host() != player || own(&roster.network());
            (kept && roster.player(&player).is_some()).then_some(roster)
        };
        let networks: Vec<Roster> = stored.networks.iter().filter_map(listed).collect();
        let held = |network: &Key| networks.iter().any(|roster| roster.network() == *network);
        founded.retain(|(_, network)| held(&network.key()));
        let chained = |(network, chain): &(Key, String)| {
            let chain = <[u8; 32]>::try_from(unhex(chain)?).ok()?;
            let mine = founded.iter().any(|(_, held)| held.key() == *network);
            mine.then_some((*network, chain))
        };
        let chains: Vec<(Key, [u8; 32])> = stored.chains.iter().filter_map(chained).collect();
        let door = |(network, door): &(Key, String)| Some((*network, unhex(door)?));
        let mut doors: Vec<(Key, Vec<u8>)> = stored.doors.iter().filter_map(door).collect();
        doors.retain(|(network, _)| held(network));
        let off: Vec<Key> = stored.off.iter().copied().filter(held).collect();
        let parsed = |list: &String| Roster::parse(&unhex(list)?);
        let buried: Vec<Roster> = stored.buried.iter().filter_map(parsed).collect();
        let dropped = networks.len() < stored.networks.len()
            || founded.len() < stored.founded.len()
            || buried.len() < stored.buried.len()
            || chains.len() < stored.chains.len()
            || doors.len() < stored.doors.len()
            || off.len() < stored.off.len();
        let (founded, hosted): (Vec<String>, Vec<Identity>) = founded.into_iter().unzip();
        let mut book = Self {
            file,
            key: stored.key,
            founded,
            chains,
            doors,
            networks,
            off,
            buried,
            known: stored.known,
            farewells: stored.parted,
            unsaved: generated || dropped,
        };
        book.prune();
        Ok((identity, hosted, book))
    }

    pub fn draft(&mut self) -> Option<Draft> {
        if !self.unsaved {
            return None;
        }
        let networks = self.networks.iter().map(|roster| hex(roster.bytes()));
        let buried = self.buried.iter().map(|roster| hex(roster.bytes()));
        let unlisted = self
            .networks
            .iter()
            .map(|roster| (roster.network(), roster.unlisted()));
        let unlisted = unlisted.filter(|(_, entries)| !entries.is_empty());
        let sealed = |(network, bytes): &(Key, Vec<u8>)| (*network, hex(bytes));
        let stored = Stored {
            key: self.key.clone(),
            networks: networks.collect(),
            known: self.known.clone(),
            parted: self.farewells.clone(),
            founded: self.founded.clone(),
            buried: buried.collect(),
            chains: self
                .chains
                .iter()
                .map(|(network, chain)| (*network, hex(chain)))
                .collect(),
            doors: self.doors.iter().map(sealed).collect(),
            unlisted: unlisted.map(|entry| sealed(&entry)).collect(),
            off: self.off.clone(),
        };
        let bytes = toml::to_string(&stored).ok()?.into_bytes();
        self.unsaved = false;
        Some(Draft {
            file: self.file.clone(),
            bytes,
        })
    }

    pub fn retry(&mut self) {
        self.unsaved = true;
    }

    pub fn create(&mut self, seed: &[u8]) {
        self.founded.push(hex(seed));
        self.unsaved = true;
    }

    pub fn delete(&mut self, list: Roster) {
        let network = list.network();
        let founded = |seed: &String| {
            let held = unhex(seed).and_then(|seed| Identity::new(&seed).ok());
            held.is_some_and(|held| held.key() == network)
        };
        self.founded.retain(|seed| !founded(seed));
        self.chains.retain(|(held, _)| *held != network);
        self.forget(&network);
        if list.marked() {
            self.buried.push(list);
            let excess = self.buried.len().saturating_sub(BURIED);
            self.buried.drain(..excess);
        }
    }

    pub fn chains(&self) -> &[(Key, [u8; 32])] {
        &self.chains
    }

    pub fn chain(&mut self, network: Key, chain: [u8; 32]) {
        let mut held = self.chains.iter_mut();
        match held.find(|(known, _)| *known == network) {
            Some((_, kept)) if *kept == chain => return,
            Some((_, kept)) => *kept = chain,
            None => self.chains.push((network, chain)),
        }
        self.unsaved = true;
    }

    pub fn doors(&self) -> &[(Key, Vec<u8>)] {
        &self.doors
    }

    pub fn door(&mut self, network: Key, door: Vec<u8>) {
        self.doors.retain(|(held, _)| *held != network);
        self.doors.push((network, door));
        self.unsaved = true;
    }

    pub fn buried(&self) -> &[Roster] {
        &self.buried
    }

    pub fn networks(&self) -> &[Roster] {
        &self.networks
    }

    pub fn off(&self) -> &[Key] {
        &self.off
    }

    pub fn set_off(&mut self, off: Vec<Key>) {
        if self.off != off {
            self.off = off;
            self.unsaved = true;
        }
    }

    pub fn known(&self) -> &Known {
        &self.known
    }

    fn prune(&mut self) {
        let networks = &self.networks;
        let listed = |player: &Key| networks.iter().any(|held| held.player(player).is_some());
        self.known.retain(|(player, _)| listed(player));
    }

    pub fn store(&mut self, roster: Roster) {
        let network = roster.network();
        self.farewells.retain(|(left, _)| *left != network);
        self.unsaved = true;
        let mut networks = self.networks.iter_mut();
        match networks.find(|held| held.network() == network) {
            Some(held) => *held = roster,
            None => self.networks.push(roster),
        }
        self.prune();
    }

    pub fn remember(&mut self, player: Key, address: SocketAddr) {
        let place = self.known.iter().position(|(known, _)| *known == player);
        let place = place.unwrap_or_else(|| {
            self.known.push((player, Vec::new()));
            self.known.len() - 1
        });
        let known = &mut self.known[place].1;
        if known.first() == Some(&address) {
            return;
        }
        known.retain(|other| *other != address);
        known.insert(0, address);
        known.truncate(REMEMBERED);
        self.unsaved = true;
    }

    pub fn forget(&mut self, network: &Key) {
        self.networks.retain(|roster| roster.network() != *network);
        self.doors.retain(|(held, _)| held != network);
        self.prune();
        self.unsaved = true;
    }

    pub fn part(&mut self, network: Key, host: Key) {
        self.farewells.push((network, host));
        let excess = self.farewells.len().saturating_sub(FAREWELLS);
        self.farewells.drain(..excess);
        self.unsaved = true;
    }

    pub fn farewells(&self) -> &[(Key, Key)] {
        &self.farewells
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::key::tests::identity;

    fn save(book: &mut Book) {
        if let Some(draft) = book.draft() {
            draft.write().unwrap();
        }
    }

    fn open(file: &Path) -> (Identity, Vec<Identity>, Book) {
        Book::open(file.to_path_buf()).unwrap()
    }

    fn with(network: &Identity, host: &Identity, guest: &Identity) -> Roster {
        let mut roster = Roster::found(network, host.key(), "Owner", 1).unwrap();
        roster.admit(guest.key(), "Guest", 2, network).unwrap();
        roster
    }

    fn stored(file: &Path) -> Stored {
        toml::from_str(&fs::read_to_string(file).unwrap()).unwrap()
    }

    fn folder(name: &str) -> PathBuf {
        let folder = std::env::temp_dir().join(format!("book-{name}-{}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        folder
    }

    fn keys(book: &Book) -> Vec<Key> {
        book.networks().iter().map(Roster::network).collect()
    }

    fn founding() -> (Vec<u8>, Identity) {
        let seed = key::generate().unwrap();
        let network = Identity::new(&seed).unwrap();
        (seed, network)
    }

    #[test]
    fn a_new_book_holds_no_network_and_writes_its_identity_at_the_first_save() {
        let folder = folder("restart");
        let file = folder.join("multiplayer.toml");
        let other = identity();
        let (own, hosted, mut book) = open(&file);
        assert!(hosted.is_empty() && book.networks().is_empty());
        save(&mut book);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        let (again, _, mut book) = open(&file);
        assert_eq!(again.key(), own.key());
        assert_eq!(again.tunnel_secret(), own.tunnel_secret());
        assert!(book.draft().is_none());
        let joined = with(&identity(), &other, &own);
        book.store(joined.clone());
        let first: SocketAddr = "203.0.113.9:40001".parse().unwrap();
        let second: SocketAddr = "[2001:db8::7]:51234".parse().unwrap();
        book.remember(other.key(), first);
        book.remember(other.key(), second);
        book.remember(other.key(), first);
        save(&mut book);

        let (again, hosted, book) = open(&file);
        assert_eq!(again.key(), own.key());
        assert!(hosted.is_empty());
        assert_eq!(book.networks(), [joined]);
        assert_eq!(book.known(), &[(other.key(), vec![first, second])]);
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn created_networks_keep_their_keys_and_lists_in_order_across_a_restart() {
        let folder = folder("created");
        let file = folder.join("multiplayer.toml");
        let (guest, other) = (identity(), identity());
        let (own, _, mut book) = open(&file);
        let ((first, one), (second, two)) = (founding(), founding());
        book.create(&first);
        book.store(Roster::found(&one, own.key(), "Owner", 1).unwrap());
        let joined = with(&identity(), &other, &own);
        book.store(joined.clone());
        book.create(&second);
        let mut closed = with(&two, &own, &guest);
        assert!(closed.lock(true, 3, &two));
        book.store(closed);
        save(&mut book);

        let (again, hosted, book) = open(&file);
        assert_eq!(again.key(), own.key());
        let hosted: Vec<Key> = hosted.iter().map(Identity::key).collect();
        assert_eq!(hosted, [one.key(), two.key()]);
        assert_eq!(keys(&book), [one.key(), joined.network(), two.key()]);
        assert!(book.networks()[2].locked());
        assert_eq!(stored(&file).founded, [hex(&first), hex(&second)]);
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn a_founded_network_keeps_its_chain_until_it_is_deleted() {
        let folder = folder("chains");
        let file = folder.join("multiplayer.toml");
        let (own, _, mut book) = open(&file);
        let ((first, one), (second, two)) = (founding(), founding());
        for (seed, network) in [(&first, &one), (&second, &two)] {
            book.create(seed);
            book.store(Roster::found(network, own.key(), "Owner", 1).unwrap());
        }
        book.chain(one.key(), [7; 32]);
        book.chain(two.key(), [8; 32]);
        book.chain(one.key(), [9; 32]);
        save(&mut book);

        let (_, _, mut book) = open(&file);
        assert_eq!(book.chains(), [(one.key(), [9; 32]), (two.key(), [8; 32])]);
        book.chain(two.key(), [8; 32]);
        assert!(book.draft().is_none());
        let list = book.networks()[0].clone();
        book.delete(list);
        save(&mut book);

        let (_, _, book) = open(&file);
        assert_eq!(book.chains(), [(two.key(), [8; 32])]);
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn a_deleted_network_leaves_only_a_marked_final_list_and_at_most_eight() {
        let folder = folder("buried");
        let file = folder.join("multiplayer.toml");
        let guest = identity();
        let (own, _, mut book) = open(&file);
        let (seed, lonely) = founding();
        book.create(&seed);
        let alone = Roster::found(&lonely, own.key(), "Owner", 1).unwrap();
        book.store(alone.clone());
        book.delete(alone);
        assert!(book.buried().is_empty() && book.networks().is_empty());
        let mut cleared = Vec::new();
        for _ in 0..=BURIED {
            let (seed, network) = founding();
            book.create(&seed);
            let mut list = with(&network, &own, &guest);
            book.store(list.clone());
            assert!(list.clear(5, &network));
            book.delete(list.clone());
            cleared.push(list);
        }
        assert_eq!(book.buried(), &cleared[1..]);
        assert!(book.networks().is_empty());
        save(&mut book);

        let (_, hosted, book) = open(&file);
        assert!(hosted.is_empty() && book.networks().is_empty());
        assert_eq!(book.buried(), &cleared[1..]);
        assert!(stored(&file).founded.is_empty());
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn a_file_with_only_a_key_and_an_unknown_field_keeps_its_identity() {
        let folder = folder("sparse");
        let file = folder.join("multiplayer.toml");
        let secret = key::generate().unwrap();
        fs::write(&file, format!("key = \"{}\"\nlater = 1\n", hex(&secret))).unwrap();
        let (own, founded, book) = open(&file);
        assert_eq!(own.key(), Identity::new(&secret).unwrap().key());
        assert!(founded.is_empty() && book.networks().is_empty());
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn a_damaged_seed_is_skipped_and_a_list_hosted_without_a_seed_is_dropped() {
        let folder = folder("seeds");
        let file = folder.join("multiplayer.toml");
        let guest = identity();
        let (own, _, mut book) = open(&file);
        let (seed, network) = founding();
        book.create(&seed);
        let kept = with(&network, &own, &guest);
        book.store(kept.clone());
        book.store(with(&identity(), &own, &guest));
        save(&mut book);
        let mut written = stored(&file);
        written.founded.insert(0, "zz".to_owned());
        written.founded.push(hex(&founding().0));
        fs::write(&file, toml::to_string(&written).unwrap()).unwrap();

        let (_, hosted, mut book) = open(&file);
        let hosted: Vec<Key> = hosted.iter().map(Identity::key).collect();
        assert_eq!(hosted, [network.key()]);
        assert_eq!(book.networks(), [kept]);
        save(&mut book);
        assert_eq!(stored(&file).founded, [hex(&seed)]);
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn a_damaged_key_starts_over_with_a_new_identity_and_no_network() {
        let folder = folder("identity");
        let file = folder.join("multiplayer.toml");
        let other = identity();
        let (old, _, mut book) = open(&file);
        book.store(with(&identity(), &other, &old));
        save(&mut book);
        let mut damaged = stored(&file);
        damaged.key = "00ff".to_owned();
        fs::write(&file, toml::to_string(&damaged).unwrap()).unwrap();
        let (new, hosted, mut book) = open(&file);
        assert_ne!(new.key(), old.key());
        assert!(hosted.is_empty() && book.networks().is_empty());
        save(&mut book);
        assert_eq!(open(&file).0.key(), new.key());
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn a_file_that_cannot_be_read_is_left_alone() {
        let folder = folder("unreadable");
        let file = folder.join("multiplayer.toml");
        fs::create_dir_all(&file).unwrap();
        assert!(Book::open(file.clone()).is_err());
        assert!(file.is_dir());
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn only_players_keep_their_addresses_and_a_known_address_writes_nothing() {
        let folder = folder("known");
        let file = folder.join("multiplayer.toml");
        let (guest, other, theirs, network) = (identity(), identity(), identity(), identity());
        let (own, _, mut book) = open(&file);
        let mut grown = with(&network, &own, &guest);
        book.store(grown.clone());
        let mut joined = with(&theirs, &other, &own);
        joined.admit(guest.key(), "Guest", 3, &theirs).unwrap();
        book.store(joined.clone());
        let address: SocketAddr = "203.0.113.9:40001".parse().unwrap();
        book.remember(guest.key(), address);
        book.unsaved = false;
        book.remember(guest.key(), address);
        assert!(!book.unsaved);
        assert!(grown.remove(&guest.key(), 3, &network));
        book.store(grown);
        assert_eq!(book.known(), &[(guest.key(), vec![address])]);
        assert!(joined.remove(&guest.key(), 4, &theirs));
        book.store(joined);
        assert!(book.known().is_empty());
        book.remember(other.key(), address);
        book.forget(&theirs.key());
        assert!(book.known().is_empty());
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn a_damaged_file_is_replaced_and_damaged_lists_are_skipped() {
        let folder = folder("damage");
        let file = folder.join("multiplayer.toml");
        let (guest, other) = (identity(), identity());
        fs::write(&file, b"{]").unwrap();
        let (own, hosted, mut book) = open(&file);
        assert!(hosted.is_empty() && book.networks().is_empty());
        save(&mut book);
        assert_eq!(fs::read_dir(&folder).unwrap().count(), 1);
        let (again, _, mut book) = open(&file);
        assert_eq!(again.key(), own.key());
        let (seed, network) = founding();
        book.create(&seed);
        save(&mut book);
        let grown = with(&network, &own, &guest);
        let joined = with(&identity(), &other, &own);
        let cut = &grown.bytes()[..grown.bytes().len() - 1];
        let lists = [
            "zz".to_owned(),
            "00ff".to_owned(),
            hex(cut),
            hex(with(&identity(), &other, &guest).bytes()),
            hex(joined.bytes()),
            hex(grown.bytes()),
        ];
        let mut written = stored(&file);
        written.networks = lists.to_vec();
        fs::write(&file, toml::to_string(&written).unwrap()).unwrap();
        let (_, hosted, book) = open(&file);
        assert_eq!(hosted.len(), 1);
        assert_eq!(book.networks(), [joined, grown]);
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn the_networks_switched_off_survive_a_restart_while_they_are_held() {
        let folder = folder("off");
        let file = folder.join("multiplayer.toml");
        let other = identity();
        let (own, _, mut book) = open(&file);
        let (first, second) = (
            with(&identity(), &other, &own),
            with(&identity(), &other, &own),
        );
        book.store(first.clone());
        book.store(second.clone());
        book.set_off(vec![first.network(), second.network()]);
        save(&mut book);
        let (_, _, mut book) = open(&file);
        assert_eq!(book.off(), [first.network(), second.network()]);
        book.set_off(vec![first.network(), second.network()]);
        assert!(book.draft().is_none());
        let mut written = stored(&file);
        written.off = vec![identity().key(), second.network()];
        fs::write(&file, toml::to_string(&written).unwrap()).unwrap();
        let (_, _, book) = open(&file);
        assert_eq!(book.off(), [second.network()]);
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn the_last_farewells_are_kept_until_their_network_is_joined_again() {
        let folder = folder("farewell");
        let file = folder.join("multiplayer.toml");
        let other = identity();
        let (own, _, mut book) = open(&file);
        let joined = with(&identity(), &other, &own);
        book.store(joined.clone());
        book.part(joined.network(), other.key());
        book.forget(&joined.network());
        save(&mut book);
        let (_, _, mut book) = open(&file);
        assert_eq!(book.farewells(), [(joined.network(), other.key())]);
        assert!(keys(&book).is_empty());
        book.store(joined);
        assert!(book.farewells().is_empty());
        let parted: Vec<(Key, Key)> = (0..FAREWELLS + 3)
            .map(|_| (identity().key(), identity().key()))
            .collect();
        for (network, host) in &parted {
            book.part(*network, *host);
        }
        assert_eq!(book.farewells(), &parted[3..]);
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn a_door_and_the_unlisted_players_survive_a_restart_until_the_network_is_left() {
        let folder = folder("doors");
        let file = folder.join("multiplayer.toml");
        let (host, guest, own) = (identity(), identity(), open(&file).2);
        let (mut book, network) = (own, identity());
        save(&mut book);
        let (own, _, mut book) = open(&file);
        let mut joined = Roster::found(&network, host.key(), "Owner", 1).unwrap();
        joined.add(own.key(), "Own").unwrap();
        joined.add(guest.key(), "Guest").unwrap();
        book.store(joined.clone());
        let other = with(&identity(), &host, &own);
        book.store(other.clone());
        for door in [vec![1; 40], vec![2; 40]] {
            book.door(network.key(), door);
        }
        book.door(other.network(), vec![3; 40]);
        save(&mut book);

        let (_, _, mut book) = open(&file);
        assert_eq!(book.networks(), [joined, other.clone()]);
        assert_eq!(
            book.doors(),
            [(network.key(), vec![2; 40]), (other.network(), vec![3; 40])]
        );
        assert!(book.draft().is_none());
        book.forget(&network.key());
        save(&mut book);

        let (_, _, book) = open(&file);
        assert_eq!(book.doors(), [(other.network(), vec![3; 40])]);
        let left = stored(&file);
        assert!(left.unlisted.is_empty());
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn damaged_doors_and_unlisted_players_cost_nothing_else() {
        let folder = folder("damaged-doors");
        let file = folder.join("multiplayer.toml");
        let (own, _, mut book) = open(&file);
        let joined = with(&identity(), &identity(), &own);
        book.store(joined.clone());
        save(&mut book);
        let mut written = stored(&file);
        let network = joined.network();
        written.doors = vec![
            (identity().key(), "00".to_owned()),
            (network, "zz".to_owned()),
        ];
        written.unlisted = vec![(network, "00ff".to_owned())];
        fs::write(&file, toml::to_string(&written).unwrap()).unwrap();
        let (_, _, mut book) = open(&file);
        assert_eq!(book.networks(), [joined]);
        assert!(book.doors().is_empty());
        save(&mut book);
        assert!(stored(&file).doors.is_empty());
        fs::remove_dir_all(folder).unwrap();
    }
}
