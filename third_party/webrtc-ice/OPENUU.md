# webrtc-ice 0.14.0, changed for OpenUU

The crates.io release (webrtc-rs/webrtc `a1f8f191`, `ice/`) without its `Cargo.lock`. It replaces the
registry crate through `[patch.crates-io]` in `Cargo.toml`, `crates/openuu-nsh-ext/Cargo.toml` and
`ui/.cargo/config.toml`, so that the host and the Mac controller use it. Every behaviour change below
is in `src/`; the released behaviour is what `cargo test` on the pristine copy shows (98 lib tests pass).

## Changes that only make the crate build here

- `Cargo.toml`: an empty `[workspace]` table. A git worktree has the main checkout's workspace above
  it, which does not list this crate, and cargo then refuses to build it. (The same holds for
  `third_party/webrtc-sctp` in a worktree: its `cargo test --manifest-path` fails for that reason.)
- `Cargo.toml`: the `clap` 3 dev-dependency is removed. Its `0.1.0` resolution needs `os_str_bytes`,
  which is not in the offline cache. Only `examples/ping_pong.rs` used it.
- `examples/ping_pong.rs`: the three flags (`-m/--use-mux`, `--controlling`, `--fullhelp`) are read
  with `std::env::args` instead of clap. Other options are ignored rather than rejected.
- `Cargo.toml`: `socket2` 0.5 (for `IP_TTL`), `libc` 0.2 (for `port_map.rs` and the wire test), and
  `rustls`, `rustls-native-certs` and `tokio-rustls` (for `turns:` over TCP), all in the versions the
  product's lock files hold already. `tokio` with `test-util` for the tests.
- `Cargo.lock` of this crate is not shipped (git-ignored); it is only written by standalone builds.

## Step 2: one socket per usable interface address

