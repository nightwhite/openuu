# turn 0.11.0, changed for OpenUU

The crates.io release 0.11.0, without its `Cargo.lock` and `.cargo-ok`. It replaces the registry crate
through `[patch.crates-io]` in `Cargo.toml`, `crates/openuu-nsh-ext/Cargo.toml` and `ui/.cargo/config.toml`.

## Permission and channel refresh (`src/client/relay_conn.rs`, `src/client/binding.rs`, `src/error.rs`)

- Each permission is refreshed with a CreatePermission of its own. Upstream sent one request for all of
  them, and the server answers a request that names a refused peer with one error for the whole request.
  So one refused peer kept every other peer from being refreshed; after five minutes their permissions
  ran out and the server dropped their packets.
- A peer the server refuses, an error response other than 438 (stale nonce), is dropped from the
  permissions. That error is the new variant `Error::ErrPermissionRefused`, and its text is the same as
  before. A request that got no answer keeps its peer for the next period.
- A channel bound more than five minutes ago is bound again by the 120-second refresh, so the server does
  not drop it after ten minutes (RFC 8656 Section 12). Upstream rebinds a channel only when a packet is
  sent on it after five minutes, and sends that packet at once on the channel. A channel idle for more
  than ten minutes has expired on the server by then, so the packets sent until the bind completes are
  lost.
- The bind that a send starts and the bind that the refresh runs share their result handling
  (`finish_refresh`).

## Other changes

- `Cargo.toml`: its own `[workspace]`, so the crate builds on its own. Dev-dependency `tokio` with
  `test-util`, for the paused clock of the new tests.
- `src/client/relay_conn/refresh_test.rs` (new): six tests against a fake server that answers
  CreatePermission and ChannelBind, with the stun crate. It refuses peers, loses requests, asks for a
  stale nonce and checks the timing of channel bindings.

## Not changed

- The dev-dependencies `clap` and `criterion` stay: they serve the examples and benches. On the build
  machine used here, `clap` 3 needs `os_str_bytes`, which the offline index cache lacks, so `cargo test`
  of this crate does not resolve offline. The lib tests were run on a copy without those two entries.
