# turn 0.11.0, changed for OpenUU

The crates.io release 0.11.0, without its `Cargo.lock` and `.cargo-ok`. It replaces the registry crate
through `[patch.crates-io]` in `Cargo.toml`, `crates/openuu-nsh-ext/Cargo.toml` and `ui/.cargo/config.toml`.

## Relayed connections keep running while housekeeping waits (`src/client/relay_conn.rs`, `src/client/mod.rs`)

A relayed session must not pause because a refresh waits for the server, and must not go deaf without saying so.

- No lock that `send_to`, `recv_from` or the read loop needs is held across a network transaction. The
  relayed connection keeps its state in separate locks (`perm_map`, `binding_mgr`, `nonce`, `lifetime`), each
  held only to read or record a value. A refresh takes what is due under the lock, releases it, talks to the
  server, and locks again only to record the result. Before, the refresh held the connection's lock across the
  whole transaction, so a send waited for a refresh in flight.
- The observer of a relayed connection is the client's state behind an `Arc`, and its methods take `&self`.
  Before, the observer was the client behind a mutex, and every transaction held that mutex, so a STUN request
  or a refresh blocked every send.
- The timers call their handler without a lock (`PeriodicTimerTimeoutHandler::on_timeout(&self)`). Before, the
  timer held the handler's lock for the whole refresh.
- Retransmissions of a transaction are sent without the transaction map lock, which the read loop needs for
  every response.
- `allocate` holds its own lock for its whole run, so two allocations never interleave. A second allocation on
  a live client still fails with `ErrOneAllocateOnly`.
- `close` still stops both refresh timers first, so no new refresh starts after it.

## Read loop (`src/client/mod.rs`)

- A datagram that cannot be handled is logged at debug level and dropped, and the loop goes on. That covers a
  STUN message that does not decode, a STUN request, channel data for an unknown channel, and any other error
  of `handle_inbound`. Before, the first such error ended the loop, and the relayed connections went silent.
- A failed read is retried after 20 ms, and ten failed reads in a row end the loop. Before, the first failed
  read ended it. On Windows a UDP socket reports an ICMP error of an earlier send as a failed read.
- Data indications and channel data count only when they come from the TURN server. Before, anyone who reached the
  socket could hand over data in the name of any peer.
- A datagram that is larger than the buffer of the reader is dropped, and `recv_from` waits for the next one. Before,
  it returned an error, and the ICE agent gives up a socket after ten of them in a row.
- When the loop ends, it drops the channel that feeds the relayed connections, so `recv_from` of a relayed
  connection returns `ErrAlreadyClosed` at once. Before, it waited for ever.

## Transactions (`src/client/transaction.rs`, `src/client/mod.rs`)

- A transaction that gets no answer ends with `ErrAllRetransmissionsFailed`, and the caller sees that error.
  Before, the timed-out transaction carried a default message, which the CreatePermission code read as success, and
  which made `allocate` and a STUN request report a missing attribute.
- A request that cannot be sent removes its transaction, so no entry is left behind.

## The allocation (`src/client/relay_conn.rs`, `src/client/periodic_timer.rs`)

- A refresh that failed, because it got no answer or an error, is tried again after 10 s, until one succeeds. The usual
  interval is half the lifetime. So after one lost refresh (seven requests in 8 s) the next one came when the server
  had already deleted the allocation, and an error response counted as a done refresh.
- The timers count the time the machine is awake. A session does not outlive a sleep of more than 30 s, because the ICE
  agent counts that time as silence, so the allocation of 600 s need not either.
- Time-limited credentials may run out while an allocation lives. Tried against coturn 4.6.3 with `use-auth-secret`, on
  2026-12-30: the refresh still succeeds afterwards, also with a new nonce, and only a new allocation gets a 401.

## Permissions (`src/client/relay_conn.rs`, `src/client/permission.rs`, `src/error.rs`)

