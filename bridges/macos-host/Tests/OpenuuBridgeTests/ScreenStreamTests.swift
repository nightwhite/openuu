import CoreVideo
import Foundation
import os
import Testing
@testable import OpenuuSystem

private final class FakeEncoder: ScreenEncoding {
    let width: Int
    let height: Int
    var room = true
    var next: [ScreenResult] = []
    /// What every picture makes once `next` is used up.
    var otherwise = ScreenResult.frame(Data([9]), complete: true)
    /// How many steps a picture takes then. Another one starts from nothing.
    var steps = 1
    private var made = 0
    /// The frames still kept to send again, or nil when they are gone.
    var kept: [Data]? = []
    /// The pictures it was given to encode, and those that became whole.
    private(set) var pictures: [CVPixelBuffer] = []
    private(set) var whole: [CVPixelBuffer] = []
    /// When it made each frame without a change.
    private(set) var beats: [Double] = []
    private(set) var refreshed = 0
    private(set) var asked: [ClosedRange<UInt32>] = []
    private(set) var acknowledged: [UInt32: Double] = [:]

    init(width: Int = 64, height: Int = 64) {
        self.width = width
        self.height = height
    }

    func ready(at now: Double) -> Bool { room }
    func encode(_ picture: CVPixelBuffer, at now: Double) -> ScreenResult {
        made = pictures.last === picture ? made + 1 : 1
        pictures.append(picture)
        guard next.isEmpty else { return next.removeFirst() }
        guard made >= steps else { return partial }
        made = 0
        whole.append(picture)
        return otherwise
    }
    func heartbeat(at now: Double) -> Data? {
        beats.append(now)
        return Data([0])
    }
    func acknowledged(_ seq: UInt32, at now: Double) { acknowledged[seq] = now }
    func again(first: UInt32, last: UInt32) -> [Data]? {
        asked.append(first...last)
        return kept
    }
    func refresh() { refreshed += 1 }
}

private final class Harness {
    let encoder = FakeEncoder()
    private(set) var sent: [Data] = []
    private(set) var stream: ScreenStream!

    init() {
        stream = ScreenStream(makeEncoder: { [encoder] _, _ in encoder }) { [unowned self] in sent.append($0) }
    }

    /// The receiver has the whole first picture, sent 30 ms after `now`.
    static func lossless(at now: Double = 1) -> Harness {
        let harness = Harness()
        harness.show(buffer(), at: now)
        precondition(harness.stream.showsLossless)
        return harness
    }

    /// A new picture, and the tick after it. Neither leaves anything to video.
    func show(_ picture: CVPixelBuffer, at now: Double) {
        #expect(!stream.picture(picture))
        #expect(stream.tick(now: now + 0.03) == nil)
    }

    /// Ticks from `from` up to `until`. None of them leaves the picture to video.
    func ticks(from: Double, until: Double, every: Double = 0.03) {
        var now = from
        while now < until {
            #expect(stream.tick(now: now) == nil)
            now += every
        }
    }
}

func buffer(_ format: OSType = kCVPixelFormatType_32BGRA, width: Int = 64, height: Int = 64) -> CVPixelBuffer {
    var buffer: CVPixelBuffer?
    CVPixelBufferCreate(nil, width, height, format, nil, &buffer)
    let made = buffer!
    CVPixelBufferLockBaseAddress(made, [])
    if let base = CVPixelBufferGetBaseAddress(made) {
        memset(base, 0, CVPixelBufferGetBytesPerRow(made) * height)
    }
    CVPixelBufferUnlockBaseAddress(made, [])
    return made
}

/// A picture that nothing makes smaller.
private func noise(width: Int, height: Int) -> CVPixelBuffer {
    let made = buffer(width: width, height: height)
    CVPixelBufferLockBaseAddress(made, [])
    arc4random_buf(CVPixelBufferGetBaseAddress(made)!, CVPixelBufferGetBytesPerRow(made) * height)
    CVPixelBufferUnlockBaseAddress(made, [])
    return made
}

private func number(of frame: Data) -> UInt32 {
    frame.subdata(in: 2..<6).withUnsafeBytes { $0.loadUnaligned(as: UInt32.self) }
}

private let partial = ScreenResult.frame(Data([1]), complete: false)

@Test func theFirstPictureGoesLossless() {
    let harness = Harness()
    let first = buffer()
    #expect(!harness.stream.picture(first))
    #expect(!harness.stream.showsLossless)
    #expect(harness.stream.tick(now: 1.03) == nil)
    #expect(harness.encoder.pictures.count == 1 && harness.encoder.pictures.last === first)
    #expect(harness.sent == [Data([9])])
    #expect(harness.stream.showsLossless)
}

