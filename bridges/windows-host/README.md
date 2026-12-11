# openuu Windows host bridge

Application discovery, window enumeration, and single-window capture for the
openuu remote control feature. This bridge runs as a real process in the
interactive Windows user session that owns the visible desktop. It uses Shell
COM APIs to discover applications, `ShellExecuteExW` to open traditional Start
Menu shortcuts, and `IApplicationActivationManager` for packaged apps. The
crate is standalone and is not a member of the repository workspace.

The bridge and hardware encoder are built and unit tested on Windows in CI,
but the bridge process itself has never been run in a Windows session against
a real desktop. Window input, the local control endpoint and the host daemon
integration are implemented; what they do on a live desktop is unverified.

## IPC

The bridge uses the macOS bridge's line-oriented JSON format: one request per
stdin line and one response per stdout line. Capture additionally emits
`video_frame` and `media_error` events on stdout. A shared writer keeps each
response or event on its own line.

```json
{"id":1,"op":"list_apps"}
{"id":1,"ok":true,"data":[{"appId":"6a1f0c9d3b2e4710","name":"Notepad","running":false}],"error":null}
{"id":2,"op":"launch_app","appId":"6a1f0c9d3b2e4710"}
{"id":2,"ok":true,"data":4242,"error":null}
{"id":3,"ok":false,"data":null,"error":"unknown appId"}
```

`launch_app` success data is a positive integer PID, matching the existing
hostd/macOS contract. The PID must fit in hostd's positive `i32` range; the
bridge reports an error if Windows returns zero or a PID outside that range.

## Discovery and launch identity

* Startup requires a nonzero user session on `WinSta0` and the `Default`
  desktop. The bridge fails explicitly when launched from service session 0 or
  another noninteractive window station/desktop.
* Both Start Menu roots must be readable. Missing profile variables or an
  unavailable current-user/public `Programs` root returns an IPC error instead
  of an empty app list.

* Traditional apps come from `.lnk` files below the current user's and the
  public Start Menu `Programs` folders. Each shortcut is resolved through
  `IShellLinkW`/`IPersistFile`. A bad or unreadable shortcut is skipped without
  aborting the rest of the scan.
* Packaged apps are enumerated from the virtual `FOLDERID_AppsFolder` Shell
  namespace. Start Menu links to `explorer.exe` with an AppsFolder AUMID and
  optional activation arguments resolve to local packaged-app entries.
* Win32 shortcuts are deduplicated only when their launch semantics match:
  resolved executable, local shortcut arguments, working directory, show
  state and Shell link flags. Equivalent user shortcuts take precedence over
  public Start Menu entries. AppsFolder aliases deduplicate by AUMID plus local
  activation arguments.
* App IDs are 16 hexadecimal characters derived from a SHA-256 digest. For
  Win32 entries the digest includes the resolved target and shortcut launch
  semantics; packaged entries use the AUMID and locally stored activation
  arguments. It never includes the shortcut filename, and the absolute target
  path, AUMID and arguments are not returned by IPC.
* `launch_app` accepts a locally discovered `appId`; window capture requests
  use a listed window ID and owner PID. The bridge accepts no remote path,
  command, or arguments. For a Win32 entry it asks Shell to open the discovered local `.lnk` with no
  overriding parameters, preserving that shortcut's locally stored arguments,
  working directory, show state and flags. A packaged Start Menu entry is
  activated with its locally discovered AUMID and activation arguments. The
  request can supply neither.
* The list is sorted by case-insensitive display name with app ID as a tie
  breaker. Discovery is cached for five seconds; running state is read on
  each `list_apps` request.

## PID and window lookup limits

* The IPC result is a PID, not a window ID. A PID can only be returned when
  Windows shows exactly one visible top-level window with provable target
  identity and that PID owns no other visible top-level window. Otherwise the
  bridge returns an explicit error (ambiguous or missing).
* A Win32 window must belong to the PID returned by Shell, and that process's
  executable path must equal the shortcut's resolved target. For a packaged app,
  the window's `PKEY_AppUserModel_ID` property or the owner process's AUMID
  equals the target AUMID. Process ancestry is not identity: windows of
  unknown child processes (updaters, helper browsers spawned by a launcher)
  are never accepted, and neither is a shared executable file name.
