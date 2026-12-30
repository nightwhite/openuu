import AppKit
@preconcurrency import AVFoundation
import CoreMedia
import Foundation
import os
import OpenuuMacCore
import OpenuuPasteboard

@MainActor
private final class NativeVideoHostBox {
    let view: NativeH264DisplayView
    nonisolated let pictures = PictureLine()
    private var assembler = H264SampleBufferAssembler()
    private var submitted = false

    init() {
        self.view = NativeH264DisplayView(frame: .zero)
    }

    func reset() {
        submitted = false
        assembler = H264SampleBufferAssembler()
        view.resetVideo()
    }

    func feed(_ data: Data, ptsSeconds: Double) {
        if view.decoderFailed { reset() }
        if assembler.ingestAnnexBFrame(data, ptsSeconds: ptsSeconds, into: view) {
            submitted = true
        } else if submitted {
            reset()
        }
    }

    /// Shows the picture left at `place`, in its turn among the video frames.
    func show(pictureAt place: Int) {
        guard let picture = pictures.take(place) else { return }
        submitted = true
        view.show(picture: picture)
    }

    // Only export readiness. Pixel buffers stay in AppKit.
    var playbackState: UInt32 {
        if view.decoderFailed { reset() }
        guard submitted else { return 0 }
        return view.pictureReady ? 2 : 1
    }
}

private final class NativeBoxRegistry: @unchecked Sendable {
    static let shared = NativeBoxRegistry()
    private let lock = OSAllocatedUnfairLock()
    private var nextHandle: Int = 1
    private var boxes: [Int: NativeVideoHostBox] = [:]
    private var audioPlayers: [Int: OpusAudioPlayer] = [:]

    func insertVideo(_ box: NativeVideoHostBox) -> Int {
        lock.withLock {
            let id = nextHandle
            nextHandle += 1
            boxes[id] = box
            return id
        }
    }

    func getVideo(_ ptr: UnsafeMutableRawPointer?) -> NativeVideoHostBox? {
        guard let ptr else { return nil }
        let id = Int(bitPattern: ptr)
        return lock.withLock { boxes[id] }
    }

    func removeVideo(_ ptr: UnsafeMutableRawPointer?) {
        guard let ptr else { return }
        let id = Int(bitPattern: ptr)
        _ = lock.withLock { boxes.removeValue(forKey: id) }
    }

    func insertAudio(_ player: OpusAudioPlayer) -> Int {
        lock.withLock {
            let id = nextHandle
            nextHandle += 1
            audioPlayers[id] = player
            return id
        }
    }

    func getAudio(_ ptr: UnsafeMutableRawPointer?) -> OpusAudioPlayer? {
        guard let ptr else { return nil }
        let id = Int(bitPattern: ptr)
        return lock.withLock { audioPlayers[id] }
    }

    func removeAudio(_ ptr: UnsafeMutableRawPointer?) {
        guard let ptr else { return }
        let id = Int(bitPattern: ptr)
        _ = lock.withLock { audioPlayers.removeValue(forKey: id) }
    }
}

private func runOnMainSync<T: Sendable>(_ body: @MainActor () -> T) -> T {
    if Thread.isMainThread {
        return MainActor.assumeIsolated(body)
    }
    return DispatchQueue.main.sync {
        MainActor.assumeIsolated(body)
    }
}

private func writeErrorString(_ msg: String, into buf: UnsafeMutablePointer<CChar>?, capacity: Int) {
    guard let buf, capacity > 0 else { return }
    let utf8 = Array(msg.utf8.prefix(max(0, capacity - 1)))
    for (idx, b) in utf8.enumerated() {
        buf[idx] = CChar(bitPattern: b)
    }
    buf[utf8.count] = 0
}

final class OpusAudioPlayer: @unchecked Sendable {
    private var engine: AVAudioEngine
    private var player = AVAudioPlayerNode()
    private let pcmFormat: AVAudioFormat
    private let opusFormat: AVAudioFormat
    private let converter: AVAudioConverter?
    let queue = DispatchQueue(label: "dev.openuu.mac.opus-player")
    private var retryAt: DispatchTime?
    private var waiting = OSAllocatedUnfairLock(initialState: 0)

    init?(engine: AVAudioEngine = AVAudioEngine()) {
        guard let pcm = AVAudioFormat(standardFormatWithSampleRate: 48_000, channels: 2) else {
            return nil
        }
        var asbd = AudioStreamBasicDescription(
            mSampleRate: 48_000,
            mFormatID: kAudioFormatOpus,
            mFormatFlags: 0,
            mBytesPerPacket: 0,
            mFramesPerPacket: 960,
            mBytesPerFrame: 0,
            mChannelsPerFrame: 2,
            mBitsPerChannel: 0,
            mReserved: 0
        )
        guard let opus = AVAudioFormat(streamDescription: &asbd) else {
            return nil
        }
        self.engine = engine
        self.pcmFormat = pcm
        self.opusFormat = opus
        self.converter = AVAudioConverter(from: opus, to: pcm)
        connect()
    }