@Test func theFirstPictureShowsOnceItsLastStepIsOut() {
    let harness = Harness()
    harness.encoder.next = [partial, partial, .frame(Data([2]), complete: true)]
    harness.show(buffer(), at: 1)
    #expect(!harness.stream.showsLossless)
    #expect(harness.stream.tick(now: 1.06) == nil)
    #expect(!harness.stream.showsLossless)
    #expect(harness.stream.tick(now: 1.09) == nil)
    #expect(harness.stream.showsLossless)
    #expect(harness.sent == [Data([1]), Data([1]), Data([2])])
}

/// The receiver shows the picture before it until the last step, so video has nothing to cover.
@Test func aChangeTooLargeForOneFrameGoesInStepsUntilItIsWhole() {
    let harness = Harness.lossless()
    harness.encoder.next = [partial, .frame(Data([2]), complete: false), .frame(Data([3]), complete: true)]
    let changed = buffer()
    harness.show(changed, at: 2)
    #expect(harness.stream.showsLossless)
    #expect(harness.sent.last == Data([1]))
    #expect(harness.stream.tick(now: 2.06) == nil)
    #expect(harness.stream.showsLossless)
    #expect(harness.sent.last == Data([2]))
    #expect(harness.stream.tick(now: 2.09) == nil)
    #expect(harness.sent.last == Data([3]))
    // Whole: there is nothing left to do.
    #expect(harness.stream.tick(now: 2.12) == nil)
    #expect(harness.sent.count == 4)
    #expect(harness.encoder.pictures.dropFirst().allSatisfy { $0 === changed })
}

/// A film: the next picture is there before this one is whole. Begun anew with each of them, none
/// would ever be, and the receiver's picture would stand still for as long as the film plays.
@Test(arguments: [false, true])
func aFilmIsShownOnePictureAfterTheOther(fromTheStart: Bool) {
    let harness = fromTheStart ? Harness() : .lossless()
    harness.encoder.steps = 3
    let film = (0..<60).map { _ in buffer() }
    let shown = harness.encoder.whole.count
    for (at, picture) in film.enumerated() { harness.show(picture, at: 2 + Double(at) / 30) }
    // Every third step ends a picture, and the next is of the newest by then.
    let whole = harness.encoder.whole.dropFirst(shown).map { picture in film.firstIndex { $0 === picture } }
    #expect(whole == (0..<20).map { $0 * 3 })
    #expect(harness.stream.showsLossless)
}

/// The one that was begun may become whole after the last of them came, which the screen then goes on
/// to show.
@Test func theLastPictureOfAFilmFollowsTheOneThatWasBegun() {
    let harness = Harness.lossless()
    harness.encoder.steps = 3
    let film = (0..<5).map { _ in buffer() }
    for (at, picture) in film.enumerated() { harness.show(picture, at: 2 + Double(at) / 30) }
    harness.ticks(from: 2.19, until: 2.6)
    #expect(harness.encoder.whole.suffix(2).map { picture in film.firstIndex { $0 === picture } } == [3, 4])
}

/// A large picture that changes ten times a second and takes longer than that to send.
@Test func aPictureThatChangesMoreSlowlyThanAFilmIsShownToo() {
    let harness = Harness.lossless()
    harness.encoder.steps = 5
    for tenth in 0..<30 {
        let now = 2 + Double(tenth) / 10
        #expect(!harness.stream.picture(buffer()))
        harness.ticks(from: now, until: now + 0.1)
    }
    #expect(harness.encoder.whole.count > 5)
}

/// Once the screen rests, nobody needs what it showed on the way.
@Test func aScreenAtRestIsSentAsItIsNow() {
    let harness = Harness.lossless()
    harness.encoder.steps = 10
    let (before, now) = (buffer(), buffer())
    harness.show(before, at: 2)
    harness.show(now, at: 2.04)
    harness.ticks(from: 2.1, until: 2.6)
    let steps = harness.encoder.pictures.dropFirst()
    #expect(steps.prefix(2).allSatisfy { $0 === before })
    #expect(steps.dropFirst(3).allSatisfy { $0 === now })
    #expect(harness.encoder.whole.last === now && !harness.encoder.whole.contains { $0 === before })
}

