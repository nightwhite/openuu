//! Bridge-format and pacing tests that run on every platform (the real
//! Windows pipeline only compiles on Windows and is only exercised there).

use openuu_windows_capture::{CaptureError, CaptureEvent, FrameClock, FrameGate};

#[test]
fn frame_event_matches_the_bridge_video_frame_format() {
    let event = CaptureEvent::Frame {
        pts_us: 1234,
        annex_b: vec![0x00, 0x00, 0x00, 0x01, 0x67, 0xff],
    };
    assert_eq!(
        event.bridge_json().as_deref(),
        Some(r#"{"event":"video_frame","pts_us":"1234","h264_b64":"AAAAAWf/"}"#)
    );
}

#[test]
fn error_event_matches_the_bridge_media_error_format() {
    let event = CaptureEvent::Error(CaptureError::WindowClosed);
    assert_eq!(
        event.bridge_json().as_deref(),
        Some(r#"{"event":"media_error","error":"captured window was closed"}"#)
    );
    assert_eq!(
        CaptureEvent::Error(CaptureError::HardwareEncoderUnavailable).bridge_json(),
        Some(
            r#"{"event":"media_error","error":"no hardware H.264 Media Foundation encoder found"}"#
                .to_string()
        )
    );
}

#[test]
fn clock_and_gate_produce_monotonic_throttled_timestamps() {
    // Presentation ticks are 100 ns units; the clock converts them to
    // microseconds, so 1050/1150 ticks land at 5 us / 15 us after start.
    let mut clock = FrameClock::new();
    let mut gate = FrameGate::new(10);
    let mut timestamps = Vec::new();
    for tick in [1_000, 1_050, 1_100, 1_150, 1_200] {
        let ts = clock.timestamp_us(tick);
        if gate.allow(ts) {
            timestamps.push(ts);
        }
    }
    assert_eq!(timestamps, vec![0, 10, 20]);
    assert!(timestamps.windows(2).all(|pair| pair[0] < pair[1]));
}

#[test]
fn media_error_json_escapes_control_characters() {
    // OS error strings can carry any byte; every control character, quote and
    // backslash must come out escaped so the bridge line stays valid JSON.
    let message = "cr\r tab\t ctrl\u{1} \"quote\" back\\slash";
    let json = CaptureEvent::Error(CaptureError::MediaFoundation(message.to_string()))
        .bridge_json()
        .expect("error event serialises");
    assert_eq!(
        json,
        "{\"event\":\"media_error\",\"error\":\"Media Foundation failure: cr\\r tab\\t ctrl\\u0001 \\\"quote\\\" back\\\\slash\"}"
    );
    // The escaped line must round-trip back to the original message.
    let parsed: serde_json::Value = serde_json::from_str(&json).expect("valid JSON line");
    assert_eq!(parsed["event"], "media_error");
    assert_eq!(
        parsed["error"],
        serde_json::json!(format!("Media Foundation failure: {message}"))
    );
}

#[test]
fn capture_errors_render_distinctly() {
    let cases = [
        CaptureError::UnsupportedPlatform,
        CaptureError::InvalidWindow,
        CaptureError::WindowClosed,
        CaptureError::WindowResized {
            width: 1280,
            height: 720,
        },
        CaptureError::HardwareEncoderUnavailable,
        CaptureError::Stopped,
    ];
    for case in &cases {
        let text = case.to_string();
        assert!(!text.is_empty());
        assert!(!text.contains("{}"));
    }
}
