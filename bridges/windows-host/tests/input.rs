//! Input injection tests.
//!
//! `src/input.rs` cannot be declared in `lib.rs` yet (that file is owned by
//! the bridge integration work), so this test target compiles it directly.
//! On any host it runs the pure planning tests; when cross-compiled for
//! `x86_64-pc-windows-gnu` the Win32 executor is type-checked as well.
//! Nothing here ever calls `SendInput`: the executor is only compiled, never
//! executed.
//!
//! The executor's public surface is not called from inside this test crate,
//! so the whole crate carries a dead-code allow. It lives here — NOT in
//! `src/input.rs` — so real dead-code detection returns once `lib.rs`
//! declares the module and the wiring calls it.

#![allow(dead_code)]

#[path = "../src/input.rs"]
mod input;

#[cfg(windows)]
use input::executor::WindowInputInjector;

/// Compile-only: the executor type must be constructible from a resolved
/// window target without touching the OS (constructor performs no syscalls).
#[cfg(windows)]
#[test]
fn executor_constructs_without_os_calls() {
    let target = input::WindowTarget::new(0x0001_0000_1234, 4242).unwrap();
    let injector = WindowInputInjector::new(target).unwrap();
    assert_eq!(injector.target().expected_pid, 4242);
}