/// Over a slow link a large picture takes seconds. The window that covers it meanwhile does not wait
/// for the end of it.
@Test func aChangeDuringALongPictureDoesNotWaitForItsEnd() {
    let harness = Harness.lossless()
    harness.encoder.steps = 200
    harness.show(buffer(), at: 2)
    harness.ticks(from: 2.06, until: 3)
    let now = buffer()
    harness.show(now, at: 3)
    harness.ticks(from: 3.06, until: 3.3)
    let before = harness.encoder.pictures.count
    harness.ticks(from: 3.3, until: 4)
    #expect(harness.encoder.pictures.dropFirst(before).allSatisfy { $0 === now })
}

/// What was begun is of no use once the stream starts over, nor when the capture has another size or
/// filter.
@Test func aPictureThatWasBegunIsNotGoneOnWithInAnotherStream() {
    for end in [{ $0.forget() }, { $0.refresh() }] as [(ScreenStream) -> Void] {
        let harness = Harness.lossless()
        harness.encoder.steps = 10
        harness.show(buffer(), at: 2)
        end(harness.stream)
        let now = buffer()
        harness.show(now, at: 2.04)
        #expect(harness.encoder.pictures.last === now)
    }
    var encoders: [FakeEncoder] = []
    let stream = ScreenStream(makeEncoder: { width, height in
        let encoder = FakeEncoder(width: width, height: height)
        encoder.steps = 10
        encoders.append(encoder)
        return encoder
    }) { _ in }
    for (at, side) in [64, 32].enumerated() {
        let picture = buffer(width: side, height: side)
        #expect(!stream.picture(picture))
        #expect(stream.tick(now: 1 + Double(at) / 100) == nil)
        #expect(encoders.count == at + 1 && encoders.last?.pictures.last === picture)
    }
}

/// A film: each picture is replaced before it is whole. However many bytes that takes, video still
/// carries none of them.
@Test func aPictureThatKeepsChangingNeverGoesAsVideo() {
    let harness = Harness.lossless()
    harness.encoder.otherwise = .frame(Data(count: 30_000), complete: false)
    for step in 0..<900 { harness.show(buffer(), at: 2 + Double(step) / 30) }
    #expect(harness.encoder.pictures.count == 901)
    #expect(harness.sent.count == 901)
    #expect(harness.stream.showsLossless)
}

@Test func aBusyLinkTakesTheNewestPictureOnceItHasRoom() {
    let harness = Harness.lossless()
    harness.encoder.room = false
    harness.show(buffer(), at: 2)
    let newest = buffer()
    harness.show(newest, at: 2.04)
    #expect(harness.encoder.pictures.count == 1)
    harness.encoder.room = true
    #expect(harness.stream.tick(now: 2.1) == nil)
    #expect(harness.encoder.pictures.count == 2 && harness.encoder.pictures.last === newest)
    #expect(harness.stream.tick(now: 2.13) == nil)
    #expect(harness.encoder.pictures.count == 2)
}

@Test func aPictureThatIsTheSameSendsNothing() {
    let harness = Harness.lossless()
    harness.encoder.next = [.unchanged]
    harness.show(buffer(), at: 1.04)
    #expect(harness.encoder.pictures.count == 2)
    #expect(harness.stream.tick(now: 1.1) == nil)
    #expect(harness.encoder.pictures.count == 2)
    #expect(harness.sent.count == 1)
}

/// Before its last step a picture can return to what the receiver has by then. The step before
/// said that more was to come, and until it hears otherwise the receiver shows an older picture.
@Test(arguments: [false, true])
func aPictureThatReturnsToWhatTheReceiverHasIsWholeAtOnce(first: Bool) {
    let harness = first ? Harness() : .lossless()
    harness.encoder.next = [partial]
    harness.show(buffer(), at: 2)
    // The frames without a change that go out during a long wait come ever more slowly.
    harness.encoder.room = false
    harness.ticks(from: 2.06, until: 4)
    let before = harness.sent.count
    harness.encoder.room = true
    harness.encoder.next = [.unchanged, .unchanged]
    #expect(harness.stream.tick(now: 4) == nil)
    #expect(harness.sent.count == before + 1 && harness.sent.last == Data([0]))
    #expect(harness.stream.showsLossless)
    // Said once, also when the same picture is captured again.
    harness.show(buffer(), at: 4.01)
    #expect(harness.encoder.pictures.count == (first ? 3 : 4))
    #expect(harness.sent.count == before + 1)
}

