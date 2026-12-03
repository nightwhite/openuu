# Real Screen Sharing & Remote Input Control Prototype Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Extend the macOS -> Web validation prototype so the user can choose a real Mac display (or the built-in test window) to stream via ScreenCaptureKit + VideoToolbox hardware H.264 and control that display with mouse, scroll, and keyboard events from the browser.

**Architecture:** `RSDeskFixture` (`prototype/capture/main.swift`) enumerates `SCShareableContent` displays alongside the existing test window, dynamically configures `SCStream` and the hardware H.264 `Encoder` to fit the chosen display aspect ratio within `1920×1080`, and maps validated normalized input commands to `CGEvent` calls inside that shared display's bounds when remote control is enabled. The Rust signaling/media bridge (`prototype/transport/src/rtc.rs`) validates strict typed input messages over the ordered `"fixture-input"` `RTCDataChannel` and forwards single-line JSON commands to `RSDeskFixture` stdin. The NSH web client (`prototype/web/host.js` + `prototype/web/App.tsx`) adapts the video stage aspect ratio to the incoming track dimensions, converts pointer coordinates relative to the actual rendered video sub-rect (avoiding letterbox drift), and forwards mouse, wheel, and keyboard events when the stage is active.

**Tech Stack:** Swift 5 (`ScreenCaptureKit`, `VideoToolbox`, `AppKit`, `ApplicationServices`), Rust (`webrtc = "0.14.0"`, `serde_json`, `tokio`), NSH + `@nsh-coss/ui` + WebRTC (`host.js`), `node --test`.

## Global Constraints

- Do not copy code from GPL/AGPL reference repos; keep all implementation self-authored.
- No silent fallbacks or degradation policies: require VideoToolbox hardware H.264, explicit Screen Recording (`CGPreflightScreenCaptureAccess`) and Accessibility (`AXIsProcessTrusted`) checks when sharing a display with control, and never inject input before sharing starts or into non-shared targets.
- Keep user-facing copy in `App.tsx` concise and directed at end users (never expose internal developer design rationale in UI copy).
- Preserve backwards compatibility for `测试窗口` mode (`tap` / `space` increments `操作 N` without touching OS mouse/keyboard).

## Review Focus

- **Letterbox coordinate offset**: If `<video>` uses `object-fit: contain` and the shared display is `16:10` (e.g. `1800×1169` Retina) inside a container with a different aspect ratio, naive `(clientX - rect.left) / rect.width` shifts click targets; compute the actual video content rect (`computeVideoContentRect`) from `videoWidth`/`videoHeight` and clamp outside clicks.
- **Drag and double-click synthesis**: Moving the mouse while the left/right button is pressed must emit `.leftMouseDragged`/`.rightMouseDragged` (not `.mouseMoved`) and increment `mouseEventClickState` for rapid clicks, or macOS drags/window-moves/double-clicks fail.
- **Display-bounded coordinate clamping & runaway prevention**: Every `x`/`y` arriving over WebRTC must be finite and clamped to `[0, 1]` in both Rust and Swift, mapped strictly to the currently shared `SCDisplay.frame`, and ignored if remote control is toggled off or sharing is stopped.
- **Self-capture / control loop on multi-display**: When sharing a real display, exclude the `RSDesk · 本地验证` window from `SCContentFilter` (`excludingWindows`) so the control panel never obscures or mirrors over the shared stream, and default-select the non-cursor display when two displays exist.
- **Non-blocking DataChannel / stdin line protocol**: High-frequency `mousemove` or `wheel` events must be throttled on the browser (~60 Hz) and bounded in Rust (`MAX_INPUT_BYTES = 256`, `mpsc` channel) so input bursts never block RTCP PLI/FIR handling or crash `serde_json`.

---

### Task 1: Typed Input Protocol & Validation in Rust Transport (`prototype/transport/src/rtc.rs`)

**Files:**
- Modify: `prototype/transport/src/rtc.rs:37-65,140-165,215-245,328-362`

**Interfaces:**
- Consumes: ordered `"fixture-input"` `RTCDataChannel` messages (JSON strings/objects, `<= 256` bytes).
- Produces: newline-delimited JSON commands written to `RSDeskFixture` stdin:
  - Legacy test-window actions `"tap"` / `"space"` serialize as `{"type":"tap"}\n` / `{"type":"space"}\n`.
  - Pointer & keyboard variants:
    - `MouseMove { x: f64, y: f64 }` (`x`, `y` finite in `0.0..=1.0`)
    - `MouseButton { state: ButtonState, button: MouseBtn, x: f64, y: f64 }` (`state`: `down | up`, `button`: `left | right | middle`)
    - `Wheel { dx: f64, dy: f64 }` (finite, clamped `[-120.0, 120.0]`)
    - `Key { state: KeyState, code: String, shift: bool, ctrl: bool, alt: bool, meta: bool }` (`code` ASCII alphanumeric `1..=24` chars)

