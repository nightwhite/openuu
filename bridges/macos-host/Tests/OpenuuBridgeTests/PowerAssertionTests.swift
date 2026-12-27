import Foundation
import IOKit.pwr_mgt
import Testing
@testable import OpenuuSystem

/// Assertions that are only counted. Nothing keeps this Mac awake.
@MainActor private final class FakePower {
    private var live: [IOPMAssertionID: String] = [:]
    private(set) var made: IOPMAssertionID = 0
    var held: [String] { live.values.sorted() }
    lazy var assertions = PowerAssertions(
        create: { [unowned self] type in
            made += 1
            live[made] = type
            return made
        },
        release: { [unowned self] id in #expect(live.removeValue(forKey: id) != nil) })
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

@Test @MainActor func theDisplayStaysAwakeWhilePicturesGoOut() async throws {
    let power = FakePower()
    let session = MediaSession(
        displays: VirtualDisplayManager(helperURL: URL(fileURLWithPath: "/unused")),
        windows: AXWindowManager(), injector: InputInjector { _ in }, power: power.assertions,
        onVideoFrame: { _, _, _ in }, onAudioPcm: { _, _ in }, onError: { _ in })
    session.startStream = { _, _, _, _, _, _ in }
    func start() async throws {
        try await session.startDesktop(reconfigure: false, displayID: 1, encodeWidth: 1920,
                                       encodeHeight: 1080, bitrateBps: 4_000_000)
    }
    try await start()
    #expect(power.held == [kIOPMAssertionTypePreventUserIdleDisplaySleep])
    // A restart of the capture never lets it go.
    try await start()
    #expect(power.held == [kIOPMAssertionTypePreventUserIdleDisplaySleep] && power.made == 1)
    await session.stop()
    #expect(power.held.isEmpty)

    session.startStream = { _, _, _, _, _, _ in throw MediaBridgeError.captureStopped }
    await #expect(throws: MediaBridgeError.self) { try await start() }
    #expect(power.held.isEmpty && power.made == 1)
}
