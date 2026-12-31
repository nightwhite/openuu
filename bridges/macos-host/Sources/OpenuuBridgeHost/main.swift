import AppKit
import CoreGraphics
import Foundation
import os
import OpenuuBridgeCore
import OpenuuPasteboard
import OpenuuSystem

private struct BridgeRequest: Decodable {
    let id: UInt64
    let op: String
    let appId: String?
    let displayID: UInt32?
    let name: String?
    let modes: [DisplayModeSpec]?
    let targetWidth: Int?
    let targetHeight: Int?
    let maxPixelsWide: UInt32?
    let maxPixelsHigh: UInt32?
    let pid: Int32?
    let windowID: UInt32?
    let windows: [PairWindowSpec]?
    let action: PairAction?
    let bottomSafeInset: Double?
    let fontSteps: Int?
    let restoreWindow: WindowRestoreSpec?
    let savedMode: SavedModePayload?
    let x: Double?
    let y: Double?
    let dx: Double?
    let dy: Double?
    let precise: Bool?
    /// The wheel distances are in points of this Mac already.
    let points: Bool?
    /// Only for the lock screen. Someone may have unlocked this Mac since the request was made.
    let onlyLocked: Bool?
    let button: BridgeMouseButton?
    let down: Bool?
    let clicks: Int64?
    let keyCode: UInt16?
    let modifiers: UInt64?
    let text: String?
    let encodeWidth: Int?
    let encodeHeight: Int?
    let bitrateBps: Int?
    let visible: Bool?
    let mode: String?
    let enabled: Bool?
    let directory: String?
    let clip: Clip?
    let count: Int?
    let seq: UInt32?
    let first: UInt32?
    let last: UInt32?
}

private struct DisplayRectPayload: Encodable {
    let x: Double
    let y: Double
    let width: Double
    let height: Double
}

private struct BridgeResponse<T: Encodable>: Encodable {
    let id: UInt64
    let ok: Bool
    let data: T?
    let error: String?
}

private let stdoutLock = OSAllocatedUnfairLock()
/// Every use of the pasteboard by this process, one at a time and off the main actor: reading it
/// waits for the app that copied, or for the person to allow it, and input must not wait with it.
private let pasteboardQueue = DispatchQueue(label: "dev.openuu.pasteboard")

private func writeJsonLine<T: Encodable>(_ value: T, to handle: FileHandle = .standardOutput) {
    if var data = try? JSONEncoder().encode(value) {
        data.append(0x0A)
        let line = data
        stdoutLock.withLock {
            try? handle.write(contentsOf: line)
        }
    }
}

let args = Array(CommandLine.arguments.dropFirst())

if args.contains("--check-permissions") {
    let status = SecurityAndPermissions.checkStatus()
    writeJsonLine(status)
    exit(0)
}

if let option = args.firstIndex(of: "--request-permission") {
    guard let app = Bundle.main.bundleIdentifier, args.indices.contains(option + 1),
          let bridge = Bundle.main.url(forAuxiliaryExecutable: "openuu-bridge-host") else { exit(2) }
    PermissionRequest.run(screenCapture: args[option + 1] == "screen", bundleID: app, bridge: bridge)
    exit(0)
}

if args.contains("--encode-selftest") {
    do {
        let bytes = try VideoToolboxH264Encoder.runHardwareSelfTest()
        print("hardware=true codec=H264 annex_b_bytes=\(bytes)")
        exit(0)
    } catch {
        FileHandle.standardError.write(Data("selftest failed: \(error)\n".utf8))
        exit(1)
    }
}