    private func connect() {
        engine.attach(player)
        engine.connect(player, to: engine.mainMixerNode, format: pcmFormat)
    }

    /// The engine stops when the sound output changes, and cannot start while there is none.
    private func isPlaying() -> Bool {
        if engine.isRunning { return true }
        if let retryAt {
            guard .now() >= retryAt else { return false }
            // An engine made while there was no output never plays, even once there is one.
            (engine, player) = (AVAudioEngine(), AVAudioPlayerNode())
            connect()
        }
        player.stop()
        do { try engine.start() } catch {
            retryAt = .now() + 1
            return false
        }
        retryAt = nil
        waiting = OSAllocatedUnfairLock(initialState: 0)
        // play() waits for the output to begin and raises after 5 s, which ends the app. This does not wait.
        player.play(at: AVAudioTime(sampleTime: 0, atRate: 48_000))
        return true
    }

    func feed(packet: Data) {
        queue.async { [weak self] in
            guard let self, let converter = self.converter, !packet.isEmpty, self.isPlaying() else { return }
            // What piles up during a stall, or while the output starts, arrives at once. Playing all of
            // it would leave sound behind the picture for good, so at most 100 ms may wait.
            let waiting = self.waiting
            guard waiting.withLock({ $0 }) < 5 else { return }
            let compressed = AVAudioCompressedBuffer(
                format: self.opusFormat,
                packetCapacity: 1,
                maximumPacketSize: max(packet.count, 512)
            )
            compressed.packetCount = 1
            compressed.byteLength = UInt32(packet.count)
            packet.withUnsafeBytes { raw in
                if let src = raw.baseAddress {
                    memcpy(compressed.data, src, packet.count)
                }
            }
            if let desc = compressed.packetDescriptions {
                desc[0] = AudioStreamPacketDescription(
                    mStartOffset: 0,
                    mVariableFramesInPacket: 960,
                    mDataByteSize: UInt32(packet.count)
                )
            }
            guard let outBuf = AVAudioPCMBuffer(pcmFormat: self.pcmFormat, frameCapacity: 960 * 2) else {
                return
            }
            let fedLock = OSAllocatedUnfairLock(initialState: false)
            var convErr: NSError?
            let status = converter.convert(to: outBuf, error: &convErr) { _, outStatus in
                let alreadyFed = fedLock.withLock { val -> Bool in
                    if val { return true }
                    val = true
                    return false
                }
                if alreadyFed {
                    outStatus.pointee = .noDataNow
                    return nil
                }
                outStatus.pointee = .haveData
                return compressed
            }
            if status == .haveData || (status == .inputRanDry && outBuf.frameLength > 0) {
                waiting.withLock { $0 += 1 }
                self.player.scheduleBuffer(outBuf) { waiting.withLock { $0 -= 1 } }
            }
        }
    }

    func stop() {
        queue.async { [weak self] in
            guard let self else { return }
            self.player.stop()
            self.engine.stop()
        }
    }
}

@MainActor
private final class ShortcutHostState {
    static let shared = ShortcutHostState()
    let interceptor = ShortcutInterceptor()
}

@_cdecl("openuu_mac_video_view_create")
public func openuu_mac_video_view_create() -> UnsafeMutableRawPointer? {
    let box = runOnMainSync { NativeVideoHostBox() }
    return UnsafeMutableRawPointer(bitPattern: NativeBoxRegistry.shared.insertVideo(box))
}

@_cdecl("openuu_mac_video_view_get_nsview")
public func openuu_mac_video_view_get_nsview(_ ptr: UnsafeMutableRawPointer?) -> UnsafeMutableRawPointer? {
    guard let box = NativeBoxRegistry.shared.getVideo(ptr) else { return nil }
    let addr = runOnMainSync {
        Int(bitPattern: Unmanaged<AnyObject>.passUnretained(box.view).toOpaque())
    }
    return UnsafeMutableRawPointer(bitPattern: addr)
}

@_cdecl("openuu_mac_video_view_feed_annex_b")
public func openuu_mac_video_view_feed_annex_b(
    _ ptr: UnsafeMutableRawPointer?,
    _ bytes: UnsafePointer<UInt8>?,
    _ len: Int,
    _ ptsUs: Int64
) {
    guard let bytes, len > 0, let box = NativeBoxRegistry.shared.getVideo(ptr) else { return }
    let data = Data(bytes: bytes, count: len)
    let ptsSeconds = Double(ptsUs) / 1_000_000.0
    DispatchQueue.main.async { [weak box] in
        box?.feed(data, ptsSeconds: ptsSeconds)
    }
}