/// One frame lost with the frame without a change that follows it would otherwise show as a gap
/// only two seconds later.
@Test func framesWithoutAChangeFollowAFrameCloselyAndThenComeSlowly() {
    let harness = Harness.lossless(at: 10)
    harness.ticks(from: 10.04, until: 15, every: 0.01)
    let beats = harness.encoder.beats
    let waits = zip([10.03] + beats, beats).map { $1 - $0 }
    #expect(waits.count == 5)
    for (wait, due) in zip(waits, [0.1, 0.2, 0.4, 2, 2]) {
        #expect(wait > due - 0.001 && wait < due + 0.011)
    }
    #expect(harness.sent == [Data([9])] + Array(repeating: Data([0]), count: 5))
    // The next frame is followed as closely.
    harness.show(buffer(), at: 15)
    harness.ticks(from: 15.04, until: 15.2, every: 0.01)
    #expect(harness.encoder.beats.count == 6)
}

@Test func noFrameWithoutAChangeComesBeforeTheFirstWholePicture() {
    let harness = Harness()
    harness.ticks(from: 1, until: 2)
    harness.encoder.next = [partial]
    harness.show(buffer(), at: 2)
    harness.encoder.room = false
    harness.ticks(from: 2.06, until: 6)
    #expect(harness.encoder.beats.isEmpty)
    #expect(harness.sent == [Data([1])])
}

/// A frame that waits for room says nothing meanwhile. If the frame before it was lost, the
/// receiver would learn of it only when the wait is given up, seconds later.
@Test func aPictureThatWaitsForRoomStillSaysTheStreamIsAlive() {
    let harness = Harness.lossless()
    harness.encoder.room = false
    #expect(!harness.stream.picture(buffer()))
    #expect(harness.stream.tick(now: 1.5) == nil)
    #expect(harness.encoder.beats.count == 1)
    #expect(harness.encoder.pictures.count == 1)
}

/// The receiver asks for a stream anew when it can make nothing of this one. A screen at rest sends
/// no new picture, so the last one goes again.
@Test func aStreamThatStartsOverSendsThePictureAgain() {
    let harness = Harness()
    let shown = buffer()
    harness.show(shown, at: 1)
    harness.stream.refresh()
    #expect(harness.encoder.refreshed == 1)
    #expect(!harness.stream.showsLossless)
    harness.encoder.next = [partial]
    #expect(harness.stream.tick(now: 1.06) == nil)
    #expect(!harness.stream.showsLossless)
    #expect(harness.stream.tick(now: 1.09) == nil)
    #expect(harness.stream.showsLossless)
    #expect(harness.encoder.pictures.count == 3)
    #expect(harness.encoder.pictures.allSatisfy { $0 === shown })
}

/// The stream itself goes on, and waits for the next picture.
@Test func aForgottenPictureIsNotSentAgain() {
    let harness = Harness.lossless()
    harness.encoder.room = false
    harness.show(buffer(), at: 2)
    harness.stream.forget()
    harness.encoder.room = true
    let beats = harness.encoder.beats.count
    harness.ticks(from: 2.06, until: 2.5)
    #expect(harness.encoder.beats.count > beats)
    harness.stream.refresh()
    #expect(harness.stream.tick(now: 2.5) == nil)
    #expect(harness.encoder.pictures.count == 1)
    let next = buffer()
    harness.show(next, at: 2.6)
    #expect(harness.encoder.pictures.count == 2 && harness.encoder.pictures.last === next)
    #expect(harness.stream.showsLossless)
}

@Test func aNewPictureSizeMakesANewEncoder() {
    var encoders: [FakeEncoder] = []
    let stream = ScreenStream(makeEncoder: { width, height in
        let encoder = FakeEncoder(width: width, height: height)
        // Its first picture takes two steps.
        encoder.next = [partial]
        encoders.append(encoder)
        return encoder
    }) { _ in }
    for (step, size) in [(64, 64), (64, 64), (32, 48)].enumerated() {
        let now = 1 + Double(step)
        #expect(!stream.picture(buffer(width: size.0, height: size.1)))
        #expect(stream.tick(now: now + 0.03) == nil)
        // What the receiver has of the size before is of no use to the new encoder.
        #expect(stream.showsLossless == (step == 1))
        #expect(stream.tick(now: now + 0.06) == nil)
        #expect(stream.showsLossless)
    }
    #expect(encoders.map(\.width) == [64, 32] && encoders.map(\.height) == [64, 48])
    #expect(encoders.map(\.pictures.count) == [3, 2])
}

