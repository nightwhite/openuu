import AppKit
import ScreenCaptureKit
import os

/// One capture of sound. Tests put a fake in its place: they do not record the Mac.
protocol SoundStream: AnyObject, Sendable {
    /// Begins to listen, or goes on, beside this display and to all but these processes. Returns
    /// those of them that macOS knew, and so left out.
    func listen(beside displayID: CGDirectDisplayID, without processes: Set<pid_t>) async throws -> Set<pid_t>
    func end() async
}

/// Captures what this Mac plays, except what OpenUU plays on it: the sound of a Mac controlled from
/// here. While that Mac controls this one too, it would go round and grow without end.
///
/// macOS leaves out the sound of whole processes, and their windows with it. So sound has a stream of
/// its own, and the picture keeps showing OpenUU's windows.
@MainActor
public final class SoundCapture {
    typealias Open = @MainActor (_ onSound: @escaping @Sendable (Data, Int64) -> Void,
                                 _ onEnd: @escaping @Sendable (Error) -> Void) -> any SoundStream

    /// How long to wait before macOS is asked for the same again, which takes it about 100 ms.
    static let pause = Duration.seconds(5)
    private let now: @MainActor () -> ContinuousClock.Instant
    private let copies: @MainActor () -> Set<pid_t>
    private let open: Open
    private let onSound: @Sendable (Data, Int64) -> Void
    private let sends = OSAllocatedUnfairLock(initialState: false)
    /// The display of the desktop that is shown, if one is.
    private var wanted: CGDirectDisplayID?
    private var running: (stream: any SoundStream, displayID: CGDirectDisplayID, unheard: Set<pid_t>)?
    private var opened = 0
    /// The stream that is open or being opened. One that ended by itself is so no longer.
    private var live: Int?
    private var settling: Task<Void, Never>?
    var changing: Bool { settling != nil }
    private var nextLook = ContinuousClock.now
    /// The copies of OpenUU that macOS was last asked to leave out.
    private var asked: Set<pid_t> = []
    /// The copies of OpenUU that the running stream leaves out.
    var unheard: Set<pid_t> { running?.unheard ?? [] }

    init(now: @escaping @MainActor () -> ContinuousClock.Instant = { .now },
         copies: @escaping @MainActor () -> Set<pid_t> = SoundCapture.runningCopies,
         open: @escaping Open,
         onSound: @escaping @Sendable (Data, Int64) -> Void) {
        (self.now, self.copies, self.open, self.onSound) = (now, copies, open, onSound)
    }

    /// `onSound` gets Opus packets of 20 ms with their time of capture in microseconds.
    public convenience init(onSound: @escaping @Sendable (Data, Int64) -> Void) {
        self.init(open: { SystemSound(onSound: $0, onEnd: $1) }, onSound: onSound)
    }

    /// The desktop is shown from this display, or no longer.
    func follow(_ displayID: CGDirectDisplayID?) {
        wanted = displayID
        sends.withLock { $0 = displayID != nil }
        settle()
    }

    /// Called every second while the desktop is shown. A copy of OpenUU opened meanwhile is left out at
    /// once, and what did not work is tried again after the pause.
    func check() {
        if wanted != nil, now() >= nextLook || !copies().isSubset(of: asked) { settle() }
    }

    /// Waits until the capture is as it was last asked for.
    func settled() async { await settling?.value }

    /// By the name of the program: a remote app kept as an app of its own has another bundle, and
    /// OpenUU's background programs play nothing.
    static func runningCopies() -> Set<pid_t> {
        Set(NSWorkspace.shared.runningApplications
            .filter { $0.executableURL?.lastPathComponent == "openuu" }.map(\.processIdentifier))
    }

    private func settle() {
        guard settling == nil else { return }
        settling = Task {
            while await step() {}
            settling = nil
        }
    }

