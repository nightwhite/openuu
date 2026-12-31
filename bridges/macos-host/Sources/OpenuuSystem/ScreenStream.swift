import COpenuuScreen
@preconcurrency import CoreVideo
import Foundation

/// What the lossless codec made of a picture.
enum ScreenResult: Equatable {
    case unchanged
    /// `complete`: the receiver has the whole picture after this frame.
    case frame(Data, complete: Bool)
    case failed
}

/// The lossless codec for one picture size. Tests put a fake here.
protocol ScreenEncoding: AnyObject {
    var width: Int { get }
    var height: Int { get }
    func ready(at now: Double) -> Bool
    func encode(_ picture: CVPixelBuffer, at now: Double) -> ScreenResult
    /// A frame without a change, or nil before the first frame.
    func heartbeat(at now: Double) -> Data?
    func acknowledged(_ seq: UInt32, at now: Double)
    /// The frames `first` to `last` that the receiver lacks, to send again. Nil when they are no
    /// longer kept.
    func again(first: UInt32, last: UInt32) -> [Data]?
    func refresh()
}

/// `crates/openuu-screen`, linked as a static library. It reads BGRA pictures.
final class ScreenEncoder: ScreenEncoding {
    private let handle: OpaquePointer
    let width: Int
    let height: Int

    init?(width: Int, height: Int) {
        guard width > 0, height > 0,
              let handle = openuu_screen_new(UInt32(width), UInt32(height)) else { return nil }
        self.handle = handle
        self.width = width
        self.height = height
    }

    deinit { openuu_screen_free(handle) }

    func ready(at now: Double) -> Bool { openuu_screen_ready(handle, now) }

    func encode(_ picture: CVPixelBuffer, at now: Double) -> ScreenResult {
        guard CVPixelBufferGetWidth(picture) == width, CVPixelBufferGetHeight(picture) == height,
              CVPixelBufferLockBaseAddress(picture, .readOnly) == kCVReturnSuccess else { return .failed }
        defer { CVPixelBufferUnlockBaseAddress(picture, .readOnly) }
        guard let base = CVPixelBufferGetBaseAddress(picture) else { return .failed }
        var out: UnsafePointer<UInt8>?
        var count = 0
        let code = openuu_screen_encode(handle, base.assumingMemoryBound(to: UInt8.self),
                                        CVPixelBufferGetBytesPerRow(picture), now, &out, &count)
        if code == OPENUU_SCREEN_UNCHANGED { return .unchanged }
        guard code == OPENUU_SCREEN_PARTIAL || code == OPENUU_SCREEN_COMPLETE, let out else { return .failed }
        return .frame(Data(bytes: out, count: count), complete: code == OPENUU_SCREEN_COMPLETE)
    }

    func heartbeat(at now: Double) -> Data? {
        var out: UnsafePointer<UInt8>?
        var count = 0
        let code = openuu_screen_heartbeat(handle, now, &out, &count)
        guard code == OPENUU_SCREEN_PARTIAL || code == OPENUU_SCREEN_COMPLETE, let out else { return nil }
        return Data(bytes: out, count: count)
    }

    func acknowledged(_ seq: UInt32, at now: Double) { openuu_screen_acked(handle, seq, now) }

    func again(first: UInt32, last: UInt32) -> [Data]? {
        var frames: [Data] = []
        while true {
            var out: UnsafePointer<UInt8>?
            var count = 0
            let code = openuu_screen_again(handle, first, last, frames.count, &out, &count)
            if code == OPENUU_SCREEN_UNCHANGED { return frames }
            guard code == OPENUU_SCREEN_PARTIAL, let out else { return nil }
            frames.append(Data(bytes: out, count: count))
        }
    }

    func refresh() { openuu_screen_reset(handle) }
}

/// Sends the pictures of a desktop capture through the lossless codec. They are the only picture the
/// receiver gets: video carries one only once the codec has failed. A change too large for one frame
/// goes in several steps, and until the last of them the receiver shows the whole picture before it.
/// A step is made only when the link has room, and a picture is begun only when it is the newest, so
/// that no old ones queue up. While the screen moves, one that was begun is sent to its end: begun
/// anew with every picture of a film, none would be whole before the film ends, and until then the
/// receiver's picture would stand still. Used on the capture queue only.
final class ScreenStream {
    /// Frames without a change go out this long after a frame, twice as long after that and twice
    /// again, so that a lost last frame soon shows as a gap.
    static let firstBeat = 0.1
    static let quickBeats = 3
    /// And then this often, so that an idle screen is told apart from a dead path.
    static let beat = 2.0
    /// The screen moves while the newest picture is no older than this.
    static let moving = 0.05
    /// It may move more slowly, as long as this from one picture to the next, once the receiver has
    /// waited so long for a whole one.
    static let movingSlowly = 0.25
    static let longWait = 0.3

    private let makeEncoder: (Int, Int) -> ScreenEncoding?
    private let send: (Data) -> Void
    private var encoder: ScreenEncoding?
    private var latest: CVPixelBuffer?
    /// The stream has yet to take the latest picture, or the rest of it.
    private var pending = false
    /// The picture of the last step, until it is whole.
    private var begun: CVPixelBuffer?
    /// When the latest picture came. Nil until the tick after it.
    private var cameAt: Double?
    /// Since when the receiver lacks something of the latest picture.
    private var lacksSince: Double?
    /// The receiver has a whole lossless picture to show, the latest or one before it.
    private(set) var showsLossless = false
    /// The last frame said that more of its picture was to come.
    private var unfinished = false
    private var sentAt = 0.0
    private var beats = 0
    /// The codec failed; only video is used from then on.
    private(set) var failed = false