@Test func lostFramesGoAgainAndTheStreamGoesOn() {
    let harness = Harness.lossless()
    harness.encoder.kept = [Data([7]), Data([8])]
    harness.stream.resend(first: 5, last: 6)
    #expect(harness.encoder.asked == [5...6])
    #expect(harness.sent.suffix(2) == [Data([7]), Data([8])])
    #expect(harness.encoder.refreshed == 0)
    #expect(harness.stream.showsLossless)
}

@Test func framesThatAreNoLongerKeptStartTheStreamOver() {
    let harness = Harness.lossless()
    harness.encoder.kept = nil
    harness.stream.resend(first: 5, last: 6)
    #expect(harness.encoder.refreshed == 1)
    #expect(!harness.stream.showsLossless)
    #expect(harness.stream.tick(now: 2) == nil)
    #expect(harness.encoder.pictures.count == 2)
    #expect(harness.stream.showsLossless)
}

@Test func whatTheReceiverHasReachesTheEncoder() {
    let harness = Harness.lossless()
    harness.stream.acknowledged(5, now: 2)
    #expect(harness.encoder.acknowledged == [5: 2])
}

@Test func aCodecThatFailsLeavesThePictureToVideo() {
    let harness = Harness.lossless()
    harness.encoder.next = [.failed]
    let last = buffer()
    harness.show(last, at: 2)
    #expect(harness.stream.failed)
    // Video goes on from the last picture, and is given each later one as it comes.
    #expect(harness.stream.tick(now: 2.06) === last)
    #expect(harness.stream.tick(now: 2.09) == nil)
    #expect(harness.stream.picture(buffer()))
    #expect(harness.stream.tick(now: 3.03) == nil)
    #expect(harness.encoder.pictures.count == 2)
}

/// A newer picture can go as video before the tick that hands over the last one. Encoded after it,
/// the last one would cover the newer, for good on a screen that then rests.
@Test func theLastPictureDoesNotCoverNewerVideo() {
    let harness = Harness.lossless()
    harness.encoder.next = [.failed]
    harness.show(buffer(), at: 2)
    #expect(harness.stream.picture(buffer()))
    #expect(harness.stream.tick(now: 2.06) == nil)
}

@Test func aSizeTheCodecCannotTakeGoesAsVideo() {
    let stream = ScreenStream(makeEncoder: { _, _ in nil }) { _ in }
    let picture = buffer()
    #expect(!stream.picture(picture))
    #expect(stream.tick(now: 1.03) == nil)
    #expect(stream.failed)
    #expect(stream.tick(now: 1.06) === picture)
    #expect(stream.picture(buffer()))
}

/// A capture that was video gives a few more of its pictures before it changes to BGRA. The codec
/// cannot read them, and on a screen that then rests one of them may be the newest for long.
@Test func picturesTheCodecCannotReadGoAsVideo() {
    let harness = Harness()
    #expect(harness.stream.picture(buffer(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange)))
    #expect(harness.stream.tick(now: 1.03) == nil)
    #expect(harness.encoder.pictures.isEmpty && harness.sent.isEmpty)
    #expect(!harness.stream.failed)
    harness.show(buffer(), at: 1.1)
    #expect(harness.stream.showsLossless)
}

/// Untagged, the video encoder takes a captured picture's values for video's own, and the receiver
/// shows mid greys eleven levels lighter than the lossless picture beside it.
@Test func aCapturedPictureSaysThatItIsSRGB() throws {
    let picture = buffer()
    MediaBridge.tagCaptured(picture)
    let space = try #require(CVBufferCopyAttachment(picture, kCVImageBufferCGColorSpaceKey, nil))
    #expect(CFEqual(space, CGColorSpace(name: CGColorSpace.sRGB)))
    // Video-range pictures already say what they hold.
    let video = buffer(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange)
    MediaBridge.tagCaptured(video)
    #expect(CVBufferCopyAttachment(video, kCVImageBufferCGColorSpaceKey, nil) == nil)
}

@Test func theLinkedCodecEncodesACapturedPicture() throws {
    let encoder = try #require(ScreenEncoder(width: 320, height: 200))
    let picture = buffer(width: 320, height: 200)
    guard case let .frame(first, complete) = encoder.encode(picture, at: 0) else {
        Issue.record("no first frame")
        return
    }
    #expect(complete)
    #expect(first.count > 10 && first[0] == 1 && first[1] & 1 == 1)
    #expect(encoder.encode(picture, at: 0.1) == .unchanged)
    CVPixelBufferLockBaseAddress(picture, [])
    CVPixelBufferGetBaseAddress(picture)!.assumingMemoryBound(to: UInt32.self)[5000] = 0xFFFF_FFFF
    CVPixelBufferUnlockBaseAddress(picture, [])
    guard case let .frame(second, _) = encoder.encode(picture, at: 0.2) else {
        Issue.record("no second frame")
        return
    }
    #expect(second[1] & 1 == 0 && second.count < 64)
    #expect(encoder.heartbeat(at: 0.3) != nil)

    // A frame the receiver lacks is given again, until it says that it has it.
    let seq = number(of: second)
    #expect(encoder.again(first: seq, last: seq) == [second])
    encoder.acknowledged(seq, at: 0.4)
    #expect(encoder.again(first: seq, last: seq) == [])
    encoder.refresh()
    #expect(encoder.again(first: seq &+ 1, last: seq &+ 1) == nil)
}

