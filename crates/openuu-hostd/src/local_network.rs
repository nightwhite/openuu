//! The first time a program reaches for the local network, macOS asks the person at the Mac whether
//! it may, and may refuse that attempt before they answer. Left to the first direct connection, the
//! question appears when whoever wants to connect is somewhere else.
//!
//! There is no call that asks it and none that reads the answer (Apple TN3179). Pointing a UDP
//! socket at an address on the local network raises it and sends nothing.

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6, UdpSocket};

use webrtc::util::ifaces::{Interface, NextHop, ifaces};

/// The discard port, should anything be sent after all.
const PORT: u16 = 9;

/// Raises the question if it is still open. Does nothing where no one guards the local network.
pub fn ask() {
    if cfg!(target_os = "macos") {
        // On a thread of its own: nothing should wait for this, least of all the service starting.
        std::thread::spawn(|| point_at(&targets(&ifaces().unwrap_or_default(), rand::random)));
    }
}

/// Addresses on the attached networks that nothing is expected to answer at. Link-local IPv6 is
/// what Apple's example uses, on any interface: where that is no local network, nothing happens.
/// The IPv4 ones cover a Mac with IPv6 turned off.
fn targets(interfaces: &[Interface], mut random: impl FnMut() -> u64) -> Vec<SocketAddr> {
    let mut targets = Vec::new();
    for interface in interfaces {
        match (interface.addr, interface.mask, &interface.hop) {
            (Some(SocketAddr::V6(own)), _, _) if own.ip().is_unicast_link_local() => {
                // Two, as Apple's example does. The first half and the zone say which link.
                for _ in 0..2 {
                    let mut octets = own.ip().octets();
                    octets[8..].copy_from_slice(&random().to_be_bytes());
                    let neighbour = Ipv6Addr::from(octets);
                    targets.push(SocketAddrV6::new(neighbour, PORT, 0, own.scope_id()).into());
                }
            }
            // Only a broadcast network is a local one: a tunnel is point to point.
            (
                Some(SocketAddr::V4(own)),
                Some(SocketAddr::V4(mask)),
                Some(NextHop::Broadcast(_)),
            ) => {
                let (own, mask) = (u32::from(*own.ip()), u32::from(*mask.ip()));
                // Without the first number, which names the network, and the last, its broadcast.
                let hosts = (!mask).saturating_sub(1);
                if hosts < 2 {
                    continue;
                }
                let mut host = (random() % u64::from(hosts)) as u32 + 1;
                if host == own & !mask {
                    host = host % hosts + 1;
                }
                let neighbour = Ipv4Addr::from((own & mask) | host);
                targets.push(SocketAddrV4::new(neighbour, PORT).into());
            }
            _ => {}
        }
    }
    targets
}

/// Points a socket at each address, which sends nothing. Returns how many took it; one that did not
/// is nothing anyone can act on here.
fn point_at(targets: &[SocketAddr]) -> usize {
    targets
        .iter()
        .filter(|target| {
            let any: SocketAddr = match target {
                SocketAddr::V4(_) => (Ipv4Addr::UNSPECIFIED, 0).into(),
                SocketAddr::V6(_) => (Ipv6Addr::UNSPECIFIED, 0).into(),
            };
            UdpSocket::bind(any).is_ok_and(|socket| socket.connect(target).is_ok())
        })
        .count()
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6, UdpSocket};

    use webrtc::util::ifaces::{Interface, Kind, NextHop};

    use super::{point_at, targets};

    fn v4(a: u8, b: u8, c: u8, d: u8) -> SocketAddr {
        SocketAddrV4::new(Ipv4Addr::new(a, b, c, d), 0).into()
    }

    fn interface(addr: SocketAddr, mask: Option<SocketAddr>, hop: Option<NextHop>) -> Interface {
        Interface {
            name: "en0".into(),
            kind: if addr.is_ipv4() {
                Kind::Ipv4
            } else {
                Kind::Ipv6
            },
            addr: Some(addr),
            mask,
            hop,
        }
    }

    fn broadcast_network(last: u8, mask: (u8, u8)) -> Interface {
        interface(
            v4(192, 168, 1, last),
            Some(v4(255, 255, mask.0, mask.1)),
            Some(NextHop::Broadcast(v4(192, 168, 1, 255))),
        )
    }

    #[test]
    fn a_broadcast_network_gets_one_other_host_of_its_own_range() {
        // Every possible draw stays between the first and the last address and off this Mac.
        for draw in 0..600 {
            let found = targets(&[broadcast_network(20, (255, 0))], || draw);
            let [SocketAddr::V4(target)] = found[..] else {
                panic!("expected one IPv4 target, got {found:?}");
            };
            assert_eq!(target.port(), 9);
            assert_eq!(target.ip().octets()[..3], [192, 168, 1]);
            assert!(![0, 20, 255].contains(&target.ip().octets()[3]), "{target}");
        }
    }

    #[test]
    fn a_network_without_another_host_gets_none() {
        for mask in [(255, 254), (255, 255)] {
            assert_eq!(targets(&[broadcast_network(20, mask)], || 7), []);
        }
    }

    #[test]
    fn point_to_point_loopback_and_far_addresses_are_left_alone() {
        let tunnel = interface(
            v4(100, 64, 0, 1),
            Some(v4(255, 255, 255, 255)),
            Some(NextHop::Destination(v4(100, 64, 0, 1))),
        );
        let loopback = interface(v4(127, 0, 0, 1), Some(v4(255, 0, 0, 0)), None);
        let global = interface(
            SocketAddr::new(IpAddr::V6("2001:db8::1".parse().unwrap()), 0),
            None,
            None,
        );
        assert_eq!(targets(&[tunnel, loopback, global], || 7), []);
    }

    #[test]
    fn a_link_local_address_gets_two_neighbours_on_the_same_link() {
        // macOS may carry the interface number inside the address as well as beside it.
        let own = Ipv6Addr::new(0xfe80, 4, 0, 0, 0x1234, 0x5678, 0x9abc, 0xdef0);
        let mut draws = [0x1111_2222_3333_4444, 0x5555_6666_7777_8888].into_iter();
        let found = targets(
            &[interface(
                SocketAddrV6::new(own, 0, 0, 4).into(),
                None,
                None,
            )],
            move || draws.next().unwrap(),
        );
        let neighbour = |ip| SocketAddr::V6(SocketAddrV6::new(ip, 9, 0, 4));
        assert_eq!(
            found,
            [
                neighbour(Ipv6Addr::new(
                    0xfe80, 4, 0, 0, 0x1111, 0x2222, 0x3333, 0x4444
                )),
                neighbour(Ipv6Addr::new(
                    0xfe80, 4, 0, 0, 0x5555, 0x6666, 0x7777, 0x8888
                )),
            ]
        );
    }

    #[test]
    fn a_socket_of_the_right_family_is_pointed_at_each_address() {
        let mut loopback = vec![SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 9)];
        // Some Linux machines have IPv6 turned off altogether.
        if UdpSocket::bind((Ipv6Addr::LOCALHOST, 0)).is_ok() {
            loopback.push(SocketAddr::new(Ipv6Addr::LOCALHOST.into(), 9));
        }
        assert_eq!(point_at(&loopback), loopback.len());
    }
}
