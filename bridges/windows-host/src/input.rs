//! Window-targeted input injection for the Windows host bridge.
//!
//! The controller sends the same macOS-semantic input messages the macOS
//! bridge already understands (`openuu-core` `InputStateTracker` -> hostd
//! `inject_window_action`): normalized 0..1 window coordinates, Mac virtual
//! key codes with `CGEventFlags` modifier masks, signed wheel deltas and
//! UTF-8 text commits. This module translates them into Win32 `SendInput`
//! calls targeted at one specific top-level window.
//!
//! # Integration contract (hostd)
//!
//! hostd addresses the target by `(pid, windowID)` — the same pair the
//! macOS bridge already accepts — and sends window-relative coordinates as
//! fixed point in `0..=65536`, dividing by [`WINDOW_INPUT_EXTENT`] before
//! they reach the bridge. The bridge resolves its own `windowID` token back
//! to an `HWND` through `WindowsPlatform::capture_target` (untouched in
//! `win.rs`), then drives this module with:
//!
//! * [`WindowTarget::new`]`(hwnd as usize, pid as u32)` — the resolved
//!   handle plus the owner PID verified at resolution time;
//! * [`WindowInputInjector::move_to`] / `button` / `wheel` — normalized
//!   `0..=1` coordinates (use [`unit_from_fixed65k`] for raw fixed point);
//! * [`WindowInputInjector::key`]`(key_code, modifiers, down)` — unchanged
//!   macOS key-code/modifier semantics;
//! * [`WindowInputInjector::text`] — the text commit string.
//!
//! # Targeting contract
//!
//! **An `HWND` plus a PID is not a stable identity**: Windows recycles
//! window handles after the owner dies, and the owner is only re-checked per
//! dispatch. The caller therefore also holds the `GraphicsCaptureItem`
//! generation for this window (its `Closed` event is the authoritative
//! termination signal). Every dispatch re-validates
//!
//! 1. the input desktop is still the interactive `Default` desktop
//!    (`OpenInputDesktop` + name check), because hostd's lock polling has
//!    gaps and a cached permission state is never trusted;
//! 2. the window still exists, is visible, is not minimized, and its owner
//!    PID is unchanged;
//! 3. its *current* `GetWindowRect` bounds (physical pixels, read under a
//!    per-monitor-v2 DPI context, so negative multi-monitor origins are
//!    exact) are used to map the 0..1 coordinates;
//! 4. before keyboard or text input, the foreground root window is the
//!    target (otherwise one `SetForegroundWindow` attempt is made; if
//!    Windows refuses, the injection is refused too — typing into the wrong
//!    application is worse than not typing).
//!
//! On any refusal the injector releases everything it previously injected
//! (best-effort, mirroring the macOS `releaseAll`) before returning the
//! error, so a failed session never leaves a Ctrl key or mouse button stuck
//! down. [`WindowInputInjector::stop`] does the same explicitly, and the
//! same happens on `Drop`.
//!
//! # Modifier semantics
//!
//! Controller `modifiers` values are `CGEventFlags` masks. A mask carries no
//! left/right information, so synthesized modifiers use the left Windows
//! keys (`VK_LSHIFT`, `VK_LCONTROL`, `VK_LMENU`). Mac Command is mapped to
//! Windows Control (Cmd-C becomes Ctrl-C); Mac Control maps to Control as
//! well, so Cmd and Ctrl chords share one ref-counted `VK_LCONTROL` instead
//! of emitting a conflicting down/up pair. When the key code itself is a
//! modifier key, its own mask bit is ignored and the *directly pressed*
//! side-preserving key is injected. Modifier holds are tracked with
//! reference counts keyed by `(VK, extended)`; a key-up whose count is zero
//! is dropped, so no unbalanced key-up/down event can be emitted. The
//! modifiers a chord synthesized are recorded per held main key, and the
//! key-up consumes exactly that record — the up event's own mask carries
//! nothing useful, because macOS stops flagging a modifier the moment it is
//! physically released and never sends the modifier key itself.
//!
//! # Remaining races and OS restrictions (do not claim otherwise)
//!
//! * A window closed between the per-dispatch PID check and `SendInput` and
//!   immediately reused by another process can still receive the first
//!   batch; the check-then-inject gap cannot be closed atomically. The
//!   caller's `GraphicsCaptureItem` Closed event is the strongest
//!   termination signal and must be treated as authoritative.
//! * `SetForegroundWindow` is subject to the Windows foreground lock and
//!   fails when the user interacts with another window at that moment.
//! * Injected input is dropped by UIPI when the foreground process is
//!   elevated and the bridge is not; `SendInput` then injects fewer events
//!   than requested, reported as [`InputError::InjectionBlocked`].
//! * The mouse is a single system-wide resource: the local user moving the
//!   cursor between validation and injection can shift a click. Between
//!   batches of one message the desktop gate re-runs and aborts the rest.
//! * Only keys present in [`map_mac_key`] are injectable. The Mac Fn key and
//!   JIS-specific keys have no `SendInput` equivalent. The Windows logo key
//!   is not reachable through the macOS key-code namespace (use Ctrl+Esc).
//! * Keypad Enter is injected as an extended `VK_RETURN`; the Mac keypad
//!   equals key has no Windows equivalent.
//!
//! No code in this module performs `SendInput` in automated tests: the Win32
//! executor is only compiled for `cfg(windows)`, and all planning logic is
//! covered by pure unit tests that never touch the OS.

use std::collections::HashMap;

/// Wire-coordinate extent used by hostd (`WINDOW_INPUT_EXTENT`): hostd keeps
/// window-relative coordinates as fixed point in `0..=65536` and divides by
/// this constant before the bridge sees them.
pub const WINDOW_INPUT_EXTENT: f64 = 65_536.0;

/// Mirrors `openuu-core::protocol::MAX_MAC_KEY_CODE`.
pub const MAX_MAC_KEY_CODE: u16 = 0xFF;

/// Mirrors `openuu-core::protocol::MAX_TEXT_COMMIT_BYTES`.
pub const MAX_TEXT_COMMIT_BYTES: usize = 512;

/// macOS precise wheel deltas are pixels; this is the Windows line length
/// they are divided into (the 32 px per line baseline Windows applications
/// apply for smooth scrolling).
const PIXELS_PER_WHEEL_LINE: f64 = 32.0;

/// Raw Win32 wheel units per line. Windows reports one notch as
/// `WHEEL_DELTA` (120) raw units and the default scroll rate is 3 lines per
/// notch, so one line is `WHEEL_DELTA / 3` = 40 raw units.
const RAW_WHEEL_UNITS_PER_LINE: f64 = 40.0;

/// Controller wheel deltas are clamped like the macOS bridge
/// (`PointerMath.clampedWheelDelta`, ±10_000).
const MAX_WHEEL_DELTA: f64 = 10_000.0;

/// Maximum UTF-16 code units per injected text chunk, mirroring the macOS
/// bridge (`PointerMath.utf16Chunks` default limit of 20).
const MAX_TEXT_CHUNK_UNITS: usize = 20;

/// Upper bound for one `SendInput` call when a message spans several
/// batches; batches are merged up to this size, never split.
pub const MAX_SEND_BATCH: usize = 64;

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputError {
    /// Window bounds are not usable for mapping (zero/negative or non-finite).
    InvalidWindowBounds,
    /// A normalized coordinate or wheel delta was not finite.
    NonFiniteInput,
    /// Text commit exceeded the protocol byte budget.
    TextCommitTooLarge,
    /// Normalized coordinate outside `[0.0, 1.0]`.
    CoordinateOutOfRange,
    /// A coordinate outside `SendInput`'s `0..=65535` absolute space.
    AbsoluteCoordinateOverflow,
    /// The key code has no Windows equivalent.
    UnmappedKeyCode(u16),
    /// Text contains a lone UTF-16 surrogate (impossible for valid UTF-8).
    InvalidUnicodeText,
    /// `OpenInputDesktop` failed or the input desktop is not `Default`.
    InputDesktopUnavailable,
    /// The target window no longer exists (or has no on-screen bounds).
    TargetClosed,
    /// The target window's owner PID differs from the expected PID.
    OwnerChanged { expected: u32, actual: u32 },
    /// The target window is hidden or minimized.
    TargetHidden,
    /// The target could not be brought to the foreground.
    FocusLost,
    /// `SendInput` injected fewer events than requested (UIPI / secure
    /// desktop / focus race). Everything previously injected is released.
    /// A zero-return from `SendInput` is reported through this variant too.
    InjectionBlocked {
        injected: u32,
        requested: u32,
        last_error: u32,
    },
}

impl std::fmt::Display for InputError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidWindowBounds => write!(f, "window bounds must be finite and positive"),
            Self::NonFiniteInput => write!(f, "input value must be finite"),
            Self::TextCommitTooLarge => {
                write!(f, "text commit exceeds {MAX_TEXT_COMMIT_BYTES} bytes")
            }
            Self::CoordinateOutOfRange => {
                write!(f, "normalized coordinate must be within 0.0..=1.0")
            }
            Self::AbsoluteCoordinateOverflow => write!(f, "absolute coordinate exceeds 65535"),
            Self::UnmappedKeyCode(code) => {
                write!(f, "mac key code {code:#06x} has no Windows equivalent")
            }
            Self::InvalidUnicodeText => write!(f, "text contains an unpaired UTF-16 surrogate"),
            Self::InputDesktopUnavailable => {
                write!(f, "the interactive Default input desktop is not accessible")
            }
            Self::TargetClosed => write!(f, "the target window no longer exists"),
            Self::OwnerChanged { expected, actual } => {
                write!(f, "window owner changed from {expected} to {actual}")
            }
            Self::TargetHidden => write!(f, "the target window is hidden or minimized"),
            Self::FocusLost => write!(f, "the target window could not take keyboard focus"),
            Self::InjectionBlocked {
                injected,
                requested,
                last_error,
            } => write!(
                f,
                "SendInput injected {injected} of {requested} events (last error {last_error}); \
                 input was refused or dropped (UIPI or secure desktop)"
            ),
        }
    }
}

impl std::error::Error for InputError {}

// ---------------------------------------------------------------------------
// Targeting and coordinate helpers
// ---------------------------------------------------------------------------

/// The resolved injection target: window handle plus the owner PID the
/// caller verified. Held alongside the caller's `GraphicsCaptureItem`
/// generation, which remains the authoritative liveness signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowTarget {
    /// Raw `HWND` value.
    pub hwnd: usize,
    /// Owner PID at resolution time.
    pub expected_pid: u32,
}

impl WindowTarget {
    pub fn new(hwnd: usize, expected_pid: u32) -> Result<Self, InputError> {
        if hwnd == 0 {
            return Err(InputError::TargetClosed);
        }
        if expected_pid == 0 {
            return Err(InputError::OwnerChanged {
                expected: 0,
                actual: 0,
            });
        }
        Ok(Self { hwnd, expected_pid })
    }
}

/// Current on-screen bounds of a window, in physical pixels. May start on a
/// negative virtual-desktop origin.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowBounds {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// Converts a hostd fixed-point coordinate (`0..=65536`) into the normalized
/// `0..=1` value this module expects. `65535/65536` maps to the rightmost
/// (bottom-most) pixel, mirroring `openuu-core::input::map_to_display`.
#[must_use]
pub fn unit_from_fixed65k(value: f64) -> f64 {
    value / WINDOW_INPUT_EXTENT
}

/// Validates a normalized coordinate and maps it to an absolute pixel inside
/// the window's current bounds. Semantics mirror `openuu-core::input`
/// `map_to_display`: `value * extent` clamped to `[0, extent - 1]`, then
/// rounded onto the integer pixel grid of the rect.
fn map_unit_to_window_pixel(value: f64, origin: f64, extent: f64) -> Result<i32, InputError> {
    if !value.is_finite() {
        return Err(InputError::NonFiniteInput);
    }
    if !(0.0..=1.0).contains(&value) {
        return Err(InputError::CoordinateOutOfRange);
    }
    if !extent.is_finite() || !origin.is_finite() || extent <= 0.0 {
        return Err(InputError::InvalidWindowBounds);
    }
    let max_offset = (extent - 1.0).max(0.0);
    let offset = (value * extent).min(max_offset);
    let pixel = origin + offset;
    if !pixel.is_finite() || pixel < f64::from(i32::MIN) || pixel > f64::from(i32::MAX) {
        return Err(InputError::InvalidWindowBounds);
    }
    Ok(pixel.round() as i32)
}