@MainActor private func runCaptureBenchmark() async {
    // Live-pipeline validation: real ScreenCaptureKit capture of the main
    // display through the real MediaBridge path (static gating, encoder,
    // annex-B). Prints the metrics snapshot after the run — the same counters
    // the media_stats IPC op exposes.
    func argInt(_ flag: String, _ fallback: Int) -> Int {
        guard let idx = args.firstIndex(of: flag), args.indices.contains(idx + 1), let v = Int(args[idx + 1]) else { return fallback }
        return v
    }
    let seconds = argInt("--seconds", 8)
    let width = argInt("--width", 1920)
    let height = argInt("--height", 1080)
    let fps = Int32(argInt("--fps", 60))

    final class Counter: @unchecked Sendable {
        var frames = 0
        var bytes = 0
    }
    let counter = Counter()
    let media = MediaBridge(
        onVideoFrame: { data, _ in
            counter.frames += 1
            counter.bytes += data.count
        },
        onError: { err in
            FileHandle.standardError.write(Data("capture-bench error: \(err)\n".utf8))
        }
    )
    if let idx = args.firstIndex(of: "--idle-refeed-ms"), args.indices.contains(idx + 1), let ms = UInt64(args[idx + 1]) {
        media.idleRefeedIntervalNs = ms * 1_000_000
    }
    do {
        try await media.start(
            displayID: CGMainDisplayID(),
            encodeWidth: width,
            encodeHeight: height,
            bitrateBps: 8_000_000,
            fps: fps
        )
    } catch {
        FileHandle.standardError.write(Data("capture-bench start failed: \(error)\n".utf8))
        exit(1)
    }
    print("capture-bench running \(seconds)s on display \(CGMainDisplayID()) — vary screen content for realistic input", to: &standardErrorStream)
    try? await Task.sleep(nanoseconds: UInt64(seconds) * 1_000_000_000)
    await media.stop()
    let snap = media.metrics.snapshot()
    print("capture-bench frames_out=\(counter.frames) bytes_out=\(counter.bytes)")
    if let data = try? JSONEncoder().encode(snap), let json = String(data: data, encoding: .utf8) {
        print("metrics=\(json)")
    }
    exit(0)
}

struct StandardErrorStream: TextOutputStream {
    mutating func write(_ string: String) {
        FileHandle.standardError.write(Data(string.utf8))
    }
}
var standardErrorStream = StandardErrorStream()

if args.contains("--capture-bench") {
    Task { @MainActor in await runCaptureBenchmark() }
    dispatchMain()
}

if args.contains("--encode-bench") {
    func argInt(_ flag: String, _ fallback: Int) -> Int {
        guard let idx = args.firstIndex(of: flag), args.indices.contains(idx + 1), let v = Int(args[idx + 1]) else { return fallback }
        return v
    }
    let width = argInt("--width", 1920)
    let height = argInt("--height", 1080)
    let fps = Int32(argInt("--fps", 60))
    let bitrate = argInt("--bitrate", 8_000_000)
    let seconds = argInt("--seconds", 10)
    let legacy = args.contains("--legacy")
    let content: EncodeBench.Content = args.contains("--content-noise") ? .noise : .screen
    let report = EncodeBench.run(
        width: width,
        height: height,
        fps: fps,
        bitrateBps: bitrate,
        frames: Int(fps) * seconds,
        legacy: legacy,
        content: content
    )
    print(report)
    exit(0)
}

let helperIdx = args.firstIndex(of: "--helper")
let helperPath = helperIdx.flatMap { idx in args.indices.contains(idx + 1) ? args[idx + 1] : nil }
    ?? CommandLine.arguments[0].replacingOccurrences(of: "openuu-bridge-host", with: "openuu-helper")
let helperURL = URL(fileURLWithPath: helperPath)

/// macOS counts this process as a running OpenUU, so opening the app while only the background
/// service is up activates the bridge instead of starting the window. Pass the request on.
@MainActor private final class ReopenForwarder: NSObject, NSApplicationDelegate {
    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows: Bool) -> Bool {
        // The activation gave this process a Dock icon.
        sender.setActivationPolicy(.accessory)
        let app = Bundle.main.bundleURL
        let running = NSRunningApplication.runningApplications(withBundleIdentifier: Bundle.main.bundleIdentifier ?? "")
        // A window of another copy, such as one still in Downloads, is not what was asked for.
        let window = running.first {
            $0.executableURL?.lastPathComponent == "openuu"
                && $0.bundleURL?.path.caseInsensitiveCompare(app.path) == .orderedSame
        }
        if let window {
            window.activate(options: [.activateAllWindows])
        } else if app.pathExtension == "app" {
            let configuration = NSWorkspace.OpenConfiguration()
            configuration.createsNewApplicationInstance = true
            NSWorkspace.shared.openApplication(at: app, configuration: configuration)
        }
        return false
    }
}

