use std::time::Duration;

use openuu_nsh_ext::{OpenuuAuth, OpenuuSession};
use serde_json::Value;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let signal_url = args.next().ok_or_else(|| {
        anyhow::anyhow!("usage: loopback_smoke <signal_url> <host_id> <pair_code> <data_dir>")
    })?;
    let host_id = args
        .next()
        .ok_or_else(|| anyhow::anyhow!("missing host_id"))?;
    let pair_code = args
        .next()
        .ok_or_else(|| anyhow::anyhow!("missing pair_code"))?;
    let data_dir = args
        .next()
        .ok_or_else(|| anyhow::anyhow!("missing data_dir"))?;

    let ctrl_pub =
        OpenuuAuth::ensure_controller_pubkey(data_dir.clone()).map_err(|e| anyhow::anyhow!(e))?;
    let hosts_json = OpenuuAuth::list_online_hosts(signal_url.clone())
        .await
        .map_err(|e| anyhow::anyhow!(e))?;
    let hosts: Vec<Value> = serde_json::from_str(&hosts_json)?;
    if !hosts
        .iter()
        .any(|h| h.get("host_id").and_then(Value::as_str) == Some(host_id.as_str()))
    {
        anyhow::bail!("host {host_id} missing from /v1/hosts: {hosts_json}");
    }

    let pair_raw = OpenuuAuth::pair_host(
        signal_url.clone(),
        host_id.clone(),
        "smoke-ctrl-mac".into(),
        "Smoke MacBook".into(),
        ctrl_pub,
        pair_code,
    )
    .await
    .map_err(|e| anyhow::anyhow!(e))?;
    let pair_val: Value = serde_json::from_str(&pair_raw)?;
    let host_pubkey_b64 = pair_val["host_pubkey_b64"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing host_pubkey_b64 in pair result"))?
        .to_string();

    let mut session = OpenuuSession::new(host_id);
    session
        .configure(
            serde_json::json!({
                "signal_url": signal_url,
                "host_pubkey_b64": host_pubkey_b64,
                "device_id": "smoke-ctrl-mac",
                "data_dir": data_dir,
            })
            .to_string(),
        )
        .map_err(|e| anyhow::anyhow!(e))?;

    session.connect(
        serde_json::json!({
            "width": 1280,
            "height": 720,
            "scale": 1.0,
            "orientation": "landscape",
            "virtual_display": false,
        })
        .to_string(),
    );

    let mut saw_connected = false;
    let mut saw_windows = false;
    let mut saw_telemetry = false;
    let mut last_rtt = 0u64;
    let mut last_fps = 0u64;
    let mut last_kbps = 0u64;
    let mut window_count = 0usize;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline && !(saw_connected && saw_windows && saw_telemetry)
    {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(remaining, session.recv_event()).await {
            Ok(Some(raw)) => {
                let ev: Value = serde_json::from_str(&raw)?;
                match ev.get("event").and_then(Value::as_str) {
                    Some("windows") => {
                        if let Some(s) = ev.get("data").and_then(Value::as_str) {
                            let wins: Vec<Value> = serde_json::from_str(s)?;
                            window_count = wins.len();
                            saw_windows = true;
                        }
                    }
                    Some("state") => {
                        if let Some(s) = ev.get("data").and_then(Value::as_str) {
                            let st: Value = serde_json::from_str(s)?;
                            let phase = st.get("phase").and_then(Value::as_str).unwrap_or("");
                            if phase == "failed" {
                                anyhow::bail!("loopback WebRTC failed: {st}");
                            }
                            if phase == "connected" {
                                saw_connected = true;
                                last_rtt = st.get("rttMs").and_then(Value::as_u64).unwrap_or(0);
                                last_fps = st.get("fps").and_then(Value::as_u64).unwrap_or(0);
                                last_kbps =
                                    st.get("bitrateKbps").and_then(Value::as_u64).unwrap_or(0);
                                if last_fps > 0 || last_kbps > 0 {
                                    saw_telemetry = true;
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            Ok(None) => anyhow::bail!("session event channel closed prematurely"),
            Err(_) => break,
        }
    }

    if !saw_connected {
        anyhow::bail!(
            "timed out waiting for connected state; last={}",
            session.state_json()
        );
    }
    if !saw_windows {
        anyhow::bail!("timed out waiting for window_list over DataChannel");
    }

    session.send_pointer_move(0.5, 0.5);
    session.send_wheel(0.0, 1.0, true);
    tokio::time::sleep(Duration::from_millis(100)).await;
    session.disconnect();

    println!(
        "WebRTC loopback session PASSED: connected=true windows={window_count} rttMs={last_rtt} fps={last_fps} bitrateKbps={last_kbps} mediaTelemetry={saw_telemetry}"
    );
    Ok(())
}