- [ ] **Step 1: Add unit tests for input parsing & rejection in `prototype/transport/src/rtc.rs`**
  - Verify `"tap"` and `"space"` parse cleanly.
  - Verify valid `mouse_move`, `mouse_button`, `wheel`, and `key` JSON payloads serialize to single-line JSON without embedded newlines.
  - Verify `NaN`/out-of-range coordinates (`x: 1.5`, `x: -0.1`), invalid button names, overly long/newline-containing key codes, and arbitrary unknown action fields (`{"type":"exec","cmd":"ls"}`) are rejected.
- [ ] **Step 2: Run `cargo test --locked` to verify new tests fail before implementation**
  - Run: `(cd prototype/transport && cargo test --locked)`
- [ ] **Step 3: Implement `Input::parse_and_validate` + `Input::to_command_line` and update `on_data_channel` message limit (`<= 256` bytes) and `mpsc::channel(64)`**
  - Ensure `read_rtcp` and `input.recv()` keep handling PLI/FIR without starvation (`try_send` drops overflow move/wheel rather than blocking WebRTC callbacks).
- [ ] **Step 4: Run `cargo fmt --check && cargo test --locked` and verify all tests pass**
  - Run: `(cd prototype/transport && cargo fmt --check && cargo test --locked)`
  - Expected: `ok` for all unit tests.

---

### Task 2: Browser Coordinate Mapping, Pointer/Wheel/Keyboard Capture & Aspect-Aware Stage (`prototype/web/host.js`, `prototype/web/App.tsx`, `prototype/web/tests/host.test.js`)

**Files:**
- Modify: `prototype/web/host.js:1-15,350-455,610-639`
- Modify: `prototype/web/App.tsx:60-175,325-427`
- Modify: `prototype/web/tests/host.test.js`

**Interfaces:**
- Export pure helper `computeVideoContentRect(rect, videoWidth, videoHeight)` and `normalizeInputPayload(payload)` in `prototype/web/host.js` for unit testing.
- `host.call("rsdesk.input", payload)` accepts either `"tap"` / `"space"` or structured `{ type: "mouse_move" | "mouse_button" | "wheel" | "key", ... }`.
- `rsdesk.video` native component forwards `pointerdown`, throttled `pointermove` (~16ms), `pointerup`, `wheel` (`preventDefault`), `contextmenu` (`preventDefault`), and focused `keydown`/`keyup` (`tabIndex = 0`) into `rsdesk.input` when the session is connected and the user interacts with the video surface.

- [ ] **Step 1: Add unit tests in `prototype/web/tests/host.test.js`**
  - Test `computeVideoContentRect` for matching `16:9` aspect, wider box (`letterbox` horizontal bars -> offset `left`/`width`), and taller box (`pillarbox` vertical bars -> offset `top`/`height`), verifying corner clamping to `[0, 1]`.
  - Test `normalizeInputPayload` validates mouse coordinates, button names, wheel clamping, and rejects invalid/oversized payloads.
- [ ] **Step 2: Run `node --test prototype/web/tests/*.test.js` to observe failure**
- [ ] **Step 3: Implement `computeVideoContentRect`, `normalizeInputPayload`, video surface pointer/wheel/keyboard forwarding in `prototype/web/host.js`**
- [ ] **Step 4: Update `prototype/web/App.tsx`**
  - Use `videoSize()` / `stats()` aspect ratio in `stageSize()` (default `16/9` before stream metadata arrives, dynamically switching to actual `width / height` once received).
  - Update waiting overlay copy to `"请在 Mac 窗口选择共享内容并点击「开始共享」"`.
  - Keep `"点击画面"` / `"空格"` buttons in the bottom bar and show `"点击画面即可远程控制，点「断开」结束"` once connected and streaming.
- [ ] **Step 5: Run `node --test prototype/web/tests/*.test.js` and `bash prototype/web/build.sh`**
  - Expected: all tests pass and `web/build.sh` packages `prototype/web/dist` cleanly.

---