/// False when the picture could not be taken, so that the caller asks for it again.
@_cdecl("openuu_mac_video_view_show_bgra")
public func openuu_mac_video_view_show_bgra(
    _ ptr: UnsafeMutableRawPointer?,
    _ pixels: UnsafePointer<UInt32>?,
    _ width: Int,
    _ height: Int
) -> Bool {
    guard let pixels, let box = NativeBoxRegistry.shared.getVideo(ptr),
          let picture = ScreenPictures.shared.buffer(copying: pixels, width: width, height: height)
    else { return false }
    let place = box.pictures.leave(picture)
    DispatchQueue.main.async { [weak box] in box?.show(pictureAt: place) }
    return true
}

@_cdecl("openuu_mac_video_view_reset")
public func openuu_mac_video_view_reset(_ ptr: UnsafeMutableRawPointer?) {
    guard let box = NativeBoxRegistry.shared.getVideo(ptr) else { return }
    // Serialized with feed calls in stream binding order, including queued frames.
    DispatchQueue.main.async { [weak box] in box?.reset() }
}

@_cdecl("openuu_mac_video_view_take_keyboard")
public func openuu_mac_video_view_take_keyboard(_ ptr: UnsafeMutableRawPointer?) {
    guard let box = NativeBoxRegistry.shared.getVideo(ptr) else { return }
    DispatchQueue.main.async { [weak box] in box?.view.takeKeyboard() }
}

@_cdecl("openuu_mac_video_view_state")
public func openuu_mac_video_view_state(_ ptr: UnsafeMutableRawPointer?) -> UInt32 {
    guard let box = NativeBoxRegistry.shared.getVideo(ptr) else { return 0 }
    return runOnMainSync { box.playbackState }
}

@_cdecl("openuu_mac_video_view_destroy")
public func openuu_mac_video_view_destroy(_ ptr: UnsafeMutableRawPointer?) {
    NativeBoxRegistry.shared.removeVideo(ptr)
}

/// Callback for one pointer/button/wheel/key event captured by a native video
/// view. The kind selects which of the scalar fields carry meaning:
/// 1 = move, 2 = button, 3 = wheel, 4 = key. The scalar after the modifiers is a
/// button's click count, 0 when it has none. After it come the text a typing key
/// types, UTF-8, and its length in bytes, 0 when there is none.
public typealias OpenuuVideoInputCallback = @convention(c) (
    UInt32, Double, Double, Double, Double, UInt32, UInt32, UInt32, UInt16, UInt64, UInt32,
    UnsafePointer<CChar>?, Int, UnsafeMutableRawPointer?
) -> Void

/// Callback for one composed text event (IME commit). The text is UTF-8 and is
/// not NUL terminated.
public typealias OpenuuVideoTextCallback = @convention(c) (
    UnsafePointer<CChar>?, Int, UnsafeMutableRawPointer?
) -> Void

/// Both the desktop viewer and an independent app render this component.
/// Rust binds it to a specific stream and gates input on session readiness.
@_cdecl("openuu_mac_video_view_set_input_handler")
public func openuu_mac_video_view_set_input_handler(
    _ ptr: UnsafeMutableRawPointer?,
    _ input: OpenuuVideoInputCallback?,
    _ text: OpenuuVideoTextCallback?,
    _ userData: UnsafeMutableRawPointer?
) {
    guard let box = NativeBoxRegistry.shared.getVideo(ptr) else { return }
    let ud = userData.map { Int(bitPattern: $0) } ?? 0
    let userPointer = UnsafeMutableRawPointer(bitPattern: ud)
    DispatchQueue.main.async {
        MainActor.assumeIsolated {
            guard let input, let text else {
                box.view.disableInputCapture()
                box.view.onInput = nil
                box.view.onText = nil
                return
            }
            box.view.onInput = { event in
                switch event {
                case .pointerMove(let x, let y):
                    input(1, x, y, 0, 0, 0, 0, 0, 0, 0, 0, nil, 0, userPointer)
                case .button(let x, let y, let button, let down, let clicks):
                    input(2, x, y, 0, 0, button.rawValue, down ? 1 : 0, 0, 0, 0,
                          UInt32(clamping: clicks ?? 0), nil, 0, userPointer)
                case .wheel(let dx, let dy, let precise):
                    input(3, 0, 0, dx, dy, 0, 0, precise ? 1 : 0, 0, 0, 0, nil, 0, userPointer)
                case .key(let keyCode, let modifiers, let down, let typed):
                    (typed ?? "").utf8CString.withUnsafeBufferPointer { bytes in
                        input(4, 0, 0, 0, 0, 0, down ? 1 : 0, 0, keyCode, modifiers, 0,
                              bytes.baseAddress, bytes.count - 1, userPointer)
                    }
                }
            }
            box.view.onText = { value in
                let bytes = Array(value.utf8)
                bytes.withUnsafeBufferPointer { buffer in
                    text(
                        buffer.baseAddress.map {
                            UnsafeRawPointer($0).assumingMemoryBound(to: CChar.self)
                        },
                        buffer.count,
                        userPointer
                    )
                }
            }
            box.view.enableInputCapture()
        }
    }
}