- Each permission is refreshed with a CreatePermission of its own. Upstream sent one request for all of them,
  and the server fails a request that names a refused peer as a whole. So one refused peer kept every other peer
  from being refreshed; after five minutes their permissions ran out and the server dropped their packets.
- A refusal is an error response with a code from 400 to 499, except 401 and 438. The peer is then dropped from
  the permissions (`Error::ErrPermissionRefused`). A 401, a 438, any other code (a 5xx included), a response
  without a code, and a request that got no answer keep the peer, and the next 120-second period asks for it
  again. A 438 takes the nonce of the response and asks again at once, up to three times in all.
- Only one CreatePermission per peer runs at a time. The send that creates a permission holds the peer's creation
  lock, and so does the refresh, so the other sends to that peer wait instead of asking again. A send to a peer
  that already has its permission does not wait. Where the creation got no answer, the sends that waited for it ask
  themselves, one after another.
- A send whose permission fails returns the error, and the peer stays in the permissions for the refresh to ask
  again.

## Channel bindings (`src/client/relay_conn.rs`, `src/client/binding.rs`)

- A binding is `Idle`, `Request`, `Ready`, `Refresh` or `Failed`. A send or a refresh moves it to `Request` or
  `Refresh` under the binding lock before it starts a bind, so at most one bind runs per binding.
- The bind of a send and the bind of the refresh end in the same place, `finish_bind`:
  - Success: `Ready`, with the time of the bind.
  - An error response to ChannelBind (refused): `Failed`, unless it is a 438. That takes the nonce of the response and
    asks again at once, up to three times in all. coturn gives out a new nonce every ten minutes here. A send does not ask again with each packet. Packets go
    out as Send indications until the periodic refresh asks again.
  - Not sent, or no answer: `Idle`. The next send binds again.
  In every case the channel number stays, so the data the server still sends on that channel is delivered.
- Upstream rebinds a channel only when a packet is sent on it after five minutes, and sends that packet at once on
  the channel. A channel idle for more than ten minutes has expired on the server by then, so the packets sent
  until the bind completes are lost. The 120-second refresh rebinds a channel bound more than five minutes ago, so
  the server does not drop it after ten minutes (RFC 8656 Section 12).

## Other changes

- `Cargo.toml`: its own `[workspace]`, so the crate builds on its own. Dev-dependency `tokio` with `test-util`,
  for the paused clock of the new tests.
- `src/client/relay_conn/refresh_test.rs`: 31 tests (six before). They run against a fake server that answers
  CreatePermission and ChannelBind with the stun crate, and that holds a request on demand, to show what the
  client does while the request is open. The fake loses requests the way the client's transactions do: an Ok
  response with an error inside, and only a request that cannot be sent is an Err.
- `src/client/client_test.rs`: 9 new tests, for the read loop (undecodable datagram, unknown channel, STUN
  request, failed reads, data from a stranger), for a send and a receive during a STUN request, for a request that
  cannot be sent, and for an allocation without an answer.
- `src/client/periodic_timer/periodic_timer_test.rs` and `src/client/relay_conn/relay_conn_test.rs`: adapted to
  the new observer and handler signatures. What they check is unchanged.

## Not changed

- The dev-dependencies `clap` and `criterion` stay: they serve the examples and benches. On the build machine
  used here, `clap` 3 needs `os_str_bytes`, which the offline index cache lacks, so `cargo test` of this crate
  does not resolve offline. The lib tests were run on a copy without those two entries.
- Permissions and channel bindings are kept as long as the allocation, also those of peers that are gone, and each is
  refreshed with a request of its own, one after another.
- An allocation that the server made and the client gave up on stays there until its lifetime ends.
- `server::server_test::test_server_vnet_echo_via_relay` hangs in the build environment used here (observed on
  the unchanged source), so the runs for this change skip it.
- Inbound channel data during a channel refresh was already delivered before this change, because the read path
  takes no lock of the relayed connection. The test
  `inbound_channel_data_is_delivered_while_a_channel_refresh_waits_for_the_server` keeps that true.
