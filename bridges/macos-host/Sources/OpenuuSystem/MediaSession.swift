import Foundation
import os
@preconcurrency import ScreenCaptureKit

/// One output lifetime per start. Closing it waits for any write already in
/// progress. Late VT callbacks retain only their original, closed lifetime.
final class MediaDelivery: Sendable {
    enum Track: String, CaseIterable, Sendable {
        case primary = "video_frame"
        case secondary = "video_frame_secondary"
    }

    private struct State {
        var active: Bool
        var closed = false
        var error: Error?
        var ready: Set<Track> = []
        var needsIDR: Set<Track> = []
    }

    private let state: OSAllocatedUnfairLock<State>

    init(pair: Bool) {
        state = OSAllocatedUnfairLock(initialState: State(active: !pair))
    }

    var isActive: Bool { state.withLock { $0.active && !$0.closed } }

    func video(_ track: Track, data: Data, send: @Sendable () -> Void) {
        state.withLock { s in
            guard !s.closed else { return }
            if !s.active || s.needsIDR.contains(track) {
                // convertSampleToAnnexB prepends the SPS only to sync frames.
                guard data.count > 4, data[data.startIndex + 4] & 0x1f == 7 else { return }
                guard s.active else { s.ready.insert(track); return }
                s.needsIDR.remove(track)
            }
            send()
        }
    }

    func activateIfReady() throws -> Bool {
        try state.withLock { s in
            if let error = s.error { throw error }
            guard !s.closed else { throw WindowPairError.inactiveTarget }
            guard s.ready.count == Track.allCases.count else { return false }
            // Frames were suppressed during startup. Resume each stream at a fresh IDR.
            s.needsIDR = s.ready
            s.active = true
            return true
        }
    }

    func sendIfActive(_ send: @Sendable () -> Void) {
        state.withLock { if $0.active && !$0.closed { send() } }
    }

    func close(error: Error? = nil, report: @Sendable () -> Void = {}) {
        state.withLock { s in
            guard !s.closed else { return }
            s.closed = true
            s.error = error
            if s.active, error != nil { report() }
        }
    }
}

@MainActor
public final class MediaSession {
    private let displays: VirtualDisplayManager
    private let windows: AXWindowManager
    private let injector: InputInjector
    private let onVideoFrame: @Sendable (String, Data, Int64) -> Void
    private let onAudioPcm: @Sendable (Data, Int64) -> Void
    private let onError: @Sendable (Error) -> Void
    private var delivery: MediaDelivery?
    private var streams: [MediaBridge] = []
    private var pair: WindowPair?
    public var pairDisplayID: UInt32? { pair?.displayID }
    public var desktopCaptureActive: Bool { pair == nil && streams.first?.isCapturing == true }
    public private(set) var metrics = MediaPipelineMetrics()
    /// Off when the controller draws the pointer itself.
    public var showsPointer = true
    /// What the link to the controller carries, as hostd last measured it.
    private var linkBitrate: Int?
    /// What one picture of the current size may use on a fast link.
    private var pictureBitrate = 4_000_000
    /// What the wheel distances of a touch controller are multiplied by on this Mac.
    public private(set) var scrollScale = 1.0

    /// A touch controller takes two picture pixels for one point of this Mac. A shrunk picture has fewer.
    static func scrollScale(width: Int, height: Int, showsPointer: Bool) -> Double {
        // A Mac controller sends its own trackpad's distances.
        guard showsPointer else { return 1 }
        return Double(width) / Double(VideoToolboxH264Encoder.encodableSize(width: width, height: height).width)
    }

    public init(displays: VirtualDisplayManager, windows: AXWindowManager, injector: InputInjector,
                onVideoFrame: @escaping @Sendable (String, Data, Int64) -> Void,
                onAudioPcm: @escaping @Sendable (Data, Int64) -> Void,
                onError: @escaping @Sendable (Error) -> Void) {
        self.displays = displays
        self.windows = windows
        self.injector = injector
        self.onVideoFrame = onVideoFrame
        self.onAudioPcm = onAudioPcm
        self.onError = onError
    }

    private func makeBridge(_ track: MediaDelivery.Track, output: MediaDelivery, paired: Bool) -> MediaBridge {
        MediaBridge(onVideoFrame: { [onVideoFrame] data, pts in
            output.video(track, data: data) { onVideoFrame(track.rawValue, data, pts) }
        }, onAudioPcm: { [onAudioPcm] data, pts in
            if !paired { output.sendIfActive { onAudioPcm(data, pts) } }
        }, onError: { [weak self, onError] error in
            guard paired else { output.sendIfActive { onError(error) }; return }
            output.close(error: error) { [weak self] in
                onError(error)
                Task { @MainActor [weak self] in
                    guard let self, self.delivery === output else { return }
                    await self.stop()
                }
            }
        })
    }

