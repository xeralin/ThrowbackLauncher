use boringtun::x25519::{PublicKey, StaticSecret};

use crate::invite::{Secret, invite};
use crate::key::{Bytes, Identity, Key, verify};
use crate::pack::take;

const CONTEXT: &[u8] = b"throwback network door";
const SIGNATURE: usize = 64;

#[derive(Clone, Debug, PartialEq)]
pub struct Door {
    pub serial: u64,
    pub network: Key,
    pub token: [u8; 32],
    pub public: [u8; 32],
    pub invite: Secret,
    bytes: Vec<u8>,
}

fn signed(content: &[u8]) -> Vec<u8> {
    [CONTEXT, content].concat()
}

fn public(secret: &[u8; 32]) -> [u8; 32] {
    PublicKey::from(&StaticSecret::from(*secret)).to_bytes()
}

impl Door {
    pub fn seal(
        serial: u64,
        network: Key,
        token: [u8; 32],
        secret: &[u8; 32],
        host: &Identity,
    ) -> Self {
        let public = public(secret);
        let mut bytes = [serial.to_be_bytes().as_slice(), &network.0, &token, &public].concat();
        let signature = host.sign(&signed(&bytes));
        bytes.extend_from_slice(&signature.0);
        Self {
            serial,
            network,
            token,
            public,
            invite: invite(&token, &host.key()),
            bytes,
        }
    }

    pub fn parse(bytes: &[u8], host: &Key) -> Option<Self> {
        let (content, signature) = bytes.split_last_chunk::<SIGNATURE>()?;
        let mut rest = content;
        let rest = &mut rest;
        let serial = u64::from_be_bytes(take(rest)?);
        let network = Bytes(take(rest)?);
        let (token, public) = (take(rest)?, take(rest)?);
        verify(host, &signed(content), &Bytes(*signature)).then(|| Self {
            serial,
            network,
            token,
            public,
            invite: invite(&token, host),
            bytes: bytes.to_vec(),
        })
    }

    pub fn unlock(bytes: &[u8], host: &Key) -> Option<([u8; 32], Self)> {
        let (secret, bytes) = bytes.split_first_chunk::<32>()?;
        let door = Self::parse(bytes, host)?;
        (door.public == public(secret)).then_some((*secret, door))
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::key::tests::identity;

    const SECRET: [u8; 32] = [7; 32];

    #[test]
    fn a_door_opens_only_with_the_signature_of_the_host_and_its_own_secret() {
        let (host, other, network) = (identity(), identity(), identity().key());
        let door = Door::seal(9, network, [5; 32], &SECRET, &host);
        assert_eq!((door.serial, door.network), (9, network));
        assert_eq!(door.invite, invite(&[5; 32], &host.key()));
        assert_eq!(Door::parse(door.bytes(), &host.key()), Some(door.clone()));
        assert_eq!(Door::parse(door.bytes(), &other.key()), None);
        let held = [&SECRET[..], door.bytes()].concat();
        assert_eq!(
            Door::unlock(&held, &host.key()),
            Some((SECRET, door.clone()))
        );
        for place in 0..held.len() {
            let mut damaged = held.clone();
            damaged[place] ^= 8;
            let opened = Door::unlock(&damaged, &host.key());
            let same = opened.is_some_and(|(_, opened)| opened == door);
            assert!(!same || place < 32, "{place}");
        }
        let wrong = [&[8; 32][..], door.bytes()].concat();
        assert_eq!(Door::unlock(&wrong, &host.key()), None);
        assert_eq!(Door::unlock(&held[..held.len() - 1], &host.key()), None);
    }

    #[test]
    fn a_door_with_a_higher_serial_is_the_newer_one() {
        let (host, network) = (identity(), identity().key());
        let seal = |serial: u64, fill: u8| {
            let door = Door::seal(serial, network, [fill; 32], &SECRET, &host);
            door.bytes().to_vec()
        };
        assert!(seal(2, 1) > seal(1, 2) && seal(256, 1) > seal(255, 2));
    }
}