/// Layout of the Windows virtual desktop (all monitors). Reported by
/// `GetSystemMetrics(SM_XVIRTUALSCREEN ..)`; origins may be negative.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VirtualScreen {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// Converts physical-pixel coordinates into the `0..=65535` normalized
/// absolute space `SendInput` uses with `MOUSEEVENTF_ABSOLUTE |
/// MOUSEEVENTF_VIRTUALDESK`.
fn virtual_screen_norm(x: i32, y: i32, screen: &VirtualScreen) -> Result<(u16, u16), InputError> {
    if screen.width <= 1 || screen.height <= 1 {
        return Err(InputError::InvalidWindowBounds);
    }
    let norm = |value: i32, origin: i32, extent: i32| -> Result<u16, InputError> {
        let scaled = i64::from(value - origin) * 65_535 / (i64::from(extent) - 1);
        if scaled < 0 || scaled > i64::from(u16::MAX) {
            return Err(InputError::AbsoluteCoordinateOverflow);
        }
        Ok(scaled as u16)
    };
    Ok((
        norm(x, screen.x, screen.width)?,
        norm(y, screen.y, screen.height)?,
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WheelAxis {
    Vertical,
    Horizontal,
}

/// A Windows virtual key with the side/extended identity that keeps
/// down/up pairs balanced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WinKey {
    Back,
    Tab,
    Return,
    Escape,
    Space,
    Prior,
    Next,
    End,
    Home,
    Left,
    Up,
    Right,
    Down,
    Insert,
    Delete,
    CapsLock,
    F1,
    F2,
    F3,
    F4,
    F5,
    F6,
    F7,
    F8,
    F9,
    F10,
    F11,
    F12,
    F13,
    F14,
    F15,
    F16,
    F17,
    F18,
    F19,
    F20,
    NumLock,
    Numpad(u8),
    Multiply,
    Add,
    Subtract,
    Decimal,
    Divide,
    KeypadEnter,
    LShift,
    RShift,
    LControl,
    RControl,
    LMenu,
    RMenu,
    VolumeMute,
    VolumeDown,
    VolumeUp,
    Char(u8),
    OemSemicolon,
    OemPlus,
    OemComma,
    OemMinus,
    OemPeriod,
    OemQuestion,
    OemTilde,
    OemOpenBrackets,
    OemPipe,
    OemCloseBrackets,
    OemQuotes,
    Oem102,
}

impl WinKey {
    /// Windows virtual-key code.
    #[must_use]
    pub fn vk(self) -> u16 {
        match self {
            Self::Back => 0x08,
            Self::Tab => 0x09,
            Self::Return | Self::KeypadEnter => 0x0D,
            Self::Escape => 0x1B,
            Self::Space => 0x20,
            Self::Prior => 0x21,
            Self::Next => 0x22,
            Self::End => 0x23,
            Self::Home => 0x24,
            Self::Left => 0x25,
            Self::Up => 0x26,
            Self::Right => 0x27,
            Self::Down => 0x28,
            Self::Insert => 0x2D,
            Self::Delete => 0x2E,
            Self::CapsLock => 0x14,
            Self::F1 => 0x70,
            Self::F2 => 0x71,
            Self::F3 => 0x72,
            Self::F4 => 0x73,
            Self::F5 => 0x74,
            Self::F6 => 0x75,
            Self::F7 => 0x76,
            Self::F8 => 0x77,
            Self::F9 => 0x78,
            Self::F10 => 0x79,
            Self::F11 => 0x7A,
            Self::F12 => 0x7B,
            Self::F13 => 0x7C,
            Self::F14 => 0x7D,
            Self::F15 => 0x7E,
            Self::F16 => 0x7F,
            Self::F17 => 0x80,
            Self::F18 => 0x81,
            Self::F19 => 0x82,
            Self::F20 => 0x83,
            Self::NumLock => 0x90,
            Self::Numpad(digit) => u16::from(0x60 + digit),
            Self::Multiply => 0x6A,
            Self::Add => 0x6B,
            Self::Subtract => 0x6D,
            Self::Decimal => 0x6E,
            Self::Divide => 0x6F,
            Self::LShift => 0xA0,
            Self::RShift => 0xA1,
            Self::LControl => 0xA2,
            Self::RControl => 0xA3,
            Self::LMenu => 0xA4,
            Self::RMenu => 0xA5,
            Self::VolumeMute => 0xAD,
            Self::VolumeDown => 0xAE,
            Self::VolumeUp => 0xAF,
            Self::Char(ascii) => u16::from(ascii),
            Self::OemSemicolon => 0xBA,
            Self::OemPlus => 0xBB,
            Self::OemComma => 0xBC,
            Self::OemMinus => 0xBD,
            Self::OemPeriod => 0xBE,
            Self::OemQuestion => 0xBF,
            Self::OemTilde => 0xC0,
            Self::OemOpenBrackets => 0xDB,
            Self::OemPipe => 0xDC,
            Self::OemCloseBrackets => 0xDD,
            Self::OemQuotes => 0xDE,
            Self::Oem102 => 0xE2,
        }
    }

    /// Keys that require `KEYEVENTF_EXTENDEDKEY` on inject (the Win32
    /// extended-key list; `VK_RSHIFT` is not extended on Windows).
    #[must_use]
    pub fn extended(self) -> bool {
        matches!(
            self,
            Self::Left
                | Self::Up
                | Self::Right
                | Self::Down
                | Self::Insert
                | Self::Delete
                | Self::Home
                | Self::End
                | Self::Prior
                | Self::Next
                | Self::NumLock
                | Self::Divide
                | Self::KeypadEnter
                | Self::RControl
                | Self::RMenu
        )
    }

    fn identity(self) -> (u16, bool) {
        (self.vk(), self.extended())
    }

    /// Every representable key, used to reverse an `(vk, extended)`
    /// identity back into a `WinKey` for release events.
    fn all_keys() -> Vec<WinKey> {
        let mut keys = vec![
            Self::Back,
            Self::Tab,
            Self::Return,
            Self::Escape,
            Self::Space,
            Self::Prior,
            Self::Next,
            Self::End,
            Self::Home,
            Self::Left,
            Self::Up,
            Self::Right,
            Self::Down,
            Self::Insert,
            Self::Delete,
            Self::CapsLock,
        ];
        keys.extend([
            Self::F1,
            Self::F2,
            Self::F3,
            Self::F4,
            Self::F5,
            Self::F6,
            Self::F7,
            Self::F8,
            Self::F9,
            Self::F10,
            Self::F11,
            Self::F12,
            Self::F13,
            Self::F14,
            Self::F15,
            Self::F16,
            Self::F17,
            Self::F18,
            Self::F19,
            Self::F20,
            Self::NumLock,
        ]);
        keys.extend((0..=9).map(Self::Numpad));
        keys.extend([
            Self::Multiply,
            Self::Add,
            Self::Subtract,
            Self::Decimal,
            Self::Divide,
            Self::KeypadEnter,
            Self::LShift,
            Self::RShift,
            Self::LControl,
            Self::RControl,
            Self::LMenu,
            Self::RMenu,
            Self::VolumeMute,
            Self::VolumeDown,
            Self::VolumeUp,
        ]);
        keys.extend((0x30..=0x5A).map(|vk| Self::Char(vk as u8)));
        keys.extend([
            Self::OemSemicolon,
            Self::OemPlus,
            Self::OemComma,
            Self::OemMinus,
            Self::OemPeriod,
            Self::OemQuestion,
            Self::OemTilde,
            Self::OemOpenBrackets,
            Self::OemPipe,
            Self::OemCloseBrackets,
            Self::OemQuotes,
            Self::Oem102,
        ]);
        keys
    }
}

/// Maps a macOS virtual key code (the protocol's key namespace) to its
/// Windows equivalent. Command/Control collapse onto Control, Option maps to
/// Alt; see the module docs for the deliberate collisions and the list of
/// intentionally unmapped codes.
#[must_use]
pub fn map_mac_key(code: u16) -> Option<WinKey> {
    let key = match code {
        // ANSI letters and digits.
        0x00 => WinKey::Char(0x41),       // a
        0x01 => WinKey::Char(0x53),       // s
        0x02 => WinKey::Char(0x44),       // d
        0x03 => WinKey::Char(0x46),       // f
        0x04 => WinKey::Char(0x48),       // h
        0x05 => WinKey::Char(0x47),       // g
        0x06 => WinKey::Char(0x5A),       // z
        0x07 => WinKey::Char(0x58),       // x
        0x08 => WinKey::Char(0x43),       // c
        0x09 => WinKey::Char(0x56),       // v
        0x0A => WinKey::Oem102,           // ISO section (PC: <> key)
        0x0B => WinKey::Char(0x42),       // b
        0x0C => WinKey::Char(0x51),       // q
        0x0D => WinKey::Char(0x57),       // w
        0x0E => WinKey::Char(0x45),       // e
        0x0F => WinKey::Char(0x52),       // r
        0x10 => WinKey::Char(0x59),       // y
        0x11 => WinKey::Char(0x54),       // t
        0x12 => WinKey::Char(0x31),       // 1
        0x13 => WinKey::Char(0x32),       // 2
        0x14 => WinKey::Char(0x33),       // 3
        0x15 => WinKey::Char(0x34),       // 4
        0x16 => WinKey::Char(0x36),       // 6
        0x17 => WinKey::Char(0x35),       // 5
        0x18 => WinKey::OemPlus,          // =
        0x19 => WinKey::Char(0x39),       // 9
        0x1A => WinKey::Char(0x37),       // 7
        0x1B => WinKey::OemMinus,         // -
        0x1C => WinKey::Char(0x38),       // 8
        0x1D => WinKey::Char(0x30),       // 0
        0x1E => WinKey::OemCloseBrackets, // ]
        0x1F => WinKey::Char(0x4F),       // o
        0x20 => WinKey::Char(0x55),       // u
        0x21 => WinKey::OemOpenBrackets,  // [
        0x22 => WinKey::Char(0x49),       // i
        0x23 => WinKey::Char(0x50),       // p
        0x25 => WinKey::Char(0x4C),       // l
        0x26 => WinKey::Char(0x4A),       // j
        0x27 => WinKey::OemQuotes,        // '
        0x28 => WinKey::Char(0x4B),       // k
        0x29 => WinKey::OemSemicolon,     // ;
        0x2A => WinKey::OemPipe,          // backslash
        0x2B => WinKey::OemComma,         // ,
        0x2C => WinKey::OemQuestion,      // /
        0x2D => WinKey::Char(0x4E),       // n
        0x2E => WinKey::Char(0x4D),       // m
        0x2F => WinKey::OemPeriod,        // .
        0x32 => WinKey::OemTilde,         // `

        0x24 => WinKey::Return,
        0x30 => WinKey::Tab,
        0x31 => WinKey::Space,
        0x33 => WinKey::Back, // Delete (backspace)
        0x35 => WinKey::Escape,
        0x39 => WinKey::CapsLock,

        // Modifiers: Command -> Control (both sides), Option -> Alt.
        0x36 => WinKey::RControl, // Right Command
        0x37 => WinKey::LControl, // Command
        0x38 => WinKey::LShift,
        0x3A => WinKey::LMenu,    // Option
        0x3B => WinKey::LControl, // Control (shares the Cmd ref-count)
        0x3C => WinKey::RShift,
        0x3D => WinKey::RMenu,    // Right Option
        0x3E => WinKey::RControl, // Right Control
        // 0x3F Function: no SendInput equivalent.
        0x40 => WinKey::F17,
        0x48 => WinKey::VolumeUp,
        0x49 => WinKey::VolumeDown,
        0x4A => WinKey::VolumeMute,
        0x4F => WinKey::F18,
        0x50 => WinKey::F19,
        0x5A => WinKey::F20,
        0x69 => WinKey::F13,
        0x6A => WinKey::F16,
        0x6B => WinKey::F14,
        0x71 => WinKey::F15,
        0x72 => WinKey::Insert, // Help (positional: PC Insert)
        0x73 => WinKey::Home,
        0x74 => WinKey::Prior,  // Page Up
        0x75 => WinKey::Delete, // Forward Delete
        0x77 => WinKey::End,
        0x79 => WinKey::Next, // Page Down
        0x7A => WinKey::F1,
        0x78 => WinKey::F2,
        0x63 => WinKey::F3,
        0x76 => WinKey::F4,
        0x60 => WinKey::F5,
        0x61 => WinKey::F6,
        0x62 => WinKey::F7,
        0x64 => WinKey::F8,
        0x65 => WinKey::F9,
        0x6D => WinKey::F10,
        0x67 => WinKey::F11,
        0x6F => WinKey::F12,
        0x7B => WinKey::Left,
        0x7C => WinKey::Right,
        0x7D => WinKey::Down,
        0x7E => WinKey::Up,

        // Keypad.
        0x41 => WinKey::Decimal, // keypad '.' (ANSI; JIS keypad comma)
        0x43 => WinKey::Multiply,
        0x45 => WinKey::Add,
        0x47 => WinKey::NumLock, // Clear
        0x4B => WinKey::Divide,
        0x4C => WinKey::KeypadEnter,
        0x4E => WinKey::Subtract,
        // 0x51 keypad '=' / JIS underscore: no Windows equivalent.
        0x52 => WinKey::Numpad(0),
        0x53 => WinKey::Numpad(1),
        0x54 => WinKey::Numpad(2),
        0x55 => WinKey::Numpad(3),
        0x56 => WinKey::Numpad(4),
        0x57 => WinKey::Numpad(5),
        0x58 => WinKey::Numpad(6),
        0x59 => WinKey::Numpad(7),
        0x5B => WinKey::Numpad(8),
        0x5C => WinKey::Numpad(9),
        // 0x5D JIS yen, 0x66 eisu, 0x68 kana: unmapped.
        _ => return None,
    };
    Some(key)
}

/// `CGEventFlags` bit values (identical to `NSEvent.ModifierFlags` rawValue).
pub mod mac_modifiers {
    pub const CONTROL: u64 = 0x4_0000;
    pub const SHIFT: u64 = 0x2_0000;
    pub const COMMAND: u64 = 0x10_0000;
    pub const OPTION: u64 = 0x8_0000;
    /// Caps-lock lamp bit (`kCGEventFlagMaskAlphaShift`); not injectable.
    pub const CAPS_LOCK: u64 = 0x1_0000;
    /// Fn (`kCGEventFlagMaskSecondaryFn`); no SendInput equivalent.
    pub const FUNCTION: u64 = 0x80_0000;
}

/// Derives the side-aware Windows keys for a `CGEventFlags` mask, in a
/// stable order (Shift, Control, Option). Left variants are used because the
/// mask carries no side information. Cmd and Ctrl both map to Control, so a
/// mask containing either (or both) contributes a single `LControl`.
#[must_use]
pub fn mac_modifier_keys(modifiers: u64) -> Vec<WinKey> {
    let mut keys = Vec::new();
    if modifiers & mac_modifiers::SHIFT != 0 {
        keys.push(WinKey::LShift);
    }
    if modifiers & mac_modifiers::CONTROL != 0 || modifiers & mac_modifiers::COMMAND != 0 {
        keys.push(WinKey::LControl);
    }
    if modifiers & mac_modifiers::OPTION != 0 {
        keys.push(WinKey::LMenu);
    }
    keys
}

/// Splits text into UTF-16 chunks of at most `limit` units without breaking
/// a surrogate pair, mirroring the macOS bridge's
/// `PointerMath.utf16Chunks(from:)`.
#[must_use]
pub fn utf16_chunks(text: &str, limit: usize) -> Vec<Vec<u16>> {
    let limit = limit.max(2);
    let units: Vec<u16> = text.encode_utf16().collect();
    let mut chunks = Vec::new();
    let mut index = 0;
    while index < units.len() {
        let mut end = units.len().min(index + limit);
        if end < units.len() {
            let last = units[end - 1];
            // Never split a surrogate pair across two injected characters.
            if (0xD800..=0xDBFF).contains(&last) && end - index > 1 {
                end -= 1;
            }
        }
        chunks.push(units[index..end].to_vec());
        index = end;
    }
    chunks
}

/// Converts one controller wheel axis delta into accumulated wheel lines.
///
/// * `precise` deltas are macOS pixel scrolling: 32 px per line
///   ([`PIXELS_PER_WHEEL_LINE`]).
/// * Line deltas are macOS lines and carry over unchanged.
///
/// Positive controller values scroll up / right; Windows wheel values are
/// positive away from the user / right, so the sign carries over. The
/// planner emits whole lines as `WHEEL_DELTA / 3` raw units each
/// ([`RAW_WHEEL_UNITS_PER_LINE`]) and keeps the fraction accumulated.
#[must_use]
pub fn wheel_lines(delta: f64, precise: bool) -> f64 {
    if !delta.is_finite() {
        return 0.0;
    }
    let clamped = delta.clamp(-MAX_WHEEL_DELTA, MAX_WHEEL_DELTA);
    if precise {
        clamped / PIXELS_PER_WHEEL_LINE
    } else {
        clamped
    }
}

/// Merges planned batches into `SendInput` calls of at most `max` events.
/// A batch is never split across a call boundary (surrogate pairs and
/// move+button pairs stay together).
#[must_use]
pub fn merge_batches(batches: &[Vec<PlannedInput>], max: usize) -> Vec<Vec<PlannedInput>> {
    let mut merged: Vec<Vec<PlannedInput>> = Vec::new();
    for batch in batches {
        match merged.last_mut() {
            Some(current) if current.len() + batch.len() <= max => {
                current.extend(batch.iter().copied());
            }
            _ => merged.push(batch.clone()),
        }
    }
    merged
}

/// One ready-to-send Win32 input, in exact send order. Mouse positions are
/// already in `SendInput`'s normalized `0..=65535` absolute space; the
/// executor converts nothing (so tests can assert exact values).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PlannedInput {
    MoveAbsolute {
        x: u16,
        y: u16,
    },
    Button {
        button: MouseButton,
        down: bool,
    },
    Wheel {
        axis: WheelAxis,
        delta: i32,
    },
    Key {
        key: WinKey,
        down: bool,
    },
    /// One UTF-16 code unit with `KEYEVENTF_UNICODE`. Order within a batch
    /// carries the surrogate-pair nesting (down h, down l, up l, up h).
    Unicode {
        unit: u16,
        down: bool,
    },
}

/// Reference-counted key state.
///
/// * `direct` holds main keys and modifier keys pressed by key code
///   (side-preserving), ref-counted.
/// * `synth` holds modifiers synthesized for chord masks, counting the
///   outstanding chords that need them. A synthesized modifier is only
///   released when its last consumer disappears and no direct hold covers
///   it, so Cmd and Ctrl chords sharing `VK_LCONTROL` can never tear each
///   other down.
/// * `chords` records, per held main key, the modifiers its chord
///   synthesized (in acquisition order). The key-up that empties the hold
///   consumes exactly those — independent of the up event's own mask,
///   which macOS leaves empty as soon as the physical modifier is released.
#[derive(Debug, Default)]
struct KeyState {
    direct: HashMap<(u16, bool), u32>,
    synth: HashMap<(u16, bool), usize>,
    chords: HashMap<(u16, bool), Vec<WinKey>>,
}

impl KeyState {
    fn direct_count(&self, key: WinKey) -> u32 {
        self.direct.get(&key.identity()).copied().unwrap_or(0)
    }

    fn clear(&mut self) {
        self.direct.clear();
        self.synth.clear();
        self.chords.clear();
    }

    fn held_identities(&self) -> Vec<(u16, bool)> {
        self.direct
            .keys()
            .chain(self.synth.keys())
            .copied()
            .collect()
    }
}

/// Fractional accumulator so sub-notch precise wheel deltas are not lost.
#[derive(Debug, Default)]
struct WheelAccumulator {
    vertical: f64,
    horizontal: f64,
}

/// State applied by the executor only after `SendInput` accepted every
/// batch of a message. Applying it early would leave phantom holds behind a
/// failed injection; not applying it would lose real holds behind a success.
#[derive(Debug, Default)]
pub struct PlanConfirmation {
    main_press: Option<WinKey>,
    main_release: Option<WinKey>,
    /// Chord-down side: +1 synth consumer per entry.
    synth_acquire: Vec<WinKey>,
    /// Chord-up side: -1 consumer per entry.
    synth_consume: Vec<WinKey>,
    /// Consumer reached zero and a key-up was injected.
    synth_release: Vec<WinKey>,
    /// Main key whose chord record this confirmation updates (`None` when
    /// the record is untouched).
    chord_main: Option<WinKey>,
    /// Modifiers the chord newly synthesized (down side): appended to the
    /// main key's chord record, deduplicated.
    chord_acquire: Vec<WinKey>,
    /// Up side: the main key's hold emptied, so its chord record is dropped.
    chord_end: bool,
    press_button: Option<MouseButton>,
    release_button: Option<MouseButton>,
    /// Window-relative normalized cursor position (0..=1 both axes).
    last_point: Option<(f64, f64)>,
    wheel_vertical: f64,
    wheel_horizontal: f64,
}

/// Pure planner: turns controller messages into ordered Win32 input batches.
/// Holds the press/release tracking so a session's held keys and buttons can
/// always be released. State changes are only applied through
/// [`InputPlanner::confirm`], after the executor reported a successful send.
#[derive(Debug, Default)]
pub struct InputPlanner {
    buttons: Vec<MouseButton>,
    keys: KeyState,
    last_point: Option<(f64, f64)>,
    wheel: WheelAccumulator,
}

/// The planning result: batches to send plus the confirmation to apply once
/// they were accepted.
pub type PlanOutcome = (Vec<Vec<PlannedInput>>, PlanConfirmation);

impl InputPlanner {
    pub fn new() -> Self {
        Self::default()
    }

    /// True when nothing is held.
    #[must_use]
    pub fn is_idle(&self) -> bool {
        self.buttons.is_empty() && self.keys.direct.is_empty() && self.keys.synth.is_empty()
    }

    /// `MouseMove { x, y }` — absolute move onto the window's current bounds.
    pub fn plan_move(
        &mut self,
        nx: f64,
        ny: f64,
        bounds: &WindowBounds,
        screen: &VirtualScreen,
    ) -> Result<PlanOutcome, InputError> {
        let (_pixel, point, norm) = resolve_point(nx, ny, bounds, screen)?;
        Ok((
            vec![vec![PlannedInput::MoveAbsolute {
                x: norm.0,
                y: norm.1,
            }]],
            PlanConfirmation {
                last_point: Some(point),
                ..PlanConfirmation::default()
            },
        ))
    }

    /// `MouseButton { x, y, button, action }` — a move to the position plus
    /// the button transition, injected as one batch so the click always
    /// lands on the requested spot (Windows buttons fire at the current
    /// cursor position).
    pub fn plan_button(
        &mut self,
        nx: f64,
        ny: f64,
        button: MouseButton,
        down: bool,
        bounds: &WindowBounds,
        screen: &VirtualScreen,
    ) -> Result<PlanOutcome, InputError> {
        let (_pixel, point, norm) = resolve_point(nx, ny, bounds, screen)?;
        let already = self.buttons.contains(&button);
        let events = if (down && already) || (!down && !already) {
            // Duplicate down or spurious up: macOS's tracker ignores both;
            // emitting a second down or a lone up would unbalance the
            // button. Only the move goes out.
            vec![PlannedInput::MoveAbsolute {
                x: norm.0,
                y: norm.1,
            }]
        } else {
            vec![
                PlannedInput::MoveAbsolute {
                    x: norm.0,
                    y: norm.1,
                },
                PlannedInput::Button { button, down },
            ]
        };
        let confirmation = if events.len() == 1 {
            PlanConfirmation {
                last_point: Some(point),
                ..PlanConfirmation::default()
            }
        } else {
            PlanConfirmation {
                last_point: Some(point),
                press_button: down.then_some(button),
                release_button: (!down).then_some(button),
                ..PlanConfirmation::default()
            }
        };
        Ok((vec![events], confirmation))
    }

    /// `Wheel { dx, dy, precise }`. Positive `dy` scrolls up, positive `dx`
    /// scrolls right (both as the controller sends them). Whole notches are
    /// emitted; fractions stay accumulated. The cursor is positioned first,
    /// like a real wheel event over the window.
    pub fn plan_wheel(
        &mut self,
        dx: f64,
        dy: f64,
        precise: bool,
        bounds: &WindowBounds,
        screen: &VirtualScreen,
    ) -> Result<PlanOutcome, InputError> {
        if !dx.is_finite() || !dy.is_finite() {
            return Err(InputError::NonFiniteInput);
        }
        let (_pixel, point, norm) = resolve_point(0.5, 0.5, bounds, screen)?;

        let vertical = self.wheel.vertical + wheel_lines(dy, precise);
        let horizontal = self.wheel.horizontal + wheel_lines(dx, precise);
        let mut events = vec![PlannedInput::MoveAbsolute {
            x: norm.0,
            y: norm.1,
        }];
        let mut confirmation = PlanConfirmation {
            last_point: Some(point),
            wheel_vertical: vertical,
            wheel_horizontal: horizontal,
            ..PlanConfirmation::default()
        };
        let v_whole = vertical.trunc();
        if v_whole != 0.0 {
            events.push(PlannedInput::Wheel {
                axis: WheelAxis::Vertical,
                delta: wheel_raw_delta(v_whole)?,
            });
            confirmation.wheel_vertical -= v_whole;
        }
        let h_whole = horizontal.trunc();
        if h_whole != 0.0 {
            events.push(PlannedInput::Wheel {
                axis: WheelAxis::Horizontal,
                delta: wheel_raw_delta(h_whole)?,
            });
            confirmation.wheel_horizontal -= h_whole;
        }
        Ok((vec![events], confirmation))
    }

    /// `KeyEvent { key_code, modifiers, action }` in macOS semantics.
    ///
    /// Down: presses every mask-derived modifier that is not already down
    /// (deduplicated after Mac-to-Windows mapping; a directly pressed side
    /// key suppresses its left-side mask twin), then the key itself. A
    /// repeat down only injects missing modifiers and never adds a second
    /// synth consumer for a modifier this chord already synthesized. Up:
    /// releases the key only if a down is outstanding (a key-up without a
    /// prior successful down is dropped — never an unbalanced up), then
    /// releases exactly the modifiers this chord synthesized, recorded at
    /// down time — the up event's own mask cannot be trusted, because
    /// macOS stops flagging a modifier the moment it is physically
    /// released and never sends the modifier key itself.
    pub fn plan_key(
        &mut self,
        key_code: u16,
        modifiers: u64,
        down: bool,
    ) -> Result<PlanOutcome, InputError> {
        if key_code > MAX_MAC_KEY_CODE {
            return Err(InputError::UnmappedKeyCode(key_code));
        }
        let main_key = map_mac_key(key_code).ok_or(InputError::UnmappedKeyCode(key_code))?;
        // The key's own modifier bit must not synthesize a second press of
        // itself (e.g. key 0x37 carrying maskCommand).
        let effective_mask = match key_code {
            0x36 | 0x37 => modifiers & !mac_modifiers::COMMAND,
            0x38 | 0x3C => modifiers & !mac_modifiers::SHIFT,
            0x3A | 0x3D => modifiers & !mac_modifiers::OPTION,
            0x3B | 0x3E => modifiers & !mac_modifiers::CONTROL,
            _ => modifiers,
        };
        let mut mods = mac_modifier_keys(effective_mask);
        if matches!(main_key, WinKey::LControl | WinKey::RControl) {
            // The directly pressed side key wins over the synthesized left
            // key; injecting both sides together is never useful.
            mods.retain(|key| *key != WinKey::LControl);
        }

        let mut events: Vec<PlannedInput> = Vec::new();
        let mut confirmation = PlanConfirmation::default();
        if down {
            // Modifiers this chord already synthesized (the main key is
            // held from an earlier down): a repeat must not add a second
            // consumer for them, or a single up will strand the hold.
            let chord_holds = self
                .keys
                .chords
                .get(&main_key.identity())
                .cloned()
                .unwrap_or_default();
            let mut recorded = Vec::new();
            for modifier in &mods {
                if chord_holds.contains(modifier) {
                    continue; // this chord already synthesized it
                }
                if self.keys.direct.contains_key(&modifier.identity()) {
                    continue; // a direct hold already covers this modifier
                }
                if !self.keys.synth.contains_key(&modifier.identity()) {
                    events.push(PlannedInput::Key {
                        key: *modifier,
                        down: true,
                    });
                }
                confirmation.synth_acquire.push(*modifier);
                recorded.push(*modifier);
            }
            if !recorded.is_empty() {
                confirmation.chord_main = Some(main_key);
                confirmation.chord_acquire = recorded;
            }
            if self.keys.direct_count(main_key) == 0 {
                // A direct press of a modifier a chord already synthesized
                // transfers the hold: count it without a duplicate down.
                if !self.keys.synth.contains_key(&main_key.identity()) {
                    events.push(PlannedInput::Key {
                        key: main_key,
                        down: true,
                    });
                }
                confirmation.main_press = Some(main_key);
            }
            // Auto-repeat with nothing new to inject: empty batches.
        } else {
            if self.keys.direct_count(main_key) == 0 {
                // Spurious or already-released: drop the up entirely.
                return Ok((Vec::new(), PlanConfirmation::default()));
            }
            confirmation.main_release = Some(main_key);
            let empties = self.keys.direct_count(main_key) == 1;
            if empties {
                // Emit the up only when no synthesized chord still needs
                // the key (the hold transfers to it until its last chord
                // consumes it).
                if !self.keys.synth.contains_key(&main_key.identity()) {
                    events.push(PlannedInput::Key {
                        key: main_key,
                        down: false,
                    });
                }
                // Consume exactly the modifiers this chord synthesized,
                // recorded at down time. The up event's mask carries
                // nothing useful here: macOS sends the letter's keyUp with
                // an empty mask when the modifier was released first, and
                // never sends the modifier key itself, so the chord's
                // modifier would never be released. The record is consumed
                // only when the hold fully empties: while any down of the
                // key is outstanding, its chord modifiers stay held.
                let chord_holds = self
                    .keys
                    .chords
                    .get(&main_key.identity())
                    .cloned()
                    .unwrap_or_default();
                for modifier in &chord_holds {
                    if let Some(consumers) = self.keys.synth.get(&modifier.identity()).copied() {
                        confirmation.synth_consume.push(*modifier);
                        // Release when the last chord consumer disappears and
                        // no direct hold covers the modifier. A direct hold
                        // released before its chord is a protocol-level
                        // interleaving the macOS semantic cannot represent;
                        // it degrades to the modifier going up early, like a
                        // physically released Cmd.
                        if consumers == 1 && self.keys.direct_count(*modifier) == 0 {
                            events.push(PlannedInput::Key {
                                key: *modifier,
                                down: false,
                            });
                            confirmation.synth_release.push(*modifier);
                        }
                    }
                }
                // The hold is gone: drop the chord's recorded modifiers.
                confirmation.chord_main = Some(main_key);
                confirmation.chord_end = true;
            }
        }
        let batches = if events.is_empty() {
            Vec::new()
        } else {
            vec![events]
        };
        Ok((batches, confirmation))
    }

    /// `TextCommit { text }` — one batch per Unicode scalar. Surrogate pairs
    /// stay nested inside their batch (down high, down low, up low, up
    /// high), and chunks never split a pair.
    pub fn plan_text(&mut self, text: &str) -> Result<PlanOutcome, InputError> {
        if text.len() > MAX_TEXT_COMMIT_BYTES {
            return Err(InputError::TextCommitTooLarge);
        }
        let mut batches = Vec::new();
        for chunk in utf16_chunks(text, MAX_TEXT_CHUNK_UNITS) {
            for scalar in chunk.scalars() {
                match scalar {
                    [unit] => batches.push(vec![
                        PlannedInput::Unicode {
                            unit: *unit,
                            down: true,
                        },
                        PlannedInput::Unicode {
                            unit: *unit,
                            down: false,
                        },
                    ]),
                    [high, low] if is_high_surrogate(*high) && is_low_surrogate(*low) => {
                        batches.push(vec![
                            PlannedInput::Unicode {
                                unit: *high,
                                down: true,
                            },
                            PlannedInput::Unicode {
                                unit: *low,
                                down: true,
                            },
                            PlannedInput::Unicode {
                                unit: *low,
                                down: false,
                            },
                            PlannedInput::Unicode {
                                unit: *high,
                                down: false,
                            },
                        ]);
                    }
                    _ => return Err(InputError::InvalidUnicodeText),
                }
            }
        }
        Ok((batches, PlanConfirmation::default()))
    }

    /// Releases everything in macOS `releaseAll` order: one move to the last
    /// injected point (when bounds are available and the move can still be
    /// computed), buttons in press order, then one key-up per held identity.
    /// The positioning move is best-effort: a stale point outside the
    /// current virtual screen is skipped instead of aborting, so the
    /// key-ups and button-ups always go out.
    /// Idempotent: a second call plans nothing. Tracking state is cleared
    /// immediately — a release is best-effort by definition, so it must
    /// never repeat.
    pub fn plan_release_all(
        &mut self,
        bounds: Option<&WindowBounds>,
        screen: Option<&VirtualScreen>,
    ) -> Result<PlanOutcome, InputError> {
        // Collect the release events first; the positioning move is only
        // prepended when something is actually released (macOS releaseAll
        // posts nothing when idle).
        let mut ups: Vec<PlannedInput> = Vec::new();
        for button in self.buttons.drain(..) {
            ups.push(PlannedInput::Button {
                button,
                down: false,
            });
        }
        let held = self.keys.held_identities();
        for identity in held.iter().rev() {
            let key = win_key_from_identity(*identity);
            ups.push(PlannedInput::Key { key, down: false });
        }
        self.keys.clear();
        self.wheel = WheelAccumulator::default();
        if ups.is_empty() {
            return Ok((Vec::new(), PlanConfirmation::default()));
        }
        let mut events = ups;
        if let (Some(bounds), Some(screen)) = (bounds, screen)
            && let Some((nx, ny)) = self.last_point
            && let Ok((_, norm)) = virtual_point(nx, ny, bounds, screen)
        {
            events.insert(
                0,
                PlannedInput::MoveAbsolute {
                    x: norm.0,
                    y: norm.1,
                },
            );
        }
        Ok((vec![events], PlanConfirmation::default()))
    }

    /// Applies the confirmation after `SendInput` accepted every batch.
    pub fn confirm(&mut self, confirmation: PlanConfirmation) {
        if let Some(key) = confirmation.main_press {
            *self.keys.direct.entry(key.identity()).or_insert(0) += 1;
        }
        if let Some(key) = confirmation.main_release
            && let Some(count) = self.keys.direct.get_mut(&key.identity())
        {
            *count -= 1;
            if *count == 0 {
                self.keys.direct.remove(&key.identity());
            }
        }
        for key in confirmation.synth_acquire {
            *self.keys.synth.entry(key.identity()).or_insert(0) += 1;
        }
        for key in confirmation.synth_consume {
            if let Some(consumers) = self.keys.synth.get_mut(&key.identity()) {
                *consumers -= 1;
                if *consumers == 0 {
                    self.keys.synth.remove(&key.identity());
                }
            }
        }
        for key in confirmation.synth_release {
            self.keys.synth.remove(&key.identity());
        }
        if let Some(main) = confirmation.chord_main {
            if confirmation.chord_end {
                self.keys.chords.remove(&main.identity());
            } else {
                let record = self.keys.chords.entry(main.identity()).or_default();
                for key in confirmation.chord_acquire {
                    if !record.contains(&key) {
                        record.push(key);
                    }
                }
            }
        }
        if let Some(button) = confirmation.press_button
            && !self.buttons.contains(&button)
        {
            self.buttons.push(button);
        }
        if let Some(button) = confirmation.release_button {
            self.buttons.retain(|held| *held != button);
        }
        if let Some(point) = confirmation.last_point {
            self.last_point = Some(point);
        }
        self.wheel.vertical = confirmation.wheel_vertical;
        self.wheel.horizontal = confirmation.wheel_horizontal;
    }

    /// Drops all tracking without emitting release events (used after a
    /// best-effort release was attempted on a broken stream).
    pub fn clear(&mut self) {
        self.buttons.clear();
        self.keys.clear();
        self.wheel = WheelAccumulator::default();
    }
}

fn is_high_surrogate(unit: u16) -> bool {
    (0xD800..=0xDBFF).contains(&unit)
}

fn is_low_surrogate(unit: u16) -> bool {
    (0xDC00..=0xDFFF).contains(&unit)
}

trait Utf16Scalars {
    /// Splits a chunk into per-scalar unit slices (1 unit BMP, 2 units pair).
    fn scalars(&self) -> Vec<&[u16]>;
}

impl Utf16Scalars for [u16] {
    fn scalars(&self) -> Vec<&[u16]> {
        let mut scalars = Vec::new();
        let mut index = 0;
        while index < self.len() {
            if is_high_surrogate(self[index])
                && index + 1 < self.len()
                && is_low_surrogate(self[index + 1])
            {
                scalars.push(&self[index..index + 2]);
                index += 2;
            } else {
                scalars.push(&self[index..index + 1]);
                index += 1;
            }
        }
        scalars
    }
}

/// Maps a normalized window point to absolute pixels and back to
/// `(window-relative normalized point, SendInput absolute pair)`.
/// The pixels a normalized window point maps to, the same point relative to
/// the window, and the `SendInput` absolute pair for the whole screen.
type ResolvedPoint = ((i32, i32), (f64, f64), (u16, u16));

fn resolve_point(
    nx: f64,
    ny: f64,
    bounds: &WindowBounds,
    screen: &VirtualScreen,
) -> Result<ResolvedPoint, InputError> {
    let pixel = (
        map_unit_to_window_pixel(nx, bounds.x, bounds.width)?,
        map_unit_to_window_pixel(ny, bounds.y, bounds.height)?,
    );
    let relative = (
        ((f64::from(pixel.0) - bounds.x) / bounds.width).clamp(0.0, 1.0),
        ((f64::from(pixel.1) - bounds.y) / bounds.height).clamp(0.0, 1.0),
    );
    let norm = virtual_screen_norm(pixel.0, pixel.1, screen)?;
    Ok((pixel, relative, norm))
}

/// The pixels a normalized window point maps to and the `SendInput` absolute
/// pair for the whole screen.
type ScreenPoint = ((i32, i32), (u16, u16));

fn virtual_point(
    nx: f64,
    ny: f64,
    bounds: &WindowBounds,
    screen: &VirtualScreen,
) -> Result<ScreenPoint, InputError> {
    let pixel = (
        map_unit_to_window_pixel(nx, bounds.x, bounds.width)?,
        map_unit_to_window_pixel(ny, bounds.y, bounds.height)?,
    );
    let norm = virtual_screen_norm(pixel.0, pixel.1, screen)?;
    Ok((pixel, norm))
}

/// Whole lines -> raw Win32 wheel units (`WHEEL_DELTA` per 3 lines).
fn wheel_raw_delta(whole_lines: f64) -> Result<i32, InputError> {
    let delta = whole_lines * RAW_WHEEL_UNITS_PER_LINE;
    if !delta.is_finite() || delta.abs() > f64::from(i32::MAX) {
        return Err(InputError::NonFiniteInput);
    }
    Ok(delta as i32)
}

fn win_key_from_identity(identity: (u16, bool)) -> WinKey {
    let (vk, extended) = identity;
    WinKey::all_keys()
        .into_iter()
        .find(|key| key.identity() == (vk, extended))
        .unwrap_or(WinKey::Char(vk as u8))
}

// ---------------------------------------------------------------------------
// Win32 executor (never compiled into tests)
// ---------------------------------------------------------------------------

#[cfg(windows)]
pub mod executor {
    use std::mem::size_of;

    use windows::Win32::Foundation::{GetLastError, HANDLE, HWND, RECT};
    use windows::Win32::System::StationsAndDesktops::{
        CloseDesktop, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS, GetUserObjectInformationW, HDESK,
        OpenInputDesktop, UOI_NAME,
    };
    use windows::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        SetThreadDpiAwarenessContext,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT,
        KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MOUSE_EVENT_FLAGS,
        MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
        MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN,
        MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEINPUT, SendInput,
        VIRTUAL_KEY,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GA_ROOT, GetAncestor, GetForegroundWindow, GetSystemMetrics, GetWindowRect,
        GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, SM_CXVIRTUALSCREEN,
        SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SetForegroundWindow,
    };

    use super::{
        InputError, InputPlanner, MAX_SEND_BATCH, MouseButton, PlanOutcome, PlannedInput,
        VirtualScreen, WheelAxis, WinKey, WindowBounds, WindowTarget, merge_batches,
    };

    /// Physical-pixel reads and injections run under per-monitor-v2 DPI
    /// awareness so multi-monitor negative origins are exact regardless of
    /// the process default. The previous context is restored on drop.
    struct DpiGuard {
        previous: DPI_AWARENESS_CONTEXT,
    }

    impl DpiGuard {
        fn enter() -> Self {
            let previous =
                unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
            Self { previous }
        }
    }

    impl Drop for DpiGuard {
        fn drop(&mut self) {
            if !self.previous.0.is_null() {
                unsafe { SetThreadDpiAwarenessContext(self.previous) };
            }
        }
    }

    fn hwnd_of(target: &WindowTarget) -> HWND {
        HWND(target.hwnd as *mut std::ffi::c_void)
    }

    fn current_virtual_screen() -> Result<VirtualScreen, InputError> {
        let _dpi = DpiGuard::enter();
        read_virtual_screen()
    }

    fn read_virtual_screen() -> Result<VirtualScreen, InputError> {
        let screen = VirtualScreen {
            x: unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) },
            y: unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) },
            width: unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN) },
            height: unsafe { GetSystemMetrics(SM_CYVIRTUALSCREEN) },
        };
        if screen.width <= 1 || screen.height <= 1 {
            return Err(InputError::InvalidWindowBounds);
        }
        Ok(screen)
    }

    /// The interactive session can lock between hostd polls; every dispatch
    /// re-opens the input desktop and requires the `Default` desktop by
    /// name. The handle is closed even when reading its name fails.
    fn ensure_interactive_input_desktop() -> Result<(), InputError> {
        let desktop =
            unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) }
                .map_err(|_| InputError::InputDesktopUnavailable)?;
        let name = desktop_name(desktop);
        let _ = unsafe { CloseDesktop(desktop) };
        match name {
            Some(name) if name.eq_ignore_ascii_case("Default") => Ok(()),
            _ => Err(InputError::InputDesktopUnavailable),
        }
    }

    fn desktop_name(desktop: HDESK) -> Option<String> {
        let mut buffer = [0u16; 256];
        unsafe {
            GetUserObjectInformationW(
                HANDLE(desktop.0),
                UOI_NAME,
                Some(buffer.as_mut_ptr().cast()),
                (buffer.len() * size_of::<u16>()) as u32,
                None,
            )
        }
        .ok()?;
        let len = buffer
            .iter()
            .position(|unit| *unit == 0)
            .unwrap_or(buffer.len());
        String::from_utf16(&buffer[..len]).ok()
    }

    /// Per-dispatch validation gate: desktop, liveness, owner, visibility,
    /// and current bounds — in that order, under the DPI guard.
    fn validate(target: &WindowTarget) -> Result<(WindowBounds, VirtualScreen), InputError> {
        let _dpi = DpiGuard::enter();
        ensure_interactive_input_desktop()?;
        let hwnd = hwnd_of(target);
        if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
            return Err(InputError::TargetClosed);
        }
        let mut owner = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut owner)) };
        if owner != target.expected_pid {
            return Err(InputError::OwnerChanged {
                expected: target.expected_pid,
                actual: owner,
            });
        }
        if !unsafe { IsWindowVisible(hwnd) }.as_bool() || unsafe { IsIconic(hwnd) }.as_bool() {
            return Err(InputError::TargetHidden);
        }
        let mut rect = RECT::default();
        unsafe { GetWindowRect(hwnd, &mut rect) }.map_err(|_| InputError::TargetClosed)?;
        let width = i64::from(rect.right) - i64::from(rect.left);
        let height = i64::from(rect.bottom) - i64::from(rect.top);
        if width <= 0 || height <= 0 {
            return Err(InputError::InvalidWindowBounds);
        }
        let bounds = WindowBounds {
            x: f64::from(rect.left),
            y: f64::from(rect.top),
            width: width as f64,
            height: height as f64,
        };
        Ok((bounds, read_virtual_screen()?))
    }

    /// Keyboard and text require the target to be the foreground root;
    /// otherwise one `SetForegroundWindow` attempt is made. Mouse actions do
    /// not focus-steal: a click legitimately raises the window.
    fn ensure_foreground(target: &WindowTarget) -> Result<(), InputError> {
        let _dpi = DpiGuard::enter();
        let hwnd = hwnd_of(target);
        if is_foreground_root(hwnd) {
            return Ok(());
        }
        let _ = unsafe { SetForegroundWindow(hwnd) };
        if is_foreground_root(hwnd) {
            return Ok(());
        }
        Err(InputError::FocusLost)
    }

    fn is_foreground_root(hwnd: HWND) -> bool {
        let foreground = unsafe { GetForegroundWindow() };
        if foreground == hwnd {
            return true;
        }
        if foreground.0.is_null() {
            return false;
        }
        let fg_root = unsafe { GetAncestor(foreground, GA_ROOT) };
        let target_root = unsafe { GetAncestor(hwnd, GA_ROOT) };
        !fg_root.0.is_null() && fg_root == target_root
    }

    fn mouse_button_flags(button: MouseButton, down: bool) -> MOUSE_EVENT_FLAGS {
        match (button, down) {
            (MouseButton::Left, true) => MOUSEEVENTF_LEFTDOWN,
            (MouseButton::Left, false) => MOUSEEVENTF_LEFTUP,
            (MouseButton::Right, true) => MOUSEEVENTF_RIGHTDOWN,
            (MouseButton::Right, false) => MOUSEEVENTF_RIGHTUP,
            (MouseButton::Middle, true) => MOUSEEVENTF_MIDDLEDOWN,
            (MouseButton::Middle, false) => MOUSEEVENTF_MIDDLEUP,
        }
    }

    fn mouse_input(dx: i32, dy: i32, flags: MOUSE_EVENT_FLAGS, mouse_data: u32) -> INPUT {
        INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx,
                    dy,
                    mouseData: mouse_data,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }
    }

    fn keyboard_input(key: WinKey, down: bool) -> INPUT {
        let mut flags = KEYBD_EVENT_FLAGS(0);
        if !down {
            flags |= KEYEVENTF_KEYUP;
        }
        if key.extended() {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(key.vk()),
                    wScan: 0,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }
    }

    fn unicode_input(unit: u16, down: bool) -> INPUT {
        let mut flags = KEYEVENTF_UNICODE;
        if !down {
            flags |= KEYEVENTF_KEYUP;
        }
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(0),
                    wScan: unit,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }
    }

    fn planned_to_inputs(batch: &[PlannedInput]) -> Vec<INPUT> {
        batch
            .iter()
            .map(|event| match *event {
                // `MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK`: dx/dy
                // carry the planner's normalized 0..=65535 virtual-desktop
                // coordinates directly.
                PlannedInput::MoveAbsolute { x, y } => mouse_input(
                    i32::from(x),
                    i32::from(y),
                    MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                    0,
                ),
                PlannedInput::Button { button, down } => {
                    mouse_input(0, 0, mouse_button_flags(button, down), 0)
                }
                PlannedInput::Wheel { axis, delta } => {
                    let flags = match axis {
                        WheelAxis::Vertical => MOUSEEVENTF_WHEEL,
                        WheelAxis::Horizontal => MOUSEEVENTF_HWHEEL,
                    };
                    mouse_input(0, 0, flags, delta as u32)
                }
                PlannedInput::Key { key, down } => keyboard_input(key, down),
                PlannedInput::Unicode { unit, down } => unicode_input(unit, down),
            })
            .collect()
    }

    fn send_batch(inputs: &[INPUT]) -> Result<(), InputError> {
        let requested = inputs.len() as u32;
        let injected = unsafe { SendInput(inputs, size_of::<INPUT>() as i32) };
        if injected == requested {
            return Ok(());
        }
        Err(InputError::InjectionBlocked {
            injected,
            requested,
            last_error: unsafe { GetLastError() }.0,
        })
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum FocusPolicy {
        /// Mouse and wheel: no focus requirement.
        None,
        /// Keyboard and text: the target must own the foreground root.
        Keyboard,
    }

    /// Window-scoped injector: validates, plans, sends, then confirms.
    ///
    /// Holds the press/release tracking so `stop` (or `Drop`) can release
    /// previously injected keys and buttons. Every public method re-runs the
    /// full validation gate — no cached permission, liveness or focus state
    /// is ever trusted across dispatches. On any refusal everything
    /// previously injected is released (best-effort) before the error is
    /// returned.
    pub struct WindowInputInjector {
        target: WindowTarget,
        planner: InputPlanner,
    }

    impl WindowInputInjector {
        /// Construction never touches the OS; every injection gates instead.
        pub fn new(target: WindowTarget) -> Result<Self, InputError> {
            Ok(Self {
                target,
                planner: InputPlanner::new(),
            })
        }

        pub fn target(&self) -> &WindowTarget {
            &self.target
        }

        /// Absolute move onto the window's current bounds.
        pub fn move_to(&mut self, nx: f64, ny: f64) -> Result<(), InputError> {
            let (bounds, screen) = validate(&self.target)?;
            let outcome = self.planner.plan_move(nx, ny, &bounds, &screen)?;
            self.dispatch(outcome, FocusPolicy::None)
        }

        pub fn button(
            &mut self,
            nx: f64,
            ny: f64,
            button: MouseButton,
            down: bool,
        ) -> Result<(), InputError> {
            let (bounds, screen) = validate(&self.target)?;
            let outcome = self
                .planner
                .plan_button(nx, ny, button, down, &bounds, &screen)?;
            self.dispatch(outcome, FocusPolicy::None)
        }

        pub fn wheel(&mut self, dx: f64, dy: f64, precise: bool) -> Result<(), InputError> {
            let (bounds, screen) = validate(&self.target)?;
            let outcome = self.planner.plan_wheel(dx, dy, precise, &bounds, &screen)?;
            self.dispatch(outcome, FocusPolicy::None)
        }

        /// macOS-semantic key event (protocol `keyCode`/`modifiers`).
        pub fn key(&mut self, key_code: u16, modifiers: u64, down: bool) -> Result<(), InputError> {
            let (_bounds, _screen) = validate(&self.target)?;
            let outcome = self.planner.plan_key(key_code, modifiers, down)?;
            self.dispatch(outcome, FocusPolicy::Keyboard)
        }

        /// UTF-8 text commit, injected as Unicode keystrokes.
        pub fn text(&mut self, text: &str) -> Result<(), InputError> {
            let (_bounds, _screen) = validate(&self.target)?;
            let outcome = self.planner.plan_text(text)?;
            self.dispatch(outcome, FocusPolicy::Keyboard)
        }

        /// Releases everything previously injected (best-effort) and stops
        /// tracking. Safe to call repeatedly; `Drop` calls this.
        pub fn stop(&mut self) {
            self.emit_release_all();
        }

        /// Releases the keys and buttons a previous session left held down,
        /// without tearing the injector down.
        ///
        /// The daemon calls this at startup: a session that ended while a
        /// modifier or a mouse button was down would otherwise leave the
        /// remote application believing it is still held.
        pub fn release_stuck_inputs(&mut self) {
            self.emit_release_all();
        }

        fn dispatch(&mut self, outcome: PlanOutcome, focus: FocusPolicy) -> Result<(), InputError> {
            match self.run(outcome, focus) {
                Ok(()) => Ok(()),
                Err(error) => {
                    // The stream may have partially injected: release every
                    // held key and button before reporting the failure.
                    self.emit_release_all();
                    Err(error)
                }
            }
        }

        fn run(
            &mut self,
            (batches, confirmation): PlanOutcome,
            focus: FocusPolicy,
        ) -> Result<(), InputError> {
            if batches.is_empty() {
                self.planner.confirm(confirmation);
                return Ok(());
            }
            if focus == FocusPolicy::Keyboard {
                ensure_foreground(&self.target)?;
            }
            for batch in merge_batches(&batches, MAX_SEND_BATCH) {
                // Re-gate the desktop between batches: hostd's lock polling
                // has gaps, so this per-batch check is the only current
                // authority.
                ensure_interactive_input_desktop()?;
                let inputs = planned_to_inputs(&batch);
                send_batch(&inputs)?;
            }
            self.planner.confirm(confirmation);
            Ok(())
        }

        fn emit_release_all(&mut self) {
            let bounds = match validate(&self.target) {
                Ok((bounds, _)) => Some(bounds),
                // Target unreachable (closed / locked desktop): release
                // without coordinates so position-independent key-ups and
                // button-ups still go out.
                Err(_) => None,
            };
            if let Ok((batches, confirmation)) = match bounds {
                Some(bounds) => {
                    let screen = current_virtual_screen();
                    match screen {
                        Ok(screen) => self.planner.plan_release_all(Some(&bounds), Some(&screen)),
                        Err(_) => self.planner.plan_release_all(None, None),
                    }
                }
                None => self.planner.plan_release_all(None, None),
            } {
                for batch in merge_batches(&batches, MAX_SEND_BATCH) {
                    let inputs = planned_to_inputs(&batch);
                    let _ = send_batch(&inputs);
                }
                self.planner.confirm(confirmation);
            }
            self.planner.clear();
        }
    }

    impl Drop for WindowInputInjector {
        fn drop(&mut self) {
            self.emit_release_all();
        }
    }

    /// Unconditional stuck-input cleanup for daemon startup, mirroring the
    /// macOS `releaseAllModifiersAndMouseAtStartup`: releases the three
    /// mouse buttons and both sides of every Windows modifier key without
    /// reading any tracking state.
    pub fn force_release_all_modifiers_and_buttons() {
        let buttons = [
            (MouseButton::Left, MOUSEEVENTF_LEFTUP),
            (MouseButton::Right, MOUSEEVENTF_RIGHTUP),
            (MouseButton::Middle, MOUSEEVENTF_MIDDLEUP),
        ];
        let modifiers = [
            WinKey::LShift,
            WinKey::RShift,
            WinKey::LControl,
            WinKey::RControl,
            WinKey::LMenu,
            WinKey::RMenu,
        ];
        let inputs: Vec<INPUT> = buttons
            .iter()
            .map(|(_button, flags)| mouse_input(0, 0, *flags, 0))
            .chain(modifiers.iter().map(|key| keyboard_input(*key, false)))
            .collect();
        let _ = send_batch(&inputs);
    }
}

