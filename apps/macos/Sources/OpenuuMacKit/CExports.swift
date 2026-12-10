import AppKit
@preconcurrency import AVFoundation
import CoreMedia
import Foundation
import os
import OpenuuMacCore

@MainActor
private final class NativeVideoHostBox {
    let view: NativeH264DisplayView
    let assembler: H264SampleBufferAssembler

    init() {
        self.view = NativeH264DisplayView(frame: .zero)
        self.assembler = H264SampleBufferAssembler()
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

private final class OpusAudioPlayer: @unchecked Sendable {
    private let engine = AVAudioEngine()
    private let player = AVAudioPlayerNode()
    private let pcmFormat: AVAudioFormat
    private let opusFormat: AVAudioFormat
    private let converter: AVAudioConverter?
    private let queue = DispatchQueue(label: "dev.openuu.mac.opus-player")
    private var started = false

    init?() {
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
        self.pcmFormat = pcm
        self.opusFormat = opus
        self.converter = AVAudioConverter(from: opus, to: pcm)
        engine.attach(player)
        engine.connect(player, to: engine.mainMixerNode, format: pcm)
    }

    func feed(packet: Data) {
        queue.async { [weak self] in
            guard let self, let converter = self.converter, !packet.isEmpty else { return }
            if !self.started {
                try? self.engine.start()
                self.player.play()
                self.started = true
            }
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
                self.player.scheduleBuffer(outBuf, completionHandler: nil)
            }
        }
    }

    func stop() {
        queue.async { [weak self] in
            guard let self else { return }
            self.player.stop()
            self.engine.stop()
            self.started = false
        }
    }
}

public typealias OpenuuShortcutCallback = @convention(c) (UInt16, UInt64, Bool, UnsafeMutableRawPointer?) -> Void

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
    DispatchQueue.main.async {
        MainActor.assumeIsolated {
            box.assembler.ingestAnnexBFrame(data, ptsSeconds: ptsSeconds, into: box.view)
        }
    }
}

@_cdecl("openuu_mac_video_view_destroy")
public func openuu_mac_video_view_destroy(_ ptr: UnsafeMutableRawPointer?) {
    NativeBoxRegistry.shared.removeVideo(ptr)
}

/// Callback for one pointer/button/wheel/key event captured by a native video
/// view. The kind selects which of the scalar fields carry meaning:
/// 1 = move, 2 = button, 3 = wheel, 4 = key.
public typealias OpenuuVideoInputCallback = @convention(c) (
    UInt32, Double, Double, Double, Double, UInt32, UInt32, UInt32, UInt16, UInt64,
    UnsafeMutableRawPointer?
) -> Void

/// Callback for one composed text event (IME commit). The text is UTF-8 and is
/// not NUL terminated.
public typealias OpenuuVideoTextCallback = @convention(c) (
    UnsafePointer<CChar>?, Int, UnsafeMutableRawPointer?
) -> Void

/// True when this process runs as a resident remote-application bundle.
///
/// Only such a window owns the remote application, so only there does the
/// user's pointer and keyboard activity belong to the remote side. The main
/// openuu window keeps its existing on-screen pointer controls.
private var isRemoteApplicationBundle: Bool {
    Bundle.main.object(forInfoDictionaryKey: "OpenuuRemoteApp") != nil
}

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
            guard let input, let text, isRemoteApplicationBundle else {
                box.view.onInput = nil
                box.view.onText = nil
                return
            }
            box.view.onInput = { event in
                switch event {
                case .pointerMove(let x, let y):
                    input(1, x, y, 0, 0, 0, 0, 0, 0, 0, userPointer)
                case .button(let x, let y, let button, let down):
                    input(2, x, y, 0, 0, button.rawValue, down ? 1 : 0, 0, 0, 0, userPointer)
                case .wheel(let dx, let dy, let precise):
                    input(3, 0, 0, dx, dy, 0, 0, precise ? 1 : 0, 0, 0, userPointer)
                case .key(let keyCode, let modifiers, let down):
                    input(4, 0, 0, 0, 0, 0, down ? 1 : 0, 0, keyCode, modifiers, userPointer)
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

@_cdecl("openuu_mac_launch_agent_install")
public func openuu_mac_launch_agent_install(
    _ errBuf: UnsafeMutablePointer<CChar>?,
    _ errCap: Int
) -> Bool {
    do {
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
public func openuu_mac_shortcut_configure(
    _ enabled: Bool,
    _ callback: OpenuuShortcutCallback?,
    _ userData: UnsafeMutableRawPointer?
) {
    let ud = userData.map { Int(bitPattern: $0) } ?? 0
    DispatchQueue.main.async {
        MainActor.assumeIsolated {
            let state = ShortcutHostState.shared
            state.interceptor.passthroughEnabled = enabled
            if let callback {
                if let win = NSApplication.shared.keyWindow ?? NSApplication.shared.windows.first {
                    state.interceptor.start(viewerWindow: win) { keyCode, mods, down in
                        callback(keyCode, mods, down, UnsafeMutableRawPointer(bitPattern: ud))
                    }
                }
            } else {
                state.interceptor.stop()
            }
        }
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
}