/// The codec sends a picture that the link does not take at once in several frames, as the receiver
/// answers. Only the last of them says that the picture is whole.
@Test func theLinkedCodecSendsALargePictureInSteps() throws {
    var sent: [Data] = []
    let stream = ScreenStream { sent.append($0) }
    #expect(!stream.picture(noise(width: 512, height: 512)))
    var now = 0.0
    while !stream.showsLossless, now < 60 {
        now += 0.1
        #expect(stream.tick(now: now) == nil)
        if let last = sent.last { stream.acknowledged(number(of: last), now: now + 0.05) }
    }
    try #require(stream.showsLossless && sent.count > 1)
    // Whether each frame starts the stream, and whether it completes the picture.
    #expect(sent.map { $0[1] & 1 != 0 } == [true] + Array(repeating: false, count: sent.count - 1))
    #expect(sent.map { $0[1] & 2 != 0 } == Array(repeating: false, count: sent.count - 1) + [true])
    stream.refresh()
    #expect(stream.tick(now: now + 0.1) == nil)
    #expect(sent.last![1] & 1 == 1)
}

/// The lossless stream shows the desktop as it is, so the capture keeps its size. The video that
/// would stand in for it still gives way on a short link: at full size it would show a few pictures
/// a second there.
@Test @MainActor func withTheLosslessStreamOnlyTheVideoShrinks() async throws {
    let session = MediaSession(
        displays: VirtualDisplayManager(helperURL: URL(fileURLWithPath: "/unused")),
        windows: AXWindowManager(), injector: InputInjector { _ in },
        power: PowerAssertions(create: { _ in nil }, release: { _ in }, declareUserActivity: { $0 }),
        sound: noSound(), onVideoFrame: { _, _, _ in }, onError: { _ in })
    session.waitForDisplayAwake = { _ in true }
    session.captureRunningForTests = true
    // What changed, the video's size after it, and the size of the pictures captured.
    var changes: [String] = []
    var captured: (width: Int, height: Int)?
    var video: (width: Int, height: Int)?
    let note: @MainActor (String) -> Void = { change in
        changes.append("\(change) \(video!.width)x\(video!.height) of \(captured!.width)x\(captured!.height)")
    }
    let capture: @MainActor (String, MediaBridge, Int, Int) -> Void = { change, bridge, width, height in
        video = (width, height)
        captured = bridge.fullSize ?? (width, height)
        note(change)
    }
    session.startStream = { bridge, _, width, height, _, _, _ in capture("start", bridge, width, height) }
    session.reconfigureStream = { bridge, _, width, height, _, _, _ in capture("capture", bridge, width, height) }
    session.resizeStreamVideo = { _, width, height, _ in
        video = (width, height)
        note("video")
    }
    session.streamSizes = { _ in (captured, video) }
    func settled(_ count: Int) async throws {
        for _ in 0..<400 where changes.count < count { try await Task.sleep(for: .milliseconds(5)) }
    }
    /// A touch controller measures its scrolling by the picture it is shown.
    func scrolls(_ scale: Double) async throws {
        for _ in 0..<400 where session.scrollScale != scale { try await Task.sleep(for: .milliseconds(5)) }
        #expect(session.scrollScale == scale)
    }

    try await session.startDesktop(reconfigure: false, displayID: 1, encodeWidth: 3024,
                                   encodeHeight: 1964, bitrateBps: 8_000_000)
    // The capture is of the size the lossless stream shows: nothing changes when it begins.
    session.setScreenCodec(true)
    // The link falls to a megabit: half the size fits it.
    session.setBitrate(8_000_000)
    session.setBitrate(1_000_000)
    try await settled(2)
    #expect(changes == ["start 3024x1964 of 3024x1964", "video 1512x982 of 3024x1964"])
    try await scrolls(1)
    // A controller that takes video only gets the capture at the video's size again.
    session.setScreenCodec(false)
    try await settled(3)
    #expect(changes.last == "capture 1512x982 of 1512x982")
    #expect(changes.count == 3)
    try await scrolls(2)
    await session.stop()
}