- `util::is_usable_interface_ip`: `local_interfaces` skips 198.18.0.0/15 (the TUN proxy's benchmark
  range), IPv4 and IPv6 link-local, and fdfe:dcba:9876::/48 (the TUN's IPv6 prefix). Their candidates
  only cost checks and bind errors.
- `agent_gather::gather_candidates_local`: one UDP socket per usable address. It carries the host
  candidate and the server reflexive questions of that address (`announce_shared_srflx`). A
  server reflexive candidate of a shared socket forms no pairs and reads no socket of its own
  (RFC 8445 6.1.2.4). Before: srflx questions came from 0.0.0.0, one per URL.
- `gather_candidates_srflx`: when the system route to the server leaves from an address that is not
  one of our interface sockets (`needs_own_srflx_socket`, the TUN case), that route also gets its own
  socket bound to any address. Its candidate has `FALLBACK_SRFLX_PRIORITY`, below the shared ones.
  The route is found by connecting a UDP socket, which sends no packet.
- `turn_bind_addr`: the TURN client's socket binds to any address unless the route to the TURN
  server leaves from a usable interface address, which then gets the socket.
- `query_mapped_address`: a server reflexive question is sent again at 0.5, 1 and 2 s intervals
  (RFC 5389 7.2.1) within the 5 s deadline, so the questions are sent at 0, 0.5, 1.5 and 3.5 s. Before,
  a lost question waited out the whole deadline. This also removed a hang in `test_connectivity_lite`
  (see Unverified).
- `recv_loop`: a socket is read from the start. It answers its own STUN answers at once and holds other
  packets (at most 64, oldest dropped) until the agent has the remote credentials, then handles them.
  Before, the reader started with the agent, so an early answer to a question was discarded.
- `recv_loop`: a read that fails is tried again after 20 ms, and only ten in a row are the end of the socket. Before,
  the first was, and the socket stayed deaf. On Windows a datagram socket reads the ICMP answers to what it sent as
  errors, and every opening packet of step 4 draws one from the router it dies at.
- `give_up_socket`: a socket that is gone takes its candidate and pairs with it. If the selected pair was one of them,
  the connection fails at once instead of after 30 s of silence when no other pair is left. While there is one (marked
  peers), it gets 3 s and three round trips to take over, also when no check has gone over it yet: the controlled side then checks its pairs
  as before a selection, and the controlling side chooses. A relay over TCP ends this way when its connection does.
- `send_stun`: what goes over a relay is sent in a task of its own, for at most 4 s. The first packet to a peer waits
  until the TURN server lets that peer in, a round trip and far longer when a datagram is lost, and the checks of all
  other pairs came after it in the same loop. Over TCP a send may be given up like this only because no send writes to
  the stream by itself (`turn_tcp.rs`, step 5).

## Step 3: checks and nomination (both sides)

- `ping_all_candidates`: a pair is no longer failed after 8 checks (1.6 s). The check schedule
  (`check_due`) sends the first check at once, then after 50, 100 and 200 ms, then every 200 ms, and
  every 1 s once 2 s have passed since the first check. `DEFAULT_CHECK_INTERVAL` is 50 ms (was 200 ms)
  so that the schedule runs.
- A generated ufrag of an OpenUU agent ends with `+ou1` (`OPENUU_UFRAG_MARK`; `+` never occurs in the
  generated ones). A remote ufrag with the mark sets `remote_openuu`. What is said of a marked peer below holds
  for no other. The schedule of the checks, the tick while connected and the opening TTL are for every peer.
- Marked controlling peer (`agent_selector`): every first check of a pair is a nomination, and the
  first pair that answers is selected, relayed or not. The unmarked controlling path keeps the waits
  (host 0, srflx 500 ms, prflx 1 s, relay 2 s) and selects once.
- `ATTR_CHOSEN` (0xC0F5, comprehension-optional, only sent to a marked peer) goes with USE-CANDIDATE when the
  controlling side uses the pair or wants to: right after its first selection, when it switches, and with every
  probe of the selected pair. The controlled side then moves to that pair, whichever it uses. Of the nominations
  without it a marked peer's first that works counts and no other, so that both ends are on one pair, and a
  message that got lost is made good by the next probe. Before, the controlled side followed the last
  nomination, the controlling side the first answer, and each judged a pair the other did not use.
- Controlled side of an unmarked peer: a USE-CANDIDATE on a pair that answers selects it, whichever pair was
  selected before (before: only when nothing was selected).
- The silence of the selected pair is counted from the last packet that came over that pair (`heard_at`), not
  from the last one of the remote candidate, which may come over another. A binding indication does not count,
  as nothing proves its sender. The clock is the wall clock on purpose: an `Instant` stands still while a Mac
  sleeps, and the peer has given up on it by then, so that a new session is to be started at once. When the clock
  was set back behind the last packet, the silence is counted from then on, not from when the clock has caught up.
- What is not STUN is taken only from an address that a check with the right credentials has come from
  (`was_checked`). Before, being told of the address was enough, so whoever guessed it could speak to DTLS.
- Marked controlling peer, after selection (`maintain_selected_pair`):
  - the selected pair is probed every 250 ms once it has been silent for 500 ms, or its last answer is 1 s old.
    The answer comes without a check in return;
  - it is lost when it has been silent for 1 s (or 500 ms and two round trips), or when no check was answered for
    3 s, although the peer is heard: the way there is the one that is cut. The best other pair that answered then
    takes over, and all pairs are checked every 200 ms until one does;
  - a better pair takes over: a direct pair replaces a relayed one at once; a direct pair replaces a
    direct one only when its round trip is more than 10 ms and 20 % lower, on two answers in a row
    (`FASTER_ROUNDS`), and not more often than every 2 s (`SWITCH_EVERY`). A pair that was given up for its
    silence has to answer again first;
  - other pairs are checked every 200 ms for 3 s after the selection, then every 3 s for a minute, then every
    15 s, at most 16 at a time: all of them while the selected pair is relayed, the spare and the best relayed
    pair otherwise (`kept_warm`).
- A nomination that no answer follows is sent again after 500 ms, counted from the last nomination of that
  pair. Counted from its last check, the checks of every 200 ms held it back for seconds. Of the pairs that may
  take over, one that left a nomination unanswered comes last.
- A remote candidate that the peer tells of takes the place of the peer-reflexive one that a check from the same
  address had revealed (`replace_remote`), in the pairs as well. Before, both stayed, and the pairs of the second
  could never be answered.
- While connected the agent looks every 100 ms (`PATH_CHECK_INTERVAL`); the released crate, every 200 ms.
- An agent whose keepalive interval is zero sends none of this after the selection, and goes silent as released.
- The stats name one nominated pair, the one in use, on both sides, and `current_round_trip_time` is the round trip
  of the last answered check, on the controlling side at most a second old. Before, every pair ever selected
  stayed nominated and the round trip was always 0, so what is read from the stats, the kind of path and its
  latency, could be that of a pair no longer used, or nothing.
- `CandidatePair` has the new `schedule` (`CheckSchedule`), `is_relayed` and `with_remote`.

## Step 4: the opening TTL (`agent_ttl.rs`, `util::send_on`)

- `OPENING_TTL` = 4. A check from a host socket to a global IPv4 address goes out with it while
  `opening_applies` says so: controlled, until a packet of the peer has arrived from that address, or for 1 s
  after the socket's server reflexive candidate was announced or the remote credentials came, whichever is
  later; controlling, only while that candidate came after the remote credentials and is younger than 100 ms,
  and never before it is known. Answers are always normal. So are triggered checks, because the arrival of the
  request is noted first. Only packets whose integrity was checked count (`note_arrival`).
- Controlled side, the first opening packet: when a remote global IPv4 candidate is known, each host
  socket sends an unauthenticated STUN binding request toward it with TTL 4 (`open_toward`). This
  happens whether the remote candidate or the host socket comes first.
- Controlled side, hold: the server reflexive candidate of a host socket is not announced (neither
  `on_candidate` nor `get_local_candidates`) until an opening packet has left that socket, or 1 s after
  the remote credentials (`holds`, `announce_unheld`). Host, IPv6 and relay candidates are announced at
  once, and so is a server reflexive candidate of the agent's own socket. Hold applies only after the
  remote credentials are set. `contact` lets the held ones go once they are due, also after a pair was selected.
- `util::send_on`: a send on an OS socket with a TTL sets IP_TTL for that one packet and restores it
  (socket2). The set, send and restore happen under one process-wide std lock around a non-blocking
  `try_send_to`; a full send buffer is awaited outside the lock and retried. Every send on a socket whose TTL is
  ever changed, which are the host sockets, goes through it (candidate writes, server questions), so no other
  packet can leave with that TTL. Sockets of the virtual network have no IP TTL and send normally.
- Test helper `gather_and_exchange_candidates` now forwards candidates announced after the exchange,
  as the product does through `on_candidate`. Without it the held server reflexive candidate never
  reached the peer in the tests.

## Step 5: relay pairing and families

- `util::is_global_unicast` and `util::may_pair`: a relayed local candidate is paired only with a
  global unicast remote address (private, shared, loopback, link-local, multicast, benchmark, documentation
  and reserved ranges are refused; IPv6 unique-local and link-local too). Both pairing sites use it.
- A peer-reflexive candidate takes the family of its address (`Udp6` for IPv6; the label was always
  `udp4`). The network type was already `Udp6` for an IPv6 address, because `determine_network_type`
  looks at the address; the label is now the same thing.
- `candidate_relay_test::test_relay_only_connection` was on loopback (`127.0.0.1` TURN, relay and peer).
  Item 7 forbids pairing a relay with a loopback address, so this test was wrong under the change; it now
  runs on the vnet TURN server at a global address with the same assertions. Measured before the change: it
  passes with the filter off and waits forever with the filter on.
- `turn_tcp.rs`: `dial` reaches a TURN server over TCP (`turn:`) or TLS (`turns:`, with the roots the
  system trusts) within 3 s, trying every address of the host, each for at most 1 s while there is another, and
  gives a `Conn` that reads and writes whole frames. A STUN message goes out as it is. ChannelData is padded to four bytes on the wire: the
  TURN client pads its own, so a frame may come padded or not. A task of its own writes the frames, whole and in
  order. A send hands one over, waits at most 250 ms for room among the 64 that wait, and then loses it, as UDP would.
  So a send that is given up leaves no half frame on the stream, and a server that reads nothing holds up neither what
  goes over another pair nor the close. A stream that takes a frame for 30 s, or fails, ends the reading too, although it
  may still bring frames: only a failed read makes the agent give the relay up.
- `gather_candidates_relay`: a `turn:` or `turns:` URL with `transport=tcp` waits 1 s, then dials only
  if no relay candidate exists yet, so a normal session does not hold two allocations. (One whose UDP
  allocation takes longer than that gets both.) The TURN client is given the address the connection reached,
  because the connection answers to no other.

## Step 6: mapped port

- `port_map.rs`: `request` asks macOS for a UDP port on the router (`DNSServiceNATPortMappingCreate`,
  which speaks PCP, NAT-PMP and UPnP), waits at most 3 s for the first reply, and takes only an address
  that is reachable from outside. The system renews the mapping while the `Mapping` lives and removes it
  when that is dropped. On other systems the answer is always `None`.
- `agent_gather::gather_mapped`: for each host socket of a private IPv4 address, a background task asks
  for a mapping of that port, unless the agent has no server to ask for reflexive addresses. The mapped
  address becomes one more server reflexive candidate (related address: that host socket), announced
  through `announce_candidate`.
- `AgentInternal::keep_mapping` holds it until the agent closes. One that comes after that ends at once.

## Closing

- A candidate that comes after `close` is refused (`announce_now`), and the caller closes it. Before, its socket,
  its reader and its TURN allocation stayed for as long as the process.
- `close` also drops the pairs. They hold the sockets, and the system closes a socket when nothing holds it.
- `delete_all_candidates` (a restart, a failure, the close) also clears the held candidates, what is known of the
  sockets, and the router's mappings.

## Patch entries

- `Cargo.toml` (root), `crates/openuu-nsh-ext/Cargo.toml`, `ui/.cargo/config.toml`: `webrtc-ice` points
  at this directory, next to the `webrtc-sctp` entries. `cargo check` of `openuu-hostd` and of nsh-ext
  builds with them.

## Tests

- `agent_socket_test` (15): usable-address filter; own-socket decision; two host sockets with their own
  srflx (vnet, two-homed LAN); a shared srflx forms no pairs; a socket that fails some reads is read on; one that is
  gone gives way to another, or fails the connection at once; what is not STUN counts only from a checked address,
  also when the peer tells of it later; a clock set back does not stop the silence; a check that waits for the relay server holds up no
  other; a way not checked yet takes over on either side when the socket in use is gone, and one that leads nowhere
  keeps the connection up for seconds only, longer where the round trip is long.
- `agent_path_test` (6): relay first, then direct, both sides move within 2 s, and the stats name the new pair
  alone and its round trip; an unmarked controller that
  nominates A then B moves the controlled side; the selected pair dying moves to the spare; relayed
  local pairs reach only global unicast; the peer-reflexive family; the global unicast table.
- `agent_ttl_test` (4): the opening rules as a table; which addresses are global IPv4; a real loopback
  socket with IP_RECVTTL receives TTL 4 for the opening packet, and the socket's TTL is restored (this
  is the wire check); the controlled server reflexive candidate is held until its opening packet leaves.