    /// `--encode-bench` at 3024×1964 gets 25 frames a second out of 4 Mbps, 44 out of 8 and 47 out
    /// of 12, where the encoder itself is the limit.
    public static func desktopBitrate(width: Int, height: Int) -> Int {
        min(8_000_000, max(4_000_000, width * height * 3 / 2))
    }

    /// All pictures share the link.
    static func share(of preferred: Int, link: Int?, among pictures: Int) -> Int {
        link.map { min(preferred, $0 / pictures) } ?? preferred
    }

    public func setBitrate(_ link: Int) {
        linkBitrate = link
        for bridge in streams {
            bridge.setBitrate(Self.share(of: pictureBitrate, link: link, among: streams.count))
        }
    }

    public func startDesktop(reconfigure: Bool, displayID: UInt32, encodeWidth: Int,
                             encodeHeight: Int, bitrateBps: Int) async throws {
        scrollScale = Self.scrollScale(width: encodeWidth, height: encodeHeight, showsPointer: showsPointer)
        pictureBitrate = bitrateBps
        let bitrateBps = Self.share(of: bitrateBps, link: linkBitrate, among: 1)
        if reconfigure, pair == nil, let desktop = streams.first {
            desktop.showsPointer = showsPointer
            try await desktop.reconfigure(displayID: displayID, encodeWidth: encodeWidth,
                                          encodeHeight: encodeHeight, bitrateBps: bitrateBps)
            return
        }
        await stop()
        let output = MediaDelivery(pair: false)
        let desktop = makeBridge(.primary, output: output, paired: false)
        desktop.showsPointer = showsPointer
        delivery = output
        streams = [desktop]
        metrics = desktop.metrics
        do {
            try await desktop.start(displayID: displayID, encodeWidth: encodeWidth,
                                    encodeHeight: encodeHeight, bitrateBps: bitrateBps)
        } catch {
            await stop()
            throw error
        }
    }

    public func startWindowPair(displayID: UInt32?, windows specs: [PairWindowSpec]?) async throws {
        await stop()
        let requested = try WindowPair(displayID: displayID, windows: specs)
        let workspace = try displays.pairWorkspace(requested.displayID)
        try windows.positionPair(requested, in: workspace)
        let content = try await SCShareableContent.excludingDesktopWindows(true, onScreenWindowsOnly: true)
        let targets = try requested.windows.map { spec in
            let bounds = try windows.validatePairWindow(spec, in: workspace)
            guard let target = content.windows.first(where: {
                spec.matches(pid: $0.owningApplication?.processID, windowID: $0.windowID)
                    && $0.isOnScreen && $0.frame == bounds
            }) else { throw WindowPairError.windowUnavailable(spec.windowID) }
            return target
        }
        let output = MediaDelivery(pair: true)
        delivery = output
        streams = MediaDelivery.Track.allCases.map { makeBridge($0, output: output, paired: true) }
        metrics = streams[0].metrics
        pictureBitrate = 4_000_000
        do {
            for (bridge, window) in zip(streams, targets) {
                let bitrate = Self.share(of: pictureBitrate, link: linkBitrate, among: streams.count)
                try await bridge.startWindow(window, bitrateBps: bitrate)
            }
            let deadline = ContinuousClock.now + .seconds(3)
            while try !output.activateIfReady() {
                guard ContinuousClock.now < deadline else { throw WindowPairError.firstFrameTimeout }
                try await Task.sleep(for: .milliseconds(10))
            }
            pair = requested
            requestKeyframe()
        } catch {
            await stop()
            throw error
        }
    }

    public func pairInput(pid: Int32?, windowID: UInt32?, action: PairAction?) async throws {
        guard let pair, let output = delivery, output.isActive else { throw WindowPairError.inactiveTarget }
        let target = try pair.target(pid: pid, windowID: windowID)
        guard let action else { throw WindowPairError.invalidAction }
        let workspace = try displays.pairWorkspace(pair.displayID)
        try await injector.sendPairAction(action, to: target, in: workspace, ax: windows) { output.isActive }
    }

    public func requestKeyframe() {
        for bridge in streams { bridge.requestKeyframe() }
    }

    public func stop() async {
        delivery?.close()
        delivery = nil
        pair = nil
        let previous = streams
        streams = []
        for bridge in previous { await bridge.stop() }
    }
}