@_cdecl("openuu_mac_audio_player_create")
public func openuu_mac_audio_player_create() -> UnsafeMutableRawPointer? {
    guard let player = OpusAudioPlayer() else { return nil }
    return UnsafeMutableRawPointer(bitPattern: NativeBoxRegistry.shared.insertAudio(player))
}

@_cdecl("openuu_mac_audio_player_feed_opus")
public func openuu_mac_audio_player_feed_opus(
    _ ptr: UnsafeMutableRawPointer?,
    _ bytes: UnsafePointer<UInt8>?,
    _ len: Int
) {
    guard let bytes, len > 0, let player = NativeBoxRegistry.shared.getAudio(ptr) else { return }
    player.feed(packet: Data(bytes: bytes, count: len))
}

@_cdecl("openuu_mac_audio_player_destroy")
public func openuu_mac_audio_player_destroy(_ ptr: UnsafeMutableRawPointer?) {
    if let player = NativeBoxRegistry.shared.getAudio(ptr) {
        player.stop()
    }
    NativeBoxRegistry.shared.removeAudio(ptr)
}

@_cdecl("openuu_mac_biometrics_authorize")
public func openuu_mac_biometrics_authorize(_ reasonPtr: UnsafePointer<CChar>?) -> Bool {
    let reason = reasonPtr.map { String(cString: $0) } ?? "验证 Mac 主人身份"
    final class ResultBox: @unchecked Sendable {
        var value = false
    }
    let box = ResultBox()
    let sem = DispatchSemaphore(value: 0)
    Task.detached {
        box.value = await MacOwnerBiometrics.authorize(reason: reason)
        sem.signal()
    }
    if Thread.isMainThread {
        while sem.wait(timeout: .now()) == .timedOut {
            RunLoop.current.run(mode: .default, before: Date(timeIntervalSinceNow: 0.02))
        }
    } else {
        sem.wait()
    }
    return box.value
}

// The installed LaunchAgent and its bridge are attributed to the enclosing app.
// Request only on a local button press. The bridge remains the authority on access.
@MainActor
enum HostPrivacy {
    private static var request: Process?
    private static var next: (@MainActor () -> Void)?

    /// The bridge first lists OpenUU in System Settings, which takes a few seconds and must not
    /// freeze the window. Success means this is under way, not that the pane is open yet.
    static func open(screenCapture: Bool, bridge: URL, openSettings: @escaping @MainActor (URL) -> Void) -> Bool {
        let pane = screenCapture ? "Privacy_ScreenCapture" : "Privacy_Accessibility"
        guard let url = URL(string: "x-apple.systempreferences:com.apple.preference.security?\(pane)") else { return false }
        let arguments = ["--request-permission", screenCapture ? "screen" : "accessibility"]
        if let request {
            // Both permissions get listed. The button pressed last decides which pane opens.
            next = nil
            if request.arguments != arguments {
                next = {
                    let started = open(screenCapture: screenCapture, bridge: bridge, openSettings: openSettings)
                    if !started { openSettings(url) }
                }
            }
            return true
        }
        let process = Process()
        process.executableURL = bridge
        process.arguments = arguments
        process.standardOutput = FileHandle.nullDevice
        process.standardError = FileHandle.nullDevice
        process.terminationHandler = { _ in
            Task { @MainActor in
                request = nil
                if let queued = next {
                    next = nil
                    queued()
                } else {
                    openSettings(url)
                }
            }
        }
        guard (try? process.run()) != nil else { return false }
        request = process
        Task {
            // Settings must open even if the request gets stuck.
            try? await Task.sleep(for: .seconds(20))
            if request === process { process.terminate() }
        }
        return true
    }
}

@_cdecl("openuu_mac_open_privacy_pane")
public func openuu_mac_open_privacy_pane(_ screenCapture: Bool) -> Bool {
    runOnMainSync {
        guard Bundle.main.bundleIdentifier == "dev.openuu.app",
              let bridge = Bundle.main.url(forAuxiliaryExecutable: "openuu-bridge-host") else { return false }
        // Permissions only help the copy that runs the service.
        guard AppInstaller.ready() else { return true }
        return HostPrivacy.open(screenCapture: screenCapture, bridge: bridge) { url in
            if NSWorkspace.shared.open(url) { PermissionGuide.present(screenCapture: screenCapture) }
        }
    }
}