// Only the interactive OpenUU app owns a Dock icon. The windowless bridge
// still needs AppKit's event loop to finish launching and handle system events.
let application = NSApplication.shared
application.setActivationPolicy(.accessory)
private let reopenForwarder = ReopenForwarder()
application.delegate = reopenForwarder
let vdm = VirtualDisplayManager(helperURL: helperURL)
let axm = AXWindowManager()
let appCatalog = ApplicationCatalog()
let injector = InputInjector()
let power = PowerAssertions()
let media = MediaSession(
    displays: vdm, windows: axm, injector: injector, power: power,
    sound: SoundCapture { data, ptsMicros in
        let payload: [String: String] = [
            "event": "audio_opus",
            "pts_us": String(ptsMicros),
            "opus_b64": data.base64EncodedString(),
        ]
        writeJsonLine(payload)
    },
    onVideoFrame: { event, data, ptsMicros in
        let payload: [String: String] = [
            "event": event,
            "pts_us": String(ptsMicros),
            "h264_b64": data.base64EncodedString(),
        ]
        writeJsonLine(payload)
    },
    onError: { err in
        let payload: [String: String] = [
            "event": "media_error",
            "error": "\(err)",
        ]
        writeJsonLine(payload)
    },
    onScreenFrame: { data, ptsMicros in
        let payload: [String: String] = [
            "event": "screen_frame",
            "pts_us": String(ptsMicros),
            "data_b64": data.base64EncodedString(),
        ]
        writeJsonLine(payload)
    }
)
DispatchQueue.global(qos: .utility).async { VideoToolboxH264Encoder.warmUp() }

private struct RequestHeader: Decodable {
    let id: UInt64
    let op: String
}

let decoder = JSONDecoder()

