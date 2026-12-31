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
  flight is sent in answer. Upstream stored such a message under an old sequence number, where nothing
  read it, so a repeat got no answer.
- `src/conn/mod.rs`, `src/handshaker.rs`: the answer is limited. A datagram draws at most one flight, however
  many of its records repeat, and no flight goes out as an answer less than 50 ms after it was sent (half the
  first retransmit interval). A repeat that comes this soon most likely crossed our flight, which is already
  on its way. The send time is kept with the last flight, including the timer's resends. Without the limit,
  every repeated record drew its own copy: at 300 ms round trip one handshake sent 26 datagrams from our
  client and 94 from our server, against 6 and 6 now (see Measurements). The timer keeps its own schedule.
- `src/handshaker.rs`: when the handshake completes on a side that has received the peer's last flight,
  that side drops its last flight. Two finished peers would otherwise answer each other's repeats for
  ever.
  Deviation: RFC 6347 Section 4.2.4 (FINISHED) says to answer. Without this rule the late-flight test in
  `tests/handshake_timing.rs` never finishes.
- Deviation: an answer to a repeat does not reset the retransmit timer, which RFC 6347 Section 4.2.4
  (WAITING, case 2) asks for. The next expiry stays on its schedule, so an answer is one flight on top of
  that schedule, within the limit above.

## Flight order (RFC 6347 Section 4.2.1)

- `src/flight/flight0.rs`: the server goes from flight 0 straight to flight 4. It no longer sends a
  HelloVerifyRequest, which the RFC allows (MAY). The cookie is what makes the server's flight wait for a
  reply from the address it is sent to, so it does add protection. ICE checks the path before DTLS starts,
  but that check does not stop a datagram with a forged source address, because a UDP source address is not
  authenticated. Without the cookie, a ClientHello with a forged source draws a full flight to the address it
  claims. The round trip is not restored; what remains is under Residual.
- `src/flight/flight2.rs` is deleted (it was the only sender of HelloVerifyRequest), and
  `src/flight/mod.rs` no longer declares it.
- `src/flight/flight1.rs` is unchanged: a client still answers a HelloVerifyRequest from an older server.
- `src/conn/mod.rs`: `COOKIE_LENGTH` is removed.

## Records of a past epoch (`src/conn/mod.rs`)

- Once the peer encrypts, a record that is not encrypted counts only as a repeat of its handshake. The released crate
  still took an alert or data of epoch 0, so one forged datagram from an address that ICE had checked ended a session
  that was up. RFC 6347 Section 4.1 lets a receiver discard records of an earlier epoch.

## What nobody vouches for takes only so much room (`src/fragment_buffer/mod.rs`, `src/conn/mod.rs`)

- Once the handshake is done, no part of a new handshake message is kept, only repeats count. Parts are not encrypted, so
  anyone can send them, and they stayed for good: when 2 MB of them had gathered, the released crate refused every
  record from then on, data too, and the session was deaf without ending.
- Data never waits for room among the parts, also during the handshake: what a record holds is looked at first.
- The size of the parts is counted as they come and go. It was added up from all parts for every record, and parts
  without content counted as nothing.
- A part counts for 2,000 bytes at least, so at most about 1,000 are kept: a message is put together with a step of the
  stack for each of its parts.
- At most 100 records wait that came before they can be read. There was no limit.

## What came too early is read (`src/conn/mod.rs`)

- A server speaks right behind its last flight. When that flight is lost or comes second, the client cannot read yet what
  the server says, and keeps it, which RFC 6347 Section 4.1 allows. Now it is read as soon as the handshake is done. The
  released crate looked at it only while a server waited for the client's last flight, so on the client it was lost, and
  the layer above had to send it again. `data_that_came_before_a_lost_last_flight_is_read_with_its_repeat` is the test.

## Other changes

- `src/config.rs`: the `flight_interval` doc says what the value is now: the wait before a flight is sent
  again, doubling up to 1 s or this value if larger. Default 100 ms.
