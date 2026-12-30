//! A UDP port mapped on the router. On macOS the system asks for it: `DNSServiceNATPortMappingCreate`
//! (dns_sd.h, in libSystem) speaks PCP, NAT-PMP and UPnP, and renews and removes the mapping by itself
//! for as long as the service reference it returns lives. Elsewhere there is no such service here, so
//! [`request`] answers `None` at once.

#[cfg(target_os = "macos")]
use std::net::Ipv4Addr;
#[cfg(not(target_os = "macos"))]
use std::net::SocketAddr;
use std::net::SocketAddrV4;
#[cfg(target_os = "macos")]
use std::time::Duration;

/// How long the system may take to give its first reply before the request is given up.
#[cfg(target_os = "macos")]
const FIRST_REPLY_LIMIT: Duration = Duration::from_secs(3);

/// `kDNSServiceErr_NoError`.
#[cfg(target_os = "macos")]
const NO_ERROR: i32 = 0;

/// Whether `external` can be reached from outside: not zero, not private (RFC 1918), not shared
/// (RFC 6598, carrier-grade NAT), not loopback or link-local.
#[cfg(target_os = "macos")]
fn is_reachable(external: Ipv4Addr) -> bool {
    let [a, b, ..] = external.octets();
    let shared = a == 100 && b & 0xC0 == 64;
    !(external.is_unspecified()
        || external.is_private()
        || external.is_loopback()
        || external.is_link_local()
        || shared)
}

/// The address a reply maps the port to, or `None` when there is none to use. An error reply has no
/// mapping, `kDNSServiceErr_DoubleNAT` included. The address and the port of a reply are in network
/// byte order.
#[cfg(target_os = "macos")]
fn mapped_address(
    error_code: i32,
    external_address: u32,
    external_port: u16,
) -> Option<SocketAddrV4> {
    if error_code != NO_ERROR {
        return None;
    }
    let external = Ipv4Addr::from(u32::from_be(external_address));
    let port = u16::from_be(external_port);
    (port != 0 && is_reachable(external)).then(|| SocketAddrV4::new(external, port))
}

#[cfg(target_os = "macos")]
pub(crate) use system::{request, Mapping};

/// A UDP port mapped on the router. The mapping ends when this value is dropped.
#[cfg(not(target_os = "macos"))]
pub(crate) enum Mapping {}

#[cfg(not(target_os = "macos"))]
impl Mapping {
    /// The address other hosts reach the port at.
    pub(crate) fn external(&self) -> SocketAddrV4 {
        match *self {}
    }
}

/// Asks the system to map the UDP port of the IPv4 socket address `local` with the same external
/// port. `None` when `local` is not IPv4, when no interface has its address, when there is no
/// answer within three seconds, or when the answer gives no address other hosts can reach.
#[cfg(not(target_os = "macos"))]
pub(crate) async fn request(_local: SocketAddr) -> Option<Mapping> {
    None
}

#[cfg(target_os = "macos")]
mod system {
    use std::ffi::{c_int, c_void};
    use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
    use std::os::fd::{AsRawFd, RawFd};
    use std::ptr;
    use std::sync::Mutex;

    use tokio::io::unix::AsyncFd;
    use tokio::time::timeout;

    use super::{mapped_address, FIRST_REPLY_LIMIT, NO_ERROR};

    /// `kDNSServiceProtocol_UDP`.
    const PROTOCOL_UDP: u32 = 0x10;

    type ServiceRef = *mut c_void;

    type NatPortMappingReply = unsafe extern "C" fn(
        service: ServiceRef,
        flags: u32,
        interface_index: u32,
        error_code: i32,
        external_address: u32,
        protocol: u32,
        internal_port: u16,
        external_port: u16,
        ttl: u32,
        context: *mut c_void,
    );

    // The C names of dns_sd.h.
    #[allow(non_snake_case)]
    extern "C" {
        fn DNSServiceNATPortMappingCreate(
            service: *mut ServiceRef,
            flags: u32,
            interface_index: u32,
            protocol: u32,
            internal_port: u16,
            external_port: u16,
            ttl: u32,
            callback: NatPortMappingReply,
            context: *mut c_void,
        ) -> i32;
        fn DNSServiceRefSockFD(service: ServiceRef) -> c_int;
        fn DNSServiceProcessResult(service: ServiceRef) -> i32;
        fn DNSServiceRefDeallocate(service: ServiceRef);
    }