    init(makeEncoder: @escaping (Int, Int) -> ScreenEncoding? = { ScreenEncoder(width: $0, height: $1) },
         send: @escaping (Data) -> Void) {
        self.makeEncoder = makeEncoder
        self.send = send
    }

    /// Makes the codec for the capture's size now, so that the first picture does not wait for it.
    func prepare(width: Int, height: Int) {
        _ = encoder(width: width, height: height)
    }

    /// A new picture, which `tick` sends. Whether the video encoder should send it instead: once the
    /// codec has failed, and while a capture that was video still gives pictures of its own, before it
    /// changes to BGRA.
    func picture(_ image: CVPixelBuffer) -> Bool {
        guard !failed, CVPixelBufferGetPixelFormatType(image) == kCVPixelFormatType_32BGRA else {
            // Newer than the last picture, which must not follow it into video.
            forget()
            return true
        }
        latest = image
        pending = true
        cameAt = nil
        return false
    }

    /// Sends the next step of the latest picture, or keeps the stream alive. Returns a picture only
    /// after the codec failed, and only once: the last one it was given, for video to go on from.
    func tick(now: Double) -> CVPixelBuffer? {
        guard !failed else {
            defer { latest = nil }
            return latest
        }
        if pending {
            cameAt = cameAt ?? now
            lacksSince = lacksSince ?? now
        }
        // While a step waits for room, a lost frame before it would not show without a beat.
        if pending, step(now) != .waiting { return nil }
        if showsLossless { beat(now) }
        return nil
    }

    private func beat(_ now: Double) {
        let wait = beats < Self.quickBeats ? Self.firstBeat * Double(1 << beats) : Self.beat
        guard now - sentAt >= wait, let frame = encoder?.heartbeat(at: now) else { return }
        emit(frame, now)
        beats += 1
    }

    func acknowledged(_ seq: UInt32, now: Double) { encoder?.acknowledged(seq, at: now) }

    /// The receiver lacks the frames `first` to `last`. They go again, or the stream starts over
    /// when they are no longer kept.
    func resend(first: UInt32, last: UInt32) {
        guard let encoder else { return }
        guard let frames = encoder.again(first: first, last: last) else { return refresh() }
        frames.forEach(send)
    }

    /// The receiver can make nothing of the stream: it starts over, with the whole latest picture.
    func refresh() {
        encoder?.refresh()
        showsLossless = false
        begun = nil
        pending = latest != nil
    }

    /// The retained picture is of an earlier size or filter and is never sent again.
    func forget() {
        latest = nil
        begun = nil
        pending = false
        lacksSince = nil
    }

    /// `waiting`: the link is busy.
    private enum Step { case complete, partial, unchanged, waiting, failed }

    /// The picture to go on with: the one that was begun while the screen moves, and otherwise the
    /// latest.
    private func next(_ latest: CVPixelBuffer, _ now: Double) -> CVPixelBuffer {
        guard let begun, let cameAt, let lacksSince else { return latest }
        let rests = now - cameAt
        let moves = rests < Self.moving || (rests < Self.movingSlowly && now - lacksSince > Self.longWait)
        return moves ? begun : latest
    }

    /// The receiver has all of `picture`.
    private func isWhole(_ picture: CVPixelBuffer, _ now: Double) {
        begun = nil
        pending = picture !== latest
        lacksSince = pending ? now : nil
    }

    /// Sends one frame of what the receiver lacks of a picture, if the link has room.
    private func step(_ now: Double) -> Step {
        guard let latest else { return .failed }
        // The encoder of another size knows nothing of the picture that was begun.
        let known = encoder
        guard let encoder = encoder(for: latest) else { return .failed }
        if encoder !== known { begun = nil }
        guard encoder.ready(at: now) else { return .waiting }
        let picture = next(latest, now)
        switch encoder.encode(picture, at: now) {
        case .unchanged:
            isWhole(picture, now)
            // The picture has returned to what the receiver has by now, which it does not show until
            // a frame says that it is whole.
            if unfinished || !showsLossless, let frame = encoder.heartbeat(at: now) {
                emit(frame, now)
                unfinished = false
                showsLossless = true
            }
            return .unchanged
        case let .frame(data, complete):
            beats = 0
            unfinished = !complete
            emit(data, now)
            if complete {
                showsLossless = true
                isWhole(picture, now)
            } else {
                begun = picture
            }
            return complete ? .complete : .partial
        case .failed:
            failed = true
            begun = nil
            return .failed
        }
    }

    /// The encoder for the picture's size. A new one starts a new stream, of which the receiver has
    /// nothing yet.
    private func encoder(for image: CVPixelBuffer) -> ScreenEncoding? {
        encoder(width: CVPixelBufferGetWidth(image), height: CVPixelBufferGetHeight(image))
    }

    private func encoder(width: Int, height: Int) -> ScreenEncoding? {
        if let encoder, (encoder.width, encoder.height) == (width, height) { return encoder }
        encoder = makeEncoder(width, height)
        showsLossless = false
        if encoder == nil { failed = true }
        return encoder
    }

    private func emit(_ data: Data, _ now: Double) {
        sentAt = now
        send(data)
    }
}