- `src/conn/conn_test.rs`: `only_so_many_records_wait_for_the_next_epoch` and
  `what_waited_for_the_handshake_is_read_before_what_comes_next` are new.
  `test_renegotiation_info` no longer does the HelloVerifyRequest round trip.
  `test_protocol_version_validation` no longer runs the second-ClientHello case, which carried the cookie.
  The `DTLSConn` test literal gets the two new fields.
- `Cargo.toml`: its own `[workspace]`, so it builds on its own. Dev-dependency `released` (registry
  dtls 0.13.0, for the interop test), dev-dependency `tokio` with `test-util` (virtual time), and
  `[[test]] handshake_timing`.
- `tests/handshake_timing.rs` (new): drops, duplicates, delays and late deliveries of datagrams on a
  virtual clock, with the released and the changed stacks against each other in both roles. It also checks
  the answer limit (one flight per datagram, the 50 ms gap, and at most 20 flights for 100 forged datagrams
  in one second, during the handshake and after it), that forged alerts and data do not end a session that is up,
  that forged parts of handshake messages do not make it deaf, and the datagram counts at 300 ms round trip.
  `print_loss_table`, `print_300_ms_table` and `print_300_ms_loss_costs` are ignored; run them with
  `--ignored --nocapture`.

## Measurements

Virtual clock. One-way delay is 150 ms (300 ms round trip) unless stated. "Before" is the crate before this
change, which had no answer limit; "after" is this change. Certificates are random, so byte counts move by a few
bytes between runs.

| Client / server     | Before: client / server time, datagrams, bytes | After: client / server time, datagrams, bytes |
| ------------------- | ---------------------------------------------- | --------------------------------------------- |
| changed / changed   | 600 / 450 ms, 26 / 94 datagrams, 25697 B       | 600 / 450 ms, 6 / 6 datagrams, 4773 B         |
| changed / released  | 900 / 750 ms, 11 / 5 datagrams, 4129 B         | 900 / 750 ms, 9 / 5 datagrams, 3813 B         |
| released / changed  | 600 / 450 ms, 2 / 4 datagrams, 3031 B          | 600 / 450 ms, 2 / 4 datagrams, 3030 B         |
| released / released | 900 / 750 ms, 3 / 3 datagrams, 1801 B          | 900 / 750 ms, 3 / 3 datagrams, 1801 B         |

- `print_loss_table` (30 ms round trip): the time columns are identical before and after, for every lost
  datagram of both stacks.
- `print_300_ms_loss_costs` (300 ms round trip, each datagram of the no-loss handshake lost in turn): for
  changed / changed the worst lost datagram adds 100 ms before and after. Each flight's first copy costs 100 ms
  when lost, both before and after, and the copies behind it cost nothing. Against a released side the worst
  adds 1000 ms before and after, the released side's own 1 s timer.

## Residual

- Whoever can forge the address of a peer in a running connection attempt can make us send that peer one
  flight per 50 ms. After the handshake the same holds for as long as the connection lives, because our
  server keeps its last flight; measured: 100 forged datagrams in one second draw 20 flights. Our client
  keeps no flight once its handshake is done.
- A ClientHello from a forged address that reaches the server before the real one may bind the handshake
  to its own random, and then the real client's ServerKeyExchange check fails. The cookie would stop this.
  Not tested; this is reasoning, not a measurement.
- During the handshake, records of epoch 0 carry no proof of who sent them. A forged one with a high number moves the
  window against repeats, and the real flights then count as old: this attempt to connect fails, and the next one starts
  anew. So does one forged part of a message that is still to come. Not tested; this is reasoning, not a measurement.
- The retransmit timer resends a flight at least once a second. This crate sets no overall handshake timeout
  and no retry limit, so an unfinished handshake keeps sending until the application gives up.
- Against the released 0.13.0 server, a lost final flight from that server is never repeated, so our client's
  handshake does not complete within 30 s. This is the same before and after this change.

## Not tested here

- A libwebrtc (BoringSSL) client: none is available to the tests.