### Task 3: Display Selector, Dynamic-Size Hardware Encoder & Bounded `CGEvent` Control in `RSDeskFixture` (`prototype/capture/main.swift`)

**Files:**
- Modify: `prototype/capture/main.swift`

**Interfaces:**
- Consumes: `SCShareableContent`, `NSScreen.screens`, `AXIsProcessTrusted`, and single-line JSON commands on `stdin`.
- Produces: length+timestamp-prefixed H.264 Annex B frames on `stdout` from either `SCContentFilter(desktopIndependentWindow:)` (`测试窗口`) or `SCContentFilter(display:excludingWindows:)` (chosen `SCDisplay`).

- [ ] **Step 1: Make `Encoder` accept `(encodeWidth, encodeHeight, bitrate)` instead of file-global constants**
  - Add pure helper `scaledEncodeSize(sourceWidth: Int, sourceHeight: Int) -> (Int, Int)` returning even dimensions fitting within `1920×1080` (`960×540` for test window, `<= 1920×1080` with `4_000_000` bps for real displays).
  - Keep `--encoder-check` running cleanly at `960×540` printing `hardware=true codec=H264 size=960x540 annex_b_bytes=... SPS/PPS/IDR=ok`.
- [ ] **Step 2: Add source picker + remote-control toggle to `CaptureApp`**
  - Populate `NSPopUpButton` with `测试窗口（仅共享本窗口）` plus each available `SCDisplay` (`<localizedName> (<w>×<h>)`), pre-selecting a non-cursor external display when multiple displays are present.
  - Add `允许远程键鼠控制` checkbox (checked by default when sharing a real display) and label button `开始共享` (`结束共享` when active).
  - Check `CGPreflightScreenCaptureAccess()` before `SCStream.startCapture()`; when sharing a real display with remote control enabled, check `AXIsProcessTrusted()` and report a clear Chinese status message if missing.
- [ ] **Step 3: Implement `InputInjector` (`CGEvent` mouse + wheel + keyCode map) strictly bounded to `sharedDisplayFrame`**
  - Track `pressedButtons` (`left` / `right` / `middle`) so moves while pressed emit `.leftMouseDragged` / `.rightMouseDragged` / `.otherMouseDragged`.
  - Track `clickState` for rapid same-button clicks within `NSEvent.doubleClickInterval`.
  - Map standard DOM `KeyboardEvent.code` strings (`KeyA`..`KeyZ`, `Digit0`..`Digit9`, `Enter`, `Space`, `Backspace`, `Tab`, `Escape`, `Arrow*`, punctuation, `F1`..`F12`, modifiers) to macOS `CGKeyCode` + `CGEventFlags`; ignore unknown codes safely.
  - Strictly refuse `CGEvent` injection unless `sharedDisplayFrame != nil` and `allowRemoteControl.state == .on`.
  - In `测试窗口` mode (`sharedDisplayFrame == nil`), `tap` / `space` / `mouse_button(down)` increment `fixture.count` (`操作 N`) as before.
- [ ] **Step 4: Build and run `--encoder-check` + visual screenshot check**
  - Run: `bash prototype/capture/build.sh && "prototype/build/RSDesk Fixture.app/Contents/MacOS/RSDeskFixture" --encoder-check`
  - Inspect rendered window via `screencapture` + `Read` to verify high-contrast layout and readable controls.

---

### Task 4: End-to-End Real Screen Sharing & Remote Control Verification + Restart Live Server

**Files:**
- Verify: `prototype/capture/main.swift`, `prototype/transport/src/rtc.rs`, `prototype/web/host.js`, `prototype/web/App.tsx`

- [ ] **Step 1: Run all automated unit tests & builds**
  - Run: `node --test prototype/web/tests/*.test.js`
  - Run: `(cd prototype/transport && cargo fmt --check && cargo test --locked && cargo build --locked)`
  - Run: `bash prototype/web/build.sh && bash prototype/capture/build.sh`
- [ ] **Step 2: Restart `RSDesk server` in a Terminal tab with the updated binaries and verify `HTTP 200`**
- [ ] **Step 3: Run automated Chrome E2E verification against live server**
  - Verify `测试窗口` mode still works (`960×540`, `tap`/`space` -> `操作 N`).
  - Verify switching picker to a real display, clicking `开始共享`, receiving live screen frames at expected display aspect ratio, sending a safe `mouse_move` roundtrip, and disconnecting cleanly.
- [ ] **Step 4: Open `http://127.0.0.1:8766/` in Safari with the active pairing code ready for the user to test interactively.**
