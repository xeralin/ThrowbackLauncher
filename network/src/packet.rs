use std::net::Ipv4Addr;

use crate::players::PREFIX;

pub type Mac = [u8; 6];

pub const EVERYONE: Mac = [0xff; 6];
pub const ETHERNET: usize = 14;
const IP: [u8; 2] = [0x08, 0x00];
const ARP: [u8; 2] = [0x08, 0x06];
const ARP_ETHERNET_IPV4: [u8; 6] = [0, 1, 8, 0, 6, 4];
const ARP_LENGTH: usize = 28;
pub const IP_HEADER: usize = 20;
pub const IP_PLAIN: u8 = 0x45;
const UDP: u8 = 17;
const UDP_HEADER: usize = 8;
const FRAGMENT: u16 = 0x3fff;

pub const HOSTS: u32 = u32::MAX >> PREFIX;

pub fn everyone(own: Ipv4Addr, address: Ipv4Addr) -> bool {
    let last = u32::from(own) | HOSTS;
    u32::from(address) == last || address == Ipv4Addr::BROADCAST
}

pub fn neighbor(own: Ipv4Addr, address: Ipv4Addr) -> bool {
    let (own, other) = (u32::from(own), u32::from(address));
    let host = other & HOSTS;
    (own ^ other) & !HOSTS == 0 && other != own && host != 0 && host != HOSTS
}

pub fn hardware(address: Ipv4Addr) -> Mac {
    let [first, second, third, fourth] = address.octets();
    [0x02, 0x54, first, second, third, fourth]
}

#[derive(Debug, PartialEq)]
pub enum Payload<'a> {
    Arp(&'a [u8]),
    Ip(&'a [u8]),
}

pub fn payload(frame: &[u8]) -> Option<Payload<'_>> {
    let (header, body) = frame.split_at_checked(ETHERNET)?;
    match [header[12], header[13]] {
        IP => Some(Payload::Ip(body)),
        ARP => Some(Payload::Arp(body)),
        _ => None,
    }
}

#[derive(Debug, PartialEq)]
pub struct Query {
    pub asker: Mac,
    pub origin: Ipv4Addr,
    pub wanted: Ipv4Addr,
}

fn quad(bytes: &[u8]) -> Ipv4Addr {
    Ipv4Addr::new(bytes[0], bytes[1], bytes[2], bytes[3])
}

pub fn query(arp: &[u8]) -> Option<Query> {
    let arp = arp.get(..ARP_LENGTH)?;
    let request = arp[..6] == ARP_ETHERNET_IPV4 && arp[6..8] == [0, 1];
    request.then(|| Query {
        asker: arp[8..14].try_into().expect("six bytes"),
        origin: quad(&arp[14..18]),
        wanted: quad(&arp[24..28]),
    })
}

pub fn answer(query: &Query) -> [u8; ETHERNET + ARP_LENGTH] {
    let holder = hardware(query.wanted);
    let mut frame = [0; ETHERNET + ARP_LENGTH];
    frame[..6].copy_from_slice(&query.asker);
    frame[6..12].copy_from_slice(&holder);
    frame[12..14].copy_from_slice(&ARP);
    let arp = &mut frame[ETHERNET..];
    arp[..6].copy_from_slice(&ARP_ETHERNET_IPV4);
    arp[6..8].copy_from_slice(&[0, 2]);
    arp[8..14].copy_from_slice(&holder);
    arp[14..18].copy_from_slice(&query.wanted.octets());
    arp[18..24].copy_from_slice(&query.asker);
    arp[24..28].copy_from_slice(&query.origin.octets());
    frame
}

#[derive(Debug, PartialEq)]
pub struct Udp<'a> {
    pub packet: &'a [u8],
    pub source: Ipv4Addr,
    pub destination: Ipv4Addr,
    pub from: u16,
    pub to: u16,
}