    #[derive(Clone, Copy)]
    struct Reply {
        error_code: i32,
        external_address: u32,
        external_port: u16,
    }

    /// Where the callback leaves the first reply. The callback runs on this thread, inside
    /// `DNSServiceProcessResult`.
    #[derive(Default)]
    struct Slot(Mutex<Option<Reply>>);

    unsafe extern "C" fn on_reply(
        _service: ServiceRef,
        _flags: u32,
        _interface_index: u32,
        error_code: i32,
        external_address: u32,
        _protocol: u32,
        _internal_port: u16,
        external_port: u16,
        _ttl: u32,
        context: *mut c_void,
    ) {
        // SAFETY: `context` is the `Slot` that `request` passed, and it lives as long as the service.
        let slot = unsafe { &*(context as *const Slot) };
        if let Ok(mut first) = slot.0.lock() {
            first.get_or_insert(Reply {
                error_code,
                external_address,
                external_port,
            });
        }
    }

    /// A service reference, deallocated when dropped, which ends the mapping. It is kept as an
    /// integer so that the futures holding it can be sent between threads.
    struct Service(usize);

    impl Drop for Service {
        fn drop(&mut self) {
            // SAFETY: the reference came from DNSServiceNATPortMappingCreate and is dropped once.
            unsafe { DNSServiceRefDeallocate(self.0 as ServiceRef) }
        }
    }

    struct Fd(RawFd);

    impl AsRawFd for Fd {
        fn as_raw_fd(&self) -> RawFd {
            self.0
        }
    }

    /// A UDP port mapped on the router. The mapping ends when this value is dropped.
    pub(crate) struct Mapping {
        external: SocketAddrV4,
        // Dropped in this order: the descriptor before the service that owns it.
        _fd: AsyncFd<Fd>,
        _service: Service,
        _slot: Box<Slot>,
    }

    impl Mapping {
        /// The address other hosts reach the port at.
        pub(crate) fn external(&self) -> SocketAddrV4 {
            self.external
        }
    }

    /// Asks the system to map the UDP port of the IPv4 socket address `local` with the same external
    /// port. `None` when `local` is not IPv4, when no interface has its address, when there is no
    /// answer within three seconds, or when the answer gives no address other hosts can reach.
    pub(crate) async fn request(local: SocketAddr) -> Option<Mapping> {
        let SocketAddr::V4(local) = local else {
            return None;
        };
        let interface_index = interface_index(*local.ip())?;
        // Boxed, and declared before the service: it stays in place and outlives it.
        let slot = Box::new(Slot::default());
        let service = start(&slot, interface_index, local.port())?;
        // SAFETY: the service owns the descriptor, and `fd` is dropped before the service.
        let fd =
            unsafe { AsyncFd::register(Fd(DNSServiceRefSockFD(service.0 as ServiceRef))) }.ok()?;
        let reply = timeout(FIRST_REPLY_LIMIT, first_reply(&fd, &service, &slot))
            .await
            .ok()??;
        let external = mapped_address(
            reply.error_code,
            reply.external_address,
            reply.external_port,
        )?;
        Some(Mapping {
            external,
            _fd: fd,
            _service: service,
            _slot: slot,
        })
    }

    /// Hands the request to the system. The callback writes to `slot`, which has to stay in place for
    /// as long as the service lives.
    fn start(slot: &Slot, interface_index: u32, port: u16) -> Option<Service> {
        let mut service: ServiceRef = ptr::null_mut();
        // SAFETY: `service` is written before the call returns, and the caller keeps `slot`.
        let status = unsafe {
            DNSServiceNATPortMappingCreate(
                &mut service,
                0,
                interface_index,
                PROTOCOL_UDP,
                port.to_be(),
                port.to_be(),
                0,
                on_reply,
                slot as *const Slot as *mut c_void,
            )
        };
        (status == NO_ERROR && !service.is_null()).then(|| Service(service as usize))
    }

    /// Waits until the system has a reply. The descriptor becomes readable when one is there, and
    /// `DNSServiceProcessResult` reads it and runs the callback.
    async fn first_reply(fd: &AsyncFd<Fd>, service: &Service, slot: &Slot) -> Option<Reply> {
        loop {
            let mut ready = fd.readable().await.ok()?;
            // SAFETY: `service` is alive for the whole call.
            let status = unsafe { DNSServiceProcessResult(service.0 as ServiceRef) };
            ready.clear_ready();
            if status != NO_ERROR {
                return None;
            }
            let first = *slot.0.lock().ok()?;
            if first.is_some() {
                return first;
            }
        }
    }

