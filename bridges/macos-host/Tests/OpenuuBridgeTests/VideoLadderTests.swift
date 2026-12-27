import Testing
@testable import OpenuuSystem

/// A MacBook Pro's screen at full size.
private let pixels = 3024 * 1964

@Test func aLowEstimateAloneKeepsTheFullPicture() {
    var ladder = VideoLadder()
    let start = ContinuousClock.now
    ladder.measured(2_000_000)
    let early = ladder.advance(pixels: pixels, now: start)
    // Still climbing: nothing was cut yet.
    ladder.measured(2_160_000)
    let later = ladder.advance(pixels: pixels, now: start + .seconds(30))
    #expect(!early && !later)
    #expect(ladder.profile == VideoProfile(scale: 1, fps: 60))
}

@Test func aShortLinkGoesStraightToASizeThatFitsAndClimbsBackStepByStep() {
    var ladder = VideoLadder()
    let start = ContinuousClock.now
    ladder.measured(4_000_000)
    ladder.measured(1_500_000)
    func step(at seconds: Int) -> VideoProfile? {
        ladder.advance(pixels: pixels, now: start + .seconds(seconds)) ? ladder.profile : nil
    }
    // Three quarters needs 2 Mbit/s, half needs 0.9.
    #expect(step(at: 0) == VideoProfile(scale: 0.5, fps: 60))
    #expect(step(at: 30) == nil)
    ladder.measured(700_000)
    #expect(step(at: 31) == VideoProfile(scale: 0.5, fps: 30))

    ladder.measured(8_000_000)
    #expect(step(at: 33) == nil)
    #expect(step(at: 34) == VideoProfile(scale: 0.5, fps: 60))
    // A larger size costs a keyframe, so it waits longer than a frame rate does.
    #expect(step(at: 41) == nil)
    #expect(step(at: 42) == VideoProfile(scale: 0.75, fps: 60))
    #expect(step(at: 50) == VideoProfile(scale: 1, fps: 60))
    #expect(step(at: 60) == nil)
}

@Test func eachModeGivesWayInItsOwnWay() {
    func settled(_ mode: VideoMode, at bps: Int) -> VideoProfile {
        var ladder = VideoLadder(mode: mode)
        let start = ContinuousClock.now
        ladder.measured(bps + 1)
        ladder.measured(bps)
        for second in 0..<20 { _ = ladder.advance(pixels: pixels, now: start + .seconds(second * 2)) }
        return ladder.profile
    }
    // Sharp never shrinks the picture.
    #expect(settled(.sharp, at: 300_000) == VideoProfile(scale: 1, fps: 30))
    #expect(settled(.sharp, at: 8_000_000) == VideoProfile(scale: 1, fps: 60))
    #expect(settled(.standard, at: 8_000_000) == VideoProfile(scale: 0.75, fps: 30))
    #expect(settled(.standard, at: 300_000) == VideoProfile(scale: 0.5, fps: 30))
    #expect(settled(.smooth, at: 300_000) == VideoProfile(scale: 0.5, fps: 60))
    #expect(settled(.auto, at: 300_000) == VideoProfile(scale: 0.5, fps: 30))
    #expect(VideoLadder(mode: .standard).ceiling == 3_000_000)
    #expect(VideoLadder(mode: .auto).ceiling == nil)
}

@Test func windowsOnlyGiveUpFrameRate() {
    var ladder = VideoLadder()
    ladder.resizes = false
    let start = ContinuousClock.now
    ladder.measured(400_000)
    ladder.measured(300_000)
    for second in 0..<20 { _ = ladder.advance(pixels: pixels, now: start + .seconds(second * 2)) }
    #expect(ladder.profile == VideoProfile(scale: 1, fps: 30))
    // The desktop after them can shrink.
    ladder.resizes = true
    let shrunk = ladder.advance(pixels: pixels, now: start + .seconds(60))
    #expect(shrunk && ladder.profile == VideoProfile(scale: 0.5, fps: 30))
}

