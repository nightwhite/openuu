//! launchd sends SIGTERM when sharing is turned off, and may never start the daemon again.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt as _;
use std::process::Command;
use std::time::{Duration, Instant};

use openuu_core::ledger::{LedgerStore, PlacedWindowRecord};
use openuu_core::service::ServiceSettings;

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_terminated_daemon_puts_windows_back_before_it_ends() {
    let dir = std::env::temp_dir().join(format!("openuu-term-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let requests = dir.join("requests");
    let bridge = dir.join("bridge.sh");
    std::fs::write(
        &bridge,
        format!(
            "#!/bin/sh\nwhile IFS= read -r line; do\n  printf '%s\\n' \"$line\" >> '{}'\n  id=$(printf '%s' \"$line\" | sed -n 's/.*\"id\":\\([0-9]*\\).*/\\1/p')\n  printf '{{\"id\":%s,\"ok\":true,\"data\":true,\"error\":null}}\\n' \"$id\"\ndone\n",
            requests.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&bridge, std::fs::Permissions::from_mode(0o755)).unwrap();
    // Sharing is off, so the daemon has no reason to use the network.
    let profile = ServiceSettings::new("https://192.0.2.7:9443", "synthetic-service-key-for-tests");
    ServiceSettings::update(&dir, |_| Ok(profile.unwrap())).unwrap();

    let mut daemon = Command::new(env!("CARGO_BIN_EXE_openuu-hostd"))
        .env("HOME", &dir)
        .env("OPENUU_DATA_DIR", &dir)
        .env("OPENUU_BRIDGE_BIN", &bridge)
        .env("OPENUU_HELPER_BIN", &bridge)
        .spawn()
        .unwrap();
    wait_for("the daemon", || dir.join("hostd.sock").exists());
    // A session has moved a window to its own display since the daemon started.
    let mut ledger = LedgerStore::open(&dir.join("openuu.sqlite")).unwrap();
    let window = PlacedWindowRecord {
        id: "window".into(),
        screen_id: 7,
        pid: 500,
        window_id: 101,
        orig_x: 10.0,
        orig_y: 20.0,
        orig_w: 800.0,
        orig_h: 600.0,
        was_fullscreen: false,
        was_minimized: false,
        font_delta: 0,
        updated_at: 1,
    };
    ledger
        .record_window_placement_atomic(7, &window, &[])
        .unwrap();

    let pid = daemon.id().to_string();
    assert!(
        Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .unwrap()
            .success()
    );
    let mut status = None;
    wait_for("the end of the daemon", || {
        status = daemon.try_wait().unwrap();
        status.is_some()
    });
    let requests = std::fs::read_to_string(&requests).unwrap_or_default();
    let unsettled = ledger.build_recovery_plan().unwrap();
    drop(ledger);
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(status.unwrap().success(), "{status:?}");
    assert!(requests.contains("\"restore_window\""), "{requests}");
    assert!(
        requests.contains("\"retire_virtual_display\""),
        "{requests}"
    );
    assert!(unsettled.is_empty(), "{unsettled:?}");
}
