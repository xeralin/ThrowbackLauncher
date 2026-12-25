use std::net::{Ipv4Addr, SocketAddr};

use crate::key::{Bytes, Key, Signature};
use crate::pack::{put, put_all, socket, sockets, take};
use crate::packet::{IP_HEADER, IP_PLAIN};

const PROTOCOL: u8 = 99;
pub const WRAP: usize = IP_HEADER + 5;
const PING: u8 = 1;
const PONG: u8 = 2;
const HELLO: u8 = 3;
const DIGEST: u8 = 4;
const LIST: u8 = 5;
const LINKS: u8 = 6;
const MEET: u8 = 7;
const RELAY: u8 = 8;
const RELAYED: u8 = 9;
const JOIN: u8 = 10;
const ADMIT: u8 = 11;
const REFUSE: u8 = 12;
const NAME: u8 = 14;
const LEAVE: u8 = 15;
const BYE: u8 = 16;
const DOOR: u8 = 17;
const UNLISTED: u8 = 18;
const LETTER: u8 = 19;

#[derive(Debug, PartialEq)]
pub enum Message<'a> {
    Ping(u64, bool),
    Pong(u64, bool, Option<SocketAddr>),
    Hello(Vec<SocketAddr>),
    Digest(Key, [u8; 32]),
    List(&'a [u8]),
    Links(Vec<Ipv4Addr>),
    Meet(Ipv4Addr, Vec<SocketAddr>),
    Relay(Ipv4Addr, &'a [u8]),
    Relayed(Ipv4Addr, &'a [u8]),
    Join(Signature, Key, &'a str),
    Admit(Key, [u8; 32], Signature, [u8; 32]),
    Refuse(u8, Key, [u8; 32], Signature),
    Name(&'a str),
    Leave(Key),
    Bye,
    Door(&'a [u8]),
    Unlisted(Key, [u8; 32], &'a [u8]),
    Letter(Key, &'a [u8]),
}

pub fn build(message: &Message<'_>, source: Ipv4Addr, destination: Ipv4Addr) -> Vec<u8> {
    let carried = match message {
        Message::Relay(_, payload) | Message::Relayed(_, payload) | Message::List(payload) => {
            payload.len()
        }
        _ => 0,
    };
    let mut packet = Vec::with_capacity(WRAP + carried);
    packet.resize(IP_HEADER, 0);
    packet[0] = IP_PLAIN;
    packet[8] = 1;
    packet[9] = PROTOCOL;
    packet[12..16].copy_from_slice(&source.octets());
    packet[16..20].copy_from_slice(&destination.octets());
    match message {
        Message::Ping(nonce, apart) => {
            packet.push(PING);
            packet.extend_from_slice(&nonce.to_be_bytes());
            packet.push(u8::from(*apart));
        }
        Message::Pong(nonce, apart, seen) => {
            packet.push(PONG);
            packet.extend_from_slice(&nonce.to_be_bytes());
            packet.push(u8::from(*apart));
            if let Some(seen) = seen {
                put(&mut packet, *seen);
            }
        }
        Message::Hello(addresses) => {
            packet.push(HELLO);
            put_all(&mut packet, addresses);
        }
        Message::Digest(network, digest) => {
            packet.push(DIGEST);
            packet.extend_from_slice(&network.0);
            packet.extend_from_slice(digest);
        }
        Message::List(list) => {
            packet.push(LIST);
            packet.extend_from_slice(list);
        }
        Message::Links(links) => {
            packet.push(LINKS);
            for link in links {
                packet.extend_from_slice(&link.octets());
            }
        }
        Message::Meet(player, addresses) => {
            packet.push(MEET);
            packet.extend_from_slice(&player.octets());
            put_all(&mut packet, addresses);
        }
        Message::Relay(player, payload) => {
            packet.push(RELAY);
            packet.extend_from_slice(&player.octets());
            packet.extend_from_slice(payload);
        }
        Message::Relayed(player, payload) => {
            packet.push(RELAYED);
            packet.extend_from_slice(&player.octets());
            packet.extend_from_slice(payload);
        }
        Message::Join(proof, player, name) => {
            packet.push(JOIN);
            packet.extend_from_slice(&proof.0);
            packet.extend_from_slice(&player.0);
            packet.extend_from_slice(name.as_bytes());
        }
        Message::Admit(inviter, token, signature, digest) => {
            packet.push(ADMIT);
            packet.extend_from_slice(&inviter.0);
            packet.extend_from_slice(token);
            packet.extend_from_slice(&signature.0);
            packet.extend_from_slice(digest);
        }
        Message::Refuse(code, inviter, token, signature) => {
            packet.extend_from_slice(&[REFUSE, *code]);
            packet.extend_from_slice(&inviter.0);
            packet.extend_from_slice(token);
            packet.extend_from_slice(&signature.0);
        }
        Message::Name(name) => {
            packet.push(NAME);
            packet.extend_from_slice(name.as_bytes());
        }
        Message::Leave(network) => {
            packet.push(LEAVE);
            packet.extend_from_slice(&network.0);
        }
        Message::Bye => packet.push(BYE),
        Message::Door(door) => {
            packet.push(DOOR);
            packet.extend_from_slice(door);
        }
        Message::Unlisted(network, digest, entries) => {
            packet.push(UNLISTED);
            packet.extend_from_slice(&network.0);
            packet.extend_from_slice(digest);
            packet.extend_from_slice(entries);
        }
        Message::Letter(network, letter) => {
            packet.push(LETTER);
            packet.extend_from_slice(&network.0);
            packet.extend_from_slice(letter);
        }
    }
    let length = (packet.len() as u16).to_be_bytes();
    packet[2..4].copy_from_slice(&length);
    packet
}

fn text(bytes: &[u8]) -> Option<&str> {
    std::str::from_utf8(bytes).ok()
}

pub fn parse(packet: &[u8]) -> Option<Message<'_>> {
    let (header, mut body) = packet.split_at_checked(IP_HEADER)?;
    if header[0] != IP_PLAIN || header[9] != PROTOCOL {
        return None;
    }
    let body = &mut body;
    let [kind] = take(body)?;
    let message = match kind {
        PING => {
            let nonce = u64::from_be_bytes(take(body)?);
            let [apart] = take(body)?;
            Message::Ping(nonce, apart & 1 == 1)
        }
        PONG => {
            let nonce = u64::from_be_bytes(take(body)?);
            let [apart] = take(body)?;
            let seen = if body.is_empty() {
                None
            } else {
                Some(socket(body)?)
            };
            Message::Pong(nonce, apart & 1 == 1, seen)
        }
        HELLO => Message::Hello(sockets(std::mem::take(body))?),
        DIGEST => Message::Digest(Bytes(take(body)?), take(body)?),
        LIST => Message::List(std::mem::take(body)),
        LINKS => {
            let (links, rest) = std::mem::take(body).as_chunks::<4>();
            if !rest.is_empty() {
                return None;
            }
            Message::Links(links.iter().map(|link| Ipv4Addr::from(*link)).collect())
        }
        MEET => {
            let player = Ipv4Addr::from(take::<4>(body)?);
            Message::Meet(player, sockets(std::mem::take(body))?)
        }
        RELAY => Message::Relay(Ipv4Addr::from(take::<4>(body)?), std::mem::take(body)),
        RELAYED => Message::Relayed(Ipv4Addr::from(take::<4>(body)?), std::mem::take(body)),
        JOIN => {
            let (proof, player) = (Bytes(take(body)?), Bytes(take(body)?));
            Message::Join(proof, player, text(std::mem::take(body))?)
        }
        ADMIT => {
            let (inviter, token, signature) = (Bytes(take(body)?), take(body)?, Bytes(take(body)?));
            Message::Admit(inviter, token, signature, take(body)?)
        }
        REFUSE => {
            let ([code], inviter) = (take(body)?, Bytes(take(body)?));
            Message::Refuse(code, inviter, take(body)?, Bytes(take(body)?))
        }
        NAME => Message::Name(text(std::mem::take(body))?),
        LEAVE => Message::Leave(Bytes(take(body)?)),
        BYE => Message::Bye,
        DOOR => Message::Door(std::mem::take(body)),
        UNLISTED => {
            let (network, digest) = (Bytes(take(body)?), take(body)?);
            Message::Unlisted(network, digest, std::mem::take(body))
        }
        LETTER => Message::Letter(Bytes(take(body)?), std::mem::take(body)),
        _ => return None,
    };
    body.is_empty().then_some(message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packet::tests::{OWN, PEER, datagram};

    fn every() -> Vec<Message<'static>> {
        let addresses: Vec<SocketAddr> = ["203.0.113.9:40001", "[2001:db8::7]:51234"]
            .map(|address| address.parse().unwrap())
            .to_vec();
        vec![
            Message::Ping(7, false),
            Message::Ping(u64::MAX, true),
            Message::Pong(u64::MAX, false, None),
            Message::Pong(8, true, Some(addresses[1])),
            Message::Pong(9, false, Some(addresses[0])),
            Message::Hello(addresses.clone()),
            Message::Hello(Vec::new()),
            Message::Digest(Bytes([8; 32]), [9; 32]),
            Message::List(b"list"),
            Message::Links(vec![OWN, PEER]),
            Message::Links(Vec::new()),
            Message::Meet(PEER, addresses),
            Message::Relay(PEER, b"sealed"),
            Message::Relayed(OWN, b"sealed"),
            Message::Join(Bytes([3; 64]), Bytes([6; 32]), "Name"),
            Message::Admit(Bytes([2; 32]), [3; 32], Bytes([4; 64]), [5; 32]),
            Message::Refuse(2, Bytes([5; 32]), [6; 32], Bytes([7; 64])),
            Message::Refuse(0, Bytes([8; 32]), [9; 32], Bytes([1; 64])),
            Message::Name("Name"),
            Message::Leave(Bytes([4; 32])),
            Message::Bye,
            Message::Door(b"door"),
            Message::Unlisted(Bytes([6; 32]), [7; 32], b"entries"),
            Message::Letter(Bytes([8; 32]), b"letter"),
        ]
    }

    #[test]
    fn every_message_round_trips() {
        for message in every() {
            let packet = build(&message, OWN, PEER);
            assert_eq!(parse(&packet), Some(message));
            assert_eq!(packet[12..16], OWN.octets());
            assert_eq!(packet[16..20], PEER.octets());
            let length = u16::from_be_bytes([packet[2], packet[3]]);
            assert_eq!(usize::from(length), packet.len());
        }
    }

    #[test]
    fn game_traffic_and_damaged_messages_are_no_messages() {
        assert_eq!(parse(&datagram(OWN, PEER, 3074, 3074, b"x")), None);
        let ping = build(&Message::Ping(1, false), OWN, PEER);
        assert_eq!(parse(&ping[..ping.len() - 1]), None);
        assert_eq!(parse(&[ping.as_slice(), &[0]].concat()), None);
        let mut unknown = ping.clone();
        unknown[IP_HEADER] = 99;
        assert_eq!(parse(&unknown), None);
        let mut other = ping;
        other[9] = 17;
        assert_eq!(parse(&other), None);
        let links = build(&Message::Links(vec![OWN]), OWN, PEER);
        assert_eq!(parse(&links[..links.len() - 1]), None);
        assert_eq!(parse(&[]), None);
    }

    #[test]
    fn a_leave_names_its_network_and_nothing_else() {
        let network = Bytes([4; 32]);
        let leave = build(&Message::Leave(network), OWN, PEER);
        assert_eq!(leave.len(), IP_HEADER + 1 + 32);
        assert_eq!(parse(&leave), Some(Message::Leave(network)));
        assert_eq!(parse(&leave[..leave.len() - 1]), None);
        assert_eq!(parse(&leave[..IP_HEADER + 1]), None);
        assert_eq!(parse(&[leave.as_slice(), &[0]].concat()), None);
    }

    #[test]
    fn pings_and_pongs_tell_right_after_their_nonce_whether_their_sender_stays_apart() {
        let seen: SocketAddr = "203.0.113.9:40001".parse().unwrap();
        let stance = IP_HEADER + 1 + 8;
        let ping = build(&Message::Ping(5, true), OWN, PEER);
        let pong = build(&Message::Pong(5, true, None), OWN, PEER);
        let witnessed = build(&Message::Pong(5, true, Some(seen)), OWN, PEER);
        assert_eq!((ping.len(), pong.len()), (stance + 1, stance + 1));
        assert_eq!(witnessed.len(), stance + 1 + 7);
        for apart in [&ping, &pong, &witnessed] {
            assert_eq!(apart[stance], 1);
            let mut later = apart.clone();
            later[stance] = 2;
            let parsed = parse(&later).unwrap();
            assert!(matches!(
                parsed,
                Message::Ping(5, false) | Message::Pong(5, false, _)
            ));
        }
        assert_eq!(parse(&ping[..stance]), None);
        assert_eq!(parse(&pong[..stance]), None);
        let bye = build(&Message::Bye, OWN, PEER);
        assert_eq!(bye.len(), IP_HEADER + 1);
        assert_eq!(parse(&[bye.as_slice(), &[0]].concat()), None);
    }

    #[test]
    fn a_message_never_looks_like_udp() {
        for message in every() {
            assert_eq!(crate::packet::udp(&build(&message, OWN, PEER)), None);
        }
    }
}