@_cdecl("openuu_mac_reveal_host_app")
public func openuu_mac_reveal_host_app() -> Bool {
    runOnMainSync {
        let app = Bundle.main
        guard app.bundleIdentifier == "dev.openuu.app", app.bundleURL.pathExtension == "app",
              app.url(forAuxiliaryExecutable: "openuu-hostd") != nil else { return false }
        NSWorkspace.shared.activateFileViewerSelecting([app.bundleURL])
        return true
    }
}

// Keep the admission key inside the native process, including when the owner
// chooses to show it on this Mac. Only the explicit copy action uses the clipboard.
@_cdecl("openuu_mac_show_service_key")
public func openuu_mac_show_service_key(_ value: UnsafePointer<CChar>?) -> Bool {
    guard let value else { return false }
    let key = String(cString: value)
    guard openuu_mac_biometrics_authorize("查看用于连接其他设备的服务密钥") else { return false }
    return runOnMainSync {
        let alert = NSAlert()
        alert.messageText = "服务密钥"
        alert.informativeText = "在自己的其他设备上填写此密钥。复制后，剪贴板中的密钥将在 60 秒后清除。"
        let field = NSTextField(labelWithString: key)
        field.isSelectable = true
        field.font = .monospacedSystemFont(ofSize: 13, weight: .medium)
        field.sizeToFit()
        alert.accessoryView = field
        alert.addButton(withTitle: "关闭")
        alert.addButton(withTitle: "复制密钥")
        if alert.runModal() == .alertSecondButtonReturn, !copyForAMinute(key) {
            let failed = NSAlert()
            failed.messageText = "没有复制密钥"
            failed.informativeText = "剪贴板正忙。先回答系统的“允许粘贴”提示，再复制一次。"
            failed.runModal()
        }
        return true
    }
}

/// Puts a secret on the pasteboard for a minute. False when it could not be done at once.
func copyForAMinute(
    _ secret: String, on name: NSPasteboard.Name = .general, queue: DispatchQueue = pasteboardQueue,
    keptFor seconds: Double = 60
) -> Bool {
    let copied: Void? = try? onPasteboard(queue, within: 1) {
        let board = NSPasteboard(name: name)
        board.clearContents()
        let item = NSPasteboardItem()
        item.setData(Data(), forType: .init("org.nspasteboard.ConcealedType"))
        item.setString(secret, forType: .string)
        guard board.writeObjects([item]) else { throw ClipPasteboardError.refused }
        // Set from here: what was written goes again, also if nobody waited for it any more.
        let count = board.changeCount
        queue.asyncAfter(deadline: .now() + seconds) {
            let board = NSPasteboard(name: name)
            if board.changeCount == count { board.clearContents() }
        }
    }
    return copied != nil
}

@_cdecl("openuu_mac_launch_agent_outdated")
public func openuu_mac_launch_agent_outdated(_ sharing: Bool) -> Bool {
    let agent = LaunchAgentManager()
    // A service that something stopped is brought back as well: the switch still says that it runs.
    return Bundle.main.bundleIdentifier == "dev.openuu.app"
        && (agent.isOutdated(sharing: sharing) || sharing && agent.isStopped)
}

@_cdecl("openuu_mac_launch_agent_can_restart")
public func openuu_mac_launch_agent_can_restart() -> Bool {
    runOnMainSync {
        guard Bundle.main.object(forInfoDictionaryKey: "OpenuuRemoteApp") == nil else { return false }
        return Bundle.main.bundleIdentifier != "dev.openuu.app"
            || (AppInstaller.installedInstead(of: Bundle.main.bundleURL) == nil
                && AppInstaller.isInstalled(Bundle.main.bundleURL)
                && !AppInstaller.isForeign(Bundle.main.bundleURL))
    }
}

/// Ends a service that an earlier version left running although sharing is off. That version may
/// still be installed, so a download offers to replace it now.
@_cdecl("openuu_mac_launch_agent_retire")
public func openuu_mac_launch_agent_retire() {
    guard Bundle.main.bundleIdentifier == "dev.openuu.app", LaunchAgentManager().isInstalled else { return }
    try? LaunchAgentManager().stopAndUninstall()
    _ = runOnMainSync(AppInstaller.ready)
}

@_cdecl("openuu_mac_launch_agent_install")
public func openuu_mac_launch_agent_install(
    _ errBuf: UnsafeMutablePointer<CChar>?,
    _ errCap: Int
) -> Bool {
    do {
        // The window of a single remote app has an identity of its own, which would need its own permissions.
        if Bundle.main.object(forInfoDictionaryKey: "OpenuuRemoteApp") != nil { throw AppInstallerError.remoteApp }
        if Bundle.main.bundleIdentifier == "dev.openuu.app", !runOnMainSync(AppInstaller.ready) {
            throw runOnMainSync { AppInstaller.isForeign(Bundle.main.bundleURL) }
                ? AppInstallerError.intelApp : AppInstallerError.notInstalled
        }
        try LaunchAgentManager().installAndStart(bundle: .main)
        return true
    } catch {
        writeErrorString(error.localizedDescription, into: errBuf, capacity: errCap)
        return false
    }
}