pub fn udp(packet: &[u8]) -> Option<Udp<'_>> {
    let header = packet.get(..IP_HEADER)?;
    let total = usize::from(u16::from_be_bytes([header[2], header[3]]));
    let fragmented = u16::from_be_bytes([header[6], header[7]]) & FRAGMENT != 0;
    if header[0] != IP_PLAIN || fragmented || header[9] != UDP {
        return None;
    }
    let packet = packet.get(..total)?;
    let ports = packet.get(IP_HEADER..IP_HEADER + UDP_HEADER)?;
    Some(Udp {
        packet,
        source: quad(&header[12..16]),
        destination: quad(&header[16..20]),
        from: u16::from_be_bytes([ports[0], ports[1]]),
        to: u16::from_be_bytes([ports[2], ports[3]]),
    })
}

pub fn frame<'a>(to: Mac, from: Mac, packet: &[u8], out: &'a mut [u8]) -> &'a [u8] {
    let frame = &mut out[..ETHERNET + packet.len()];
    frame[..6].copy_from_slice(&to);
    frame[6..12].copy_from_slice(&from);
    frame[12..ETHERNET].copy_from_slice(&IP);
    frame[ETHERNET..].copy_from_slice(packet);
    frame
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub const OWN: Ipv4Addr = Ipv4Addr::new(10, 186, 0, 5);
    pub const PEER: Ipv4Addr = Ipv4Addr::new(10, 186, 3, 9);

    pub fn datagram(
        source: Ipv4Addr,
        destination: Ipv4Addr,
        from: u16,
        to: u16,
        body: &[u8],
    ) -> Vec<u8> {
        let total = (IP_HEADER + UDP_HEADER + body.len()) as u16;
        let mut packet = vec![0x45, 0];
        packet.extend_from_slice(&total.to_be_bytes());
        packet.extend_from_slice(&[0, 0, 0, 0, 64, UDP, 0, 0]);
        packet.extend_from_slice(&source.octets());
        packet.extend_from_slice(&destination.octets());
        packet.extend_from_slice(&from.to_be_bytes());
        packet.extend_from_slice(&to.to_be_bytes());
        packet.extend_from_slice(&(total - IP_HEADER as u16).to_be_bytes());
        packet.extend_from_slice(&[0, 0]);
        packet.extend_from_slice(body);
        packet
    }

    pub fn request(asker: Mac, origin: Ipv4Addr, wanted: Ipv4Addr) -> Vec<u8> {
        let mut frame = [
            EVERYONE.as_slice(),
            &asker,
            &ARP,
            &ARP_ETHERNET_IPV4,
            &[0, 1],
        ]
        .concat();
        frame.extend_from_slice(&asker);
        frame.extend_from_slice(&origin.octets());
        frame.extend_from_slice(&[0; 6]);
        frame.extend_from_slice(&wanted.octets());
        frame
    }

    #[test]
    fn the_subnet_knows_its_broadcast_addresses_and_neighbors() {
        assert!(everyone(OWN, Ipv4Addr::new(10, 186, 255, 255)));
        assert!(everyone(OWN, Ipv4Addr::BROADCAST));
        assert!(!everyone(OWN, PEER));
        assert!(neighbor(OWN, PEER));
        assert!(!neighbor(OWN, OWN));
        assert!(!neighbor(OWN, Ipv4Addr::new(10, 186, 0, 0)));
        assert!(!neighbor(OWN, Ipv4Addr::new(10, 186, 255, 255)));
        assert!(!neighbor(OWN, Ipv4Addr::new(10, 187, 0, 1)));
        assert!(!neighbor(OWN, Ipv4Addr::new(192, 168, 1, 1)));
    }

    #[test]
    fn every_address_has_its_own_local_hardware_address() {
        assert_eq!(hardware(PEER), [0x02, 0x54, 10, 186, 3, 9]);
        assert_ne!(hardware(PEER), hardware(OWN));
        assert_eq!(hardware(PEER)[0] & 0b11, 0b10);
    }

    #[test]
    fn frames_are_told_apart_by_their_type() {
        let packet = datagram(OWN, PEER, 3074, 3074, b"x");
        let mut room = [0; 64];
        let mut carried = frame(EVERYONE, hardware(OWN), &packet, &mut room).to_vec();
        assert_eq!(carried[..6], EVERYONE);
        assert_eq!(carried[6..12], hardware(OWN));
        assert_eq!(payload(&carried), Some(Payload::Ip(packet.as_slice())));
        let asked = request(hardware(OWN), OWN, PEER);
        assert_eq!(payload(&asked), Some(Payload::Arp(&asked[ETHERNET..])));
        carried[12..14].copy_from_slice(&[0x86, 0xdd]);
        assert_eq!(payload(&carried), None);
        assert_eq!(payload(&carried[..ETHERNET - 1]), None);
    }

    #[test]
    fn an_arp_request_is_answered_with_the_address_of_the_wanted_host() {
        let asker = [2, 0, 0, 0, 0, 1];
        let asked = request(asker, OWN, PEER);
        let query = query(&asked[ETHERNET..]).unwrap();
        assert_eq!(
            query,
            Query {
                asker,
                origin: OWN,
                wanted: PEER
            }
        );
        let reply = answer(&query);
        assert_eq!(reply[..6], asker);
        assert_eq!(reply[6..12], hardware(PEER));
        assert_eq!(reply[12..14], ARP);
        assert_eq!(reply[20..22], [0, 2]);
        assert_eq!(reply[22..28], hardware(PEER));
        assert_eq!(reply[28..32], PEER.octets());
        assert_eq!(reply[32..38], asker);
        assert_eq!(reply[38..42], OWN.octets());
    }

    #[test]
    fn only_requests_for_ipv4_over_ethernet_count_as_queries() {
        let asked = request([2, 0, 0, 0, 0, 1], OWN, PEER);
        let mut reply = asked[ETHERNET..].to_vec();
        reply[7] = 2;
        assert_eq!(query(&reply), None);
        let mut other = asked[ETHERNET..].to_vec();
        other[1] = 6;
        assert_eq!(query(&other), None);
        assert_eq!(query(&asked[ETHERNET..ETHERNET + ARP_LENGTH - 1]), None);
    }

    #[test]
    fn a_udp_datagram_shows_addresses_and_ports() {
        let packet = datagram(OWN, PEER, 50000, 1200, b"search");
        let seen = udp(&packet).unwrap();
        assert_eq!((seen.source, seen.destination), (OWN, PEER));
        assert_eq!((seen.from, seen.to), (50000, 1200));
        assert_eq!(seen.packet, packet);
    }

    #[test]
    fn padding_behind_the_packet_is_cut_off() {
        let packet = datagram(OWN, PEER, 1, 2, b"x");
        let padded = [packet.as_slice(), &[0; 17]].concat();
        assert_eq!(udp(&padded).unwrap().packet, packet);
    }

    #[test]
    fn everything_but_whole_udp_over_ipv4_is_rejected() {
        let packet = datagram(OWN, PEER, 1, 2, b"body");
        let change = |index: usize, value: u8| {
            let mut changed = packet.clone();
            changed[index] = value;
            changed
        };
        assert_eq!(udp(&change(0, 0x65)), None);
        assert_eq!(udp(&change(0, 0x44)), None);
        assert_eq!(udp(&change(0, 0x46)), None);
        assert_eq!(udp(&change(0, 0x4f)), None);
        assert_eq!(udp(&change(9, 6)), None);
        assert_eq!(udp(&change(6, 0x20)), None);
        assert_eq!(udp(&change(7, 1)), None);
        assert_eq!(udp(&change(3, packet.len() as u8 + 1)), None);
        assert_eq!(udp(&packet[..IP_HEADER + UDP_HEADER - 1]), None);
        assert_eq!(udp(&change(3, (IP_HEADER + UDP_HEADER - 1) as u8)), None);
        assert!(udp(&change(6, 0x40)).is_some());
    }
}