    /// Makes one change. True when there may be more to do at once.
    private func step() async -> Bool {
        guard let displayID = wanted else {
            guard let old = running?.stream else { return false }
            (running, live) = (nil, nil)
            await old.end()
            return true
        }
        let copies = copies()
        if let running, running.displayID == displayID, copies.isSubset(of: running.unheard) { return false }
        (nextLook, asked) = (now() + Self.pause, copies)
        let stream = running?.stream ?? openStream()
        do {
            let unheard = try await stream.listen(beside: displayID, without: copies)
            running = live == nil ? nil : (stream, displayID, unheard)
        } catch {
            FileHandle.standardError.write(Data("[openuu-bridge] sound: \(error)\n".utf8))
            (running, live) = (nil, nil)
            await stream.end()
        }
        return wanted != displayID
    }

    private func openStream() -> any SoundStream {
        opened += 1
        live = opened
        return open({ [sends, onSound] data, ptsUs in
            // Not under the lock: the receiver can take its time.
            if sends.withLock({ $0 }) { onSound(data, ptsUs) }
        }, { [weak self, opened] error in
            Task { @MainActor in self?.ended(opened, error) }
        })
    }

    private func ended(_ number: Int, _ error: Error) {
        guard live == number else { return }
        (running, live) = (nil, nil)
        // The desktop is still shown: only the person can mean its sound to end.
        if (error as? SCStreamError)?.code == .userStopped { wanted = nil }
    }
}

/// The Mac's sound from ScreenCaptureKit, compressed.
private final class SystemSound: NSObject, SoundStream, SCStreamOutput, SCStreamDelegate, @unchecked Sendable {
    private let queue = DispatchQueue(label: "dev.openuu.capture.sound", qos: .userInteractive)
    private let encoder = OpusEncoder()
    private let onSound: @Sendable (Data, Int64) -> Void
    private let onEnd: @Sendable (Error) -> Void
    private var stream: SCStream?

    init(onSound: @escaping @Sendable (Data, Int64) -> Void, onEnd: @escaping @Sendable (Error) -> Void) {
        (self.onSound, self.onEnd) = (onSound, onEnd)
    }

    func listen(beside displayID: CGDirectDisplayID, without processes: Set<pid_t>) async throws -> Set<pid_t> {
        let content = try await SCShareableContent.excludingDesktopWindows(false, onScreenWindowsOnly: false)
        guard let display = content.displays.first(where: { $0.displayID == displayID }) else {
            throw MediaBridgeError.displayNotFound(displayID)
        }
        let unheard = content.applications.filter { processes.contains($0.processID) }
        let filter = SCContentFilter(display: display, excludingApplications: unheard, exceptingWindows: [])
        if let stream {
            try await stream.updateContentFilter(filter)
        } else {
            let next = SCStream(filter: filter, configuration: Self.configuration(), delegate: self)
            // macOS logs an error for every picture that nobody takes.
            try next.addStreamOutput(self, type: .screen, sampleHandlerQueue: queue)
            try next.addStreamOutput(self, type: .audio, sampleHandlerQueue: queue)
            stream = next
            try await next.startCapture()
        }
        return Set(unheard.map(\.processID))
    }

    /// Sound, and as little of the picture as a stream can have.
    private static func configuration() -> SCStreamConfiguration {
        let config = SCStreamConfiguration()
        config.width = 2
        config.height = 2
        config.minimumFrameInterval = CMTime(value: 1, timescale: 1)
        config.showsCursor = false
        config.capturesAudio = true
        config.sampleRate = 48_000
        config.channelCount = 2
        return config
    }

    func end() async {
        try? await stream?.stopCapture()
    }

    func stream(_ stream: SCStream, didOutputSampleBuffer sample: CMSampleBuffer, of type: SCStreamOutputType) {
        guard type == .audio else { return }
        for packet in encoder.encode(sample) { onSound(packet.data, packet.ptsUs) }
    }

    func stream(_ stream: SCStream, didStopWithError error: Error) {
        onEnd(error)
    }
}
