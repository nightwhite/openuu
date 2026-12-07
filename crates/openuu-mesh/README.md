# openuu-mesh

A library for an IPv4 WireGuard mesh in `100.64.0.0/10`. The caller supplies
verified device identities, forwards UDP actions, delivers decrypted packets,
and drives session timers. TUN integration and a directory implementation are
outside this crate.

- `keys`: libsodium-compatible Ed25519-to-X25519 conversion.
- `session`, `routing`, `node`: per-peer boringtun sessions, routes, and packet
  processing. Paths start on a relay and can be changed manually.
- `frame`, `relay`: ciphertext-only relay framing and forwarding core.
- `directory`, `transport`: integration interfaces.
- `mtu`: path size limits and future TUN requirements.

The requested WireGuard MTU is 1420. The Sealos measurement allows a UDP
payload of 1452 bytes: 1420 inner bytes plus 32 WireGuard bytes. The current
20-byte relay header leaves only 1400 bytes for an inner packet on that path.
With an IPv6 outer endpoint, the assumed budget is 1380; that IPv6 path was not
measured. A future TUN adapter must use the smallest applicable limit. Smaller
network PMTUs may require a lower value. Fragmentation and ICMP errors are not
implemented here.

A relay cannot authenticate endpoint ownership by itself. Production use
requires an authenticated registration protocol, endpoint binding,
authorization, and revocation propagation supplied by the caller. The
in-memory relay used in tests is not a deployable production service.

```bash
cargo test -p openuu-mesh --all-features
```