    /// The index of the interface that has `ip`, as dns_sd takes it.
    pub(super) fn interface_index(ip: Ipv4Addr) -> Option<u32> {
        let mut list: *mut libc::ifaddrs = ptr::null_mut();
        // SAFETY: getifaddrs allocates the list, which is freed below.
        if unsafe { libc::getifaddrs(&mut list) } != 0 {
            return None;
        }
        let mut found = None;
        let mut entry = list;
        while !entry.is_null() {
            // SAFETY: the entries form a list that stays allocated until freeifaddrs.
            let ifa = unsafe { &*entry };
            if !ifa.ifa_addr.is_null()
                && i32::from(unsafe { (*ifa.ifa_addr).sa_family }) == libc::AF_INET
            {
                // SAFETY: the family says this address is a sockaddr_in.
                let sin = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
                if Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr)) == ip {
                    // SAFETY: ifa_name is a NUL-terminated name from the list.
                    found = Some(unsafe { libc::if_nametoindex(ifa.ifa_name) });
                    break;
                }
            }
            entry = ifa.ifa_next;
        }
        // SAFETY: the list came from getifaddrs and is freed exactly once.
        unsafe { libc::freeifaddrs(list) };
        found.filter(|index| *index != 0)
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use std::net::SocketAddr;

    use super::*;

    /// An IPv4 address as the system gives it in a reply: the bytes in network order.
    fn wire(addr: Ipv4Addr) -> u32 {
        u32::from_ne_bytes(addr.octets())
    }

    #[test]
    fn a_reply_without_error_gives_the_mapped_address() {
        let external = Ipv4Addr::new(198, 51, 100, 7);
        assert_eq!(
            mapped_address(NO_ERROR, wire(external), 5000u16.to_be()),
            Some(SocketAddrV4::new(external, 5000))
        );
    }

    #[test]
    fn an_error_reply_gives_no_address_double_nat_included() {
        let external = Ipv4Addr::new(198, 51, 100, 7);
        let double_nat = -65558;
        let bad_param = -65540;
        assert_eq!(
            mapped_address(double_nat, wire(external), 5000u16.to_be()),
            None
        );
        assert_eq!(
            mapped_address(bad_param, wire(external), 5000u16.to_be()),
            None
        );
    }

    #[test]
    fn a_private_shared_or_zero_external_address_gives_none() {
        for external in [
            Ipv4Addr::UNSPECIFIED,
            Ipv4Addr::new(10, 0, 0, 1),
            Ipv4Addr::new(172, 16, 5, 4),
            Ipv4Addr::new(192, 168, 1, 1),
            Ipv4Addr::new(100, 64, 0, 1),
            Ipv4Addr::new(127, 0, 0, 1),
        ] {
            assert_eq!(
                mapped_address(NO_ERROR, wire(external), 5000u16.to_be()),
                None,
                "{external}"
            );
        }
    }

    #[test]
    fn a_zero_port_gives_none() {
        assert_eq!(
            mapped_address(NO_ERROR, wire(Ipv4Addr::new(198, 51, 100, 7)), 0),
            None
        );
    }

    #[tokio::test]
    async fn an_ipv6_local_address_gives_none_at_once() {
        assert!(request("[::1]:5000".parse().unwrap()).await.is_none());
    }

    #[test]
    fn the_interface_of_the_loopback_address_is_found() {
        assert!(system::interface_index(Ipv4Addr::LOCALHOST).is_some());
    }

    /// Asks the router for a mapping of a UDP socket bound by this test, and removes it at the end.
    /// Run it with `cargo test -- --ignored`: it talks to the router of this machine.
    #[tokio::test]
    #[ignore = "asks the router of this machine for a port mapping"]
    async fn a_mapping_for_a_socket_bound_by_this_test_is_made_and_removed() {
        let probe = tokio::net::UdpSocket::bind("0.0.0.0:0").await.unwrap();
        probe.connect("192.0.2.1:9").await.unwrap();
        let ip = probe.local_addr().unwrap().ip();
        let socket = tokio::net::UdpSocket::bind(SocketAddr::new(ip, 0))
            .await
            .unwrap();
        let started = tokio::time::Instant::now();
        if let Some(mapping) = request(socket.local_addr().unwrap()).await {
            assert_ne!(mapping.external().port(), 0);
            drop(mapping);
        }
        assert!(started.elapsed() < FIRST_REPLY_LIMIT + Duration::from_secs(1));
    }
}