@_cdecl("openuu_mac_launch_agent_stop")
public func openuu_mac_launch_agent_stop(
    _ errBuf: UnsafeMutablePointer<CChar>?,
    _ errCap: Int
) -> Bool {
    do {
        try LaunchAgentManager().stopAndUninstall()
        return true
    } catch {
        writeErrorString(error.localizedDescription, into: errBuf, capacity: errCap)
        return false
    }
}

@_cdecl("openuu_mac_shortcut_configure")
public func openuu_mac_shortcut_configure(_ enabled: Bool) {
    DispatchQueue.main.async {
        MainActor.assumeIsolated { ShortcutHostState.shared.interceptor.forwarding = enabled }
    }
}

private func writeUtf8Output(_ text: String, into buf: UnsafeMutablePointer<CChar>?, capacity: Int) -> Bool {
    guard let buf, capacity > 1 else { return false }
    let bytes = Array(text.utf8)
    guard bytes.count < capacity else { return false }
    for (idx, b) in bytes.enumerated() {
        buf[idx] = CChar(bitPattern: b)
    }
    buf[bytes.count] = 0
    return true
}

@_cdecl("openuu_mac_remote_app_target")
public func openuu_mac_remote_app_target(
    _ outBuf: UnsafeMutablePointer<CChar>?,
    _ outCap: Int
) -> Bool {
    guard let raw = Bundle.main.object(forInfoDictionaryKey: "OpenuuRemoteApp") else {
        return writeUtf8Output("null", into: outBuf, capacity: outCap)
    }
    guard let target = raw as? [String: String],
          let hostId = target["hostId"], !hostId.isEmpty,
          let appId = target["appId"], !appId.isEmpty,
          let appName = target["appName"], !appName.isEmpty,
          let data = try? JSONSerialization.data(withJSONObject: [
              "hostId": hostId, "appId": appId, "appName": appName,
          ]),
          let json = String(data: data, encoding: .utf8) else {
        return false
    }
    return writeUtf8Output(json, into: outBuf, capacity: outCap)
}

@_cdecl("openuu_mac_remote_app_open")
public func openuu_mac_remote_app_open(
    _ hostIdPtr: UnsafePointer<CChar>?,
    _ appIdPtr: UnsafePointer<CChar>?,
    _ appNamePtr: UnsafePointer<CChar>?,
    _ errBuf: UnsafeMutablePointer<CChar>?,
    _ errCap: Int
) -> Bool {
    guard let hostIdPtr, let appIdPtr, let appNamePtr,
          let hostId = String(validatingCString: hostIdPtr),
          let appId = String(validatingCString: appIdPtr),
          let appName = String(validatingCString: appNamePtr) else {
        writeErrorString("远程应用信息无效", into: errBuf, capacity: errCap)
        return false
    }
    let identity = OpenuuRemoteAppIdentity(hostId: hostId, appId: appId, appName: appName)
    do {
        guard let applications = FileManager.default.urls(for: .applicationDirectory, in: .userDomainMask).first else {
            throw RemoteAppBundleError.invalidDestinationRoot("无法找到用户应用程序目录")
        }
        let root = applications.appendingPathComponent("openuu Remote Apps", isDirectory: true)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
        let manager = RemoteAppBundleManager()
        let bundleURL: URL
        if try manager.installedMetadata(identity: identity, destinationRoot: root) != nil {
            bundleURL = manager.unmanagedBundlePath(identity: identity, destinationRoot: root)
        } else {
            bundleURL = try manager.install(
                identity: identity,
                sourceBundleURL: Bundle.main.bundleURL,
                destinationRoot: root
            )
        }
        let result = runMainAsyncSync {
            let configuration = NSWorkspace.OpenConfiguration()
            configuration.activates = true
            _ = try await NSWorkspace.shared.openApplication(at: bundleURL, configuration: configuration)
            return true
        }
        switch result {
        case .success:
            return true
        case .failure(let error):
            throw error
        }
    } catch {
        writeErrorString(error.localizedDescription, into: errBuf, capacity: errCap)
        return false
    }
}

private final class AsyncResultBox<T: Sendable>: @unchecked Sendable {
    var result: Result<T, Error> = .failure(MacPasskeyError.authorizationFailed("请求未完成"))
}

