use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const MAX_TEXT_COMMIT_BYTES: usize = 512;
/// What one keystroke types.
pub const MAX_KEY_TEXT_BYTES: usize = 32;
pub const MAX_CONTROL_FRAME_BYTES: usize = 65_536;
pub const MAX_POINTER_FRAME_BYTES: usize = 256;
pub const MAX_WHEEL_DELTA: f64 = 10_000.0;
/// The widest a controller can say its picture is, in points or in pixels.
pub const MAX_PICTURE_WIDTH: f64 = 100_000.0;
pub const MAX_MAC_KEY_CODE: u16 = 0xFF;
pub const MAX_APP_ID_BYTES: usize = 255;
pub const WINDOWS_PLATFORM_CAPABILITY_HEADER: &str = "x-openuu-windows-platform";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DevicePlatform {
    Ios,
    IpadOs,
    Android,
    MacOs,
    Windows,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Orientation {
    Portrait,
    Landscape,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseButtonKind {
    Left,
    Right,
    Middle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyAction {
    Down,
    Up,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ViewportSpec {
    pub width: u32,
    pub height: u32,
    pub scale: f64,
    pub orientation: Orientation,
    pub virtual_display: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowSummary {
    pub window_id: u32,
    pub pid: i32,
    pub app_name: String,
    pub title: String,
    pub is_on_virtual_display: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppSummary {
    #[serde(alias = "appId")]
    pub app_id: String,
    pub name: String,
    pub running: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceActor {
    Controller,
    Host,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectoryDeviceSummary {
    pub device_id: String,
    pub display_name: String,
    pub platform: DevicePlatform,
    pub can_be_controlled: bool,
    pub can_control: bool,
    pub sharing_enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_pubkey_b64: Option<String>,
    pub cert_version: u32,
    pub device_cert_json: String,
    pub online: bool,
    pub last_seen_at: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SignalMessage {
    AuthSession {
        session_token: String,
        device_id: String,
        actor: DeviceActor,
        #[serde(default)]
        last_revocation_seq: u64,
    },
    DeviceDirectorySnapshot {
        devices: Vec<DirectoryDeviceSummary>,
        revocations: Vec<crate::account::RevocationEvent>,
        max_revocation_seq: u64,
    },
    RevocationAck {
        applied_seq: u64,
    },
    DevicePresenceChanged {
        device_id: String,
        online: bool,
        last_seen_at: i64,
        sharing_enabled: bool,
    },
    DeviceRenamed {
        device_id: String,
        display_name: String,
    },
    RevocationSync {
        events: Vec<crate::account::RevocationEvent>,
    },
    RegisterHost {
        host_id: String,
        host_name: String,
        host_pubkey_b64: String,
    },
    /// A private host publishes one short-lived code on its own WebSocket.
    /// The server echoes this message only to that socket after registration.
    PublishPairing {
        host_id: String,
        code: String,
        expires_at_unix: i64,
    },
    PairRequest {
        host_id: String,
        device_id: String,
        device_name: String,
        platform: DevicePlatform,
        device_pubkey_b64: String,
        code_6digit: String,
    },
    PairApprove {
        host_id: String,
        device_id: String,
        approved: bool,
        host_pubkey_b64: String,
        reason: Option<String>,
    },
    ConnectHello {
        host_id: String,
        device_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        device_cert_json: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        known_revocation_seq: Option<u64>,
        /// The controller is reconnecting by itself. The host refuses it once that session was
        /// ended on purpose, so a computer that comes back cannot take the screen from another.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        resume: bool,
    },
    ConnectChallenge {
        host_id: String,
        device_id: String,
        nonce_b64: String,
        host_pubkey_b64: String,
        host_sig_b64: String,
        /// Set in answer to a hello with `resume`: the host knows it and lets this one through. A
        /// controller reconnecting by itself goes on only then, as an older host would reopen a
        /// session the person at it had ended.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        resume: bool,
    },
    ConnectResponse {
        host_id: String,
        device_id: String,
        nonce_b64: String,
        device_sig_b64: String,
    },
    Offer {
        host_id: String,
        device_id: String,
        sdp: String,
    },
    Answer {
        host_id: String,
        device_id: String,
        sdp: String,
        /// The host's signature on the offer it took and on this answer (`HostIdentity::sign_answer`). A host from
        /// before that has none.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        answer_sig_b64: Option<String>,
    },
    IceCandidate {
        host_id: String,
        device_id: String,
        candidate: String,
        sdp_mid: Option<String>,
        sdp_mline_index: Option<u16>,
    },
    TakeoverNotice {
        host_id: String,
        new_device_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_device_id: Option<String>,
    },
    Error {
        code: String,
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        device_id: Option<String>,
    },
}

/// One display-independent surface, in iPad logical points. Array order is track order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairWindow {
    pub pid: i32,
    pub window_id: u32,
    pub width: u32,
    pub height: u32,
}

/// Atomic inputs on the ordered channel. No key/button may remain down across a focus change.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PairAction {
    Tap {
        x: f64,
        y: f64,
        button: MouseButtonKind,
    },
    Key {
        key_code: u16,
        modifiers: u64,
    },
    Scroll {
        dx: f64,
        dy: f64,
    },
    Text {
        text: String,
    },
}

/// Why the controlled Mac ended a session on purpose. A controller does not try such a session again by itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndReason {
    TakenOver,
    CaptureStopped,
}

/// How the pictures give way when the link is short, as the person watching chose.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoMode {
    #[default]
    Auto,
    Sharp,
    Standard,
    Smooth,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ControlMessage {
    Handshake {
        device_id: String,
        platform: DevicePlatform,
        viewport: ViewportSpec,
    },
    WindowList {
        windows: Vec<WindowSummary>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    RequestWindows,
    RequestApps {
        request_id: u64,
    },
    AppList {
        request_id: u64,
        apps: Vec<AppSummary>,
        done: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    LaunchApp {
        request_id: u64,
        app_id: String,
    },
    AppLaunchResult {
        request_id: u64,
        app_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pid: Option<i32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    SwitchWindow {
        window_id: u32,
        font_delta: i8,
    },
    OpenWindowPair {
        request_id: u64,
        windows: [PairWindow; 2],
    },
    CloseWindowPair {
        request_id: u64,
    },
    WindowPairResult {
        request_id: u64,
        opened: bool,
        error: Option<String>,
    },
    PairInput {
        request_id: u64,
        window_id: u32,
        action: PairAction,
    },
    PairInputRejected {
        request_id: u64,
        window_id: u32,
    },
    PairCaptureStopped {
        request_id: u64,
    },
    RestorePhysicalDisplay {
        display_id: Option<u32>,
    },
    MouseButton {
        x: f64,
        y: f64,
        button: MouseButtonKind,
        action: KeyAction,
        /// The controller's click count, so a double click does not depend on when the two arrive.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        clicks: Option<u8>,
    },
    KeyEvent {
        key_code: u16,
        modifiers: u64,
        action: KeyAction,
        /// What the controller's keyboard layout types for this key, when it is typing.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
    },
    TextCommit {
        text: String,
    },
    ClipboardText {
        text: String,
    },
    AudioControl {
        enabled: bool,
    },
    VideoMode {
        mode: VideoMode,
    },
    /// From the controller: it reads the lossless screen stream (`openuu-screen`) and speaks this
    /// version of the exchange about it, and every one before; 0 ends the stream. A host that does
    /// not know this, or speaks less, goes on with video only. From the host, in answer: the
    /// exchange it reads the stream by, `openuu_screen::CHANNEL_EXCHANGE` over the "screen" data
    /// channel or `openuu_screen::EXCHANGE` over the video track; nothing when it sends video only.
    ScreenCodec {
        version: u8,
    },
    /// The controller has every screen frame up to this one.
    ScreenAck {
        seq: u32,
    },
    /// The controller lacks the screen frames `first` to `last` and wants them again. A host that
    /// no longer has them starts the stream over.
    ScreenResend {
        first: u32,
        last: u32,
    },
    /// The controller can make nothing of the screen stream as it is: the host starts it over.
    ScreenRestart,
    SessionLocked {
        locked: bool,
        /// The lock screen is in the picture and takes input, so the password can be typed from here.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        controllable: bool,
    },
    /// From the host, once its session is up: it knows `Unlock`. Without this no password is sent, as a
    /// host from before would leave it unread.
    TakesUnlock,
    /// From the controller: the login password of the host, for its lock screen and nothing else. The
    /// host looks at its screen first, types this and Return on a lock screen that takes input, and
    /// types nothing on a desktop. It answers with `UnlockTried`.
    Unlock {
        password: Password,
    },
    /// From the host: what became of an `Unlock`.
    UnlockTried {
        /// The password and Return were passed on for the lock screen. Whether it was the right one shows in the lock.
        entered: bool,
    },
    /// Blacks out the screens of the controlled Mac while the picture still shows its desktop. The
    /// host sends back what now holds. A host that does not know this answers nothing.
    PrivacyScreen {
        enabled: bool,
        /// Someone who unlocked the Mac there lit them, so they are to stay lit.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        at_the_mac: bool,
    },
    SessionEnded {
        reason: EndReason,
    },
    PathReport {
        relayed: bool,
        rtt_ms: u32,
        fps: f32,
        bitrate_kbps: u32,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PointerMessage {
    MouseMove {
        x: f64,
        y: f64,
    },
    Wheel {
        dx: f64,
        dy: f64,
        precise: bool,
        /// How wide the whole picture is in the unit of `dx` and `dy`, from a controller that measures them on it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        across: Option<f64>,
    },
}

/// A login password on its way. It never shows in what is logged.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Password(pub String);

impl std::fmt::Debug for Password {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Password")
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ProtocolError {
    #[error("frame exceeds maximum size ({len} > {max} bytes)")]
    FrameTooLarge { len: usize, max: usize },
    #[error("invalid JSON payload: {0}")]
    InvalidJson(String),
    #[error("text_commit exceeds {max} UTF-8 bytes (got {len})")]
    TextCommitTooLarge { len: usize, max: usize },
    #[error("coordinate outside finite [0.0, 1.0] range")]
    InvalidCoordinate,
    #[error("wheel delta must be finite and within bounds")]
    InvalidWheelDelta,
    #[error("key code outside valid macOS virtual key range")]
    InvalidKeyCode,
    #[error("application identifier is empty, too long, or contains control characters")]
    InvalidAppId,
    #[error("expected two distinct, valid window targets")]
    InvalidWindowPair,
}

fn is_valid_unit_coord(v: f64) -> bool {
    v.is_finite() && (0.0..=1.0).contains(&v)
}

/// Cuts `text` between characters into pieces that each fit one `text_commit`.
pub fn text_commit_chunks(mut text: &str) -> impl Iterator<Item = &str> {
    std::iter::from_fn(move || {
        if text.is_empty() {
            return None;
        }
        let (piece, rest) = text.split_at(text.floor_char_boundary(MAX_TEXT_COMMIT_BYTES));
        text = rest;
        Some(piece)
    })
}

pub fn is_valid_app_id(app_id: &str) -> bool {
    !app_id.is_empty() && app_id.len() <= MAX_APP_ID_BYTES && !app_id.chars().any(char::is_control)
}

impl ControlMessage {
    pub fn decode_checked(bytes: &[u8]) -> Result<Self, ProtocolError> {
        if bytes.len() > MAX_CONTROL_FRAME_BYTES {
            return Err(ProtocolError::FrameTooLarge {
                len: bytes.len(),
                max: MAX_CONTROL_FRAME_BYTES,
            });
        }
        let msg: Self =
            serde_json::from_slice(bytes).map_err(|e| ProtocolError::InvalidJson(e.to_string()))?;
        match &msg {
            Self::OpenWindowPair { windows, .. }
                if windows[0].window_id == windows[1].window_id
                    || windows.iter().any(|w| {
                        w.pid <= 0
                            || w.window_id == 0
                            || !(1..=4096).contains(&w.width)
                            || !(1..=4096).contains(&w.height)
                    }) =>
            {
                return Err(ProtocolError::InvalidWindowPair);
            }
            Self::PairInput {
                action:
                    PairAction::Tap {
                        button: MouseButtonKind::Middle,
                        ..
                    },
                ..
            } => {
                return Err(ProtocolError::InvalidWindowPair);
            }
            Self::PairInput {
                action: PairAction::Scroll { dx, dy },
                ..
            } if !dx.is_finite()
                || !dy.is_finite()
                || dx.abs() > MAX_WHEEL_DELTA
                || dy.abs() > MAX_WHEEL_DELTA =>
            {
                return Err(ProtocolError::InvalidWheelDelta);
            }
            Self::TextCommit { text }
            | Self::PairInput {
                action: PairAction::Text { text },
                ..
            } if text.len() > MAX_TEXT_COMMIT_BYTES => {
                return Err(ProtocolError::TextCommitTooLarge {
                    len: text.len(),
                    max: MAX_TEXT_COMMIT_BYTES,
                });
            }
            Self::Unlock { password } if password.0.len() > MAX_TEXT_COMMIT_BYTES => {
                return Err(ProtocolError::TextCommitTooLarge {
                    len: password.0.len(),
                    max: MAX_TEXT_COMMIT_BYTES,
                });
            }
            Self::MouseButton { x, y, .. }
            | Self::PairInput {
                action: PairAction::Tap { x, y, .. },
                ..
            } if !is_valid_unit_coord(*x) || !is_valid_unit_coord(*y) => {
                return Err(ProtocolError::InvalidCoordinate);
            }
            Self::KeyEvent { key_code, .. }
            | Self::PairInput {
                action: PairAction::Key { key_code, .. },
                ..
            } if *key_code > MAX_MAC_KEY_CODE => {
                return Err(ProtocolError::InvalidKeyCode);
            }
            Self::KeyEvent {
                text: Some(text), ..
            } if text.len() > MAX_KEY_TEXT_BYTES => {
                return Err(ProtocolError::TextCommitTooLarge {
                    len: text.len(),
                    max: MAX_KEY_TEXT_BYTES,
                });
            }
            Self::LaunchApp { app_id, .. } if !is_valid_app_id(app_id) => {
                return Err(ProtocolError::InvalidAppId);
            }
            _ => {}
        }
        Ok(msg)
    }
}

impl PointerMessage {
    pub fn decode_checked(bytes: &[u8]) -> Result<Self, ProtocolError> {
        if bytes.len() > MAX_POINTER_FRAME_BYTES {
            return Err(ProtocolError::FrameTooLarge {
                len: bytes.len(),
                max: MAX_POINTER_FRAME_BYTES,
            });
        }
        let msg: Self =
            serde_json::from_slice(bytes).map_err(|e| ProtocolError::InvalidJson(e.to_string()))?;
        match &msg {
            Self::MouseMove { x, y } if !is_valid_unit_coord(*x) || !is_valid_unit_coord(*y) => {
                return Err(ProtocolError::InvalidCoordinate);
            }
            Self::Wheel { dx, dy, across, .. }
                if !dx.is_finite()
                    || !dy.is_finite()
                    || dx.abs() > MAX_WHEEL_DELTA
                    || dy.abs() > MAX_WHEEL_DELTA
                    || across.is_some_and(|width| !(1.0..=MAX_PICTURE_WIDTH).contains(&width)) =>
            {
                return Err(ProtocolError::InvalidWheelDelta);
            }
            _ => {}
        }
        Ok(msg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wheel_may_tell_how_wide_the_picture_is_in_its_own_unit() {
        let decode = |across: &str| {
            let text = format!(r#"{{"type":"wheel","dx":0.0,"dy":3.0,"precise":true{across}}}"#);
            PointerMessage::decode_checked(text.as_bytes())
        };
        let wheel = |across| PointerMessage::Wheel {
            dx: 0.0,
            dy: 3.0,
            precise: true,
            across,
        };
        // A Mac, and an app from before this, tell nothing.
        assert_eq!(decode(""), Ok(wheel(None)));
        assert_eq!(decode(r#","across":1512.0"#), Ok(wheel(Some(1512.0))));
        for bad in ["0.0", "-1512.0", "0.5", "1e30"] {
            assert_eq!(
                decode(&format!(r#","across":{bad}"#)),
                Err(ProtocolError::InvalidWheelDelta),
                "{bad}"
            );
        }
        let sent = serde_json::to_value(wheel(None)).unwrap();
        assert_eq!(sent.get("across"), None);
    }

    #[test]
    fn pair_controls_validate_both_surfaces_and_scoped_input() {
        let decode = |action: serde_json::Value| {
            ControlMessage::decode_checked(
            serde_json::json!({"type":"pair_input", "request_id":4, "window_id":2, "action":action}).to_string().as_bytes())
        };
        assert!(decode(serde_json::json!({"type":"text","text":"你好"})).is_ok());
        assert!(decode(serde_json::json!({"type":"text","text":"你".repeat(171)})).is_err());
        assert!(decode(serde_json::json!({"type":"tap","x":1.1,"y":0.5,"button":"left"})).is_err());
        assert!(decode(serde_json::json!({"type":"key","key_code":256,"modifiers":0})).is_err());
        assert!(decode(serde_json::json!({"type":"scroll","dx":0,"dy":10001})).is_err());
        let w = PairWindow {
            pid: 10,
            window_id: 2,
            width: 600,
            height: 800,
        };
        let open = |other| {
            serde_json::to_vec(&ControlMessage::OpenWindowPair {
                request_id: 4,
                windows: [w, other],
            })
            .unwrap()
        };
        assert!(ControlMessage::decode_checked(&open(w)).is_err());
        assert!(ControlMessage::decode_checked(&open(PairWindow { window_id: 3, ..w })).is_ok());
        assert!(
            ControlMessage::decode_checked(&open(PairWindow {
                window_id: 3,
                width: 0,
                ..w
            }))
            .is_err()
        );
    }

    #[test]
    fn screen_stream_messages_keep_their_names() {
        for (wire, message) in [
            (
                r#"{"type":"screen_codec","version":2}"#,
                ControlMessage::ScreenCodec { version: 2 },
            ),
            (
                r#"{"type":"screen_ack","seq":4294967295}"#,
                ControlMessage::ScreenAck { seq: u32::MAX },
            ),
            (
                r#"{"type":"screen_resend","first":7,"last":9}"#,
                ControlMessage::ScreenResend { first: 7, last: 9 },
            ),
            (
                r#"{"type":"screen_restart"}"#,
                ControlMessage::ScreenRestart,
            ),
        ] {
            assert_eq!(
                ControlMessage::decode_checked(wire.as_bytes()).unwrap(),
                message
            );
            assert_eq!(serde_json::to_string(&message).unwrap(), wire);
        }
    }

    #[test]
    fn a_password_for_the_lock_screen_goes_over_whole_and_never_shows() {
        let unlock = |password: &str| ControlMessage::Unlock {
            password: Password(password.into()),
        };
        let wire = r#"{"type":"unlock","password":"päss \"wörd\""}"#;
        assert_eq!(
            serde_json::to_string(&unlock("päss \"wörd\"")).unwrap(),
            wire
        );
        assert_eq!(
            ControlMessage::decode_checked(wire.as_bytes()).unwrap(),
            unlock("päss \"wörd\"")
        );
        assert!(!format!("{:?}", unlock("hunter2")).contains("hunter2"));
        let longest = "a".repeat(MAX_TEXT_COMMIT_BYTES);
        let decoded = |password: &str| {
            ControlMessage::decode_checked(&serde_json::to_vec(&unlock(password)).unwrap())
        };
        assert_eq!(decoded(&longest), Ok(unlock(&longest)));
        assert!(decoded(&(longest + "a")).is_err());
        assert_eq!(
            ControlMessage::decode_checked(br#"{"type":"takes_unlock"}"#).unwrap(),
            ControlMessage::TakesUnlock
        );
        assert_eq!(
            ControlMessage::decode_checked(br#"{"type":"unlock_tried","entered":true}"#).unwrap(),
            ControlMessage::UnlockTried { entered: true }
        );
    }

    #[test]
    fn application_catalog_messages_roundtrip_and_reject_invalid_ids() {
        let bridge_app: AppSummary = serde_json::from_str(
            r#"{"appId":"org.example.Editor","name":"Editor","running":false}"#,
        )
        .unwrap();
        let messages = [
            ControlMessage::RequestWindows,
            ControlMessage::RequestApps { request_id: 3 },
            ControlMessage::AppList {
                request_id: 3,
                apps: vec![bridge_app],
                done: true,
                error: None,
            },
            ControlMessage::LaunchApp {
                request_id: 4,
                app_id: "org.example.Editor".into(),
            },
            ControlMessage::AppLaunchResult {
                request_id: 4,
                app_id: "org.example.Editor".into(),
                pid: Some(500),
                error: None,
            },
        ];
        for message in messages {
            let bytes = serde_json::to_vec(&message).unwrap();
            assert_eq!(ControlMessage::decode_checked(&bytes).unwrap(), message);
        }
        for app_id in [
            String::new(),
            "x".repeat(MAX_APP_ID_BYTES + 1),
            "bad\napp".into(),
        ] {
            let bytes = serde_json::to_vec(&ControlMessage::LaunchApp {
                request_id: 5,
                app_id,
            })
            .unwrap();
            assert_eq!(
                ControlMessage::decode_checked(&bytes),
                Err(ProtocolError::InvalidAppId)
            );
        }
    }

    #[test]
    fn roundtrips_signal_and_control_messages() {
        let sig = SignalMessage::Offer {
            host_id: "mac-studio".into(),
            device_id: "iphone-17".into(),
            sdp: "v=0\r\n".into(),
        };
        let encoded_sig = serde_json::to_vec(&sig).unwrap();
        let decoded_sig: SignalMessage = serde_json::from_slice(&encoded_sig).unwrap();
        assert_eq!(sig, decoded_sig);

        let ctrl = ControlMessage::Handshake {
            device_id: "iphone-17".into(),
            platform: DevicePlatform::Ios,
            viewport: ViewportSpec {
                width: 1320,
                height: 2868,
                scale: 3.0,
                orientation: Orientation::Portrait,
                virtual_display: true,
            },
        };
        let encoded_ctrl = serde_json::to_vec(&ctrl).unwrap();
        let decoded_ctrl = ControlMessage::decode_checked(&encoded_ctrl).unwrap();
        assert_eq!(ctrl, decoded_ctrl);

        // What controllers send when the person picks how pictures give way.
        assert_eq!(
            ControlMessage::decode_checked(br#"{"type":"video_mode","mode":"sharp"}"#).unwrap(),
            ControlMessage::VideoMode {
                mode: VideoMode::Sharp
            }
        );
        assert_eq!(
            ControlMessage::decode_checked(br#"{"type":"privacy_screen","enabled":true}"#).unwrap(),
            ControlMessage::PrivacyScreen {
                enabled: true,
                at_the_mac: false,
            }
        );
        // A host from before says nothing about typing on its lock screen: it cannot.
        assert_eq!(
            ControlMessage::decode_checked(br#"{"type":"session_locked","locked":true}"#).unwrap(),
            ControlMessage::SessionLocked {
                locked: true,
                controllable: false
            }
        );

        let list = ControlMessage::WindowList {
            windows: vec![WindowSummary {
                window_id: 42,
                pid: 1001,
                app_name: "Safari".into(),
                title: "Docs".into(),
                is_on_virtual_display: true,
            }],
            error: None,
        };
        let encoded_list = serde_json::to_vec(&list).unwrap();
        assert_eq!(ControlMessage::decode_checked(&encoded_list).unwrap(), list);

        let hello = SignalMessage::ConnectHello {
            host_id: "mac-studio".into(),
            device_id: "iphone-17".into(),
            device_cert_json: None,
            known_revocation_seq: None,
            resume: false,
        };
        let encoded_hello = serde_json::to_vec(&hello).unwrap();
        assert_eq!(
            serde_json::from_slice::<SignalMessage>(&encoded_hello).unwrap(),
            hello
        );

        let challenge = SignalMessage::ConnectChallenge {
            host_id: "mac-studio".into(),
            device_id: "iphone-17".into(),
            nonce_b64: "AAAA".into(),
            host_pubkey_b64: "BBBB".into(),
            host_sig_b64: "CCCC".into(),
            resume: false,
        };
        let encoded_ch = serde_json::to_vec(&challenge).unwrap();
        assert_eq!(
            serde_json::from_slice::<SignalMessage>(&encoded_ch).unwrap(),
            challenge
        );
    }

    #[test]
    fn window_list_error_field_roundtrips_and_stays_wire_compatible() {
        let with_error = ControlMessage::WindowList {
            windows: vec![WindowSummary {
                window_id: 7,
                pid: 321,
                app_name: "Finder".into(),
                title: "Home".into(),
                is_on_virtual_display: false,
            }],
            error: Some("无法获取窗口列表".into()),
        };
        let bytes = serde_json::to_vec(&with_error).unwrap();
        assert_eq!(ControlMessage::decode_checked(&bytes).unwrap(), with_error);

        // A frame from an old sender without the field decodes with no error.
        let legacy = br#"{"type":"window_list","windows":[]}"#;
        assert_eq!(
            ControlMessage::decode_checked(legacy).unwrap(),
            ControlMessage::WindowList {
                windows: Vec::new(),
                error: None,
            }
        );

        // A successful frame omits the key entirely on the wire.
        let success = serde_json::to_string(&ControlMessage::WindowList {
            windows: Vec::new(),
            error: None,
        })
        .unwrap();
        assert!(!success.contains("error"));
    }

    #[test]
    fn a_long_commit_splits_between_characters_into_pieces_the_host_accepts() {
        // 600 Chinese characters are 1,800 bytes; the emoji sits across the 512-byte mark.
        for text in ["字".repeat(600), "a".repeat(510) + "👋" + &"好".repeat(400)] {
            let pieces: Vec<&str> = text_commit_chunks(&text).collect();
            assert_eq!(pieces.concat(), text);
            for piece in &pieces {
                let frame = serde_json::to_vec(&ControlMessage::TextCommit {
                    text: (*piece).into(),
                })
                .unwrap();
                ControlMessage::decode_checked(&frame).unwrap();
            }
        }
        let lengths: Vec<usize> = text_commit_chunks(&"字".repeat(600))
            .map(|piece| piece.chars().count())
            .collect();
        assert_eq!(lengths, [170, 170, 170, 90]);
        assert_eq!(text_commit_chunks("").count(), 0);
    }

    #[test]
    fn a_mouse_button_carries_an_optional_click_count() {
        let older = br#"{"type":"mouse_button","x":0.5,"y":0.5,"button":"left","action":"down"}"#;
        let decoded = ControlMessage::decode_checked(older).unwrap();
        assert!(matches!(
            decoded,
            ControlMessage::MouseButton { clicks: None, .. }
        ));
        // Without a count nothing changes on the wire, and a host that predates it ignores it.
        assert_eq!(
            serde_json::to_string(&decoded).unwrap().as_bytes(),
            older.as_slice()
        );
        let counted = br#"{"type":"mouse_button","x":0.5,"y":0.5,"button":"left","action":"down","clicks":2,"later":1}"#;
        assert!(matches!(
            ControlMessage::decode_checked(counted).unwrap(),
            ControlMessage::MouseButton {
                clicks: Some(2),
                ..
            }
        ));
    }

    #[test]
    fn rejects_oversized_text_commit_and_non_finite_coords() {
        let too_long = ControlMessage::TextCommit {
            text: "字".repeat(171), // 513 UTF-8 bytes
        };
        let bytes = serde_json::to_vec(&too_long).unwrap();
        assert_eq!(
            ControlMessage::decode_checked(&bytes),
            Err(ProtocolError::TextCommitTooLarge {
                len: 513,
                max: MAX_TEXT_COMMIT_BYTES
            })
        );

        let exact_max = ControlMessage::TextCommit {
            text: "a".repeat(MAX_TEXT_COMMIT_BYTES),
        };
        let ok_bytes = serde_json::to_vec(&exact_max).unwrap();
        assert_eq!(
            ControlMessage::decode_checked(&ok_bytes).unwrap(),
            exact_max
        );

        let neg_coord =
            serde_json::to_vec(&PointerMessage::MouseMove { x: -0.01, y: 0.5 }).unwrap();
        assert_eq!(
            PointerMessage::decode_checked(&neg_coord),
            Err(ProtocolError::InvalidCoordinate)
        );

        let over_coord =
            serde_json::to_vec(&PointerMessage::MouseMove { x: 1.01, y: 0.5 }).unwrap();
        assert_eq!(
            PointerMessage::decode_checked(&over_coord),
            Err(ProtocolError::InvalidCoordinate)
        );

        let raw_nan = br#"{"type":"mouse_move","x":1e999,"y":0.5}"#;
        assert!(PointerMessage::decode_checked(raw_nan).is_err());

        let oversized_ptr = vec![b' '; MAX_POINTER_FRAME_BYTES + 1];
        assert_eq!(
            PointerMessage::decode_checked(&oversized_ptr),
            Err(ProtocolError::FrameTooLarge {
                len: MAX_POINTER_FRAME_BYTES + 1,
                max: MAX_POINTER_FRAME_BYTES
            })
        );

        let extreme_wheel = serde_json::to_vec(&PointerMessage::Wheel {
            dx: 0.0,
            dy: 1e30,
            precise: true,
            across: None,
        })
        .unwrap();
        assert_eq!(
            PointerMessage::decode_checked(&extreme_wheel),
            Err(ProtocolError::InvalidWheelDelta)
        );

        let long_key_text = serde_json::to_vec(&ControlMessage::KeyEvent {
            key_code: 0,
            modifiers: 0,
            action: KeyAction::Down,
            text: Some("a".repeat(MAX_KEY_TEXT_BYTES + 1)),
        })
        .unwrap();
        assert!(ControlMessage::decode_checked(&long_key_text).is_err());

        let bad_key = serde_json::to_vec(&ControlMessage::KeyEvent {
            key_code: 0x1FFF,
            modifiers: 0,
            action: KeyAction::Down,
            text: None,
        })
        .unwrap();
        assert_eq!(
            ControlMessage::decode_checked(&bad_key),
            Err(ProtocolError::InvalidKeyCode)
        );
    }

    #[test]
    fn signal_v2_messages_and_legacy_connect_hello_roundtrip() {
        let legacy_json = br#"{"type":"connect_hello","host_id":"mac-1","device_id":"dev-1"}"#;
        let decoded: SignalMessage = serde_json::from_slice(legacy_json).unwrap();
        assert_eq!(
            decoded,
            SignalMessage::ConnectHello {
                host_id: "mac-1".into(),
                device_id: "dev-1".into(),
                device_cert_json: None,
                known_revocation_seq: None,
                resume: false,
            }
        );

        let v2_msgs = vec![
            SignalMessage::AuthSession {
                session_token: "tok-1".into(),
                device_id: "dev-1".into(),
                actor: DeviceActor::Host,
                last_revocation_seq: 3,
            },
            SignalMessage::RevocationAck { applied_seq: 5 },
            SignalMessage::DevicePresenceChanged {
                device_id: "dev-1".into(),
                online: true,
                last_seen_at: 1_733_280_000,
                sharing_enabled: true,
            },
            SignalMessage::DeviceRenamed {
                device_id: "dev-1".into(),
                display_name: "Studio Mac".into(),
            },
        ];
        for msg in v2_msgs {
            let encoded = serde_json::to_vec(&msg).unwrap();
            let roundtrip: SignalMessage = serde_json::from_slice(&encoded).unwrap();
            assert_eq!(msg, roundtrip);
        }
    }
}
