use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

const V4: u8 = 4;
const V6: u8 = 6;

pub fn take<const N: usize>(bytes: &mut &[u8]) -> Option<[u8; N]> {
    let (head, rest) = bytes.split_first_chunk::<N>()?;
    *bytes = rest;
    Some(*head)
}

pub fn put(out: &mut Vec<u8>, address: SocketAddr) {
    match address.ip() {
        IpAddr::V4(ip) => {
            out.push(V4);
            out.extend_from_slice(&ip.octets());
        }
        IpAddr::V6(ip) => {
            out.push(V6);
            out.extend_from_slice(&ip.octets());
        }
    }
    out.extend_from_slice(&address.port().to_be_bytes());
}

fn reachable(address: &SocketAddr) -> bool {
    let ip = address.ip();
    let everyone = matches!(ip, IpAddr::V4(ip) if ip.is_broadcast());
    address.port() != 0 && !ip.is_unspecified() && !ip.is_multicast() && !everyone
}

pub fn socket(bytes: &mut &[u8]) -> Option<SocketAddr> {
    let ip = match take::<1>(bytes)? {
        [V4] => IpAddr::from(Ipv4Addr::from(take::<4>(bytes)?)),
        [V6] => IpAddr::from(Ipv6Addr::from(take::<16>(bytes)?)),
        _ => return None,
    };
    let address = SocketAddr::new(ip, u16::from_be_bytes(take(bytes)?));
    reachable(&address).then_some(address)
}

pub fn put_all(out: &mut Vec<u8>, addresses: &[SocketAddr]) {
    for address in addresses {
        put(out, *address);
    }
}

pub fn sockets(mut bytes: &[u8]) -> Option<Vec<SocketAddr>> {
    let mut found = Vec::new();
    while !bytes.is_empty() {
        found.push(socket(&mut bytes)?);
    }
    Some(found)
}

pub fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let digit = |nibble: u8| char::from(DIGITS[usize::from(nibble)]);
    bytes
        .iter()
        .flat_map(|byte| [digit(byte >> 4), digit(byte & 15)])
        .collect()
}

pub fn unhex(text: &str) -> Option<Vec<u8>> {
    let (pairs, rest) = text.as_bytes().as_chunks::<2>();
    if !rest.is_empty() {
        return None;
    }
    let byte = |[high, low]: &[u8; 2]| {
        let high = char::from(*high).to_digit(16)?;
        let low = char::from(*low).to_digit(16)?;
        Some((high << 4 | low) as u8)
    };
    pairs.iter().map(byte).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_of_both_families_round_trip() {
        let addresses: Vec<SocketAddr> = ["203.0.113.9:40001", "[2001:db8::7]:51234"]
            .map(|address| address.parse().unwrap())
            .to_vec();
        let mut packed = Vec::new();
        for address in &addresses {
            put(&mut packed, *address);
        }
        assert_eq!(packed.len(), 7 + 19);
        assert_eq!(sockets(&packed), Some(addresses));
    }

    #[test]
    fn cut_off_and_unknown_addresses_are_rejected() {
        let mut packed = Vec::new();
        put(&mut packed, "203.0.113.9:40001".parse().unwrap());
        assert_eq!(sockets(&packed[..6]), None);
        packed[0] = 5;
        assert_eq!(sockets(&packed), None);
        assert_eq!(sockets(&[]), Some(Vec::new()));
    }

    #[test]
    fn addresses_that_name_no_single_host_are_rejected() {
        let unusable = [
            "0.0.0.0:5",
            "224.0.0.1:5",
            "255.255.255.255:5",
            "203.0.113.9:0",
            "[::]:5",
            "[ff02::1]:5",
        ];
        for address in unusable {
            let mut packed = Vec::new();
            put(&mut packed, address.parse().unwrap());
            assert_eq!(sockets(&packed), None, "{address}");
        }
        let mut packed = Vec::new();
        put(&mut packed, "127.0.0.1:5".parse().unwrap());
        put(&mut packed, "192.168.1.5:4000".parse().unwrap());
        assert_eq!(sockets(&packed).map(|found| found.len()), Some(2));
    }

    #[test]
    fn hex_round_trips_and_rejects_damage() {
        assert_eq!(hex(&[0, 255, 16]), "00ff10");
        assert_eq!(unhex("00FF10"), Some(vec![0, 255, 16]));
        assert_eq!(unhex("0"), None);
        assert_eq!(unhex("zz"), None);
        assert_eq!(unhex(""), Some(Vec::new()));
    }
}
