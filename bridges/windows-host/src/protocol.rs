//! Line oriented JSON IPC, identical in shape to the macOS bridge.

use serde::{Deserialize, Serialize};

pub const OP_LIST_APPS: &str = "list_apps";
pub const OP_LAUNCH_APP: &str = "launch_app";
pub const OP_LIST_WINDOWS: &str = "list_windows";
pub const OP_CHECK_PERMISSIONS: &str = "check_permissions";
pub const OP_START_WINDOW_MEDIA: &str = "start_window_media";
pub const OP_STOP_MEDIA: &str = "stop_media";
pub const OP_REQUEST_KEYFRAME: &str = "request_keyframe";
pub const OP_SET_CLIPBOARD: &str = "set_clipboard";
pub const OP_INJECT_WINDOW_ACTION: &str = "inject_window_action";
pub const OP_RELEASE_STUCK_INPUTS: &str = "release_stuck_inputs";

/// One input action for the selected window.
///
/// The coordinates are normalized to the window (`0..=1`), the key codes and
/// modifier masks keep the macOS semantics the controller already speaks.
///
/// The wire shape is pinned by `shared/window_action_examples.json`, which the
/// host daemon also asserts against: the two sides of the bridge are separate
/// crates, so the shared file is what keeps the field names in step.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum WindowAction {
    Move {
        x: f64,
        y: f64,
    },
    Button {
        x: f64,
        y: f64,
        button: String,
        down: bool,
    },
    Wheel {
        dx: f64,
        dy: f64,
        precise: bool,
    },
    Key {
        key_code: u16,
        modifiers: u64,
        down: bool,
    },
    Text {
        text: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BridgePermissions {
    pub screen_recording: bool,
    pub accessibility: bool,
    pub screen_locked: bool,
}

/// A request line. Unknown fields are ignored, so a request can never smuggle
/// an extra path or command line into the bridge.
#[derive(Debug, Clone, Deserialize)]
pub struct BridgeRequest {
    pub id: u64,
    pub op: String,
    #[serde(rename = "appId", default)]
    pub app_id: Option<String>,
    #[serde(default)]
    pub pid: Option<i32>,
    #[serde(rename = "windowID", default)]
    pub window_id: Option<u32>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub action: Option<WindowAction>,
}

/// A response line: `{"id":…, "ok":…, "data":…, "error":…}`.
#[derive(Debug, Clone, Serialize)]
pub struct BridgeResponse<T: Serialize> {
    pub id: u64,
    pub ok: bool,
    pub data: Option<T>,
    pub error: Option<String>,
}

impl<T: Serialize> BridgeResponse<T> {
    pub fn ok(id: u64, data: T) -> Self {
        Self {
            id,
            ok: true,
            data: Some(data),
            error: None,
        }
    }

    pub fn err(id: u64, error: impl Into<String>) -> Self {
        Self {
            id,
            ok: false,
            data: None,
            error: Some(error.into()),
        }
    }
}

/// One entry of the `list_apps` result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppEntryView {
    pub app_id: String,
    pub name: String,
    pub running: bool,
}

/// A visible window in hostd's bridge IPC format.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowEntryView {
    #[serde(rename = "windowID")]
    pub window_id: u32,
    pub pid: i32,
    pub app_name: String,
    pub title: String,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub was_fullscreen: bool,
    pub was_minimized: bool,
    pub is_on_virtual_display: bool,
}

/// Parses one request line.
///
/// A line that is not a JSON object is reported as an error instead of being
/// dropped silently, so a broken controller does not block on a timeout.
pub fn decode_request(line: &str) -> Result<BridgeRequest, String> {
    serde_json::from_str::<BridgeRequest>(line).map_err(|err| format!("invalid request: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The canonical window-action wire shapes, shared with the host daemon.
    const EXAMPLES: &str = include_str!("../../../shared/window_action_examples.json");

    /// Every canonical example must decode here and survive a round trip.
    ///
    /// The host daemon builds the same JSON on its side, so a field renamed on
    /// one side only would make every key press fail to decode.
    #[test]
    fn canonical_window_actions_decode_and_round_trip() {
        let examples: Vec<serde_json::Value> = serde_json::from_str(EXAMPLES).unwrap();
        assert!(!examples.is_empty());
        for example in examples {
            let action: WindowAction = serde_json::from_value(example.clone())
                .unwrap_or_else(|err| panic!("cannot decode {example}: {err}"));
            let encoded = serde_json::to_value(&action).unwrap();
            assert_eq!(encoded, example, "the action must round trip unchanged");
        }
    }

    #[test]
    fn decodes_app_id_in_camel_case() {
        let request = decode_request(r#"{"id":7,"op":"launch_app","appId":"abc"}"#).unwrap();
        assert_eq!(request.id, 7);
        assert_eq!(request.op, "launch_app");
        assert_eq!(request.app_id.as_deref(), Some("abc"));
    }

    #[test]
    fn request_requires_id_and_op() {
        assert!(decode_request(r#"{"op":"list_apps"}"#).is_err());
        assert!(decode_request(r#"{"id":1}"#).is_err());
    }

    #[test]
    fn ignores_unknown_request_fields() {
        let request = decode_request(
            r#"{"id":1,"op":"launch_app","appId":"abc","path":"C:\\Windows\\System32\\cmd.exe"}"#,
        )
        .unwrap();
        assert_eq!(request.app_id.as_deref(), Some("abc"));
    }

    #[test]
    fn serialises_response_like_the_macos_bridge() {
        let response = BridgeResponse::ok(
            3u64,
            AppEntryView {
                app_id: "0123456789abcdef".into(),
                name: "Notepad".into(),
                running: false,
            },
        );
        let encoded = serde_json::to_string(&response).unwrap();
        assert_eq!(
            encoded,
            r#"{"id":3,"ok":true,"data":{"appId":"0123456789abcdef","name":"Notepad","running":false},"error":null}"#
        );
    }

    #[test]
    fn successful_launch_payload_is_the_numeric_pid_expected_by_hostd() {
        let response = BridgeResponse::ok(9u64, 1234i32);
        assert_eq!(
            serde_json::to_string(&response).unwrap(),
            r#"{"id":9,"ok":true,"data":1234,"error":null}"#
        );
    }

    #[test]
    fn error_response_has_no_data() {
        let response = BridgeResponse::<serde_json::Value>::err(4, "boom");
        assert_eq!(
            serde_json::to_string(&response).unwrap(),
            r#"{"id":4,"ok":false,"data":null,"error":"boom"}"#
        );
    }
}
