import Foundation
import IOKit.pwr_mgt
import Testing
@testable import OpenuuSystem

/// Assertions that are only counted. Nothing keeps this Mac awake.
@MainActor private final class FakePower {
    private var live: [IOPMAssertionID: String] = [:]
    private(set) var made: IOPMAssertionID = 0
    private(set) var declaredUserActivity = 0
    /// The assertion handed to each declaration: the one to carry on, not to add to.
    private(set) var carried: [IOPMAssertionID] = []
    var held: [String] { live.values.sorted() }
    lazy var assertions = PowerAssertions(
        create: { [unowned self] type in
            made += 1
            live[made] = type
            return made
        },
        release: { [unowned self] id in #expect(live.removeValue(forKey: id) != nil) },
        declareUserActivity: { [unowned self] previous in
            carried.append(previous)
            declaredUserActivity += 1
            return 700
        })
}

@Test @MainActor func theSystemIsKeptAwakeOnceAndOnlyWhileAsked() {
    let power = FakePower()
    power.assertions.keepSystemAwake(true)
    power.assertions.keepSystemAwake(true)
    #expect(power.held == [kIOPMAssertionTypePreventSystemSleep] && power.made == 1)
    power.assertions.keepSystemAwake(false)
    power.assertions.keepSystemAwake(false)
    #expect(power.held.isEmpty)
}

@Test @MainActor func everythingHeldIsReleased() {
    let power = FakePower()
    power.assertions.keepSystemAwake(true)
    power.assertions.keepDisplayAwake(true)
    #expect(power.held.count == 2)
    power.assertions.releaseAll()
    #expect(power.held.isEmpty)
}

@Test @MainActor func wakingTheDisplayDeclaresUserActivity() {
    let power = FakePower()
    power.assertions.wakeDisplay()
    power.assertions.wakeDisplay()
    #expect(power.declaredUserActivity == 2 && power.held.isEmpty)
}

@Test @MainActor func remoteInputSaysSomeoneIsAtTheMacNowAndThenNotAtEveryEvent() {
    let power = FakePower()
    let start = ContinuousClock.now
    power.assertions.noteRemoteInput(now: start)
    power.assertions.noteRemoteInput(now: start + .milliseconds(8))
    #expect(power.declaredUserActivity == 1)
    power.assertions.noteRemoteInput(now: start + .seconds(2))
    #expect(power.declaredUserActivity == 2)
    #expect(power.carried == [0, 700])
}

@Test @MainActor func theDisplayStaysAwakeWhilePicturesGoOut() async throws {
    let power = FakePower()
    let session = MediaSession(
        displays: VirtualDisplayManager(helperURL: URL(fileURLWithPath: "/unused")),
        windows: AXWindowManager(), injector: InputInjector { _ in }, power: power.assertions,
        onVideoFrame: { _, _, _ in }, onAudioPcm: { _, _ in }, onError: { _ in })
    session.startStream = { _, _, _, _, _, _, _ in }
    session.waitForDisplayAwake = { _ in true }
    func start() async throws {
        try await session.startDesktop(reconfigure: false, displayID: 1, encodeWidth: 1920,
                                       encodeHeight: 1080, bitrateBps: 4_000_000)
    }
    try await start()
    #expect(power.held == [kIOPMAssertionTypePreventUserIdleDisplaySleep])
    #expect(power.declaredUserActivity == 1)
    // A restart of the capture never lets it go.
    try await start()
    #expect(power.held == [kIOPMAssertionTypePreventUserIdleDisplaySleep] && power.made == 1)
    await session.stop()
    #expect(power.held.isEmpty)

    session.startStream = { _, _, _, _, _, _, _ in throw MediaBridgeError.captureStopped }
    await #expect(throws: MediaBridgeError.self) { try await start() }
    #expect(power.held.isEmpty && power.made == 1)
}