- `agent_matrix_test::print_connectivity_matrix` (ignored): NAT kinds for both sides over a 10 ms WAN.
  Run with `cargo test --manifest-path third_party/webrtc-ice/Cargo.toml --lib print_connectivity_matrix
  -- --ignored --nocapture`. `direct` is yes when both sides selected a pair with no relayed candidate
  within 3 s of connecting; `direct after` says when. A pair may start on a relay and move later.
  In three runs of three the 13 combinations that can be direct were: 23 to 39 ms, and with a symmetric
  controlling NAT 75 to 238 ms, most of them after a start on the relay at about 100 ms. The other three
  (port-restricted with symmetric, either way round, and symmetric with symmetric) stay on the relay,
  connected after 96 to 167 ms. They need a mapped port (step 6) or IPv6.
- `agent_tcp_relay_test` (2): against the TURN server of the `turn` crate on a loopback TCP port, a relay
  candidate is gathered over TCP, and messages of 1 to 9 bytes cross the relay both ways, over
  indications and over a channel.
- `turn_tcp` (12) and `port_map` (6, and 1 ignored that asks the real router).
- `agent_agree_test` (10): both ends settle on one pair; a dead pair is noticed while the peer is heard on
  another; a loss in one direction, either way, moves both ends to the relay, and they come back once the direct
  path works; every pair is tried again when the selected one is lost; what is kept warm; a told candidate
  replaces the revealed one; a stranger's packets are not remembered; the sockets are let go at the close, also
  those of candidates that come after it. Each failed before the change it is for.