// The Windows executor lives at `input::executor`; win.rs wiring imports
// `crate::input::executor::{WindowInputInjector,
// force_release_all_modifiers_and_buttons}` directly (a root re-export would
// be an unused import until that wiring lands).

// ---------------------------------------------------------------------------
// Tests (pure planning only; never calls SendInput)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn bounds(x: f64, y: f64, width: f64, height: f64) -> WindowBounds {
        WindowBounds {
            x,
            y,
            width,
            height,
        }
    }

    fn screen(x: i32, y: i32, width: i32, height: i32) -> VirtualScreen {
        VirtualScreen {
            x,
            y,
            width,
            height,
        }
    }

    fn flat(batches: &[Vec<PlannedInput>]) -> Vec<PlannedInput> {
        batches.iter().flatten().copied().collect()
    }

    fn wheel_events(batches: &[Vec<PlannedInput>]) -> Vec<PlannedInput> {
        flat(batches)
            .into_iter()
            .filter(|event| matches!(event, PlannedInput::Wheel { .. }))
            .collect()
    }

    #[test]
    fn fixed_point_conversion_matches_hostd_extent() {
        assert_eq!(unit_from_fixed65k(0.0), 0.0);
        assert_eq!(unit_from_fixed65k(32_768.0), 0.5);
        assert_eq!(unit_from_fixed65k(65_535.0), 65_535.0 / 65_536.0);
        assert_eq!(unit_from_fixed65k(65_536.0), 1.0);
    }

    #[test]
    fn edge_coordinates_map_to_first_and_last_pixel() {
        // Window on a secondary monitor sharing the virtual screen origin.
        let b = bounds(-1200.0, -300.0, 800.0, 600.0);
        let s = screen(-1200, -300, 3840, 2160);

        let mut planner = InputPlanner::new();
        let (batches, confirmation) = planner.plan_move(0.0, 0.0, &b, &s).unwrap();
        planner.confirm(confirmation);
        assert_eq!(
            flat(&batches),
            vec![PlannedInput::MoveAbsolute { x: 0, y: 0 }]
        );

        // Last pixel: x = -1200 + 799 = -401 -> 799 * 65535 / 3839 = 13639;
        // y = -300 + 599 = 299 -> 599 * 65535 / 2159 = 18182.
        let (batches, confirmation) = planner.plan_move(1.0, 1.0, &b, &s).unwrap();
        planner.confirm(confirmation);
        assert_eq!(
            flat(&batches),
            vec![PlannedInput::MoveAbsolute {
                x: 13_639,
                y: 18_182
            }]
        );
    }

    #[test]
    fn hostd_fixed_point_extremes_hit_the_outer_pixels() {
        let b = bounds(100.0, 50.0, 540.0, 950.0);
        let s = screen(0, 0, 1920, 1080);
        let mut planner = InputPlanner::new();

        let (batches, confirmation) = planner
            .plan_move(
                unit_from_fixed65k(65_535.0),
                unit_from_fixed65k(65_535.0),
                &b,
                &s,
            )
            .unwrap();
        planner.confirm(confirmation);
        let events = flat(&batches);
        assert_eq!(events.len(), 1);
        match events[0] {
            PlannedInput::MoveAbsolute { x, y } => {
                // x pixel = 100 + 539 = 639 -> 639 * 65535 / 1919 = 21822;
                // y pixel = 50 + 949 = 999 -> 999 * 65535 / 1079 = 60676.
                assert_eq!((x, y), (21_822, 60_676));
            }
            other => panic!("expected move, got {other:?}"),
        }
    }

    #[test]
    fn out_of_range_and_non_finite_coordinates_are_rejected() {
        let b = bounds(0.0, 0.0, 100.0, 100.0);
        let s = screen(0, 0, 1000, 1000);
        let mut planner = InputPlanner::new();
        assert_eq!(
            planner.plan_move(-0.01, 0.5, &b, &s).unwrap_err(),
            InputError::CoordinateOutOfRange
        );
        assert_eq!(
            planner.plan_move(1.01, 0.5, &b, &s).unwrap_err(),
            InputError::CoordinateOutOfRange
        );
        assert_eq!(
            planner.plan_move(f64::NAN, 0.5, &b, &s).unwrap_err(),
            InputError::NonFiniteInput
        );
        assert!(planner.is_idle(), "failures never mutate tracking state");
    }

    #[test]
    fn zero_bounds_and_invalid_targets_fail_safely() {
        let s = screen(0, 0, 1000, 1000);
        let mut planner = InputPlanner::new();
        assert_eq!(
            planner
                .plan_move(0.5, 0.5, &bounds(0.0, 0.0, 0.0, 0.0), &s)
                .unwrap_err(),
            InputError::InvalidWindowBounds
        );
        assert_eq!(
            WindowTarget::new(0, 5).unwrap_err(),
            InputError::TargetClosed
        );
        assert_eq!(
            WindowTarget::new(42, 0).unwrap_err(),
            InputError::OwnerChanged {
                expected: 0,
                actual: 0
            }
        );
        assert!(WindowTarget::new(42, 7).is_ok());
    }

    #[test]
    fn middle_button_roundtrips_independently() {
        let b = bounds(0.0, 0.0, 100.0, 100.0);
        let s = screen(0, 0, 1000, 1000);
        let mut planner = InputPlanner::new();
        let (_, confirmation) = planner
            .plan_button(0.5, 0.5, MouseButton::Middle, true, &b, &s)
            .unwrap();
        planner.confirm(confirmation);
        let (batches, confirmation) = planner
            .plan_button(0.5, 0.5, MouseButton::Middle, false, &b, &s)
            .unwrap();
        planner.confirm(confirmation);
        let events = flat(&batches);
        assert_eq!(
            events[1],
            PlannedInput::Button {
                button: MouseButton::Middle,
                down: false
            }
        );
        assert!(planner.is_idle());
    }

    #[test]
    fn button_tracks_press_and_release_and_ignores_unbalanced_events() {
        let b = bounds(0.0, 0.0, 100.0, 100.0);
        let s = screen(0, 0, 1000, 1000);
        let mut planner = InputPlanner::new();

        let (batches, confirmation) = planner
            .plan_button(0.25, 0.75, MouseButton::Right, true, &b, &s)
            .unwrap();
        planner.confirm(confirmation);
        let events = flat(&batches);
        assert_eq!(events.len(), 2, "move + down in one batch");
        // x pixel 25 -> 25 * 65535 / 999 = 1640; y pixel 75 -> 4920.
        assert_eq!(events[0], PlannedInput::MoveAbsolute { x: 1_640, y: 4_920 });
        assert_eq!(
            events[1],
            PlannedInput::Button {
                button: MouseButton::Right,
                down: true
            }
        );

        // Duplicate down: move only, no second down.
        let (batches, confirmation) = planner
            .plan_button(0.25, 0.75, MouseButton::Right, true, &b, &s)
            .unwrap();
        planner.confirm(confirmation);
        assert_eq!(flat(&batches).len(), 1);

        // Spurious up for a never-pressed button: no button event.
        let (batches, confirmation) = planner
            .plan_button(0.5, 0.5, MouseButton::Left, false, &b, &s)
            .unwrap();
        planner.confirm(confirmation);
        assert_eq!(flat(&batches).len(), 1);

        // Release.
        let (batches, confirmation) = planner
            .plan_button(0.5, 0.5, MouseButton::Right, false, &b, &s)
            .unwrap();
        planner.confirm(confirmation);
        assert_eq!(
            flat(&batches),
            vec![
                PlannedInput::MoveAbsolute { x: 3_280, y: 3_280 },
                PlannedInput::Button {
                    button: MouseButton::Right,
                    down: false
                },
            ]
        );
        assert!(planner.is_idle());
    }

    #[test]
    fn release_all_emits_buttons_then_keys_once() {
        let b = bounds(0.0, 0.0, 200.0, 100.0);
        let s = screen(0, 0, 2000, 1000);
        let mut planner = InputPlanner::new();
        let (_, confirmation) = planner
            .plan_button(0.5, 0.5, MouseButton::Left, true, &b, &s)
            .unwrap();
        planner.confirm(confirmation);
        let (_, confirmation) = planner
            .plan_key(0x37, mac_modifiers::COMMAND, true)
            .unwrap();
        planner.confirm(confirmation);
        assert!(!planner.is_idle());

        let (batches, confirmation) = planner.plan_release_all(Some(&b), Some(&s)).unwrap();
        planner.confirm(confirmation);
        let events = flat(&batches);
        // Move to last point: x pixel 100 -> 100*65535/1999 = 3278;
        // y pixel 50 -> 50*65535/999 = 3280.
        assert_eq!(
            events,
            vec![
                PlannedInput::MoveAbsolute { x: 3_278, y: 3_280 },
                PlannedInput::Button {
                    button: MouseButton::Left,
                    down: false
                },
                PlannedInput::Key {
                    key: WinKey::LControl,
                    down: false
                },
            ]
        );
        // Idempotent.
        let (batches, _) = planner.plan_release_all(Some(&b), Some(&s)).unwrap();
        assert!(batches.is_empty());
        assert!(planner.is_idle());
    }

    #[test]
    fn shortcut_down_up_sends_balanced_modifier_and_key_events() {
        let mut planner = InputPlanner::new();

        let (batches, confirmation) = planner
            .plan_key(0x08, mac_modifiers::COMMAND, true)
            .unwrap();
        planner.confirm(confirmation);
        assert_eq!(
            flat(&batches),
            vec![
                PlannedInput::Key {
                    key: WinKey::LControl,
                    down: true
                },
                PlannedInput::Key {
                    key: WinKey::Char(0x43),
                    down: true
                },
            ]
        );

        let (batches, confirmation) = planner
            .plan_key(0x08, mac_modifiers::COMMAND, false)
            .unwrap();
        planner.confirm(confirmation);
        assert_eq!(
            flat(&batches),
            vec![
                PlannedInput::Key {
                    key: WinKey::Char(0x43),
                    down: false
                },
                PlannedInput::Key {
                    key: WinKey::LControl,
                    down: false
                },
            ]
        );
        assert!(planner.is_idle());
    }

    #[test]
    fn command_and_control_share_one_ctrl_ref_count() {
        let mut planner = InputPlanner::new();
        // Hold Cmd (0x37 down), then press/release a Ctrl chord, then Cmd up.
        let (_, confirmation) = planner
            .plan_key(0x37, mac_modifiers::COMMAND, true)
            .unwrap();
        planner.confirm(confirmation);
        let (batches, confirmation) = planner
            .plan_key(0x00, mac_modifiers::CONTROL, true)
            .unwrap();
        planner.confirm(confirmation);
        assert_eq!(
            flat(&batches),
            vec![PlannedInput::Key {
                key: WinKey::Char(0x41),
                down: true
            }],
            "Ctrl must not be double-pressed while Cmd already holds it"
        );
        let (batches, confirmation) = planner
            .plan_key(0x00, mac_modifiers::CONTROL, false)
            .unwrap();
        planner.confirm(confirmation);
        assert_eq!(
            flat(&batches),
            vec![PlannedInput::Key {
                key: WinKey::Char(0x41),
                down: false
            }],
            "and must not release the Ctrl Cmd still holds"
        );
        let (batches, confirmation) = planner
            .plan_key(0x37, mac_modifiers::COMMAND, false)
            .unwrap();
        planner.confirm(confirmation);
        assert_eq!(
            flat(&batches),
            vec![PlannedInput::Key {
                key: WinKey::LControl,
                down: false
            }]
        );
        assert!(planner.is_idle());
    }

    #[test]
    fn overlapping_chords_release_the_shared_modifier_once() {
        let mut planner = InputPlanner::new();
        // Two synthesized chords sharing Ctrl, released in reverse order.
        let (_, confirmation) = planner
            .plan_key(0x08, mac_modifiers::COMMAND, true)
            .unwrap();
        planner.confirm(confirmation);
        let (_, confirmation) = planner
            .plan_key(0x09, mac_modifiers::COMMAND, true)
            .unwrap();
        planner.confirm(confirmation);
        let (batches, confirmation) = planner
            .plan_key(0x08, mac_modifiers::COMMAND, false)
            .unwrap();
        planner.confirm(confirmation);
        assert_eq!(
            flat(&batches),
            vec![PlannedInput::Key {
                key: WinKey::Char(0x43),
                down: false
            }],
            "first chord up keeps Ctrl down for the second chord"
        );
        let (batches, confirmation) = planner
            .plan_key(0x09, mac_modifiers::COMMAND, false)
            .unwrap();
        planner.confirm(confirmation);
        assert_eq!(
            flat(&batches),
            vec![
                PlannedInput::Key {
                    key: WinKey::Char(0x56),
                    down: false
                },
                PlannedInput::Key {
                    key: WinKey::LControl,
                    down: false
                },
            ],
            "last chord up releases the shared Ctrl exactly once"
        );
        assert!(planner.is_idle());
    }

    #[test]
    fn direct_modifier_hold_outlives_a_chord_and_releases_cleanly() {
        let mut planner = InputPlanner::new();
        // Synthesize a chord's Ctrl, then press Cmd directly: the hold
        // transfers, so no duplicate Ctrl down goes out.
        let (_, confirmation) = planner
            .plan_key(0x08, mac_modifiers::COMMAND, true)
            .unwrap();
        planner.confirm(confirmation);
        let (batches, confirmation) = planner
            .plan_key(0x37, mac_modifiers::COMMAND, true)
            .unwrap();
        planner.confirm(confirmation);
        assert!(
            batches.is_empty(),
            "Cmd (0x37 = LControl direct) over a synthesized Ctrl injects nothing"
        );
        // Chord up must NOT release Ctrl (the direct Cmd hold covers it).
        let (batches, confirmation) = planner
            .plan_key(0x08, mac_modifiers::COMMAND, false)
            .unwrap();
        planner.confirm(confirmation);
        assert_eq!(
            flat(&batches),
            vec![PlannedInput::Key {
                key: WinKey::Char(0x43),
                down: false
            }]
        );
        // Direct Cmd release emits the single Ctrl up.
        let (batches, confirmation) = planner
            .plan_key(0x37, mac_modifiers::COMMAND, false)
            .unwrap();
        planner.confirm(confirmation);
        assert_eq!(
            flat(&batches),
            vec![PlannedInput::Key {
                key: WinKey::LControl,
                down: false
            }]
        );
        assert!(planner.is_idle());
    }

    #[test]
    fn modifier_key_pressed_directly_does_not_double_inject_itself() {
        let mut planner = InputPlanner::new();
        let (batches, confirmation) = planner
            .plan_key(0x37, mac_modifiers::COMMAND, true)
            .unwrap();
        planner.confirm(confirmation);
        assert_eq!(flat(&batches).len(), 1, "no synthesized second Ctrl");
        let (batches, confirmation) = planner.plan_key(0x3C, mac_modifiers::SHIFT, true).unwrap();
        planner.confirm(confirmation);
        assert_eq!(
            flat(&batches),
            vec![PlannedInput::Key {
                key: WinKey::RShift,
                down: true
            }],
            "right-side key is injected directly; no left twin synthesized"
        );
    }

    #[test]
    fn auto_repeat_and_spurious_up_do_not_unbalance_state() {
        let mut planner = InputPlanner::new();
        let (_, confirmation) = planner.plan_key(0x31, 0, true).unwrap();
        planner.confirm(confirmation);
        // Auto-repeat down: no new events.
        let (batches, confirmation) = planner.plan_key(0x31, 0, true).unwrap();
        planner.confirm(confirmation);
        assert!(batches.is_empty());
        // Spurious up with nothing held: nothing.
        let (batches, confirmation) = planner.plan_key(0x32, 0, false).unwrap();
        planner.confirm(confirmation);
        assert!(batches.is_empty());
        // Real up works.
        let (batches, confirmation) = planner.plan_key(0x31, 0, false).unwrap();
        planner.confirm(confirmation);
        assert_eq!(flat(&batches).len(), 1);
        assert!(planner.is_idle());
    }

    #[test]
    fn three_key_chord_and_release_all_are_balanced() {
        let mut planner = InputPlanner::new();
        let mask = mac_modifiers::COMMAND | mac_modifiers::OPTION | mac_modifiers::SHIFT;
        let (batches, confirmation) = planner.plan_key(0x00, mask, true).unwrap();
        planner.confirm(confirmation);
        assert_eq!(
            flat(&batches),
            vec![
                PlannedInput::Key {
                    key: WinKey::LShift,
                    down: true
                },
                PlannedInput::Key {
                    key: WinKey::LControl,
                    down: true
                },
                PlannedInput::Key {
                    key: WinKey::LMenu,
                    down: true
                },
                PlannedInput::Key {
                    key: WinKey::Char(0x41),
                    down: true
                },
            ]
        );
        let (release, confirmation) = planner.plan_release_all(None, None).unwrap();
        planner.confirm(confirmation);
        let ups: Vec<PlannedInput> = flat(&release)
            .into_iter()
            .filter(|event| matches!(event, PlannedInput::Key { down: false, .. }))
            .collect();
        assert_eq!(ups.len(), 4, "one up per injected key, none missing");
        assert!(planner.is_idle());
    }

    #[test]
    fn masked_auto_repeat_does_not_strand_the_synthesized_modifier() {
        let mut planner = InputPlanner::new();
        let (_, confirmation) = planner
            .plan_key(0x08, mac_modifiers::COMMAND, true)
            .unwrap();
        planner.confirm(confirmation);
        // Holding the chord auto-repeats the same masked down; every repeat
        // must inject nothing new and must not add a second synth consumer.
        for _ in 0..3 {
            let (batches, confirmation) = planner
                .plan_key(0x08, mac_modifiers::COMMAND, true)
                .unwrap();
            planner.confirm(confirmation);
            assert!(batches.is_empty(), "repeat injects nothing new");
        }
        // A single up must release the letter AND the synthesized Ctrl.
        let (batches, confirmation) = planner
            .plan_key(0x08, mac_modifiers::COMMAND, false)
            .unwrap();
        planner.confirm(confirmation);
        assert_eq!(
            flat(&batches),
            vec![
                PlannedInput::Key {
                    key: WinKey::Char(0x43),
                    down: false
                },
                PlannedInput::Key {
                    key: WinKey::LControl,
                    down: false
                },
            ]
        );
        assert!(
            planner.is_idle(),
            "one up must release the whole repeat-ref-counted chord"
        );
    }

    #[test]
    fn key_up_with_omitted_modifier_mask_still_releases_the_chord_modifiers() {
        let mut planner = InputPlanner::new();
        let (_, confirmation) = planner
            .plan_key(0x08, mac_modifiers::COMMAND, true)
            .unwrap();
        planner.confirm(confirmation);
        // macOS: Cmd released before the letter, so the letter's keyUp
        // carries mask 0 — the synthesized Ctrl must go up anyway.
        let (batches, confirmation) = planner.plan_key(0x08, 0, false).unwrap();
        planner.confirm(confirmation);
        assert_eq!(
            flat(&batches),
            vec![
                PlannedInput::Key {
                    key: WinKey::Char(0x43),
                    down: false
                },
                PlannedInput::Key {
                    key: WinKey::LControl,
                    down: false
                },
            ]
        );
        assert!(planner.is_idle(), "no modifier survives a mask-0 key-up");
    }

    #[test]
    fn release_all_emits_key_ups_when_the_last_point_is_off_screen() {
        let b = bounds(0.0, 0.0, 100.0, 100.0);
        let s = screen(0, 0, 1000, 1000);
        let mut planner = InputPlanner::new();
        let (_, confirmation) = planner.plan_move(0.5, 0.5, &b, &s).unwrap();
        planner.confirm(confirmation);
        let (_, confirmation) = planner
            .plan_key(0x08, mac_modifiers::COMMAND, true)
            .unwrap();
        planner.confirm(confirmation);
        assert!(!planner.is_idle());

        // Display topology change: the window's pixels now lie outside the
        // virtual screen, so the positioning move cannot be computed. The
        // release must still go out.
        let moved_screen = screen(2_000, 2_000, 1_000, 1_000);
        let (batches, confirmation) = planner
            .plan_release_all(Some(&b), Some(&moved_screen))
            .unwrap();
        planner.confirm(confirmation);
        let events = flat(&batches);
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, PlannedInput::MoveAbsolute { .. })),
            "the uncomputable positioning move is skipped"
        );
        let ups: Vec<&PlannedInput> = events
            .iter()
            .filter(|event| matches!(event, PlannedInput::Key { down: false, .. }))
            .collect();
        assert_eq!(ups.len(), 2, "letter and synthesized Ctrl both go up");
        assert!(ups.contains(&&PlannedInput::Key {
            key: WinKey::Char(0x43),
            down: false
        }));
        assert!(ups.contains(&&PlannedInput::Key {
            key: WinKey::LControl,
            down: false
        }));
        assert!(planner.is_idle());
    }

    #[test]
    fn text_chunks_and_surrogate_pairs() {
        let mut planner = InputPlanner::new();
        let (batches, _) = planner.plan_text("A\u{754C}\u{1F600}").unwrap();
        // A: down+up. U+754C (BMP): down+up. U+1F600: nested pair.
        assert_eq!(batches.len(), 3);
        assert_eq!(
            batches[0],
            vec![
                PlannedInput::Unicode {
                    unit: 0x41,
                    down: true
                },
                PlannedInput::Unicode {
                    unit: 0x41,
                    down: false
                },
            ]
        );
        assert_eq!(
            batches[1],
            vec![
                PlannedInput::Unicode {
                    unit: 0x754C,
                    down: true
                },
                PlannedInput::Unicode {
                    unit: 0x754C,
                    down: false
                },
            ]
        );
        assert_eq!(
            batches[2],
            vec![
                PlannedInput::Unicode {
                    unit: 0xD83D,
                    down: true
                },
                PlannedInput::Unicode {
                    unit: 0xDE00,
                    down: true
                },
                PlannedInput::Unicode {
                    unit: 0xDE00,
                    down: false
                },
                PlannedInput::Unicode {
                    unit: 0xD83D,
                    down: false
                },
            ]
        );
        assert!(planner.is_idle(), "text never leaves held state");
    }

    #[test]
    fn ascii_runs_merge_into_limited_send_batches() {
        let mut planner = InputPlanner::new();
        let (batches, _) = planner.plan_text(&"a".repeat(21)).unwrap();
        assert_eq!(batches.len(), 21);
        let merged = merge_batches(&batches, MAX_SEND_BATCH);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].len(), 42);

        // Exactly MAX_SEND_BATCH events stay one call; one more splits.
        let (batches, _) = planner.plan_text(&"a".repeat(32)).unwrap();
        assert_eq!(merge_batches(&batches, MAX_SEND_BATCH).len(), 1);
        let (batches, _) = planner.plan_text(&"a".repeat(33)).unwrap();
        let merged = merge_batches(&batches, MAX_SEND_BATCH);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].len(), MAX_SEND_BATCH);
    }

    #[test]
    fn text_chunk_boundaries_never_split_surrogate_pairs() {
        let mut planner = InputPlanner::new();
        // 19 BMP units + an astral pair: the chunk limit would cut between
        // the pair's units, so the pair is pulled into the next chunk.
        let mut text = String::new();
        text.push_str(&"a".repeat(19));
        text.push('\u{1F600}');
        let (batches, _) = planner.plan_text(&text).unwrap();
        assert_eq!(batches.len(), 20, "19 ASCII scalars + the pair");
        assert_eq!(batches[19].len(), 4, "pair stays nested in one batch");
    }

    #[test]
    fn text_commit_size_is_enforced() {
        let mut planner = InputPlanner::new();
        let oversized = "\u{5B57}".repeat(171); // 513 bytes, mirrors core's test
        assert_eq!(
            planner.plan_text(&oversized).unwrap_err(),
            InputError::TextCommitTooLarge
        );
        let exactly_512 = "a".repeat(512);
        assert!(planner.plan_text(&exactly_512).is_ok());
    }

    #[test]
    fn wheel_precise_accumulates_fractions_into_lines() {
        let b = bounds(0.0, 0.0, 100.0, 100.0);
        let s = screen(0, 0, 1000, 1000);
        let mut planner = InputPlanner::new();

        // 32 px precise = exactly one line (WHEEL_DELTA / 3 raw units).
        let (batches, confirmation) = planner.plan_wheel(0.0, 32.0, true, &b, &s).unwrap();
        planner.confirm(confirmation);
        assert_eq!(
            wheel_events(&batches),
            vec![PlannedInput::Wheel {
                axis: WheelAxis::Vertical,
                delta: 40
            }]
        );

        // +8 px: 8/32 = 0.25 lines — no event, fraction kept.
        let (batches, confirmation) = planner.plan_wheel(0.0, 8.0, true, &b, &s).unwrap();
        planner.confirm(confirmation);
        assert!(wheel_events(&batches).is_empty());
        // +40 px: total 48/32 = 1.5 -> one more line.
        let (batches, confirmation) = planner.plan_wheel(0.0, 40.0, true, &b, &s).unwrap();
        planner.confirm(confirmation);
        assert_eq!(
            wheel_events(&batches),
            vec![PlannedInput::Wheel {
                axis: WheelAxis::Vertical,
                delta: 40
            }]
        );
        // -160 px: 0.5 - 5.0 = -4.5 -> one -160 event (4 lines), -0.5 kept.
        let (batches, confirmation) = planner.plan_wheel(0.0, -160.0, true, &b, &s).unwrap();
        planner.confirm(confirmation);
        assert_eq!(
            wheel_events(&batches),
            vec![PlannedInput::Wheel {
                axis: WheelAxis::Vertical,
                delta: -160
            }]
        );
        assert!(
            planner.is_idle(),
            "no held keys or buttons; only a sub-line fraction remains"
        );
    }

    #[test]
    fn wheel_lines_scale_and_horizontal_axis_splits() {
        let b = bounds(0.0, 0.0, 100.0, 100.0);
        let s = screen(0, 0, 1000, 1000);
        let mut planner = InputPlanner::new();
        // 1 line dy + 1 line dx -> one line event on each axis.
        let (batches, confirmation) = planner.plan_wheel(1.0, 1.0, false, &b, &s).unwrap();
        planner.confirm(confirmation);
        assert_eq!(
            wheel_events(&batches),
            vec![
                PlannedInput::Wheel {
                    axis: WheelAxis::Vertical,
                    delta: 40
                },
                PlannedInput::Wheel {
                    axis: WheelAxis::Horizontal,
                    delta: 40
                },
            ]
        );
        assert!(planner.is_idle());
        // Non-finite wheel deltas are rejected.
        assert_eq!(
            planner
                .plan_wheel(f64::INFINITY, 0.0, false, &b, &s)
                .unwrap_err(),
            InputError::NonFiniteInput
        );
    }

    #[test]
    fn mac_key_table_covers_shortcuts_and_nav() {
        // Letters of the shipped quick keys (Cmd-C/V/W, Esc, Tab, Return).
        assert_eq!(map_mac_key(0x08), Some(WinKey::Char(0x43)));
        assert_eq!(map_mac_key(0x09), Some(WinKey::Char(0x56)));
        assert_eq!(map_mac_key(0x0D), Some(WinKey::Char(0x57)));
        assert_eq!(map_mac_key(0x35), Some(WinKey::Escape));
        assert_eq!(map_mac_key(0x30), Some(WinKey::Tab));
        assert_eq!(map_mac_key(0x24), Some(WinKey::Return));
        // Modifiers on both sides.
        assert_eq!(map_mac_key(0x37), Some(WinKey::LControl));
        assert_eq!(map_mac_key(0x36), Some(WinKey::RControl));
        assert_eq!(map_mac_key(0x3B), Some(WinKey::LControl));
        assert_eq!(map_mac_key(0x3E), Some(WinKey::RControl));
        assert_eq!(map_mac_key(0x3A), Some(WinKey::LMenu));
        assert_eq!(map_mac_key(0x3D), Some(WinKey::RMenu));
        assert_eq!(map_mac_key(0x38), Some(WinKey::LShift));
        assert_eq!(map_mac_key(0x3C), Some(WinKey::RShift));
        // Navigation and extended keys.
        assert_eq!(map_mac_key(0x7B), Some(WinKey::Left));
        assert!(WinKey::Left.extended());
        assert_eq!(map_mac_key(0x7E), Some(WinKey::Up));
        assert_eq!(map_mac_key(0x75), Some(WinKey::Delete));
        assert!(WinKey::Delete.extended());
        assert!(!WinKey::RShift.extended());
        assert_eq!(map_mac_key(0x4C), Some(WinKey::KeypadEnter));
        assert!(WinKey::KeypadEnter.extended());
        assert_eq!(map_mac_key(0x52), Some(WinKey::Numpad(0)));
        assert!(!WinKey::Numpad(0).extended());
        assert_eq!(map_mac_key(0x48), Some(WinKey::VolumeUp));
        // Function keys.
        assert_eq!(map_mac_key(0x7A), Some(WinKey::F1));
        assert_eq!(map_mac_key(0x6F), Some(WinKey::F12));
        assert_eq!(map_mac_key(0x5A), Some(WinKey::F20));
        // Intentionally unmapped.
        assert_eq!(map_mac_key(0x3F), None, "Fn is not injectable");
        assert_eq!(map_mac_key(0x51), None, "keypad = / JIS underscore");
        assert_eq!(map_mac_key(0x5D), None, "JIS yen");
        assert_eq!(map_mac_key(0x66), None, "JIS eisu");
        assert_eq!(map_mac_key(0x68), None, "JIS kana");
        // Protocol bound and unmapped codes are refused by the planner.
        let mut planner = InputPlanner::new();
        assert_eq!(
            planner.plan_key(0x100, 0, true).unwrap_err(),
            InputError::UnmappedKeyCode(0x100)
        );
        assert_eq!(
            planner.plan_key(0x3F, 0, true).unwrap_err(),
            InputError::UnmappedKeyCode(0x3F)
        );
    }

    #[test]
    fn modifier_mask_mapping_is_side_aware_and_ordered() {
        assert!(mac_modifier_keys(0).is_empty());
        assert_eq!(mac_modifier_keys(mac_modifiers::CAPS_LOCK), vec![]);
        assert_eq!(mac_modifier_keys(mac_modifiers::FUNCTION), vec![]);
        assert_eq!(
            mac_modifier_keys(
                mac_modifiers::SHIFT | mac_modifiers::COMMAND | mac_modifiers::OPTION
            ),
            vec![WinKey::LShift, WinKey::LControl, WinKey::LMenu]
        );
        assert_eq!(
            mac_modifier_keys(mac_modifiers::COMMAND | mac_modifiers::CONTROL),
            vec![WinKey::LControl],
            "Cmd and Ctrl collapse onto one Ctrl"
        );
    }

    #[test]
    fn utf16_chunker_matches_macos_bridge_behavior() {
        let text = '\u{1F600}'.to_string().repeat(5); // 10 units, 5 pairs
        let chunks = utf16_chunks(&text, 6);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].len(), 6, "3 whole pairs");
        assert_eq!(chunks[1].len(), 4, "2 whole pairs");

        // A high surrogate never ends a chunk.
        let mut mixed = String::new();
        mixed.push_str("aaaaa");
        mixed.push('\u{1F600}');
        let chunks = utf16_chunks(&mixed, 6);
        assert_eq!(chunks[0], vec![0x61, 0x61, 0x61, 0x61, 0x61]);
        assert_eq!(chunks[1], vec![0xD83D, 0xDE00]);
    }

    #[test]
    fn virtual_screen_norm_handles_negative_origins() {
        let s = screen(-1920, -1080, 5760, 3240);
        assert_eq!(virtual_screen_norm(-1920, -1080, &s).unwrap(), (0, 0));
        assert_eq!(
            virtual_screen_norm(3839, 2159, &s).unwrap(),
            (65_535, 65_535)
        );
        // x = 0: (0 + 1920) * 65535 / 5759 = 21848.
        assert_eq!(virtual_screen_norm(0, 0, &s).unwrap().0, 21_848);
        assert_eq!(
            virtual_screen_norm(-9999, 0, &s).unwrap_err(),
            InputError::AbsoluteCoordinateOverflow
        );
        assert_eq!(
            virtual_screen_norm(0, 0, &screen(0, 0, 1, 1)).unwrap_err(),
            InputError::InvalidWindowBounds
        );
    }

    #[test]
    fn error_display_is_informative() {
        let rendered = InputError::OwnerChanged {
            expected: 1,
            actual: 2,
        }
        .to_string();
        assert!(rendered.contains("1") && rendered.contains("2"));
        assert!(
            InputError::UnmappedKeyCode(0x3F)
                .to_string()
                .contains("0x003f")
        );
        assert!(
            InputError::InjectionBlocked {
                injected: 1,
                requested: 3,
                last_error: 5
            }
            .to_string()
            .contains("1 of 3")
        );
        assert!(
            InputError::InputDesktopUnavailable
                .to_string()
                .contains("Default")
        );
    }
}
