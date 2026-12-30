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
- `src/association/outage_test.rs` (new), with `dtls` as a dev-dependency.

Test with `cargo test --manifest-path third_party/webrtc-sctp/Cargo.toml --lib`. The two
`fuzz_artifact_test` cases fail: the release does not ship their input files. On a busy machine
`test_assoc_unreliable_rexmit_unordered_fragment` now and then panics in the fake network it drives:
the release does the same (2 of 60 full runs on 24 cores, 4 of 60 with these changes).

When `webrtc` is upgraded, a Cargo warning that the patch was not used means these changes are gone.