- Lib tests: on Linux 147 pass and 1 is ignored; on macOS those of `port_map` come on top. Two fail on a machine that is
  far too busy: `test_udp_mux`, which counts on no datagram being lost, and the gathering over TCP, whose dial has 3 s.
  `test_udp_mux` needs a machine with IPv6. The 98 released tests all pass. `test_relay_only_connection` moved from
  loopback to vnet (Step 5); the shared helper `gather_and_exchange_candidates` forwards candidates
  announced after the exchange (Step 4).

## Not verified by these tests

- The opening TTL's effect behind a NAT pair is not tested. The vnet has no TTL and no port-changing NAT,
  so the matrix cannot show it, and the NAT double the brief asks for (a port change toward an
  unsolicited sender, and a hop-count TTL) is not built. So the claim that the released code never gets a
  direct path behind such NATs is not tested. Only the wire is: TTL 4 leaves the socket, and the socket
  keeps its TTL (loopback).
- The bound of one round trip after the answer (controlling side) and one and a half (controlled side) is
  not measured.
- `test_connectivity_lite` hung in the released crate in 5 of 18 runs, and in 0 of 10 runs of the changed
  crate after the retransmission. The root cause is not traced. The hypothesis (a reply queued in the vnet
  router is delivered only when another packet is pushed) is not proven.
- The released matrix had 4 of 16 pairs with no result within 60 s; the changed matrix had none. The
  released stall is not traced.
- The matrix ran under a load average of about 160 (other builds on the same machine). The released
  matrix numbers come from an earlier run under a different load. The released crate sets its selected
  pair only when none is set (`agent_selector.rs`), so its first selection is its final one, and its
  recorded values hold under the settle window too.
- Cross-version interop (the released crate against the changed one, on the wire) is not tested. The
  crate's tests cover unmarked agents only with both sides unmarked.
- IPv6 peer-reflexive data is not tested end to end; only the family label is.
- Data on the old pair during a switch is accepted, because `validate_non_stun_traffic` accepts any remote candidate
  that was checked, whichever pair is selected. No test checks it.
- The errors a Windows socket reads are simulated; no test ran on Windows.
- `turns:` (TLS) is not tested against a server; `turn:` over TCP only against the one of the `turn` crate.
- The mapped port (step 6) is tested without a router: only the reading of a reply and the choice of the
  interface. A new mapping during a session, or a changed one, is not looked at.
- The end-of-candidates signal is not in the crate's API. The controlled side's srflx hold ends on the
  opening packet or 1 s after the remote credentials, not on the remote side's end of candidates.