@MainActor private func handleRequest(_ line: String) async {
    guard !line.isEmpty, let data = line.data(using: .utf8) else { return }
    guard let req = try? decoder.decode(BridgeRequest.self, from: data) else {
        // Even a malformed action/descriptor needs a reply on the request channel.
        if let header = try? decoder.decode(RequestHeader.self, from: data),
           header.op == "pair_input" || header.op == "start_window_pair" {
            if header.op == "start_window_pair" { await media.stop() }
            writeJsonLine(BridgeResponse<Bool>(id: header.id, ok: false, data: nil, error: "invalid \(header.op) payload"))
        }
        return
    }
    if media.pairDisplayID != nil && req.op.hasPrefix("inject_") {
        writeJsonLine(BridgeResponse<Bool>(id: req.id, ok: false, data: nil, error: "pair_input required"))
        return
    }
    // The login password, and Return behind it: on a desktop the one would show and the other go to an app. A key that
    // is down is always let go.
    if req.onlyLocked == true, req.down != false, !SecurityAndPermissions.isScreenLocked() { return }
    if req.op.hasPrefix("inject_") || req.op == "pair_input" { power.noteRemoteInput() }

    switch req.op {
    case "check_permissions":
        // macOS can take a second to answer. Input that arrives meanwhile must not wait behind it.
        let id = req.id, capturing = media.desktopCaptureActive, ended = media.desktopCaptureEndedBySystem
        let pairStopped = media.pairStoppedByUser
        let covered = media.privacyScreenOn
        DispatchQueue.global().async {
            let status = SecurityAndPermissions.checkStatus()
            let snapshot = [
                "screenRecording": status.screenRecording,
                "accessibility": status.accessibility,
                "screenLocked": status.screenLocked,
                "desktopCaptureActive": capturing,
                "captureEndedBySystem": ended,
                "pairStoppedByUser": pairStopped,
                "privacyScreen": covered,
            ]
            writeJsonLine(BridgeResponse(id: id, ok: true, data: snapshot, error: nil))
        }
    case "list_display_modes":
        let modes = DisplayModeNative.onlineDisplayIDs().compactMap { DisplayModeNative.currentPayload(for: $0) }
        writeJsonLine(BridgeResponse(id: req.id, ok: true, data: modes, error: nil))
    case "display_bounds":
        let rect = CGDisplayBounds(DisplayIDResolver.resolve(req.displayID, mainDisplayID: CGMainDisplayID()))
        let payload = DisplayRectPayload(
            x: Double(rect.origin.x),
            y: Double(rect.origin.y),
            width: Double(rect.size.width),
            height: Double(rect.size.height)
        )
        writeJsonLine(BridgeResponse(id: req.id, ok: true, data: payload, error: nil))
    case "list_windows":
        let list = await MainActor.run { axm.listWindows(virtualDisplayID: req.displayID) }
        writeJsonLine(BridgeResponse(id: req.id, ok: true, data: list, error: nil))
    case "list_apps":
        let apps = await MainActor.run { appCatalog.listApps() }
        writeJsonLine(BridgeResponse(id: req.id, ok: true, data: apps, error: nil))
    case "launch_app":
        do {
            guard let appId = req.appId else { throw ApplicationCatalogError.missingAppId }
            let pid = try await appCatalog.launch(appId: appId)
            writeJsonLine(BridgeResponse(id: req.id, ok: true, data: pid, error: nil))
        } catch {
            writeJsonLine(BridgeResponse<Int32>(id: req.id, ok: false, data: nil, error: error.localizedDescription))
        }
    case "create_virtual_display":
        do {
            let did = try await vdm.createDisplay(
                name: req.name ?? "openuu Virtual",
                modesDescending: req.modes ?? [],
                targetWidth: req.targetWidth ?? 540,
                targetHeight: req.targetHeight ?? 950,
                maxPixelsWide: req.maxPixelsWide ?? 2160,
                maxPixelsHigh: req.maxPixelsHigh ?? 4320
            )
            writeJsonLine(BridgeResponse(id: req.id, ok: true, data: did, error: nil))
        } catch {
            writeJsonLine(BridgeResponse<UInt32>(id: req.id, ok: false, data: nil, error: "\(error)"))
        }
    case "reshape_virtual_display":
        let ok = await vdm.reshapeDisplay(
            req.displayID ?? 0,
            modesDescending: req.modes ?? [],
            targetWidth: req.targetWidth ?? 540,
            targetHeight: req.targetHeight ?? 950
        )
        writeJsonLine(BridgeResponse(id: req.id, ok: ok, data: ok, error: ok ? nil : "reshape failed"))
    case "retire_virtual_display":
        if let id = req.displayID, media.pairDisplayID == id { await media.stop() }
        let ok = await vdm.retireDisplay(req.displayID ?? 0)
        writeJsonLine(BridgeResponse(id: req.id, ok: true, data: ok, error: nil))
    case "restore_display_mode":
        if let saved = req.savedMode {
            let ok = await vdm.restorePhysicalDisplayMode(saved)
            writeJsonLine(BridgeResponse(id: req.id, ok: true, data: ok, error: nil))
        } else {
            writeJsonLine(BridgeResponse<Bool>(id: req.id, ok: false, data: nil, error: "missing savedMode"))
        }
    case "move_window":
        let moveOk: Bool = await MainActor.run {
            axm.moveAndFillWindow(
                pid: req.pid ?? 0,
                windowID: req.windowID ?? 0,
                displayID: DisplayIDResolver.resolve(req.displayID, mainDisplayID: CGMainDisplayID()),
                bottomSafeInset: CGFloat(req.bottomSafeInset ?? 0),
                fontSteps: req.fontSteps ?? 0
            )
        }
        writeJsonLine(BridgeResponse(id: req.id, ok: true, data: moveOk, error: nil))
    case "undo_font":
        let fontOk = await MainActor.run {
            axm.sendFontDelta(pid: req.pid ?? 0, windowID: req.windowID, steps: req.fontSteps ?? 0)
        }
        writeJsonLine(BridgeResponse(id: req.id, ok: fontOk, data: fontOk, error: fontOk ? nil : "window unavailable"))
    case "restore_window":
        if let spec = req.restoreWindow {
            let restoreOk: Bool = await MainActor.run { axm.restoreWindow(spec) }
            writeJsonLine(BridgeResponse(id: req.id, ok: true, data: restoreOk, error: nil))
        } else {
            writeJsonLine(BridgeResponse<Bool>(id: req.id, ok: false, data: nil, error: "missing restoreWindow"))
        }
    case "start_window_pair":
        do {
            try await media.startWindowPair(displayID: req.displayID, windows: req.windows)
            writeJsonLine(BridgeResponse(id: req.id, ok: true, data: true, error: nil))
        } catch {
            writeJsonLine(BridgeResponse<Bool>(id: req.id, ok: false, data: nil, error: "\(error)"))
        }
    case "pair_input":
        do {
            try await media.pairInput(pid: req.pid, windowID: req.windowID, action: req.action)
            writeJsonLine(BridgeResponse(id: req.id, ok: true, data: true, error: nil))
        } catch {
            writeJsonLine(BridgeResponse<Bool>(id: req.id, ok: false, data: nil, error: "\(error)"))
        }
    case "keep_awake":
        power.keepSystemAwake(req.enabled ?? false)
    case "show_pointer":
        media.showsPointer = req.visible ?? true
    case "reset_video":
        media.resetVideo()
    case "set_screen_codec":
        media.setScreenCodec(req.enabled ?? false)
    case "screen_ack":
        if let seq = req.seq { media.screenAcknowledged(seq) }
    case "screen_resend":
        if let first = req.first, let last = req.last { media.screenResend(first: first, last: last) }
    case "screen_restart":
        media.screenRestart()
    case "set_video_mode":
        media.setVideoMode(req.mode.flatMap(VideoMode.init(rawValue:)) ?? .auto)
    case "set_bitrate":
        if let bitrate = req.bitrateBps { media.setBitrate(bitrate) }
    case "start_media", "reconfigure_media":
        let screen = DisplayIDResolver.resolve(req.displayID, mainDisplayID: CGMainDisplayID())
        do {
            try await media.startDesktop(
                reconfigure: req.op == "reconfigure_media",
                displayID: screen,
                encodeWidth: req.encodeWidth ?? 960,
                encodeHeight: req.encodeHeight ?? 540,
                // A virtual display always has the pixels it is asked for.
                pixels: vdm.ownsDisplay(screen) ? nil : DisplayModeNative.pixels(of: screen),
                bitrateBps: req.bitrateBps
            )
            writeJsonLine(BridgeResponse(id: req.id, ok: true, data: true, error: nil))
        } catch {
            writeJsonLine(BridgeResponse<Bool>(id: req.id, ok: false, data: nil, error: "\(error)"))
        }
    case "stop_media":
        await media.stop()
        writeJsonLine(BridgeResponse(id: req.id, ok: true, data: true, error: nil))
    case "privacy_screen":
        do {
            let now = try await media.setPrivacyScreen(req.enabled ?? false)
            writeJsonLine(BridgeResponse(id: req.id, ok: true, data: now, error: nil))
        } catch {
            writeJsonLine(BridgeResponse<Bool>(id: req.id, ok: false, data: nil, error: "\(error)"))
        }
    case "media_stats":
        // Additive op (pre-change hostd never sends it): pipeline counters
        // for end-to-end latency decomposition — capture/encode rates, drops,
        // static skips, encode latency percentiles, encoder queue depth.
        writeJsonLine(BridgeResponse(id: req.id, ok: true, data: media.metrics.snapshot(), error: nil))
    case "request_keyframe":
        // Additive op: pre-change builds exposed no way to ask for an IDR at
        // all (MediaBridge.requestKeyframe existed but was unreachable over
        // IPC). Required for the infinite-GOP configuration: decoder recovery
        // after packet loss depends on the client being able to force one.
        media.requestKeyframe()
        writeJsonLine(BridgeResponse(id: req.id, ok: true, data: true, error: nil))
    case "inject_move":
        await MainActor.run { injector.move(to: CGPoint(x: req.x ?? 0, y: req.y ?? 0)) }
    case "inject_button":
        await MainActor.run {
            injector.mouseButton(
                req.button ?? .left,
                down: req.down ?? true,
                at: CGPoint(x: req.x ?? 0, y: req.y ?? 0),
                clicks: req.clicks
            )
        }
    case "inject_wheel":
        let scale = req.points == true ? 1 : media.scrollScale
        await MainActor.run {
            injector.scroll(dx: (req.dx ?? 0) * scale, dy: (req.dy ?? 0) * scale, precise: req.precise ?? true)
        }
    case "inject_key":
        await MainActor.run {
            injector.key(keyCode: req.keyCode ?? 0, modifiers: req.modifiers ?? 0, down: req.down ?? false,
                         text: req.text)
        }
    case "inject_text":
        await MainActor.run { injector.commitUnicodeText(req.text ?? "") }
    case "set_clipboard":
        let id = req.id, text = req.text ?? ""
        // The daemon stops waiting after 12 seconds: what comes later must not replace what was
        // copied since.
        let deadline = Date() + 10
        pasteboardQueue.async {
            guard Date() < deadline else {
                let late = "\(ClipPasteboardError.tooLate)"
                writeJsonLine(BridgeResponse<Bool>(id: id, ok: false, data: nil, error: late))
                return
            }
            NSPasteboard.general.clearContents()
            NSPasteboard.general.setString(text, forType: .string)
            writeJsonLine(BridgeResponse(id: id, ok: true, data: true, error: nil))
        }
    case "get_clipboard":
        let id = req.id
        pasteboardQueue.async {
            let text = NSPasteboard.general.string(forType: .string) ?? ""
            writeJsonLine(BridgeResponse(id: id, ok: true, data: text, error: nil))
        }
    case "clipboard_count":
        let id = req.id
        pasteboardQueue.async {
            writeJsonLine(BridgeResponse(id: id, ok: true, data: NSPasteboard.general.changeCount, error: nil))
        }
    case "clipboard_asks":
        let id = req.id
        pasteboardQueue.async {
            writeJsonLine(BridgeResponse(id: id, ok: true, data: ClipPasteboard.asks(.general), error: nil))
        }
    case "clipboard_read":
        let id = req.id, directory = req.directory ?? ""
        // The daemon stops waiting after 30 seconds, and what comes later must not stay behind.
        let deadline = Date() + 25
        pasteboardQueue.async {
            do {
                guard !directory.isEmpty else { throw ClipPasteboardError.refused }
                let into = URL(fileURLWithPath: directory)
                let clip = try ClipPasteboard.read(of: .general, into: into, by: deadline)
                writeJsonLine(BridgeResponse(id: id, ok: true, data: clip, error: nil))
            } catch {
                writeJsonLine(BridgeResponse<Clip>(id: id, ok: false, data: nil, error: "\(error)"))
            }
        }
    case "clipboard_write":
        let id = req.id, clip = req.clip, expected = req.count
        // The daemon stops waiting after 30 seconds, and then tells that it was not put on.
        let deadline = Date() + 25
        pasteboardQueue.async {
            do {
                guard let clip, let expected else { throw ClipPasteboardError.refused }
                guard Date() < deadline else { throw ClipPasteboardError.tooLate }
                let loaded = try ClipPasteboard.load(clip)
                // No data when something was copied since: it stays.
                let count = try ClipPasteboard.put(clip, loaded: loaded, on: .general, expecting: expected)
                writeJsonLine(BridgeResponse(id: id, ok: true, data: count, error: nil))
            } catch {
                writeJsonLine(BridgeResponse<Int>(id: id, ok: false, data: nil, error: "\(error)"))
            }
        }
    case "release_all_input":
        await MainActor.run { injector.releaseAll() }
    case "release_stuck_inputs":
        await MainActor.run { injector.releaseAllModifiersAndMouseAtStartup() }
        writeJsonLine(BridgeResponse(id: req.id, ok: true, data: true, error: nil))
    default:
        writeJsonLine(BridgeResponse<Bool>(id: req.id, ok: false, data: nil, error: "unknown op"))
    }
}

Task { @MainActor in
    do {
        for try await line in FileHandle.standardInput.bytes.lines {
            await handleRequest(line)
        }
        await media.stop()
        power.releaseAll()
        exit(EXIT_SUCCESS)
    } catch {
        await media.stop()
        power.releaseAll()
        exit(EXIT_FAILURE)
    }
}
application.run()