/// A mode of smaller pictures is video, captured at its own size. The others bring the lossless stream back, but only to
/// a controller that reads it.
@Test @MainActor func aModeOfSmallerPicturesIsVideo() async throws {
    let session = MediaSession(
        displays: VirtualDisplayManager(helperURL: URL(fileURLWithPath: "/unused")),
        windows: AXWindowManager(), injector: InputInjector { _ in },
        power: PowerAssertions(create: { _ in nil }, release: { _ in }, declareUserActivity: { $0 }),
        sound: noSound(), onVideoFrame: { _, _, _ in }, onError: { _ in })
    session.waitForDisplayAwake = { _ in true }
    session.captureRunningForTests = true
    var captured: (width: Int, height: Int)?
    var video: (width: Int, height: Int)?
    var stream: MediaBridge?
    let capture: @MainActor (MediaBridge, Int, Int) -> Void = { bridge, width, height in
        stream = bridge
        video = (width, height)
        captured = bridge.fullSize ?? (width, height)
    }
    session.startStream = { bridge, _, width, height, _, _, _ in capture(bridge, width, height) }
    session.reconfigureStream = { bridge, _, width, height, _, _, _ in capture(bridge, width, height) }
    session.resizeStreamVideo = { _, width, height, _ in video = (width, height) }
    session.streamSizes = { _ in (captured, video) }
    func shows(_ expected: String) async throws {
        func now() -> String {
            "\(stream?.screenCodec == true ? "lossless" : "video") \(captured!.width)x\(captured!.height)"
        }
        for _ in 0..<4000 where now() != expected { try await Task.sleep(for: .milliseconds(5)) }
        #expect(now() == expected)
    }

    try await session.startDesktop(reconfigure: false, displayID: 1, encodeWidth: 3024,
                                   encodeHeight: 1964, bitrateBps: 8_000_000)
    session.setScreenCodec(true)
    try await shows("lossless 3024x1964")
    session.setVideoMode(.smooth)
    try await shows("video 1512x982")
    session.setVideoMode(.sharp)
    try await shows("lossless 3024x1964")
    session.setVideoMode(.standard)
    try await shows("video 2268x1472")
    session.setVideoMode(.auto)
    try await shows("lossless 3024x1964")
    // The mode was chosen before the controller said what it reads, as it is when a session begins.
    session.resetVideo()
    session.setVideoMode(.smooth)
    session.setScreenCodec(true)
    try await shows("video 1512x982")
    // This one reads video only.
    session.resetVideo()
    session.setVideoMode(.sharp)
    try await shows("video 3024x1964")
    await session.stop()
}

/// A large screen is captured whole for the lossless stream, which shows every pixel. Only the video is limited to
/// what hardware encodes, and the capture follows the codec switch without changing the video's size.
@Test @MainActor func theLosslessStreamCapturesTheWholeScreenAndOnlyTheVideoIsCapped() async throws {
    let session = MediaSession(
        displays: VirtualDisplayManager(helperURL: URL(fileURLWithPath: "/unused")),
        windows: AXWindowManager(), injector: InputInjector { _ in },
        power: PowerAssertions(create: { _ in nil }, release: { _ in }, declareUserActivity: { $0 }),
        sound: noSound(), onVideoFrame: { _, _, _ in }, onError: { _ in })
    session.waitForDisplayAwake = { _ in true }
    session.captureRunningForTests = true
    // What changed, the video's size after it, and the size of the pictures captured.
    var changes: [String] = []
    var captured: (width: Int, height: Int)?
    var video: (width: Int, height: Int)?
    var stream: MediaBridge?
    let note: @MainActor (String) -> Void = { change in
        changes.append("\(change) \(video!.width)x\(video!.height) of \(captured!.width)x\(captured!.height)")
    }
    let capture: @MainActor (String, MediaBridge, Int, Int) -> Void = { change, bridge, width, height in
        stream = bridge
        video = (width, height)
        captured = bridge.fullSize ?? (width, height)
        note(change)
    }
    session.startStream = { bridge, _, width, height, _, _, _ in capture("start", bridge, width, height) }
    session.reconfigureStream = { bridge, _, width, height, _, _, _ in capture("capture", bridge, width, height) }
    session.resizeStreamVideo = { _, width, height, _ in
        video = (width, height)
        note("video")
    }
    session.streamSizes = { _ in (captured, video) }
    func settled(_ count: Int) async throws {
        for _ in 0..<400 where changes.count < count { try await Task.sleep(for: .milliseconds(5)) }
    }

    try await session.startDesktop(reconfigure: false, displayID: 1, encodeWidth: 5120,
                                   encodeHeight: 2880, bitrateBps: 8_000_000)
    #expect(session.scrollScale == 1.25)
    // The controller has seen video. It measures its scrolling by that until other video comes, whatever size the
    // lossless picture has and the video would have.
    stream?.noteVideo(width: 4096)
    session.setScreenCodec(true)
    try await settled(2)
    #expect(session.scrollScale == 1.25)
    // The link falls to a megabit: half the size fits it.
    session.setBitrate(8_000_000)
    session.setBitrate(1_000_000)
    try await settled(3)
    #expect(session.scrollScale == 1.25)
    session.setScreenCodec(false)
    try await settled(4)
    #expect(changes == [
        "start 4096x2304 of 4096x2304",
        "capture 4096x2304 of 5120x2880",
        "video 2048x1152 of 5120x2880",
        "capture 2048x1152 of 2048x1152",
    ])
    stream?.noteVideo(width: 2048)
    #expect(session.scrollScale == 2.5)
    // The next controller has seen nothing yet.
    session.resetVideo()
    for _ in 0..<400 where session.scrollScale != 1.25 { try await Task.sleep(for: .milliseconds(5)) }
    #expect(session.scrollScale == 1.25)
    await session.stop()
}

