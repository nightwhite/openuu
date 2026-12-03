import AppKit
@preconcurrency import AVFoundation
import CoreMedia
import Foundation
import os
import RSDeskMacCore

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
    private let queue = DispatchQueue(label: "dev.rsdesk.mac.opus-player")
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

public typealias RsdeskShortcutCallback = @convention(c) (UInt16, UInt64, Bool, UnsafeMutableRawPointer?) -> Void

@MainActor
private final class ShortcutHostState {
    static let shared = ShortcutHostState()
    let interceptor = ShortcutInterceptor()
}

@_cdecl("rsdesk_mac_video_view_create")
public func rsdesk_mac_video_view_create() -> UnsafeMutableRawPointer? {
    let box = runOnMainSync { NativeVideoHostBox() }
    return UnsafeMutableRawPointer(bitPattern: NativeBoxRegistry.shared.insertVideo(box))
}

@_cdecl("rsdesk_mac_video_view_get_nsview")
public func rsdesk_mac_video_view_get_nsview(_ ptr: UnsafeMutableRawPointer?) -> UnsafeMutableRawPointer? {
    guard let box = NativeBoxRegistry.shared.getVideo(ptr) else { return nil }
    let addr = runOnMainSync {
        Int(bitPattern: Unmanaged<AnyObject>.passUnretained(box.view).toOpaque())
    }
    return UnsafeMutableRawPointer(bitPattern: addr)
}

@_cdecl("rsdesk_mac_video_view_feed_annex_b")
public func rsdesk_mac_video_view_feed_annex_b(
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

@_cdecl("rsdesk_mac_video_view_destroy")
public func rsdesk_mac_video_view_destroy(_ ptr: UnsafeMutableRawPointer?) {
    NativeBoxRegistry.shared.removeVideo(ptr)
}

@_cdecl("rsdesk_mac_audio_player_create")
public func rsdesk_mac_audio_player_create() -> UnsafeMutableRawPointer? {
    guard let player = OpusAudioPlayer() else { return nil }
    return UnsafeMutableRawPointer(bitPattern: NativeBoxRegistry.shared.insertAudio(player))
}

@_cdecl("rsdesk_mac_audio_player_feed_opus")
public func rsdesk_mac_audio_player_feed_opus(
    _ ptr: UnsafeMutableRawPointer?,
    _ bytes: UnsafePointer<UInt8>?,
    _ len: Int
) {
    guard let bytes, len > 0, let player = NativeBoxRegistry.shared.getAudio(ptr) else { return }
    player.feed(packet: Data(bytes: bytes, count: len))
}

@_cdecl("rsdesk_mac_audio_player_destroy")
public func rsdesk_mac_audio_player_destroy(_ ptr: UnsafeMutableRawPointer?) {
    if let player = NativeBoxRegistry.shared.getAudio(ptr) {
        player.stop()
    }
    NativeBoxRegistry.shared.removeAudio(ptr)
}

@_cdecl("rsdesk_mac_biometrics_authorize")
public func rsdesk_mac_biometrics_authorize(_ reasonPtr: UnsafePointer<CChar>?) -> Bool {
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

@_cdecl("rsdesk_mac_launch_agent_install")
public func rsdesk_mac_launch_agent_install(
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

@_cdecl("rsdesk_mac_launch_agent_stop")
public func rsdesk_mac_launch_agent_stop(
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

@_cdecl("rsdesk_mac_shortcut_configure")
public func rsdesk_mac_shortcut_configure(
    _ enabled: Bool,
    _ callback: RsdeskShortcutCallback?,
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
