//! Packet size budgets for direct and relayed WireGuard datagrams.
//!
//! The Sealos investigation measured a 1452-byte UDP payload ceiling along
//! one relay path. With boringtun 0.7.1 a transport-data datagram contains
//! the inner packet plus 32 bytes, without additional padding. This supports
//! a 1420-byte WireGuard inner MTU on that path without relay framing.
//!
//! The relay protocol adds a 20-byte destination header: a 1420-byte inner
//! packet would therefore produce a 1472-byte UDP payload. The largest one
//! guaranteed to fit this measured ceiling is 1400 bytes. Other network paths
//! may have a lower PMTU; this budget is not a universal guarantee.
//!
//! Assuming the same outer IP MTU for IPv6, its 20-byte larger header leaves
//! 1380 bytes for relayed inner packets. IPv6 was not measured in the Sealos
//! investigation, so this is a conservative assumption, not a verification.
//!
//! A future TUN adapter should choose the smallest path budget it may use.
//! IPv4 packets with DF and IPv6 packets exceeding a path MTU require an ICMP
//! error from that adapter; this library does not fragment or generate ICMP.
//! Oversized input currently produces no send action, including when a path
//! changes while a packet is queued. Callers must configure the TUN MTU or
//! implement their own error handling.

pub const OUTER_PAYLOAD_BUDGET: usize = 1452;
pub const WG_ENCAP_OVERHEAD: usize = 32;
pub const RELAY_FRAME_OVERHEAD: usize = crate::frame::FRAME_HEADER_LEN;

/// Requested default WireGuard inner MTU, before relay framing.
pub const DEFAULT_WG_MTU: usize = 1420;
pub const INNER_MTU_DIRECT: usize = DEFAULT_WG_MTU;
pub const INNER_MTU_RELAY: usize = OUTER_PAYLOAD_BUDGET - WG_ENCAP_OVERHEAD - RELAY_FRAME_OVERHEAD;
/// Recommended TUN MTU while relay fallback is available.
pub const VIRTUAL_INTERFACE_MTU: usize = INNER_MTU_RELAY;
/// Recommended TUN MTU when an IPv6 outer relay endpoint can be used.
pub const VIRTUAL_INTERFACE_MTU_IPV6: usize = INNER_MTU_RELAY - 20;

pub fn outer_payload_budget(endpoint: std::net::SocketAddr) -> usize {
    OUTER_PAYLOAD_BUDGET - if endpoint.is_ipv6() { 20 } else { 0 }
}

pub fn inner_budget(endpoint: std::net::SocketAddr, relay_path: bool) -> usize {
    outer_payload_budget(endpoint)
        - WG_ENCAP_OVERHEAD
        - if relay_path { RELAY_FRAME_OVERHEAD } else { 0 }
}

pub fn fits_inner_budget(len: usize, relay_path: bool) -> bool {
    len <= if relay_path {
        INNER_MTU_RELAY
    } else {
        INNER_MTU_DIRECT
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_budgets_include_wireguard_and_relay_overhead() {
        assert_eq!(DEFAULT_WG_MTU, 1420);
        assert_eq!(INNER_MTU_RELAY, 1400);
        assert_eq!(INNER_MTU_DIRECT + WG_ENCAP_OVERHEAD, OUTER_PAYLOAD_BUDGET);
        assert_eq!(
            INNER_MTU_RELAY + WG_ENCAP_OVERHEAD + RELAY_FRAME_OVERHEAD,
            OUTER_PAYLOAD_BUDGET
        );
        assert!(fits_inner_budget(1400, true));
        assert!(!fits_inner_budget(1401, true));
        assert!(fits_inner_budget(1420, false));
        assert!(!fits_inner_budget(1421, false));
        let v6 = "[2001:db8::1]:41820".parse().unwrap();
        assert_eq!(outer_payload_budget(v6), 1432);
        assert_eq!(inner_budget(v6, false), 1400);
        assert_eq!(inner_budget(v6, true), 1380);
    }
}
