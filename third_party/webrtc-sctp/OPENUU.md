# webrtc-sctp 0.13.0, changed for OpenUU

The crates.io release (webrtc-rs/webrtc `a1f8f191`) without its `Cargo.lock`. It replaces the
registry crate through `[patch.crates-io]` in `Cargo.toml` and `crates/openuu-nsh-ext/Cargo.toml`,
and through `ui/.cargo/config.toml` for the workspace nsh writes to build the app.

- `src/timer/rtx_timer.rs`: the timers that never give up (data, stream reset, shutdown) wait at
  most 3 s. Upstream doubles up to 60 s, so input stayed dead long after the network was back.
- `src/timer/rtx_timer.rs`: the INIT and COOKIE ECHO timers start at 500 ms instead of 3 s, until a
  round trip is measured. The DTLS handshake has already crossed the path by then, so a lost INIT
  costs 500 ms, not 3 s. RFC 4960 sec 6.3.1 says 3 s. The timer sees only the value, so a measured
  RTO of exactly 3000 ms also starts at 500 ms.
- `src/association/mod.rs`: a failed send loses that packet, as the network would. Upstream ended
  the association on the first one, so an interface gone for a second ended the session. It still
  ends when the error says the connection is closed (the texts of `dtls` 0.13 and `webrtc-ice`
  0.14).
- `src/association/association_internal.rs`: the delayed-acknowledgement timer is stopped when it
  fires. Upstream left it "running", so later delayed acknowledgements were never sent and recovery
  took two retransmission periods.
- `src/association/association_internal.rs`: a SACK brings a FORWARD-TSN only when it reports a
  gap (a timeout still brings one). Upstream counts an unreliable message as abandoned from its
  first send, so every SACK with data still on its way brought a FORWARD-TSN, and each of those
  another SACK: about 250 kbit/s each way while the pointer moved.
- `src/association/association_internal.rs`: a chunk that only timeouts have resent may still be
  fast retransmitted, once. Upstream left it to the next timeout, so keys typed during an outage
  waited seconds after the network was back.
- `src/chunk/chunk_payload_data.rs`, `src/association/association_internal.rs`: when a chunk was sent
  is kept as an `Instant`. Upstream keeps the time of day, and macOS sets that back by some 50 to
  450 ms several times a day. The acknowledgement that came right after failed half way, and with it
  every later one: nothing sent was acknowledged any more, so clicks and keys stopped arriving while
  the picture went on.
- `src/queue/pending_queue.rs`, `src/stream/mod.rs`, `src/association/association_internal.rs`: a
  channel opened with the protocol "bulk" (both ends see it in the DATA_CHANNEL_OPEN) queues apart,
  with 1 MiB of its own, behind everything else. Other messages may go 16 KiB beyond the congestion
  window, and are resent first. Upstream had one 128 KiB queue for all, so a large transfer made
  what was typed wait for it.
- `src/association/mod.rs`, `src/association/association_internal.rs`,
  `src/association/bulk_pace.rs` (new): the write loop serialises packets itself, and sends bulk at
  most 16 KiB a millisecond (14 full packets). Only the oldest chunk resent after a timeout, a
  zero-window probe, and a fast retransmission (one packet per acknowledgement) go outside it.
  Upstream handed each packet to a blocking thread, and waking it and being woken by it was most of
  what a packet cost to send: the sender's processor time for a transfer is about half of what it
  was. Without the pause a window leaves at once and overruns the receiver's socket buffer (Linux's
  default holds 93 full packets) and holds up what is pictured: 32 KiB a millisecond raised the
  picture's wait p95 on the simulated 100 ms link to 3–5 ms, 16 KiB keeps it at 3 ms (2–3 ms
  before). Tokio's millisecond timer wakes about every 1.6 ms, so bulk on a fast link goes at about
  10 MB/s.
- `src/association/association_internal.rs`: the congestion window grows when the SACK found it full,
  not when data waits to be sent: a paced sender rarely has any at that moment, and bulk held back
  by the pause above has some with the window half empty. A bulk message half out goes beyond the
  window by its remaining fragments while something else waits behind it, which cannot go between
  them. Bytes acknowledged while the window is not full are no longer added to
  `partial_bytes_acked`, which would otherwise grow for a whole transfer, and a timeout resets it.
  `test_assoc_congestion_control_congestion_avoidance` ends slow start at half the receiver's buffer
  now: with the whole of it the window was full only when the reader was never a packet behind.
- `src/association/association_internal.rs`: until all that was sent by a timeout is acknowledged,
  what is found missing is resent without cutting the window again (RFC 6582 3.2). A second timeout
  does not lower the slow-start threshold again (RFC 5681 3.1). Upstream left the window at a few
  packets after every outage, and a transfer took minutes to get its speed back.
- `src/association/association_internal.rs`: what a timeout marked is resent only as far as the
  window has room beyond what is already on the way (RFC 4960 6.3.3). Upstream sent a window's worth
  for each acknowledgement, several windows a round trip.
- `src/association/association_internal.rs`: what one fast retransmission packet has no room for is
  sent as what a timeout marked is, the oldest and what is not bulk right away. Upstream sent it only
  as long as fast recovery went on; otherwise it waited for a timeout.
- `src/queue/pending_queue.rs`, `src/stream/mod.rs`, `src/association/association_internal.rs`,
  `src/error.rs`: closing the association closes the pending queue, so a write that waits for room
  fails, and so does every later one. Upstream never closed it: a write waiting on a path that is
  gone waited for ever, and so did whatever awaited it. `push` and `append` return that result, and
  `src/queue/queue_test.rs` takes it.
- `src/association/outage_test.rs` (new), with `dtls` as a dev-dependency, and
  `src/association/priority_test.rs` (new).

Test with `cargo test --manifest-path third_party/webrtc-sctp/Cargo.toml --lib`. The two
`fuzz_artifact_test` cases fail: the release does not ship their input files. On a busy machine
`test_assoc_unreliable_rexmit_unordered_fragment` now and then panics in the fake network it drives:
the release does the same (2 of 60 full runs on 24 cores, 4 of 60 with these changes).
`priority_test.rs` runs on tokio's paused clock (`test-util`, a dev-dependency), so what arrives
when does not depend on how busy the machine is.

When `webrtc` is upgraded, a Cargo warning that the patch was not used means these changes are gone.
