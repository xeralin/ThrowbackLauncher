use std::fmt;
use std::io;

use curve25519_dalek::edwards::CompressedEdwardsY;
use ring::digest;
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey};
use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::pack::unhex;

#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Bytes<const N: usize>(pub [u8; N]);

pub type Key = Bytes<32>;
pub type Signature = Bytes<64>;

impl<const N: usize> Bytes<N> {
    pub fn parse(text: &str) -> Option<Self> {
        unhex(text)?.try_into().ok().map(Self)
    }
}

impl<const N: usize> fmt::Display for Bytes<N> {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|byte| write!(out, "{byte:02x}"))
    }
}

impl<const N: usize> fmt::Debug for Bytes<N> {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, out)
    }
}

impl<const N: usize> Serialize for Bytes<N> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de, const N: usize> Deserialize<'de> for Bytes<N> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text).ok_or_else(|| D::Error::custom("malformed bytes"))
    }
}

pub struct Identity {
    pair: Ed25519KeyPair,
    tunnel: [u8; 32],
}

pub fn generate() -> io::Result<Vec<u8>> {
    let mut seed = vec![0; 32];
    SystemRandom::new()
        .fill(&mut seed)
        .map_err(io::Error::other)?;
    Ok(seed)
}

pub fn derive<const N: usize>(key: &[u8], data: &[u8]) -> [u8; N] {
    let tag = ring::hmac::sign(&ring::hmac::Key::new(ring::hmac::HMAC_SHA256, key), data);
    std::array::from_fn(|index| tag.as_ref()[index])
}

pub fn tunnel(key: &Key) -> Option<Key> {
    let point = CompressedEdwardsY(key.0).decompress()?;
    (!point.is_small_order()).then(|| Bytes(point.to_montgomery().to_bytes()))
}

pub fn verify(key: &Key, message: &[u8], signature: &Signature) -> bool {
    let key = UnparsedPublicKey::new(&ED25519, key.0);
    key.verify(message, &signature.0).is_ok()
}

impl Identity {
    pub fn new(seed: &[u8]) -> io::Result<Self> {
        let pair = Ed25519KeyPair::from_seed_unchecked(seed).map_err(io::Error::other)?;
        let scalar = digest::digest(&digest::SHA512, seed);
        let mut tunnel = [0; 32];
        tunnel.copy_from_slice(&scalar.as_ref()[..32]);
        Ok(Self { pair, tunnel })
    }

    pub fn key(&self) -> Key {
        let mut key = Bytes([0; 32]);
        key.0.copy_from_slice(self.pair.public_key().as_ref());
        key
    }

    pub fn tunnel_secret(&self) -> [u8; 32] {
        self.tunnel
    }

    pub fn sign(&self, message: &[u8]) -> Signature {
        let mut signature = Bytes([0; 64]);
        signature
            .0
            .copy_from_slice(self.pair.sign(message).as_ref());
        signature
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn secret() -> Vec<u8> {
        generate().unwrap()
    }

    pub fn identity() -> Identity {
        Identity::new(&secret()).unwrap()
    }

    #[test]
    fn bytes_read_and_write_lowercase_hex() {
        let text = "00ff".repeat(16);
        let parsed = Key::parse(&text).unwrap();
        assert_eq!(parsed.0[..4], [0, 255, 0, 255]);
        assert_eq!(parsed.to_string(), text);
        assert_eq!(Key::parse(&text.to_uppercase()), Some(parsed));
    }

    #[test]
    fn malformed_hex_is_rejected() {
        assert_eq!(Key::parse(""), None);
        assert_eq!(Key::parse(&"0".repeat(63)), None);
        assert_eq!(Key::parse(&"0".repeat(65)), None);
        assert_eq!(Key::parse(&format!("+f{}", "0".repeat(62))), None);
        assert_eq!(Key::parse(&format!("zz{}", "0".repeat(62))), None);
    }

    #[test]
    fn keys_travel_as_strings() {
        #[derive(Debug, PartialEq, Serialize, Deserialize)]
        struct Held {
            key: Key,
        }
        let held = Held {
            key: Bytes([0xab; 32]),
        };
        let text = toml::to_string(&held).unwrap();
        assert_eq!(text, format!("key = \"{}\"\n", "ab".repeat(32)));
        assert_eq!(toml::from_str::<Held>(&text).unwrap(), held);
        assert!(toml::from_str::<Held>("key = \"ab\"").is_err());
    }

    #[test]
    fn the_same_secret_gives_the_same_identity() {
        let secret = secret();
        let (first, second) = (
            Identity::new(&secret).unwrap(),
            Identity::new(&secret).unwrap(),
        );
        assert_eq!(first.key(), second.key());
        assert_eq!(first.tunnel_secret(), second.tunnel_secret());
        assert_ne!(identity().key(), first.key());
    }

    #[test]
    fn a_signature_fits_only_its_key_and_message() {
        let (signer, other) = (identity(), identity());
        let signature = signer.sign(b"message");
        assert!(verify(&signer.key(), b"message", &signature));
        assert!(!verify(&signer.key(), b"other", &signature));
        assert!(!verify(&other.key(), b"message", &signature));
    }

    #[test]
    fn everyone_can_compute_the_tunnel_key_of_an_identity() {
        use boringtun::x25519::{PublicKey, StaticSecret};
        let (first, second) = (identity(), identity());
        let secret = |identity: &Identity| StaticSecret::from(identity.tunnel_secret());
        let public = |identity: &Identity| PublicKey::from(&secret(identity));
        assert_eq!(tunnel(&first.key()), Some(Bytes(public(&first).to_bytes())));
        assert_ne!(tunnel(&first.key()), tunnel(&second.key()));
        let theirs = PublicKey::from(tunnel(&second.key()).unwrap().0);
        let ours = PublicKey::from(tunnel(&first.key()).unwrap().0);
        assert_eq!(
            secret(&first).diffie_hellman(&theirs).to_bytes(),
            secret(&second).diffie_hellman(&ours).to_bytes()
        );
        let mut neutral = [0; 32];
        neutral[0] = 1;
        assert_eq!(tunnel(&Bytes(neutral)), None);
    }

    #[test]
    fn a_damaged_key_is_an_error() {
        assert!(Identity::new(b"broken").is_err());
    }
}