* Win32 shortcuts open with `SEE_MASK_NOCLOSEPROCESS`. Shell may return a
  launcher process that exits before the app window appears, or no process
  handle for DDE/single-instance activation. Without a returned PID, or when
  a different process owns the window, this bridge reports an error even if
  launch succeeded. It does not adopt an existing process by executable path
  alone, since different shortcuts can use different arguments.
* Packaged apps use `IApplicationActivationManager::ActivateApplication`,
  which may reuse an existing app process. A reused app is accepted only when
  its single identity-matching window belongs to the PID the activation API
  returned for this launch, and that PID owns no other visible windows (the
  `ApplicationFrameHost.exe` frame case is handled through the window
  AppUserModelID property). When one host PID carries several app windows, the
  bridge reports ambiguity instead of picking one. A newly appearing window
  with the same AUMID can also be opened by another concurrent launch, so the
  PID-only protocol cannot always prove which activation created it.
* A returned PID owns the target window at resolution time, but the app may
  close it immediately afterward. The host should enumerate windows promptly
  by PID. If no provable target window appears within six seconds,
  `launch_app` returns an error even though Shell or the AppModel API may
  already have activated the application.
* The `running` flag is coarser than launch: Win32 entries match executable
  path, so different local argument profiles of one executable can all show as
  running; UWP entries match process AUMID and can not distinguish local
  activation-argument variants. This flag never decides which window a launch
  produced.
* Process information can be denied for protected or elevated processes. In
  that case no window identity can be proven for them and they are ignored
  during launch resolution; `running` can be false even when an app is active.
* Shell execution honors the local shortcut and Windows executable policy.
  Windows may display its own elevation or consent UI; the bridge neither
  supplies credentials nor reports success until it has a confirmed window
  owner. Shortcuts that resolve to non-`.exe` targets, `explorer.exe`, or
  protected `WindowsApps` executables are not listed as traditional Win32
  apps. Store/UWP entries are supported through AppsFolder instead.

## Known limitations

* **The bridge process has never run against a real desktop.** Its unit tests
  run on Windows in CI, but every one of them drives a fake: the Shell COM,
  Graphics Capture, Media Foundation encoder, `SendInput`, DPAPI and Windows
  Hello paths are only cross-compiled.
* **One window, one controller.** The bridge keeps a single active capture and
  the host daemon keeps a single active controller and a single active window,
  so two remote applications on the same Windows host cannot run at the same
  time, and a second controller for the same host takes the session over. The
  signaling server attributes a host reply to the newest controller socket of
  that device; separating two sockets of one device needs the per-connection
  session model, which arrives with the multi-session host daemon.
* **Modifier chords on pointer events are dropped.** The window action wire
  format carries the modifier mask for key events only, so Cmd/Ctrl+click and
  Shift+scroll arrive at the remote application as plain clicks and scrolls.
* **Owner consent needs a desktop shell.** Windows Hello verification needs the
  main window handle of the signed-in process; this repository has no Windows
  desktop shell to register it, so owner-gated actions are refused (fail
  closed) until one exists.
* **Capture is downscaled.** The client offers Constrained Baseline level 3.1,
  whose maximum frame size is below 1080p, so a 1080p window is captured at
  720p.
* **PLI/FIR keyframe requests are implemented but unverified.** The
  `request_keyframe` op arms the hardware encoder's force-key-frame property
  and, on a static window that produces no new frames, resubmits the newest
  accepted capture so the forced IDR is actually encoded. Its behavior against
  a real desktop and hardware encoder remains unverified like the rest of the
  capture pipeline.

## Verification

The automated tests simulate Start Menu entries in temporary directories and
fake the process launcher. They never start a real app or inspect a real
Windows desktop.

```sh
cargo test --locked
cargo check --locked --target x86_64-pc-windows-gnu --all-targets
```

The Windows GNU target check type-checks the Windows API integration; it does
not execute the Shell, Graphics Capture, or hardware encoder APIs. Capture
requires a supported interactive desktop and a hardware H.264 encoder; resize
rebuilds the encoder, but decoder behavior after a resolution change remains
unverified. Runtime behavior still needs validation on a real Windows session.
