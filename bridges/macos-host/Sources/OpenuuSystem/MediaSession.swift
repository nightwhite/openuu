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
        var stoppedByUser = false
        var ready: Set<Track> = []
        var needsIDR: Set<Track> = []
    }

    private let state: OSAllocatedUnfairLock<State>
    private let screenLocked: @Sendable () -> Bool

    init(pair: Bool, screenLocked: @escaping @Sendable () -> Bool = SecurityAndPermissions.isScreenLocked) {
        self.screenLocked = screenLocked
        state = OSAllocatedUnfairLock(initialState: State(active: !pair))
    }

    var isActive: Bool { state.withLock { $0.active && !$0.closed } }
    var stoppedByUser: Bool { state.withLock { $0.stoppedByUser } }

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
        // Nobody can stop sharing at a locked Mac: what ends there was not stopped by a person.
        let byUser = error.map(MediaBridge.stoppedByUser) == true && !screenLocked()
        state.withLock { s in
            // Either stream of a pair may be the one to say this, and not the first to end.
            if byUser { s.stoppedByUser = true }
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
    private let power: PowerAssertions
    private let privacy: PrivacyScreen
    /// What this Mac plays, heard only while its desktop is shown.
    private let sound: SoundCapture
    private let onVideoFrame: @Sendable (String, Data, Int64) -> Void
    private let onError: @Sendable (Error) -> Void
    private let onScreenFrame: @Sendable (Data, Int64) -> Void
    /// Whether the controller reads the lossless screen stream.
    private var readsLossless = false
    /// Whether the desktop goes as that stream. It is then captured at full size, as the stream shows it
    /// exactly, and only the video gives way in size on a short link.
    private var screenCodec = false
    /// How often that was chosen.
    private var codecRequests = 0
    private var delivery: MediaDelivery?
    private var streams: [MediaBridge] = []
    private var pair: WindowPair?
    /// The last window pair's, kept after it has ended to tell how it did.
    private var pairDelivery: MediaDelivery?
    /// Window IDs the running desktop capture leaves out, so they can be put back on turning it off.
    private var streamExclusion: [CGWindowID] = []
    public var pairDisplayID: UInt32? { pair?.displayID }
    /// The person stopped the last window pair. Said until another capture is started.
    public var pairStoppedByUser: Bool { pairDelivery?.stoppedByUser == true }
    /// Whether black covers are over this Mac's screens.
    public var privacyScreenOn: Bool { privacy.isEnabled }
    public var desktopCaptureActive: Bool { pair == nil && streams.first?.isCapturing == true }
    public var desktopCaptureEndedBySystem: Bool { pair == nil && streams.first?.endedBySystem == true }
    public private(set) var metrics = MediaPipelineMetrics()
    /// Off when the controller draws the pointer itself.
    public var showsPointer = true
    /// What the link to the controller carries, as hostd last measured it.
    private var linkBitrate: Int?
    /// What one picture of the current size may use on a fast link.
    private var pictureBitrate = 4_000_000
    /// What the wheel distances of a touch controller are multiplied by on this Mac, unless hostd has them in points.
    /// hostd asks for two pixels to a point, and the controller counts on them. The picture it goes by may have fewer:
    /// the last video it was sent, or the lossless picture when it has seen no video.
    public var scrollScale: Double {
        // A Mac controller sends its own trackpad's distances.
        guard showsPointer, let scrolled else { return 1 }
        return Double(scrolled.asked) / Double(streams.first?.lastVideoWidth ?? scrolled.shown)
    }
    /// The width the desktop was asked for in, and the one it is shown in.
    private var scrolled: (asked: Int, shown: Int)?
    private var ladder = VideoLadder()
    /// The desktop hostd last asked for, in the screen's own pixels, and the width it was asked for in.
    private var desktop: (displayID: UInt32, width: Int, height: Int, asked: Int)?
    private var pacer: Task<Void, Never>?
    /// One change of the running capture at a time: each suspends while ScreenCaptureKit works.
    private var changing = false
    private var queued: [CheckedContinuation<Void, Never>] = []
    /// Tests put a fake here: they do not record the screen.
    var startStream: @MainActor (MediaBridge, CGDirectDisplayID, Int, Int, Int, Int32, [CGWindowID]) async throws -> Void = {
        try await $0.start(displayID: $1, encodeWidth: $2, encodeHeight: $3, bitrateBps: $4, fps: $5,
                           excludingWindowIDs: $6)
    }
    /// Tests put a fake here: they do not ask ScreenCaptureKit to change a running filter.
    var setStreamExclusion: @MainActor (MediaBridge, [CGWindowID]) async throws -> Void = {
        try await $0.updateExclusion($1)
    }
    /// Tests put a fake here: they do not reconfigure a real ScreenCaptureKit stream.
    var reconfigureStream: @MainActor (MediaBridge, CGDirectDisplayID, Int, Int, Int, Int32, [CGWindowID]) async throws -> Void = {
        try await $0.reconfigure(displayID: $1, encodeWidth: $2, encodeHeight: $3, bitrateBps: $4, fps: $5,
                                 excludingWindowIDs: $6)
    }
    /// Tests put fakes here: without ScreenCaptureKit a stream has no sizes to report or to change.
    var streamSizes: @MainActor (MediaBridge) -> (captured: (width: Int, height: Int)?, video: (width: Int, height: Int)?) = {
        ($0.pictureSize, $0.videoSize)
    }
    var resizeStreamVideo: @MainActor (MediaBridge, Int, Int, Int) throws -> Void = {
        try $0.resizeVideo(width: $1, height: $2, bitrateBps: $3)
    }
    var setStreamCodec: @MainActor (MediaBridge, Bool) async throws -> Void = { try await $0.setScreenCodec($1) }
    /// Tests put a fake here: they do not wait for CoreGraphics to report the target display awake.
    var waitForDisplayAwake: @MainActor (CGDirectDisplayID) async -> Bool = { displayID in
        await DisplayWake.waitUntilAwake(displayID: displayID)
    }
    /// Tests put a fake here: without ScreenCaptureKit there is no running stream to report.
    var captureRunningForTests: Bool?

    /// The picture at a mode's scale of the largest size up to the asked one that hardware encodes.
    static func scaled(width: Int, height: Int, by scale: Double) -> (width: Int, height: Int) {
        let full = VideoToolboxH264Encoder.encodableSize(width: width, height: height)
        guard scale < 1 else { return full }
        return VideoToolboxH264Encoder.encodableSize(width: Int(Double(full.width) * scale),
                                                     height: Int(Double(full.height) * scale))
    }

    public init(displays: VirtualDisplayManager, windows: AXWindowManager, injector: InputInjector,
                power: PowerAssertions = PowerAssertions(),
                privacy: PrivacyScreen? = nil,
                sound: SoundCapture,
                onVideoFrame: @escaping @Sendable (String, Data, Int64) -> Void,
                onError: @escaping @Sendable (Error) -> Void,
                onScreenFrame: @escaping @Sendable (Data, Int64) -> Void = { _, _ in }) {
        self.onScreenFrame = onScreenFrame
        self.displays = displays
        self.windows = windows
        self.injector = injector
        self.power = power
        self.privacy = privacy ?? PrivacyScreen(displays: displays)
        self.onVideoFrame = onVideoFrame
        self.sound = sound
        self.onError = onError
        self.privacy.onScreensChanged = { [weak self] in self?.privacyScreensDidChange() }
    }

    private var desktopCaptureRunning: Bool {
        pair == nil && (captureRunningForTests ?? streams.first?.isCapturing == true)
    }

    private func makeBridge(_ track: MediaDelivery.Track, output: MediaDelivery, paired: Bool) -> MediaBridge {
        MediaBridge(onVideoFrame: { [onVideoFrame] data, pts in
            output.video(track, data: data) { onVideoFrame(track.rawValue, data, pts) }
        }, onError: { [weak self, onError] error in
            guard paired else {
                output.sendIfActive { onError(error) }
                Task { @MainActor in self?.checkSound() }
                return
            }
            output.close(error: error) { [weak self] in
                onError(error)
                Task { @MainActor [weak self] in
                    guard let self, self.delivery === output else { return }
                    await self.stop()
                }
            }
        }, onScreenFrame: { [onScreenFrame] data, pts in
            if !paired { output.sendIfActive { onScreenFrame(data, pts) } }
        })
    }

    /// `--encode-bench` at 3024×1964 gets 25 frames a second out of 4 Mbps, 44 out of 8 and 47 out
    /// of 12, where the encoder itself is the limit.
    static func desktopBitrate(width: Int, height: Int) -> Int {
        min(8_000_000, max(4_000_000, width * height * 3 / 2))
    }

    /// All pictures share the link.
    static func share(of preferred: Int, link: Int?, among pictures: Int) -> Int {
        link.map { min(preferred, $0 / pictures) } ?? preferred
    }

    public func setBitrate(_ link: Int) {
        linkBitrate = link
        ladder.measured(link)
        setBitrates()
        stepLadder()
    }

    public func setVideoMode(_ mode: VideoMode) {
        ladder.choose(mode)
        stepLadder()
        chooseCodec()
    }

    /// A new controller: it starts on auto and on video only, and nothing is known about the link to it.
    public func resetVideo() {
        ladder = VideoLadder()
        ladder.resizes = pair == nil
        streams.first?.noteVideo(width: nil)
        setScreenCodec(false)
        applySoon()
    }

    /// The controller reads the lossless screen stream, or no longer does.
    public func setScreenCodec(_ enabled: Bool) {
        readsLossless = enabled
        chooseCodec()
    }

    /// The desktop goes without loss to a controller that reads it so, unless the person there chose a mode of
    /// smaller pictures: those are video.
    private func chooseCodec() {
        screenCodec = readsLossless && ladder.mode.isLossless
        codecRequests += 1
        let request = codecRequests
        Task {
            await self.exclusively {
                if self.pair == nil, let stream = self.streams.first {
                    do {
                        try await self.setStreamCodec(stream, self.screenCodec)
                    } catch {
                        // The capture kept what it was: so does the desktop's size, unless it was
                        // asked for again meanwhile.
                        if request == self.codecRequests { self.screenCodec = stream.screenCodec }
                        FileHandle.standardError.write(Data("[openuu-bridge] screen codec: \(error)\n".utf8))
                    }
                }
                await self.apply()
            }
        }
    }

    public func screenAcknowledged(_ seq: UInt32) {
        if pair == nil { streams.first?.screenAcknowledged(seq) }
    }

    /// The controller lacks the frames `first` to `last` of the lossless stream.
    public func screenResend(first: UInt32, last: UInt32) {
        if pair == nil { streams.first?.screenResend(first: first, last: last) }
    }

    /// The controller can make nothing of the lossless stream as it is.
    public func screenRestart() {
        if pair == nil { streams.first?.screenRestart() }
    }

    /// The size the desktop is captured at while the lossless stream shows it.
    private func fullSize(width: Int, height: Int) -> (width: Int, height: Int)? {
        screenCodec ? (width, height) : nil
    }

    private var pictureShare: Int {
        let preferred = ladder.ceiling.map { min(pictureBitrate, $0) } ?? pictureBitrate
        return Self.share(of: preferred, link: linkBitrate, among: max(1, streams.count))
    }

    private func setBitrates() {
        for bridge in streams { bridge.setBitrate(pictureShare) }
    }

    /// All pictures at full size.
    private var fullPixels: Int {
        if pair == nil, let desktop {
            let full = Self.scaled(width: desktop.width, height: desktop.height, by: 1)
            return full.width * full.height
        }
        return streams.reduce(0) { total, bridge in total + (bridge.pictureSize.map { $0.width * $0.height } ?? 0) }
    }

    private func stepLadder() {
        guard !streams.isEmpty, ladder.advance(pixels: fullPixels, now: .now) else { return }
        applySoon()
    }

    /// Moves the ladder on while the link estimate stands still, and tells it what the pictures take.
    private func startPacer() {
        pacer?.cancel()
        pacer = Task { [weak self] in
            while !Task.isCancelled {
                try? await Task.sleep(for: .seconds(1))
                guard !Task.isCancelled, let self else { return }
                ladder.encoded(total: streams.reduce(0) { $0 + $1.metrics.snapshot().encodedBytes }, now: .now)
                stepLadder()
                checkSound()
            }
        }
    }

    /// Sound ends with the picture, also when that ends by itself.
    private func checkSound() {
        if desktopCaptureRunning { sound.check() } else { sound.follow(nil) }
    }

    private func applySoon() {
        Task { await self.exclusively { await self.apply() } }
    }

    /// Shows the ladder's current step on the running capture. A window keeps its size.
    private func apply() async {
        let profile = ladder.profile
        do {
            if pair == nil, let desktop, let stream = streams.first {
                let size = Self.scaled(width: desktop.width, height: desktop.height, by: profile.scale)
                let full = fullSize(width: desktop.width, height: desktop.height)
                stream.fullSize = full
                let sizes = streamSizes(stream)
                if let captured = sizes.captured, captured == full ?? size {
                    // The capture stays: at most the video changes its size.
                    if let video = sizes.video, video != size {
                        try resizeStreamVideo(stream, size.width, size.height, pictureShare)
                    }
                    try await stream.setFrameRate(profile.fps)
                } else {
                    try await leavingOutCovers {
                        try await reconfigureStream(stream, desktop.displayID, size.width, size.height,
                                                    pictureShare, profile.fps, $0)
                    }
                }
                scrolled = (desktop.asked, (full ?? size).width)
            } else {
                for stream in streams { try await stream.setFrameRate(profile.fps) }
            }
        } catch {
            // The capture reports its own end. Until then it goes on as it was.
            FileHandle.standardError.write(Data("[openuu-bridge] picture not changed: \(error)\n".utf8))
        }
        setBitrates()
    }

    private func exclusively<T>(_ work: @MainActor () async throws -> T) async rethrows -> T {
        if changing {
            await withCheckedContinuation { queued.append($0) }
        } else {
            changing = true
        }
        defer {
            // Only between changes, so that a restart of the capture never lets the display go.
            power.keepDisplayAwake(!streams.isEmpty)
            if queued.isEmpty { changing = false } else { queued.removeFirst().resume() }
        }
        return try await work()
    }

    /// `pixels` are the screen's own, when known. One that is not Retina has half of those asked for, and shows nothing
    /// more at twice its size.
    public func startDesktop(reconfigure: Bool, displayID: UInt32, encodeWidth: Int, encodeHeight: Int,
                             pixels: (width: Int, height: Int)? = nil, bitrateBps: Int? = nil) async throws {
        let asked = (width: encodeWidth, height: encodeHeight)
        let own = pixels.flatMap { $0.width < asked.width ? $0 : nil } ?? asked
        try await exclusively {
            pairDelivery = nil
            let profile = ladder.profile
            let size = Self.scaled(width: own.width, height: own.height, by: profile.scale)
            pictureBitrate = bitrateBps ?? Self.desktopBitrate(width: own.width, height: own.height)
            power.wakeDisplay()
            _ = await waitForDisplayAwake(displayID)
            // One that has ended, as it can while the Mac locks, takes no new settings: it starts anew.
            if reconfigure, desktopCaptureRunning, let stream = streams.first {
                stream.showsPointer = showsPointer
                stream.fullSize = fullSize(width: own.width, height: own.height)
                do {
                    try await leavingOutCovers {
                        try await reconfigureStream(stream, displayID, size.width, size.height,
                                                    pictureShare, profile.fps, $0)
                    }
                } catch {
                    await privacyExclusionFailed(error)
                    throw error
                }
                desktop = (displayID, own.width, own.height, encodeWidth)
                scrolled = (encodeWidth, (stream.fullSize ?? size).width)
                sound.follow(displayID)
                return
            }
            await stopStreams()
            ladder.resizes = true
            let output = MediaDelivery(pair: false)
            let stream = makeBridge(.primary, output: output, paired: false)
            stream.showsPointer = showsPointer
            stream.fullSize = fullSize(width: own.width, height: own.height)
            // Nothing is running yet: this only sets what the capture starts with.
            try await stream.setScreenCodec(screenCodec)
            delivery = output
            streams = [stream]
            metrics = stream.metrics
            desktop = (displayID, own.width, own.height, encodeWidth)
            scrolled = (encodeWidth, (stream.fullSize ?? size).width)
            do {
                try await leavingOutCovers {
                    try await startStream(stream, displayID, size.width, size.height, pictureShare, profile.fps, $0)
                }
            } catch {
                await stopStreams()
                if error is PrivacyScreenError, privacy.isEnabled {
                    privacy.disable()
                }
                throw error
            }
            sound.follow(displayID)
            startPacer()
        }
    }

    /// Turns the black covers on or off and keeps a running desktop capture excluding them.
    /// Returns the state now in force.
    public func setPrivacyScreen(_ enabled: Bool) async throws -> Bool {
        try await exclusively { try await applyPrivacyScreen(enabled) }
    }

    private func applyPrivacyScreen(_ enabled: Bool) async throws -> Bool {
        if enabled {
            guard !privacy.isEnabled else { return true }
            privacy.enable()
            if desktopCaptureRunning, let stream = streams.first {
                do {
                    try await leavingOutCovers { try await setStreamExclusion(stream, $0) }
                } catch where Self.mayShowCovers(error) && desktopCaptureRunning {
                    privacy.disable()
                    if streamExclusion != [] {
                        try? await setStreamExclusion(stream, [])
                        streamExclusion = []
                    }
                    throw error
                } catch {
                    // The capture is gone: the next one leaves the covers out.
                }
            }
            return true
        }
        privacy.disable()
        if desktopCaptureRunning, let stream = streams.first, streamExclusion != [] {
            try? await setStreamExclusion(stream, [])
            streamExclusion = []
        }
        return false
    }

    private func privacyScreensDidChange() {
        Task { @MainActor [weak self] in
            await self?.refreshPrivacyCovers()
        }
    }

    private func refreshPrivacyCovers() async {
        await exclusively {
            guard privacy.isEnabled, desktopCaptureRunning, let stream = streams.first else { return }
            do {
                try await leavingOutCovers { try await setStreamExclusion(stream, $0) }
            } catch where Self.mayShowCovers(error) && desktopCaptureRunning {
                privacy.disable()
                if streamExclusion != [] {
                    try? await setStreamExclusion(stream, [])
                    streamExclusion = []
                }
                FileHandle.standardError.write(Data("[openuu-bridge] privacy screen turned off: \(error)\n".utf8))
            } catch {
                // The capture is gone: the next one leaves the covers out.
            }
        }
    }

    /// Whether a capture that failed to leave the covers out may now show them. One that has ended,
    /// or lost its display, shows nothing.
    private static func mayShowCovers(_ error: Error) -> Bool {
        switch error {
        case MediaBridgeError.captureStopped, MediaBridgeError.displayNotFound: false
        default: true
        }
    }

    /// Runs one change of the capture that leaves the covers out. Screens can change while
    /// ScreenCaptureKit works, which swaps the covers: missing the old ones is then no failure, and
    /// the change is made again with the new ones.
    private func leavingOutCovers(_ change: @MainActor ([CGWindowID]) async throws -> Void) async throws {
        var retries = 0
        while true {
            let covers = privacy.isEnabled ? privacy.windowIDs : []
            do {
                try await change(covers)
                streamExclusion = covers
                return
            } catch let error as PrivacyScreenError {
                // A change of screens may be announced and not yet handled.
                privacy.screensChanged()
                guard retries < 4, privacy.isEnabled, privacy.windowIDs != covers else { throw error }
                retries += 1
            }
        }
    }

    private func privacyExclusionFailed(_ error: Error) async {
        guard error is PrivacyScreenError, privacy.isEnabled else { return }
        privacy.disable()
        if desktopCaptureRunning, let stream = streams.first, streamExclusion != [] {
            try? await setStreamExclusion(stream, [])
            streamExclusion = []
        }
    }

    public func startWindowPair(displayID: UInt32?, windows specs: [PairWindowSpec]?) async throws {
        try await exclusively {
            try await openWindowPair(displayID: displayID, windows: specs)
        }
    }

    private func openWindowPair(displayID: UInt32?, windows specs: [PairWindowSpec]?) async throws {
        pairDelivery = nil
        await stopStreams()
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
        pairDelivery = output
        streams = MediaDelivery.Track.allCases.map { makeBridge($0, output: output, paired: true) }
        metrics = streams[0].metrics
        pictureBitrate = 4_000_000
        ladder.resizes = false
        do {
            for (bridge, window) in zip(streams, targets) {
                try await bridge.startWindow(window, bitrateBps: pictureShare, fps: ladder.profile.fps)
            }
            let deadline = ContinuousClock.now + .seconds(3)
            while try !output.activateIfReady() {
                guard ContinuousClock.now < deadline else { throw WindowPairError.firstFrameTimeout }
                try await Task.sleep(for: .milliseconds(10))
            }
            pair = requested
            requestKeyframe()
            startPacer()
        } catch {
            await stopStreams()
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
        await exclusively { await stopStreams() }
        await sound.settled()
    }

    private func stopStreams() async {
        pacer?.cancel()
        pacer = nil
        desktop = nil
        sound.follow(nil)
        delivery?.close()
        delivery = nil
        pair = nil
        streamExclusion = []
        let previous = streams
        streams = []
        for bridge in previous { await bridge.stop() }
    }
}
