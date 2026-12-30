# dtls 0.13.0, changed for OpenUU

The crates.io release 0.13.0, without its `Cargo.lock` and `.cargo-ok`. It replaces the registry crate
through `[patch.crates-io]` in `Cargo.toml`, `crates/openuu-nsh-ext/Cargo.toml` and `ui/.cargo/config.toml`.

## Handshake timing (RFC 6347 Section 4.2.4)

- `src/conn/mod.rs`, `src/handshaker.rs`: a flight is sent again after 100 ms, not 1 s. The wait doubles
  with each retransmission up to 1 s, and a new flight starts again at 100 ms. DTLS only starts on a
  path that ICE has checked, so a lost flight is worth sending again sooner.
  Deviation: RFC 6347 Section 4.2.4.1 says SHOULD 1 s as the initial value, doubling up to at least 60 s.
  The 100 ms start and the 1 s cap are ours.
- `src/fragment_buffer/mod.rs`, `src/conn/mod.rs`: a message the peer sends again is noticed, and our last
  flight is sent at once. Upstream stored such a message under an old sequence number, where nothing
  read it, so a repeat got no answer.
- `src/handshaker.rs`: when the handshake completes on a side that has received the peer's last flight,
  that side drops its last flight. Two finished peers would otherwise answer each other's repeats for
  ever.
  Deviation: RFC 6347 Section 4.2.4 (FINISHED) says to answer. Without this rule the late-flight test in
  `tests/handshake_timing.rs` never finishes.
- Deviation: an answer to a repeat does not reset the retransmit timer, which RFC 6347 Section 4.2.4
  (WAITING, case 2) asks for. The next expiry stays on its schedule, so each repeat costs one extra
  flight.

## Flight order (RFC 6347 Section 4.2.1)

- `src/flight/flight0.rs`: the server goes from flight 0 straight to flight 4. It no longer sends a
  HelloVerifyRequest, which the RFC allows (MAY). ICE checks the path before DTLS starts, so the cookie
  adds no protection here.
- `src/flight/flight2.rs` is deleted (it was the only sender of HelloVerifyRequest), and
  `src/flight/mod.rs` no longer declares it.
- `src/flight/flight1.rs` is unchanged: a client still answers a HelloVerifyRequest from an older server.
- `src/conn/mod.rs`: `COOKIE_LENGTH` is removed.

## Other changes

- `src/config.rs`: the `flight_interval` doc says what the value is now: the wait before a flight is sent
  again, doubling up to 1 s or this value if larger. Default 100 ms.
- `src/conn/conn_test.rs`: `test_renegotiation_info` no longer does the HelloVerifyRequest round trip.
  `test_protocol_version_validation` no longer runs the second-ClientHello case, which carried the cookie.
  The `DTLSConn` test literal gets the two new fields.
- `Cargo.toml`: its own `[workspace]`, so it builds on its own. Dev-dependency `released` (registry
  dtls 0.13.0, for the interop test), dev-dependency `tokio` with `test-util` (virtual time), and
  `[[test]] handshake_timing`.
- `tests/handshake_timing.rs` (new): drops, duplicates, delays and late deliveries of datagrams on a
  virtual clock, with the released and the changed stacks against each other in both roles.
  `print_loss_table` is ignored; run it with `--ignored --nocapture`.

## Not tested here

- A libwebrtc (BoringSSL) client: none is available to the tests.