private func runMainAsyncSync<T: Sendable>(_ work: @escaping @MainActor () async throws -> T) -> Result<T, Error> {
    let box = AsyncResultBox<T>()
    let sem = DispatchSemaphore(value: 0)
    Task { @MainActor in
        do {
            let value = try await work()
            box.result = .success(value)
        } catch {
            box.result = .failure(error)
        }
        sem.signal()
    }
    if Thread.isMainThread {
        while sem.wait(timeout: .now()) == .timedOut {
            RunLoop.current.run(mode: .default, before: Date(timeIntervalSinceNow: 0.02))
        }
    } else {
        sem.wait()
    }
    return box.result
}

@_cdecl("openuu_mac_passkey_capability")
public func openuu_mac_passkey_capability(
    _ rpIdPtr: UnsafePointer<CChar>?,
    _ outBuf: UnsafeMutablePointer<CChar>?,
    _ outCap: Int
) -> Bool {
    let rpId = rpIdPtr.map { String(cString: $0) } ?? ""
    let cap = runOnMainSync {
        MacPasskeyBridge.capability(serverRpId: rpId)
    }
    guard let data = try? JSONEncoder().encode(cap),
          let json = String(data: data, encoding: .utf8) else {
        return false
    }
    return writeUtf8Output(json, into: outBuf, capacity: outCap)
}

private func signalHttpURL(from signalUrl: String, path: String) -> URL? {
    guard var comps = URLComponents(string: signalUrl) else { return nil }
    switch comps.scheme?.lowercased() {
    case "ws": comps.scheme = "http"
    case "wss": comps.scheme = "https"
    case "http", "https": break
    default: return nil
    }
    comps.path = path
    comps.query = nil
    return comps.url
}

@_cdecl("openuu_mac_passkey_register")
public func openuu_mac_passkey_register(
    _ reqJsonPtr: UnsafePointer<CChar>?,
    _ outBuf: UnsafeMutablePointer<CChar>?,
    _ outCap: Int,
    _ errBuf: UnsafeMutablePointer<CChar>?,
    _ errCap: Int
) -> Bool {
    struct Req: Decodable {
        let signalUrl: String?
        let rpId: String
        let challengeId: String?
        let challengeB64Url: String?
        let userIdB64Url: String?
        let userName: String?
        let label: String?
        let prfEvalFirstB64: String?
    }
    guard let reqJsonPtr,
          let reqData = String(cString: reqJsonPtr).data(using: .utf8),
          let req = try? JSONDecoder().decode(Req.self, from: reqData) else {
        writeErrorString("通行密钥注册参数无效", into: errBuf, capacity: errCap)
        return false
    }
    let prfEval = req.prfEvalFirstB64.flatMap { Base64UrlCodec.decode($0) }
        ?? MasterVaultCrypto.webauthnPrfEvalFirst
    let userName = req.userName ?? req.label ?? Host.current().localizedName ?? "我的 Mac"
    let res = runMainAsyncSync {
        let challengeId: String
        let challenge: Data
        let userId: Data
        if let cid = req.challengeId, !cid.isEmpty,
           let chStr = req.challengeB64Url, let ch = Base64UrlCodec.decode(chStr) {
            challengeId = cid
            challenge = ch
            userId = req.userIdB64Url.flatMap { Base64UrlCodec.decode($0) } ?? Data(UUID().uuidString.utf8)
        } else if let sig = req.signalUrl,
                  let startURL = signalHttpURL(from: sig, path: "/v2/auth/passkey/register/start") {
            var httpReq = URLRequest(url: startURL)
            httpReq.httpMethod = "POST"
            httpReq.setValue("application/json", forHTTPHeaderField: "Content-Type")
            httpReq.httpBody = Data("{}".utf8)
            let (respData, resp) = try await URLSession.shared.data(for: httpReq)
            guard let http = resp as? HTTPURLResponse, (200..<300).contains(http.statusCode),
                  let parsed = try? PasskeyStartChallengeParser.parseRegisterStart(respData) else {
                throw MacPasskeyError.authorizationFailed("无法获取服务器通行密钥注册挑战")
            }
            challengeId = parsed.challengeId
            challenge = parsed.challenge
            userId = parsed.userId
        } else {
            throw MacPasskeyError.invalidRequest
        }
        let bridge = MacPasskeyBridge()
        return try await bridge.register(
            challengeId: challengeId,
            rpId: req.rpId,
            challenge: challenge,
            userId: userId,
            userName: userName,
            prfEvalFirst: prfEval
        )
    }
    switch res {
    case .success(let output):
        guard let data = try? JSONEncoder().encode(output),
              let json = String(data: data, encoding: .utf8) else {
            writeErrorString("序列化通行密钥注册结果失败", into: errBuf, capacity: errCap)
            return false
        }
        return writeUtf8Output(json, into: outBuf, capacity: outCap)
    case .failure(let err):
        writeErrorString(err.localizedDescription, into: errBuf, capacity: errCap)
        return false
    }
}