/// The controller has been told that the lossless stream is on. The capture can refuse the change to it,
/// but not a change that was asked for after that.
@Test @MainActor func aRefusedChangeOfTheCodecLeavesALaterOneAsItWasAsked() async throws {
    let session = MediaSession(
        displays: VirtualDisplayManager(helperURL: URL(fileURLWithPath: "/unused")),
        windows: AXWindowManager(), injector: InputInjector { _ in },
        power: PowerAssertions(create: { _ in nil }, release: { _ in }, declareUserActivity: { $0 }),
        sound: noSound(), onVideoFrame: { _, _, _ in }, onError: { _ in })
    session.waitForDisplayAwake = { _ in true }
    session.captureRunningForTests = true
    session.startStream = { _, _, _, _, _, _, _ in }
    session.reconfigureStream = { _, _, _, _, _, _, _ in }
    var asked: [Bool] = []
    session.setStreamCodec = { _, enabled in
        asked.append(enabled)
        if asked.count == 1 { throw MediaBridgeError.captureStopped }
    }
    try await session.startDesktop(reconfigure: false, displayID: 1, encodeWidth: 1920,
                                   encodeHeight: 1080, bitrateBps: 8_000_000)
    session.setScreenCodec(true)
    session.setScreenCodec(true)
    for _ in 0..<4000 where asked.count < 2 { try await Task.sleep(for: .milliseconds(5)) }
    #expect(asked == [true, true])
    await session.stop()
}

/// The codec for the capture's size is made when the capture starts, not with its first picture.
@Test func theCodecIsMadeWhenTheCaptureStartsNotWithItsFirstPicture() {
    var made: [(Int, Int)] = []
    let stream = ScreenStream(makeEncoder: { width, height in
        made.append((width, height))
        return FakeEncoder(width: width, height: height)
    }) { _ in }
    stream.prepare(width: 64, height: 64)
    #expect(made.count == 1)
    #expect(!stream.failed)
    #expect(!stream.picture(buffer()))
    #expect(stream.tick(now: 1.03) == nil)
    #expect(made.count == 1)
    #expect(stream.showsLossless)
}

@Test func aCodecThatCannotBeMadeAtTheStartFailsTheStreamAtOnce() {
    let stream = ScreenStream(makeEncoder: { _, _ in nil }) { _ in }
    stream.prepare(width: 64, height: 64)
    #expect(stream.failed)
    #expect(stream.picture(buffer()))
}

/// The video keyframe a lossless stream leaves waiting must not make it encode the pictures that
/// carry no change: only a video that is going out needs its keyframe forced.
@Test func aPendingVideoKeyframeOnlyForcesVideoEncoding() {
    #expect(!MediaBridge.forcesEncode(keyframeRequested: true, takenByLossless: true))
    #expect(MediaBridge.forcesEncode(keyframeRequested: true, takenByLossless: false))
    #expect(!MediaBridge.forcesEncode(keyframeRequested: false, takenByLossless: false))
}
