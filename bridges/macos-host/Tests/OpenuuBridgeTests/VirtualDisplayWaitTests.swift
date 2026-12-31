import CoreGraphics
import Foundation
import Testing
@testable import OpenuuSystem

/// Time moves only when a wait pauses, so a display state that a test gives says what the wait sees.
@MainActor
private final class FakeClock {
    private let start = ContinuousClock.now
    private(set) var elapsed = Duration.zero
    private(set) var pauses: [Duration] = []

    var now: ContinuousClock.Instant { start + elapsed }

    func pause(_ duration: Duration) async throws {
        pauses.append(duration)
        elapsed += duration
    }
}

/// A display that is active and lists the mode from the times given on.
@MainActor
private func settleMode(
    _ clock: FakeClock,
    active: Duration,
    listed: Duration,
    attempt: () async throws -> Int32
) async throws -> Int32 {
    try await VirtualDisplayWait.setMode(
        7, width: 540, height: 950, until: clock.now + VirtualDisplayWait.settle, attempt: attempt,
        isActive: { _ in clock.elapsed >= active },
        listsMode: { _, _, _ in clock.elapsed >= listed },
        now: { clock.now }, pause: clock.pause
    )
}

@Test func theBoundsAreTheOldFixedSleeps() {
    #expect(VirtualDisplayWait.settle == .milliseconds(800))
    #expect(VirtualDisplayWait.reshape == .milliseconds(400))
    #expect(VirtualDisplayWait.poll == .milliseconds(10))
}

@MainActor
@Test func aWaitLooksEveryTenMillisecondsAndEndsWhenItHolds() async {
    let clock = FakeClock()
    var looks = 0
    let held = await VirtualDisplayWait.until(clock.now + VirtualDisplayWait.settle, holds: {
        looks += 1
        return clock.elapsed >= .milliseconds(250)
    }, now: { clock.now }, pause: clock.pause)
    #expect(held)
    #expect(clock.elapsed == .milliseconds(250))
    #expect(clock.pauses.allSatisfy { $0 == .milliseconds(10) })
    #expect(looks == 26)
}

@MainActor
@Test func aWaitGivesUpAtItsDeadlineWhenItNeverHolds() async {
    let clock = FakeClock()
    let held = await VirtualDisplayWait.until(clock.now + VirtualDisplayWait.settle, holds: { false },
                                              now: { clock.now }, pause: clock.pause)
    #expect(!held)
    #expect(clock.elapsed == .milliseconds(800))
    #expect(clock.pauses.count == 80)
}

@MainActor
@Test func aWaitThatHoldsAtOnceDoesNotPause() async {
    let clock = FakeClock()
    let held = await VirtualDisplayWait.until(clock.now + .seconds(1), holds: { true },
                                              now: { clock.now }, pause: clock.pause)
    #expect(held)
    #expect(clock.pauses.isEmpty)
}

@MainActor
@Test func aCancelledWaitEndsWithoutWaitingOut() async {
    let clock = FakeClock()
    let held = await VirtualDisplayWait.until(clock.now + .seconds(1), holds: { false },
                                              now: { clock.now }, pause: { _ in throw CancellationError() })
    #expect(!held)
    #expect(clock.elapsed == .zero)
}

@MainActor
@Test func theModeIsSetAsSoonAsItIsListedAndTheDisplayIsActive() async throws {
    let clock = FakeClock()
    var tries: [Duration] = []
    let status = try await settleMode(clock, active: .milliseconds(30), listed: .milliseconds(250)) {
        tries.append(clock.elapsed)
        return 0
    }
    #expect(status == 0)
    #expect(tries == [.milliseconds(250)])
}

@MainActor
@Test func aListedModeWaitsForTheDisplayToBeActive() async throws {
    let clock = FakeClock()
    var tries: [Duration] = []
    let status = try await settleMode(clock, active: .milliseconds(500), listed: .milliseconds(100)) {
        tries.append(clock.elapsed)
        return 0
    }
    #expect(status == 0)
    #expect(tries == [.milliseconds(500)])
}

@MainActor
@Test func aSettingThatFailsIsTriedAgainEveryTenMillisecondsUntilItWorks() async throws {
    let clock = FakeClock()
    var tries: [Duration] = []
    let status = try await settleMode(clock, active: .zero, listed: .zero) {
        tries.append(clock.elapsed)
        return tries.count == 6 ? 0 : -1
    }
    #expect(status == 0)
    #expect(tries == (0..<6).map { Duration.milliseconds(10 * $0) })
}

@MainActor
@Test func aSettingThatKeepsFailingIsTriedUntilTheBoundAndOnceAtIt() async throws {
    let clock = FakeClock()
    var tries: [Duration] = []
    let status = try await settleMode(clock, active: .zero, listed: .zero) {
        tries.append(clock.elapsed)
        return -1
    }
    #expect(status == -1)
    #expect(tries.count == 81)
    #expect(tries.last == VirtualDisplayWait.settle)
}

/// A slower display that the old fixed sleep set at the bound still gets its setting there.
@MainActor
@Test func aDisplayReadyOnlyAtTheBoundIsSetThereAsBefore() async throws {
    let clock = FakeClock()
    var tries: [Duration] = []
    let status = try await settleMode(clock, active: .milliseconds(900), listed: .milliseconds(900)) {
        tries.append(clock.elapsed)
        return clock.elapsed >= VirtualDisplayWait.settle ? 0 : -1
    }
    #expect(status == 0)
    #expect(tries == [VirtualDisplayWait.settle])
}

@MainActor
@Test func aDisplayThatListsTheModeLateButBeforeTheBoundIsSetAtOnce() async throws {
    let clock = FakeClock()
    var tries: [Duration] = []
    let status = try await settleMode(clock, active: .milliseconds(790), listed: .milliseconds(790)) {
        tries.append(clock.elapsed)
        return 0
    }
    #expect(status == 0)
    #expect(tries == [.milliseconds(790)])
}

@MainActor
@Test func aSettingThatCannotBeLaunchedIsNotTriedAgain() async {
    let clock = FakeClock()
    var tries = 0
    await #expect(throws: CocoaError.self) {
        _ = try await settleMode(clock, active: .zero, listed: .zero) {
            tries += 1
            throw CocoaError(.fileNoSuchFile)
        }
    }
    #expect(tries == 1)
}

@MainActor
@Test func theOnlineWaitEndsWhenTheDisplayAppearsAndGivesUpAtItsTimeout() async {
    let clock = FakeClock()
    let online = await VirtualDisplayWait.online(7, expected: true, timeout: .seconds(6),
                                                 isOnline: { _ in clock.elapsed >= .milliseconds(120) },
                                                 now: { clock.now }, pause: clock.pause)
    #expect(online)
    #expect(clock.elapsed == .milliseconds(120))
    let gone = await VirtualDisplayWait.online(7, expected: false, timeout: .seconds(10),
                                               isOnline: { _ in true }, now: { clock.now }, pause: clock.pause)
    #expect(!gone)
    #expect(clock.elapsed == .milliseconds(10_120))
}