@Test func anotherChoiceKeepsWhatIsKnownAboutTheLink() {
    var ladder = VideoLadder()
    ladder.measured(2_000_000)
    ladder.measured(600_000)
    ladder.choose(.sharp)
    #expect(ladder.profile == VideoProfile(scale: 1, fps: 60))
    let moved = ladder.advance(pixels: pixels, now: .now)
    #expect(moved && ladder.profile == VideoProfile(scale: 1, fps: 30))
}

/// The estimate fell from 8 to 3.4 Mbit/s. Full size needs 3.6, and 4.6 to return to it.
private final class Cut {
    var ladder = VideoLadder()
    let start = ContinuousClock.now
    var bytes: UInt64 = 0

    init() {
        ladder.measured(8_000_000, now: start)
        ladder.measured(3_400_000, now: start)
        _ = ladder.advance(pixels: pixels, now: start)
    }

    /// The second in which the pictures took `bps`. Returns whether the picture changed.
    func second(_ second: Int, taking bps: Int = 50_000) -> Bool {
        bytes += UInt64(bps / 8)
        ladder.encoded(total: bytes, now: start + .seconds(second))
        return ladder.advance(pixels: pixels, now: start + .seconds(second))
    }

    func estimate(_ bps: Int, at second: Int) {
        ladder.measured(bps, now: start + .seconds(second))
    }
}

@Test func aStillScreenReturnsToFullSizeAfterACut() {
    let run = Cut()
    #expect(run.ladder.profile == VideoProfile(scale: 0.75, fps: 60))
    for second in 1..<10 { #expect(!run.second(second)) }
    #expect(run.second(10) && run.ladder.profile == VideoProfile(scale: 1, fps: 60))
    // The estimate that did not fit it does not take it back, until it falls again.
    for second in 11..<30 { #expect(!run.second(second)) }
    run.estimate(3_300_000, at: 30)
    #expect(run.second(30) && run.ladder.profile == VideoProfile(scale: 0.75, fps: 60))
}

@Test func onlyAStillScreenIsTriedAtALargerSize() {
    let run = Cut()
    // Half the estimate or more is a screen that moves.
    for second in 1...20 { #expect(!run.second(second, taking: 1_700_000)) }
    for second in 21...24 { #expect(!run.second(second)) }
    // Other pictures count from zero, and stillness starts over with them.
    run.bytes = 0
    for second in 25...30 { #expect(!run.second(second)) }
    #expect(run.second(31))
}

@Test func aTryTheLinkDoesNotCarryWaitsLongerForTheNext() {
    let run = Cut()
    var second = 0
    func untilItMoves() -> Int {
        let from = second
        repeat { second += 1 } while !run.second(second) && second < from + 1_000
        return second - from
    }
    var waits: [Int] = []
    for attempt in 1...7 {
        waits.append(untilItMoves())
        // The larger picture filled a queue.
        second += 2
        run.estimate(3_400_000 - attempt * 10_000, at: second)
        #expect(run.second(second) && run.ladder.profile.scale == 0.75)
    }
    #expect(waits == [10, 20, 40, 80, 160, 160, 160])

    // An estimate that carries the size on its own starts the waiting over.
    run.estimate(8_000_000, at: second)
    _ = untilItMoves()
    second += 30
    run.estimate(3_000_000, at: second)
    _ = run.second(second)
    #expect(untilItMoves() == 10)
}

@Test @MainActor func aScaledPictureStaysEncodableAndScrollsAsFar() {
    func scaled(_ width: Int, _ height: Int, by scale: Double) -> [Int] {
        let size = MediaSession.scaled(width: width, height: height, by: scale)
        return [size.width, size.height]
    }
    #expect(scaled(3024, 1964, by: 1) == [3024, 1964])
    #expect(scaled(3024, 1964, by: 0.5) == [1512, 982])
    // Past what hardware encodes, the scale counts from the largest size it does.
    #expect(scaled(5120, 2880, by: 0.75) == [3072, 1728])
    // A finger's distances are in picture pixels, and a smaller picture has fewer of them.
    #expect(MediaSession.scrollScale(width: 3024, height: 1964, showsPointer: true, scale: 0.5) == 2)
}
