import CoreVideo
import Foundation
import IOSurface

/// The lossless picture of one session (contract C3). Frames arrive from WebRTC on any thread. Decoding, the turn and
/// the copy of each picture run on one queue, the only one that touches the codec's handle, so the main thread waits
/// for no frame. The main thread takes the newest finished picture and reports back what became of it.
final class ScreenStream: @unchecked Sendable {
    /// A finished picture, and how many video frames the main thread had shown when the picture was made.
    struct Picture: @unchecked Sendable {
        let buffer: CVPixelBuffer
        let videoCount: UInt64
    }

    /// The view that cannot take a picture asks again this soon.
    static let refusedRetry: TimeInterval = 0.08

    /// Main thread only: how many video frames have been shown so far.
    private(set) var videoCount: UInt64 = 0

    private let queue = DispatchQueue(label: "dev.openuu.screen-stream", qos: .userInitiated)
    private let deliver: @MainActor @Sendable (Picture) -> Void
    private let send: @MainActor @Sendable (Data) -> Void
    /// The newest picture made. Pictures that come while the main thread is busy replace it, so none piles up.
    private let waiting = IOSNewestSlot<Picture>()

    // Used on `queue` only.
    private var side: ScreenSide?
    private var pool = ScreenPicturePool()
    private var timer: DispatchSourceTimer?
    private var turnQueued = false
    private var viewLost = false
    private var hasTarget = false
    private var videoCountOnQueue: UInt64 = 0

    private static let sRGBPropertyList = CGColorSpace(name: CGColorSpace.sRGB)?.copyPropertyList()

    /// `deliver` gets the newest picture made, on the main thread; `send` gets each message for the Mac, likewise.
    init?(deliver: @escaping @MainActor @Sendable (Picture) -> Void,
          send: @escaping @MainActor @Sendable (Data) -> Void) {
        guard let side = ScreenSide(now: Self.clock()) else { return nil }
        self.side = side
        self.deliver = deliver
        self.send = send
    }

    /// A frame or a piece of one, as it arrives. Any thread.
    func receive(_ data: Data) {
        queue.async { [self] in
            guard let side, side.message(data) else { return }
            scheduleTurn()
        }
    }

    /// Main thread: a video frame was shown. It is newer than every frame of the stream so far.
    func videoShown() {
        videoCount &+= 1
        queue.async { [self] in
            videoCountOnQueue &+= 1
            side?.videoShown()
        }
    }

    /// Main thread: whether a view of the stream is in a window to show a picture on.
    func setTarget(available: Bool) {
        queue.async { [self] in
            hasTarget = available
            guard available else { return }
            viewLost = true
            scheduleTurn()
        }
    }

    /// Main thread: the view could not take the picture it was given.
    func pictureRefused() {
        queue.async { [self] in
            viewLost = true
            schedule(after: Self.refusedRetry)
        }
    }

    /// Main thread: the session is over. The codec's handle is freed on the queue, after what is already queued.
    func close() {
        queue.async { [self] in
            timer?.cancel()
            timer = nil
            side = nil
            pool = ScreenPicturePool()
            hasTarget = false
        }
    }

    /// Frames that come together are answered with one turn. Those queued behind the first are all in it.
    private func scheduleTurn() {
        guard !turnQueued else { return }
        turnQueued = true
        queue.async { [self] in
            turnQueued = false
            turn()
        }
    }

    private func turn() {
        guard let side else { return }
        let now = Self.clock()
        let action = side.turn(viewLost: viewLost, repairs: true, now: now)
        viewLost = false
        if action.gave, hasTarget {
            if let buffer = copyPicture(of: side) {
                hand(Picture(buffer: buffer, videoCount: videoCountOnQueue))
            } else {
                // The picture counts as given to the codec, so it is given again on the next turn.
                viewLost = true
            }
        }
        if let seq = action.ack { tell(Self.json(["type": "screen_ack", "seq": seq])) }
        if let lost = action.resend {
            tell(Self.json(["type": "screen_resend", "first": lost.first, "last": lost.last]))
        }
        if action.restart { tell(Self.json(["type": "screen_restart"])) }
        schedule(after: side.next(after: now))
    }

