//! Input events captured from a native remote-application video view.
//!
//! The macOS controller can run as a resident "remote application" bundle that
//! shows one remote application in its own window (the Parallels-style
//! experience). That window must forward the user's pointer, button, wheel and
//! keyboard activity to the host, which injects it into the remote window.
//!
//! The registry here is the meeting point between the two sides: the native
//! view publishes an event for the stream it renders, and the controller
//! session that owns that stream consumes it. The mapping is keyed by the
//! native stream id so several windows can never cross-talk.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

/// One input event captured from a native video view.
///
/// Pointer coordinates are normalized to the rendered video rectangle
/// (`0..=1`), which is the space the host maps back onto the remote window.
#[derive(Debug, Clone, PartialEq)]
pub enum ViewInputEvent {
    PointerMove {
        x: f64,
        y: f64,
    },
    Button {
        x: f64,
        y: f64,
        button: String,
        down: bool,
        /// How many clicks in a row this is, when the view knows.
        clicks: Option<u8>,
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
        /// What the controller's keyboard layout types for this key, when it is typing.
        text: Option<String>,
    },
    Text {
        text: String,
    },
}

impl ViewInputEvent {
    /// A button as the native view reports it: 0, 1, 2 are left, right, middle; a count of 0 is none.
    pub fn native_button(x: f64, y: f64, button: u32, down: u32, clicks: u32) -> Self {
        let button = match button {
            1 => "right",
            2 => "middle",
            _ => "left",
        };
        Self::Button {
            x,
            y,
            button: button.into(),
            down: down != 0,
            clicks: (clicks > 0).then(|| clicks.min(u8::MAX.into()) as u8),
        }
    }
}

/// Sink that consumes the input events of one stream.
pub type InputSink = Arc<dyn Fn(ViewInputEvent) + Send + Sync>;

fn sinks() -> &'static Mutex<HashMap<String, InputSink>> {
    static SINKS: OnceLock<Mutex<HashMap<String, InputSink>>> = OnceLock::new();
    SINKS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn handles() -> &'static Mutex<HashMap<usize, String>> {
    static HANDLES: OnceLock<Mutex<HashMap<usize, String>>> = OnceLock::new();
    HANDLES.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Registers the sink that receives the input events of `stream_id`.
///
/// A later registration replaces the earlier one, so a reconnecting session
/// never leaves a stale sink behind.
pub fn set_input_sink(stream_id: &str, sink: InputSink) {
    if stream_id.is_empty() {
        return;
    }
    sinks().lock().unwrap().insert(stream_id.to_owned(), sink);
}

/// Removes the sink of `stream_id`.
pub fn clear_input_sink(stream_id: &str) {
    sinks().lock().unwrap().remove(stream_id);
}

/// Delivers one event to the sink of `stream_id`.
pub fn publish(stream_id: &str, event: ViewInputEvent) {
    let sink = sinks().lock().unwrap().get(stream_id).cloned();
    if let Some(sink) = sink {
        sink(event);
    }
}

/// Allocates a stable, non-zero handle for one native video view.
///
/// The handle travels to the native side as the callback's `user_data` and
/// maps back to the stream the view currently renders. Handles are never
/// reused: a native callback that is still in flight when a view is torn
/// down must not resolve against a later view's stream.
pub fn allocate_handle() -> usize {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1);
    let handle = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    handles().lock().unwrap().insert(handle, String::new());
    handle
}

/// Binds a handle to the stream its view renders.
pub fn bind_handle(handle: usize, stream_id: &str) {
    handles()
        .lock()
        .unwrap()
        .insert(handle, stream_id.to_owned());
}

/// Returns the stream a handle currently renders.
pub fn stream_for_handle(handle: usize) -> Option<String> {
    let map = handles().lock().unwrap();
    map.get(&handle).filter(|id| !id.is_empty()).cloned()
}

/// Releases a handle and its stream binding.
pub fn release_handle(handle: usize) {
    handles().lock().unwrap().remove(&handle);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn events_reach_the_sink_of_their_stream_only() {
        let hits = Arc::new(AtomicUsize::new(0));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (counter, log) = (Arc::clone(&hits), Arc::clone(&seen));
        set_input_sink(
            "stream-a",
            Arc::new(move |event| {
                counter.fetch_add(1, Ordering::Relaxed);
                log.lock().unwrap().push(event);
            }),
        );

        publish("stream-b", ViewInputEvent::PointerMove { x: 0.5, y: 0.5 });
        assert_eq!(
            hits.load(Ordering::Relaxed),
            0,
            "another stream must not receive it"
        );

        publish("stream-a", ViewInputEvent::PointerMove { x: 0.25, y: 0.75 });
        assert_eq!(hits.load(Ordering::Relaxed), 1);
        assert_eq!(
            seen.lock().unwrap()[0],
            ViewInputEvent::PointerMove { x: 0.25, y: 0.75 }
        );

        clear_input_sink("stream-a");
        publish("stream-a", ViewInputEvent::PointerMove { x: 0.1, y: 0.1 });
        assert_eq!(
            hits.load(Ordering::Relaxed),
            1,
            "a cleared sink receives nothing"
        );
    }

    #[test]
    fn a_native_button_keeps_its_name_and_click_count() {
        for (code, name, count, clicks) in [
            (0, "left", 2, Some(2)),
            (1, "right", 0, None),
            (2, "middle", 300, Some(255)),
        ] {
            assert_eq!(
                ViewInputEvent::native_button(0.5, 0.25, code, 1, count),
                ViewInputEvent::Button {
                    x: 0.5,
                    y: 0.25,
                    button: name.into(),
                    down: true,
                    clicks,
                }
            );
        }
    }

    #[test]
    fn a_handle_resolves_to_its_stream_only_while_bound() {
        let handle = allocate_handle();
        assert_eq!(
            stream_for_handle(handle),
            None,
            "an unbound handle has no stream"
        );
        bind_handle(handle, "stream-c");
        assert_eq!(stream_for_handle(handle).as_deref(), Some("stream-c"));
        release_handle(handle);
        assert_eq!(stream_for_handle(handle), None);
    }
}
