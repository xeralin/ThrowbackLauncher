use std::net::{IpAddr, Ipv6Addr, SocketAddrV6, UdpSocket};

#[cfg(target_os = "linux")]
pub fn stable(socket: &UdpSocket) {
    use std::os::fd::AsRawFd;
    let public = libc::IPV6_PREFER_SRC_PUBLIC;
    unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::IPPROTO_IPV6,
            libc::IPV6_ADDR_PREFERENCES,
            (&raw const public).cast(),
            size_of_val(&public) as libc::socklen_t,
        );
    }
}

#[cfg(not(target_os = "linux"))]
pub fn stable(_socket: &UdpSocket) {}

fn probe() -> Option<Ipv6Addr> {
    let probe = UdpSocket::bind((Ipv6Addr::UNSPECIFIED, 0)).ok()?;
    stable(&probe);
    let anywhere = Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1);
    probe.connect((anywhere, 9)).ok()?;
    match probe.local_addr().ok()?.ip() {
        IpAddr::V6(address) if address.segments()[0] & 0xe000 == 0x2000 => Some(address),
        _ => None,
    }
}

#[cfg(not(windows))]
pub fn global() -> Option<(Ipv6Addr, u32)> {
    probe().map(|address| (address, 0))
}

#[cfg(not(windows))]
pub fn send(socket: &UdpSocket, to: SocketAddrV6, datagram: &[u8], _from: Option<(Ipv6Addr, u32)>) {
    let _ = socket.send_to(datagram, to);
}

#[cfg(windows)]
pub fn global() -> Option<(Ipv6Addr, u32)> {
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        FreeMibTable, GetUnicastIpAddressTable, MIB_UNICASTIPADDRESS_ROW,
        MIB_UNICASTIPADDRESS_TABLE,
    };
    use windows_sys::Win32::Networking::WinSock::{
        AF_INET6, IpDadStatePreferred, IpPrefixOriginRouterAdvertisement, IpSuffixOriginRandom,
    };
    let chosen = probe()?;
    let mut table: *mut MIB_UNICASTIPADDRESS_TABLE = std::ptr::null_mut();
    if unsafe { GetUnicastIpAddressTable(AF_INET6, &mut table) } != 0 || table.is_null() {
        return Some((chosen, 0));
    }
    let rows: &[MIB_UNICASTIPADDRESS_ROW] = unsafe {
        let count = (*table).NumEntries as usize;
        std::slice::from_raw_parts((&raw const (*table).Table).cast(), count)
    };
    let address = |row: &MIB_UNICASTIPADDRESS_ROW| unsafe {
        (row.Address.si_family == AF_INET6)
            .then(|| Ipv6Addr::from(row.Address.Ipv6.sin6_addr.u.Byte))
    };
    let index = rows
        .iter()
        .find(|row| address(row) == Some(chosen))
        .map(|row| row.InterfaceIndex);
    let stable = rows.iter().find(|row| {
        let temporary = row.PrefixOrigin == IpPrefixOriginRouterAdvertisement
            && row.SuffixOrigin == IpSuffixOriginRandom;
        let same =
            address(row).is_some_and(|other| other.segments()[..4] == chosen.segments()[..4]);
        Some(row.InterfaceIndex) == index
            && same
            && row.DadState == IpDadStatePreferred
            && !row.SkipAsSource
            && !temporary
    });
    let found = stable.and_then(address).zip(index);
    unsafe { FreeMibTable(table.cast()) };
    Some(found.unwrap_or((chosen, index.unwrap_or(0))))
}

#[cfg(windows)]
pub fn send(socket: &UdpSocket, to: SocketAddrV6, datagram: &[u8], from: Option<(Ipv6Addr, u32)>) {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{
        AF_INET6, CMSGHDR, IN6_ADDR, IN6_ADDR_0, IN6_PKTINFO, IPPROTO_IPV6, IPV6_PKTINFO,
        SOCKADDR_IN6, SOCKADDR_IN6_0, WSABUF, WSAMSG, WSASendMsg,
    };
    #[repr(C)]
    struct Control {
        header: CMSGHDR,
        info: IN6_PKTINFO,
    }
    let Some((source, index)) = from.filter(|(_, index)| *index != 0) else {
        let _ = socket.send_to(datagram, to);
        return;
    };
    let mut control = Control {
        header: CMSGHDR {
            cmsg_len: size_of::<CMSGHDR>() + size_of::<IN6_PKTINFO>(),
            cmsg_level: IPPROTO_IPV6,
            cmsg_type: IPV6_PKTINFO,
        },
        info: IN6_PKTINFO {
            ipi6_addr: IN6_ADDR {
                u: IN6_ADDR_0 {
                    Byte: source.octets(),
                },
            },
            ipi6_ifindex: index,
        },
    };
    let mut target = SOCKADDR_IN6 {
        sin6_family: AF_INET6,
        sin6_port: to.port().to_be(),
        sin6_flowinfo: to.flowinfo(),
        sin6_addr: IN6_ADDR {
            u: IN6_ADDR_0 {
                Byte: to.ip().octets(),
            },
        },
        Anonymous: SOCKADDR_IN6_0 {
            sin6_scope_id: to.scope_id(),
        },
    };
    let mut buffer = WSABUF {
        len: datagram.len() as u32,
        buf: datagram.as_ptr().cast_mut(),
    };
    let message = WSAMSG {
        name: (&raw mut target).cast(),
        namelen: size_of::<SOCKADDR_IN6>() as i32,
        lpBuffers: &raw mut buffer,
        dwBufferCount: 1,
        Control: WSABUF {
            len: size_of::<Control>() as u32,
            buf: (&raw mut control).cast(),
        },
        dwFlags: 0,
    };
    let mut sent = 0;
    let raw = socket.as_raw_socket() as usize;
    let failed = unsafe { WSASendMsg(raw, &message, 0, &mut sent, std::ptr::null_mut(), None) };
    if failed != 0 {
        let _ = socket.send_to(datagram, to);
    }
}