    /// The newest picture waits for the main thread. A picture that arrives while one is due replaces it.
    private func hand(_ picture: Picture) {
        guard waiting.leave(picture) else { return }
        Task { @MainActor [self] in
            guard let picture = waiting.take() else { return }
            deliver(picture)
        }
    }

    private func tell(_ message: Data) {
        Task { @MainActor [self] in send(message) }
    }

    /// The picture as a BGRA pixel buffer of its own, so the layer that shows it and the next picture do not share it.
    private func copyPicture(of side: ScreenSide) -> CVPixelBuffer? {
        guard let picture = side.picture(),
              let buffer = pool.buffer(width: picture.width, height: picture.height) else { return nil }
        CVPixelBufferLockBaseAddress(buffer, [])
        defer { CVPixelBufferUnlockBaseAddress(buffer, []) }
        guard let base = CVPixelBufferGetBaseAddress(buffer) else { return nil }
        let stride = CVPixelBufferGetBytesPerRow(buffer)
        for row in 0..<picture.height {
            memcpy(base + row * stride, UnsafeRawPointer(picture.words + row * picture.width), picture.width * 4)
        }
        if let surface = CVPixelBufferGetIOSurface(buffer)?.takeUnretainedValue(),
           let space = Self.sRGBPropertyList {
            IOSurfaceSetValue(surface, kIOSurfaceColorSpace, space)
        }
        return buffer
    }

    private func schedule(after delay: TimeInterval?) {
        timer?.cancel()
        timer = nil
        guard let delay else { return }
        let source = DispatchSource.makeTimerSource(queue: queue)
        source.setEventHandler { [self] in
            timer?.cancel()
            timer = nil
            turn()
        }
        source.schedule(deadline: .now() + max(0.001, delay))
        source.resume()
        timer = source
    }

    private static func clock() -> Double {
        Double(DispatchTime.now().uptimeNanoseconds) / 1e9
    }

    private static func json(_ payload: [String: Any]) -> Data {
        (try? JSONSerialization.data(withJSONObject: payload, options: [])) ?? Data()
    }
}

/// The session's lossless stream as the WebRTC thread reads it: a frame goes to the stream's queue without a hop
/// through the main thread.
final class ScreenInbox: @unchecked Sendable {
    private let lock = NSLock()
    private var stream: ScreenStream?

    func set(_ stream: ScreenStream?) {
        lock.lock()
        defer { lock.unlock() }
        self.stream = stream
    }

    func receive(_ data: Data) {
        lock.lock()
        let current = stream
        lock.unlock()
        current?.receive(data)
    }
}

/// Pixel buffers for pictures, backed by IOSurfaces and reused once nothing holds them. Used on the stream's queue only.
private struct ScreenPicturePool {
    private var pool: CVPixelBufferPool?
    private var width = 0
    private var height = 0

    mutating func buffer(width: Int, height: Int) -> CVPixelBuffer? {
        if pool == nil || self.width != width || self.height != height {
            let attributes: [CFString: Any] = [
                kCVPixelBufferPixelFormatTypeKey: kCVPixelFormatType_32BGRA,
                kCVPixelBufferWidthKey: width,
                kCVPixelBufferHeightKey: height,
                kCVPixelBufferIOSurfacePropertiesKey: [String: Any](),
            ]
            var made: CVPixelBufferPool?
            guard CVPixelBufferPoolCreate(nil, nil, attributes as CFDictionary, &made) == kCVReturnSuccess else {
                return nil
            }
            (pool, self.width, self.height) = (made, width, height)
        }
        var buffer: CVPixelBuffer?
        guard let pool, CVPixelBufferPoolCreatePixelBuffer(nil, pool, &buffer) == kCVReturnSuccess else { return nil }
        return buffer
    }
}