@_cdecl("openuu_mac_passkey_login")
public func openuu_mac_passkey_login(
    _ reqJsonPtr: UnsafePointer<CChar>?,
    _ outBuf: UnsafeMutablePointer<CChar>?,
    _ outCap: Int,
    _ errBuf: UnsafeMutablePointer<CChar>?,
    _ errCap: Int
) -> Bool {
    struct Req: Decodable {
        let signalUrl: String?
        let rpId: String
        let challengeId: String?
        let challengeB64Url: String?
        let credentialIdB64: String?
        let prfEvalFirstB64: String?
    }
    guard let reqJsonPtr,
          let reqData = String(cString: reqJsonPtr).data(using: .utf8),
          let req = try? JSONDecoder().decode(Req.self, from: reqData) else {
        writeErrorString("通行密钥登录参数无效", into: errBuf, capacity: errCap)
        return false
    }
    let credId = req.credentialIdB64.flatMap { Base64UrlCodec.decode($0) }
    let prfEval = req.prfEvalFirstB64.flatMap { Base64UrlCodec.decode($0) }
        ?? MasterVaultCrypto.webauthnPrfEvalFirst
    let res = runMainAsyncSync {
        let challengeId: String
        let challenge: Data
        if let cid = req.challengeId, !cid.isEmpty,
           let chStr = req.challengeB64Url, let ch = Base64UrlCodec.decode(chStr) {
            challengeId = cid
            challenge = ch
        } else if let sig = req.signalUrl,
                  let startURL = signalHttpURL(from: sig, path: "/v2/auth/passkey/login/start") {
            var httpReq = URLRequest(url: startURL)
            httpReq.httpMethod = "POST"
            httpReq.setValue("application/json", forHTTPHeaderField: "Content-Type")
            httpReq.httpBody = Data("{}".utf8)
            let (respData, resp) = try await URLSession.shared.data(for: httpReq)
            guard let http = resp as? HTTPURLResponse, (200..<300).contains(http.statusCode),
                  let parsed = try? PasskeyStartChallengeParser.parseLoginStart(respData) else {
                throw MacPasskeyError.authorizationFailed("无法获取服务器通行密钥登录挑战")
            }
            challengeId = parsed.challengeId
            challenge = parsed.challenge
        } else {
            throw MacPasskeyError.invalidRequest
        }
        let bridge = MacPasskeyBridge()
        return try await bridge.login(
            challengeId: challengeId,
            rpId: req.rpId,
            challenge: challenge,
            credentialId: credId,
            prfEvalFirst: prfEval
        )
    }
    switch res {
    case .success(let output):
        guard let data = try? JSONEncoder().encode(output),
              let json = String(data: data, encoding: .utf8) else {
            writeErrorString("序列化通行密钥登录结果失败", into: errBuf, capacity: errCap)
            return false
        }
        return writeUtf8Output(json, into: outBuf, capacity: outCap)
    case .failure(let err):
        writeErrorString(err.localizedDescription, into: errBuf, capacity: errCap)
        return false
    }
}

@_cdecl("openuu_mac_keychain_save_master")
public func openuu_mac_keychain_save_master(
    _ seedPtr: UnsafePointer<UInt8>?,
    _ seedLen: Int,
    _ errBuf: UnsafeMutablePointer<CChar>?,
    _ errCap: Int
) -> Bool {
    guard let seedPtr, seedLen == 32 else {
        writeErrorString("无效的主密钥长度", into: errBuf, capacity: errCap)
        return false
    }
    do {
        try MacKeychainVault.saveMasterSeed(Data(bytes: seedPtr, count: seedLen))
        return true
    } catch {
        writeErrorString(error.localizedDescription, into: errBuf, capacity: errCap)
        return false
    }
}

@_cdecl("openuu_mac_keychain_load_master")
public func openuu_mac_keychain_load_master(
    _ reasonPtr: UnsafePointer<CChar>?,
    _ outSeed: UnsafeMutablePointer<UInt8>?,
    _ outCap: Int,
    _ errBuf: UnsafeMutablePointer<CChar>?,
    _ errCap: Int
) -> Bool {
    guard let outSeed, outCap >= 32 else {
        writeErrorString("输出缓冲区不足", into: errBuf, capacity: errCap)
        return false
    }
    let reason = reasonPtr.map { String(cString: $0) } ?? "验证身份以解锁账户主密钥"
    do {
        let data = try MacKeychainVault.loadMasterSeed(reason: reason)
        data.copyBytes(to: outSeed, count: 32)
        return true
    } catch {
        writeErrorString(error.localizedDescription, into: errBuf, capacity: errCap)
        return false
    }
}

@_cdecl("openuu_mac_keychain_wipe_account")
public func openuu_mac_keychain_wipe_account() {
    MacKeychainVault.wipeAccount()
    UnlockKeychain.forgetAll(service: UnlockKeychain.service)
}
