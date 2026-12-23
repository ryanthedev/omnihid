//! Interface discovery and per-interface UDP sockets shared by both ends.
use crate::{
    audio::{backend::Clock, hal::MachClock},
    proto::handshake::{CandidateAddr, Class},
};
use socket2::{Domain, Protocol, Socket, Type};
use std::{
    collections::BTreeSet,
    ffi::CStr,
    io::{self, Read, Write},
    net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket},
    num::NonZeroU32,
    os::{
        fd::{AsRawFd, RawFd},
        unix::net::UnixStream,
    },
    sync::Arc,
    time::Duration,
};

/// `<sys/socket.h>` values that the libc crate does not define.
const SO_NET_SERVICE_TYPE: libc::c_int = 0x1116;
const NET_SERVICE_TYPE_VO: libc::c_int = 4;

/// Monotonic microseconds, never zero in practice because the epoch is boot.
pub fn now_us() -> u64 {
    MachClock::new().now_ns() / 1000
}
pub fn now_ms() -> u64 {
    now_us() / 1000
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Interface {
    pub index: u32,
    pub ip: Ipv4Addr,
    pub prefix_len: u8,
    pub class: Class,
}
impl Interface {
    /// Whether `ip` is on this interface's subnet.
    pub fn contains(&self, ip: Ipv4Addr) -> bool {
        let mask = u32::MAX
            .checked_shl(32 - u32::from(self.prefix_len.min(32)))
            .unwrap_or(0);
        (u32::from(ip) ^ u32::from(self.ip)) & mask == 0
    }
}
/// Lists usable interfaces given the configured overlay addresses.
pub type Discover = Arc<dyn Fn(&[Ipv4Addr]) -> io::Result<Vec<Interface>> + Send + Sync>;

/// Physical LAN interfaces, and those that hold a configured overlay address. Any other
/// tunnel, such as a corporate VPN, is never used.
fn classify(name: &str, flags: libc::c_int, ip: Ipv4Addr, overlay: &[Ipv4Addr]) -> Option<Class> {
    let has = |bit| flags & bit != 0;
    if !has(libc::IFF_UP)
        || !has(libc::IFF_RUNNING)
        || has(libc::IFF_LOOPBACK)
        || ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
    {
        None
    } else if overlay.contains(&ip) {
        Some(Class::Overlay)
    } else if has(libc::IFF_BROADCAST)
        && !has(libc::IFF_POINTOPOINT)
        && !ip.is_link_local()
        && (name.starts_with("en") || name == "bridge0")
    {
        Some(Class::Lan)
    } else {
        None
    }
}
/// # Safety
/// `address` must be null or point to a socket address valid for its family.
unsafe fn ipv4(address: *const libc::sockaddr) -> Option<Ipv4Addr> {
    // SAFETY: guaranteed by the caller. `AF_INET` addresses are `sockaddr_in`; the
    // unaligned read tolerates any placement inside the kernel's list.
    unsafe {
        if address.is_null() || libc::c_int::from((*address).sa_family) != libc::AF_INET {
            return None;
        }
        let v4 = address.cast::<libc::sockaddr_in>().read_unaligned();
        Some(Ipv4Addr::from(u32::from_be(v4.sin_addr.s_addr)))
    }
}
/// The current interfaces according to `getifaddrs`.
pub fn discover(overlay: &[Ipv4Addr]) -> io::Result<Vec<Interface>> {
    let mut list = std::ptr::null_mut();
    // SAFETY: `list` is a valid out-pointer.
    if unsafe { libc::getifaddrs(&raw mut list) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let mut found = Vec::new();
    let mut next = list;
    // SAFETY: `next` walks the list the kernel returned, which stays allocated until
    // `freeifaddrs`. Names are NUL-terminated strings within it.
    while let Some(entry) = unsafe { next.as_ref() } {
        next = entry.ifa_next;
        // SAFETY: as above; these are null or valid addresses.
        let Some(ip) = (unsafe { ipv4(entry.ifa_addr) }) else {
            continue;
        };
        // The kernel may leave the netmask's family unset, so only trust `AF_INET` ones.
        // SAFETY: as above.
        let prefix_len =
            unsafe { ipv4(entry.ifa_netmask) }.map_or(32, |m| m.to_bits().count_ones());
        // SAFETY: as above.
        let name = unsafe { CStr::from_ptr(entry.ifa_name) };
        let flags = libc::c_int::from_ne_bytes(entry.ifa_flags.to_ne_bytes());
        let Some(class) = classify(&name.to_string_lossy(), flags, ip, overlay) else {
            continue;
        };
        // SAFETY: `name` is NUL-terminated.
        let index = unsafe { libc::if_nametoindex(name.as_ptr()) };
        let interface = Interface {
            index,
            ip,
            prefix_len: u8::try_from(prefix_len).unwrap_or(32),
            class,
        };
        let binding = [(index, IpAddr::V4(ip))];
        let candidate = interface.candidate(1);
        if candidate.allowed(&binding, &binding) {
            found.push(interface);
        }
    }
    // SAFETY: `list` came from `getifaddrs` and is freed once.
    unsafe { libc::freeifaddrs(list) };
    Ok(found)
}
impl Interface {
    fn candidate(&self, port: u16) -> CandidateAddr {
        CandidateAddr {
            ip: self.ip.into(),
            prefix_len: self.prefix_len,
            port,
            if_index: self.index,
            class: self.class,
        }
    }
}

/// The local address the kernel would use to reach `peer`. Sends nothing.
pub fn source_for(peer: Ipv4Addr) -> io::Result<Ipv4Addr> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    socket.connect((peer, 9))?;
    match socket.local_addr()? {
        SocketAddr::V4(a) => Ok(*a.ip()),
        SocketAddr::V6(_) => Err(io::Error::other("unexpected IPv6 source")),
    }
}

pub struct Endpoint {
    pub interface: Interface,
    pub socket: UdpSocket,
    port: u16,
}
impl Endpoint {
    pub fn bind(interface: Interface) -> io::Result<Self> {
        let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
        socket.set_nonblocking(true)?;
        let index = NonZeroU32::new(interface.index)
            .ok_or_else(|| io::Error::other("interface has no index"))?;
        socket.bind_device_by_index_v4(Some(index))?;
        let service = NET_SERVICE_TYPE_VO;
        // SAFETY: passes a live `c_int` with its exact size.
        let status = unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                SO_NET_SERVICE_TYPE,
                (&raw const service).cast(),
                size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        if status != 0 {
            return Err(io::Error::last_os_error());
        }
        socket.bind(&SocketAddrV4::new(interface.ip, 0).into())?;
        let socket = UdpSocket::from(socket);
        let port = socket.local_addr()?.port();
        Ok(Self {
            interface,
            socket,
            port,
        })
    }
    pub fn candidate(&self) -> CandidateAddr {
        self.interface.candidate(self.port)
    }
}
pub fn candidates(endpoints: &[Endpoint]) -> Vec<CandidateAddr> {
    endpoints.iter().map(Endpoint::candidate).collect()
}
/// Match sockets to the current interfaces, keeping those that did not change. Returns
/// whether the set changed. An interface that cannot be bound is retried next time.
pub fn refresh(
    endpoints: &mut Vec<Endpoint>,
    discover: &Discover,
    overlay: &[Ipv4Addr],
) -> io::Result<bool> {
    let wanted = discover(overlay)?;
    let before = endpoints.len();
    endpoints.retain(|e| wanted.contains(&e.interface));
    let mut changed = endpoints.len() != before;
    for interface in wanted {
        if !endpoints.iter().any(|e| e.interface == interface)
            && let Ok(endpoint) = Endpoint::bind(interface)
        {
            endpoints.push(endpoint);
            changed = true;
        }
    }
    Ok(changed)
}

/// Wakes a thread blocked in [`wait`] without ever blocking the caller.
pub struct Waker(UnixStream);
pub struct Wakeup(UnixStream);
pub fn waker() -> io::Result<(Waker, Wakeup)> {
    let (a, b) = UnixStream::pair()?;
    a.set_nonblocking(true)?;
    b.set_nonblocking(true)?;
    Ok((Waker(a), Wakeup(b)))
}
impl Waker {
    pub fn wake(&self) {
        // A full pipe already guarantees a wake-up, and a closed one has no sleeper.
        let _ = (&self.0).write(&[1]);
    }
}
impl Wakeup {
    fn clear(&self) {
        let mut buffer = [0; 64];
        while matches!((&self.0).read(&mut buffer), Ok(n) if n == buffer.len()) {}
    }
}
/// Sleep until a datagram, a wake-up or the timeout.
pub fn wait(endpoints: &[Endpoint], wakeup: &Wakeup, timeout: Duration) -> io::Result<()> {
    let poll = |fd: RawFd| libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let mut fds: Vec<_> = endpoints
        .iter()
        .map(|e| poll(e.socket.as_raw_fd()))
        .collect();
    fds.push(poll(wakeup.0.as_raw_fd()));
    let count = libc::nfds_t::try_from(fds.len()).map_err(io::Error::other)?;
    let millis = libc::c_int::try_from(timeout.as_millis()).unwrap_or(libc::c_int::MAX);
    // SAFETY: `fds` holds `count` initialized entries for open descriptors.
    if unsafe { libc::poll(fds.as_mut_ptr(), count, millis) } < 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    wakeup.clear();
    Ok(())
}

/// Configured overlay addresses, IPv4 only.
pub fn overlay_v4<'a>(ips: impl IntoIterator<Item = &'a IpAddr>) -> Vec<Ipv4Addr> {
    let unique: BTreeSet<_> = ips
        .into_iter()
        .filter_map(|ip| match ip {
            IpAddr::V4(ip) => Some(*ip),
            IpAddr::V6(_) => None,
        })
        .collect();
    unique.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ETHER: libc::c_int = libc::IFF_UP | libc::IFF_RUNNING | libc::IFF_BROADCAST;
    const TUNNEL: libc::c_int = libc::IFF_UP | libc::IFF_RUNNING | libc::IFF_POINTOPOINT;

    #[test]
    fn only_lan_and_configured_overlays_are_used() {
        let lan = Ipv4Addr::new(192, 168, 1, 7);
        let vpn = Ipv4Addr::new(10, 213, 0, 2);
        let overlay = Ipv4Addr::new(100, 64, 0, 1);
        let class = |name, flags, ip| classify(name, flags, ip, &[overlay]);
        assert_eq!(class("en0", ETHER, lan), Some(Class::Lan));
        assert_eq!(class("utun3", TUNNEL, overlay), Some(Class::Overlay));
        // A corporate tunnel, even one that claims to broadcast.
        assert_eq!(class("utun0", TUNNEL, vpn), None);
        assert_eq!(class("utun0", ETHER, vpn), None);
        assert_eq!(class("en0", libc::IFF_UP | libc::IFF_BROADCAST, lan), None);
        assert_eq!(class("bridge100", ETHER, lan), None);
        let loopback = libc::IFF_UP | libc::IFF_RUNNING | libc::IFF_LOOPBACK;
        assert_eq!(class("lo0", loopback, Ipv4Addr::LOCALHOST), None);
    }
    #[test]
    fn real_discovery_never_returns_loopback_or_unconfigured_tunnels() {
        for interface in discover(&[]).unwrap() {
            assert_eq!(interface.class, Class::Lan);
            assert!(!interface.ip.is_loopback() && interface.index != 0);
        }
    }
    #[test]
    fn subnets() {
        let interface = |prefix_len| Interface {
            index: 1,
            ip: Ipv4Addr::new(192, 168, 1, 7),
            prefix_len,
            class: Class::Lan,
        };
        assert!(interface(24).contains(Ipv4Addr::new(192, 168, 1, 200)));
        assert!(!interface(24).contains(Ipv4Addr::new(192, 168, 2, 7)));
        assert!(!interface(32).contains(Ipv4Addr::new(192, 168, 1, 8)));
        assert!(interface(0).contains(Ipv4Addr::new(8, 8, 8, 8)));
    }
}
