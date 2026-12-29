import AppKit
import CoreGraphics
import Foundation
import Testing
@testable import OpenuuSystem

@MainActor
private final class FakeCover: PrivacyCoverWindow {
    let windowID: CGWindowID
    private(set) var fronts = 0
    private(set) var outs = 0
    private(set) var closes = 0
    var event: ((String) -> Void)?

    init(windowID: CGWindowID) {
        self.windowID = windowID
    }

    func orderFront() {
        fronts += 1
        event?("front \(windowID)")
    }
    func orderOut() {
        outs += 1
        event?("out \(windowID)")
    }
    func close() { closes += 1 }
}

@MainActor
private final class CoverFactory {
    var screens: [PrivacyScreenInfo]
    var screenHandler: (@MainActor @Sendable () -> Void)?
    private(set) var made: [(displayID: CGDirectDisplayID, frame: CGRect, cover: FakeCover)] = []
    private var nextID: CGWindowID = 100
    private(set) var events: [String] = []

    lazy var privacy = PrivacyScreen(
        listScreens: { [weak self] in self?.screens ?? [] },
        makeCover: { [weak self] screen in
            guard let self else { return FakeCover(windowID: 0) }
            nextID += 1
            let cover = FakeCover(windowID: nextID)
            cover.event = { [weak self] in self?.events.append($0) }
            made.append((screen.displayID, screen.frame, cover))
            return cover
        },
        observe: { [weak self] handler in
            self?.screenHandler = handler
            return nil
        }
    )

    init(screens: [PrivacyScreenInfo]) {
        self.screens = screens
    }
}

@MainActor
private final class TestPower {
    private(set) var declared = 0
    var onDeclare: (() -> Void)?
    lazy var assertions = PowerAssertions(
        create: { _ in nil },
        release: { _ in },
        declareUserActivity: { [weak self] previous in
            guard let self else { return previous }
            declared += 1
            onDeclare?()
            return previous
        }
    )
}

@MainActor
private func makeSession(privacy: PrivacyScreen, power: TestPower) -> MediaSession {
    let session = MediaSession(
        displays: VirtualDisplayManager(helperURL: URL(fileURLWithPath: "/unused")),
        windows: AXWindowManager(),
        injector: InputInjector { _ in },
        power: power.assertions,
        privacy: privacy,
        onVideoFrame: { _, _, _ in },
        onAudioPcm: { _, _ in },
        onError: { _ in }
    )
    session.waitForDisplayAwake = { _ in true }
    return session
}

private let firstScreen = PrivacyScreenInfo(displayID: 1, frame: CGRect(x: 0, y: 0, width: 1440, height: 900))
private let secondScreen = PrivacyScreenInfo(displayID: 2, frame: CGRect(x: 1440, y: 0, width: 1920, height: 1080))

@Test @MainActor func aCoverIsABorderlessBlackShieldThatLetsInputThrough() {
    let spec = PrivacyCoverSpec.standard
    #expect(spec.styleMask == .borderless)
    #expect(spec.level.rawValue == Int(CGShieldingWindowLevel()) + 1)
    #expect(spec.backgroundColor == .black)
    #expect(spec.isOpaque)
    #expect(!spec.hasShadow)
    #expect(spec.ignoresMouseEvents)
    #expect(!spec.isReleasedWhenClosed)
    #expect(spec.collectionBehavior == [.canJoinAllSpaces, .fullScreenAuxiliary, .stationary, .ignoresCycle])
}

@Test func virtualDisplaysAreNeverCovered() {
    #expect(!PrivacyScreen.isPhysical(vendor: 0x5253, ownedByVirtualManager: false))
    #expect(!PrivacyScreen.isPhysical(vendor: 0x5253, ownedByVirtualManager: true))
    #expect(!PrivacyScreen.isPhysical(vendor: 0x10ac, ownedByVirtualManager: true))
    #expect(PrivacyScreen.isPhysical(vendor: 0x10ac, ownedByVirtualManager: false))
}

@Test @MainActor func coversEveryPhysicalScreenAndRebuildsWhenScreensChange() {
    let factory = CoverFactory(screens: [firstScreen, secondScreen])
    let privacy = factory.privacy
    var changes = 0
    privacy.onScreensChanged = { changes += 1 }

    privacy.screensChanged()
    #expect(factory.made.isEmpty && changes == 0)

    privacy.enable()
    #expect(privacy.isEnabled)
    #expect(factory.made.map(\.displayID) == [1, 2])
    #expect(factory.made.map(\.frame) == [firstScreen.frame, secondScreen.frame])
    #expect(factory.made.allSatisfy { $0.cover.fronts == 1 })
    let firstCovers = factory.made.map(\.cover)
    #expect(privacy.windowIDs == firstCovers.map(\.windowID))

    factory.screens = [secondScreen]
    factory.screenHandler?()
    #expect(changes == 1)
    #expect(firstCovers.allSatisfy { $0.outs == 1 && $0.closes == 1 })
    #expect(factory.made.count == 3)
    #expect(privacy.windowIDs == [factory.made[2].cover.windowID])
    #expect(factory.made[2].cover.fronts == 1)

    privacy.disable()
    #expect(!privacy.isEnabled && privacy.windowIDs.isEmpty)
    #expect(factory.made.allSatisfy { $0.cover.outs == 1 && $0.cover.closes == 1 })
}

@Test @MainActor func togglingAnswersWithTheStateThatHolds() async throws {
    let factory = CoverFactory(screens: [firstScreen])
    let power = TestPower()
    let session = makeSession(privacy: factory.privacy, power: power)

    #expect(!session.privacyScreenOn)
    #expect(try await session.setPrivacyScreen(true))
    #expect(session.privacyScreenOn)
    #expect(factory.privacy.isEnabled && factory.made.count == 1)
    #expect(try await session.setPrivacyScreen(true))
    #expect(factory.made.count == 1)

    #expect(try await session.setPrivacyScreen(false) == false)
    #expect(!factory.privacy.isEnabled)
    #expect(factory.made[0].cover.outs == 1 && factory.made[0].cover.closes == 1)
    #expect(try await session.setPrivacyScreen(false) == false)
    #expect(factory.made.count == 1)
}

@Test @MainActor func turningOnExcludesTheCoversFromTheRunningCapture() async throws {
    let factory = CoverFactory(screens: [firstScreen])
    let power = TestPower()
    let session = makeSession(privacy: factory.privacy, power: power)
    session.captureRunningForTests = true
    session.startStream = { _, _, _, _, _, _, _ in }
    try await session.startDesktop(reconfigure: false, displayID: 1, encodeWidth: 640, encodeHeight: 360,
                                   bitrateBps: 1_000_000)
    var updates: [[CGWindowID]] = []
    session.setStreamExclusion = { _, ids in updates.append(ids) }

    #expect(try await session.setPrivacyScreen(true))
    let coverIDs = factory.privacy.windowIDs
    #expect(!coverIDs.isEmpty && updates == [coverIDs])
    #expect(try await session.setPrivacyScreen(false) == false)
    #expect(updates == [coverIDs, []])
    await session.stop()
}

@Test @MainActor func coversThatCannotBeExcludedTurnTheScreenOffAgain() async throws {
    let factory = CoverFactory(screens: [firstScreen])
    let power = TestPower()
    let session = makeSession(privacy: factory.privacy, power: power)
    session.captureRunningForTests = true
    session.startStream = { _, _, _, _, _, _, _ in }
    try await session.startDesktop(reconfigure: false, displayID: 1, encodeWidth: 640, encodeHeight: 360,
                                   bitrateBps: 1_000_000)
    session.setStreamExclusion = { _, _ in throw PrivacyScreenError.windowsNotListed([9]) }

    await #expect(throws: PrivacyScreenError.self) {
        _ = try await session.setPrivacyScreen(true)
    }
    #expect(!factory.privacy.isEnabled)
    #expect(factory.made[0].cover.outs == 1 && factory.made[0].cover.closes == 1)
    await session.stop()
}

@Test @MainActor func aCaptureStartedWhileOnExcludesCoversAndStoppingKeepsThemOn() async throws {
    let factory = CoverFactory(screens: [firstScreen])
    let power = TestPower()
    let session = makeSession(privacy: factory.privacy, power: power)
    #expect(try await session.setPrivacyScreen(true))
    let coverIDs = factory.privacy.windowIDs
    var started: [[CGWindowID]] = []
    session.startStream = { _, _, _, _, _, _, ids in started.append(ids) }

    try await session.startDesktop(reconfigure: false, displayID: 1, encodeWidth: 640, encodeHeight: 360,
                                   bitrateBps: 1_000_000)
    #expect(started == [coverIDs])
    await session.stop()
    #expect(factory.privacy.isEnabled && factory.privacy.windowIDs == coverIDs)
    #expect(factory.made[0].cover.outs == 0)

    try await session.startDesktop(reconfigure: false, displayID: 2, encodeWidth: 640, encodeHeight: 360,
                                   bitrateBps: 1_000_000)
    #expect(started == [coverIDs, coverIDs])
    await session.stop()
}

@Test @MainActor func aCaptureThatFailsToExcludeCoversTurnsTheScreenOff() async throws {
    let factory = CoverFactory(screens: [firstScreen])
    let power = TestPower()
    let session = makeSession(privacy: factory.privacy, power: power)
    #expect(try await session.setPrivacyScreen(true))
    session.startStream = { _, _, _, _, _, _, _ in throw PrivacyScreenError.windowsNotListed([101]) }

    await #expect(throws: PrivacyScreenError.self) {
        try await session.startDesktop(reconfigure: false, displayID: 1, encodeWidth: 640, encodeHeight: 360,
                                       bitrateBps: 1_000_000)
    }
    #expect(!factory.privacy.isEnabled)
    #expect(factory.made[0].cover.outs == 1 && factory.made[0].cover.closes == 1)
    await session.stop()
}

@Test @MainActor func aSwitchedCaptureStillExcludesCoversAndKeepsPrivacyOn() async throws {
    let factory = CoverFactory(screens: [firstScreen])
    let power = TestPower()
    let session = makeSession(privacy: factory.privacy, power: power)
    #expect(try await session.setPrivacyScreen(true))
    let coverIDs = factory.privacy.windowIDs
    session.startStream = { _, _, _, _, _, _, _ in }
    try await session.startDesktop(reconfigure: false, displayID: 1, encodeWidth: 640, encodeHeight: 360,
                                   bitrateBps: 1_000_000)
    var reconfigured: [[CGWindowID]] = []
    session.captureRunningForTests = true
    session.reconfigureStream = { _, _, _, _, _, _, ids in reconfigured.append(ids) }

    try await session.startDesktop(reconfigure: true, displayID: 2, encodeWidth: 640, encodeHeight: 360,
                                   bitrateBps: 1_000_000)
    #expect(reconfigured == [coverIDs])
    #expect(factory.privacy.isEnabled && factory.made[0].cover.outs == 0)
    await session.stop()
    #expect(factory.privacy.isEnabled)
}

@Test @MainActor func aSwitchedCaptureThatCannotExcludeCoversTurnsTheScreenOff() async throws {
    let factory = CoverFactory(screens: [firstScreen])
    let power = TestPower()
    let session = makeSession(privacy: factory.privacy, power: power)
    session.captureRunningForTests = true
    session.startStream = { _, _, _, _, _, _, _ in }
    #expect(try await session.setPrivacyScreen(true))
    try await session.startDesktop(reconfigure: false, displayID: 1, encodeWidth: 640, encodeHeight: 360,
                                   bitrateBps: 1_000_000)
    var updates: [[CGWindowID]] = []
    session.setStreamExclusion = { _, ids in updates.append(ids) }
    session.captureRunningForTests = true
    session.reconfigureStream = { _, _, _, _, _, _, _ in throw PrivacyScreenError.windowsNotListed([101]) }

    await #expect(throws: PrivacyScreenError.self) {
        try await session.startDesktop(reconfigure: true, displayID: 2, encodeWidth: 640, encodeHeight: 360,
                                       bitrateBps: 1_000_000)
    }
    #expect(!factory.privacy.isEnabled && updates == [[]])
    #expect(factory.made[0].cover.outs == 1 && factory.made[0].cover.closes == 1)
    await session.stop()
}

@Test @MainActor func changedScreensRebuildCoversAndUpdateTheRunningCapture() async throws {
    let factory = CoverFactory(screens: [firstScreen])
    let power = TestPower()
    let session = makeSession(privacy: factory.privacy, power: power)
    session.captureRunningForTests = true
    session.startStream = { _, _, _, _, _, _, _ in }
    try await session.startDesktop(reconfigure: false, displayID: 1, encodeWidth: 640, encodeHeight: 360,
                                   bitrateBps: 1_000_000)
    var updates: [[CGWindowID]] = []
    session.setStreamExclusion = { _, ids in updates.append(ids) }
    #expect(try await session.setPrivacyScreen(true))
    let firstIDs = factory.privacy.windowIDs

    factory.screens = [secondScreen]
    factory.screenHandler?()
    for _ in 0..<100 where updates.count < 2 {
        try await Task.sleep(for: .milliseconds(5))
    }
    #expect(updates.count == 2)
    #expect(updates[0] == firstIDs)
    #expect(factory.privacy.windowIDs.count == 1)
    #expect(updates[1] == factory.privacy.windowIDs)
    #expect(updates[1] != firstIDs)
    #expect(factory.made[0].cover.outs == 1 && factory.made[1].cover.fronts == 1)
    await session.stop()
}

@Test @MainActor func changedCoversThatCannotBeExcludedTurnTheScreenOff() async throws {
    let factory = CoverFactory(screens: [firstScreen])
    let power = TestPower()
    let session = makeSession(privacy: factory.privacy, power: power)
    session.captureRunningForTests = true
    session.startStream = { _, _, _, _, _, _, _ in }
    try await session.startDesktop(reconfigure: false, displayID: 1, encodeWidth: 640, encodeHeight: 360,
                                   bitrateBps: 1_000_000)
    var updates: [[CGWindowID]] = []
    session.setStreamExclusion = { _, ids in
        updates.append(ids)
        if updates.count == 2 { throw PrivacyScreenError.windowsNotListed(ids) }
    }
    #expect(try await session.setPrivacyScreen(true))
    let firstIDs = factory.privacy.windowIDs

    factory.screens = [secondScreen]
    factory.screenHandler?()
    for _ in 0..<100 where factory.privacy.isEnabled {
        try await Task.sleep(for: .milliseconds(5))
    }
    #expect(!factory.privacy.isEnabled)
    #expect(updates.count == 3 && updates[0] == firstIDs && updates[2] == [])
    #expect(factory.made.allSatisfy { $0.cover.outs == 1 && $0.cover.closes == 1 })
    await session.stop()
}

/// Screens change while ScreenCaptureKit works, so it misses the covers it was asked to leave out.
@MainActor
private func swapScreens(_ factory: CoverFactory, _ screens: [PrivacyScreenInfo], missing ids: [CGWindowID]) throws {
    factory.screens = screens
    factory.screenHandler?()
    throw PrivacyScreenError.windowsNotListed(ids)
}

@Test @MainActor func screensThatChangeWhileTheCoversAreLeftOutKeepThePrivacyScreenOn() async throws {
    let factory = CoverFactory(screens: [firstScreen])
    let power = TestPower()
    let session = makeSession(privacy: factory.privacy, power: power)
    session.captureRunningForTests = true
    session.startStream = { _, _, _, _, _, _, _ in }
    try await session.startDesktop(reconfigure: false, displayID: 1, encodeWidth: 640, encodeHeight: 360,
                                   bitrateBps: 1_000_000)
    var updates: [[CGWindowID]] = []
    session.setStreamExclusion = { _, ids in
        updates.append(ids)
        // Once while it is turned on, and once more while the new screens are followed up.
        if updates.count == 1 { try swapScreens(factory, [firstScreen, secondScreen], missing: ids) }
        if updates.count == 3 { try swapScreens(factory, [secondScreen], missing: ids) }
    }

    #expect(try await session.setPrivacyScreen(true))
    #expect(factory.privacy.isEnabled)
    for _ in 0..<100 where updates.count < 4 {
        try await Task.sleep(for: .milliseconds(5))
    }
    #expect(updates.count >= 4 && updates.last == factory.privacy.windowIDs)
    #expect(factory.privacy.isEnabled && factory.privacy.windowIDs.count == 1)
    await session.stop()
}

@Test @MainActor func screensThatChangeWhileTheCaptureStartsOrSwitchesKeepThePrivacyScreenOn() async throws {
    let factory = CoverFactory(screens: [firstScreen])
    let power = TestPower()
    let session = makeSession(privacy: factory.privacy, power: power)
    #expect(try await session.setPrivacyScreen(true))
    var started: [[CGWindowID]] = []
    session.startStream = { _, _, _, _, _, _, ids in
        started.append(ids)
        if started.count == 1 { try swapScreens(factory, [firstScreen, secondScreen], missing: ids) }
    }

    try await session.startDesktop(reconfigure: false, displayID: 1, encodeWidth: 640, encodeHeight: 360,
                                   bitrateBps: 1_000_000)
    #expect(started.count == 2 && started.last == factory.privacy.windowIDs)

    var switched: [[CGWindowID]] = []
    session.captureRunningForTests = true
    session.setStreamExclusion = { _, _ in }
    session.reconfigureStream = { _, _, _, _, _, _, ids in
        switched.append(ids)
        if switched.count == 1 { try swapScreens(factory, [secondScreen], missing: ids) }
    }
    try await session.startDesktop(reconfigure: true, displayID: 2, encodeWidth: 640, encodeHeight: 360,
                                   bitrateBps: 1_000_000)
    #expect(switched.count == 2 && switched.last == factory.privacy.windowIDs)
    #expect(factory.privacy.isEnabled)
    await session.stop()
}

@Test @MainActor func screensThatNeverSettleTurnThePrivacyScreenOffAgain() async throws {
    let factory = CoverFactory(screens: [firstScreen])
    let power = TestPower()
    let session = makeSession(privacy: factory.privacy, power: power)
    session.captureRunningForTests = true
    session.startStream = { _, _, _, _, _, _, _ in }
    try await session.startDesktop(reconfigure: false, displayID: 1, encodeWidth: 640, encodeHeight: 360,
                                   bitrateBps: 1_000_000)
    var tries = 0
    session.setStreamExclusion = { _, ids in
        guard !ids.isEmpty else { return }
        tries += 1
        try swapScreens(factory, tries.isMultiple(of: 2) ? [firstScreen] : [secondScreen], missing: ids)
    }

    await #expect(throws: PrivacyScreenError.self) {
        _ = try await session.setPrivacyScreen(true)
    }
    #expect(tries > 1 && tries <= 5)
    #expect(!factory.privacy.isEnabled)
    await session.stop()
}

@Test @MainActor func theCoverWindowTellsSomeoneAtTheMacHowToGetTheScreenBack() throws {
    // Never ordered front, so nothing appears on the screen.
    let cover = ShieldingWindow(frame: CGRect(x: 0, y: 0, width: 1440, height: 900))
    defer { cover.close() }
    let content = try #require(cover.window.contentView)
    content.layoutSubtreeIfNeeded()
    let label = try #require(content.subviews.first as? NSTextField)
    #expect(label.stringValue.contains("远程控制") && label.stringValue.contains("⌃⌘Q"))
    #expect(label.frame.width > 200 && label.frame.height > 20)
    #expect(abs(label.frame.midX - 720) <= 1 && abs(label.frame.midY - 450) <= 1)
}

@Test @MainActor func screensAnnouncedButNotYetHandledStillCountAsChanged() async throws {
    let factory = CoverFactory(screens: [firstScreen])
    let power = TestPower()
    let session = makeSession(privacy: factory.privacy, power: power)
    session.captureRunningForTests = true
    session.startStream = { _, _, _, _, _, _, _ in }
    try await session.startDesktop(reconfigure: false, displayID: 1, encodeWidth: 640, encodeHeight: 360,
                                   bitrateBps: 1_000_000)
    var updates: [[CGWindowID]] = []
    session.setStreamExclusion = { _, ids in
        updates.append(ids)
        if updates.count == 1 {
            // The notification is still on its way to the covers.
            factory.screens = [secondScreen]
            throw PrivacyScreenError.windowsNotListed(ids)
        }
    }

    #expect(try await session.setPrivacyScreen(true))
    #expect(updates.count >= 2 && updates[1] != updates[0])
    #expect(session.privacyScreenOn)
    await session.stop()
}

@Test @MainActor func aCaptureThatIsGoneLeavesTheCoversUp() async throws {
    let factory = CoverFactory(screens: [firstScreen, secondScreen])
    let power = TestPower()
    let session = makeSession(privacy: factory.privacy, power: power)
    session.captureRunningForTests = true
    session.startStream = { _, _, _, _, _, _, _ in }
    try await session.startDesktop(reconfigure: false, displayID: 1, encodeWidth: 640, encodeHeight: 360,
                                   bitrateBps: 1_000_000)
    var failure = MediaBridgeError.displayNotFound(1)
    var tries = 0
    session.setStreamExclusion = { _, _ in
        tries += 1
        throw failure
    }

    // Turned on just as the captured display was unplugged: the next capture leaves the covers out.
    #expect(try await session.setPrivacyScreen(true))
    failure = .captureStopped
    factory.screens = [secondScreen]
    factory.screenHandler?()
    for _ in 0..<100 where tries < 2 {
        try await Task.sleep(for: .milliseconds(5))
    }
    await session.stop()
    #expect(tries == 2)
    #expect(session.privacyScreenOn && factory.privacy.windowIDs.count == 1)
}

@Test @MainActor func aCaptureThatStopsWhileTheCoversAreLeftOutKeepsThemUp() async throws {
    let factory = CoverFactory(screens: [firstScreen])
    let power = TestPower()
    let session = makeSession(privacy: factory.privacy, power: power)
    session.captureRunningForTests = true
    session.startStream = { _, _, _, _, _, _, _ in }
    try await session.startDesktop(reconfigure: false, displayID: 1, encodeWidth: 640, encodeHeight: 360,
                                   bitrateBps: 1_000_000)
    // The system stops the stream while ScreenCaptureKit changes it, and it fails in its own way.
    session.setStreamExclusion = { _, _ in
        session.captureRunningForTests = false
        throw CancellationError()
    }

    #expect(try await session.setPrivacyScreen(true))
    #expect(session.privacyScreenOn && factory.made[0].cover.outs == 0)
    await session.stop()
}

@Test @MainActor func coversStayUpWhenThePhysicalScreensDoNotChange() {
    // A virtual display coming or going changes the screens too.
    let factory = CoverFactory(screens: [firstScreen])
    let privacy = factory.privacy
    var changes = 0
    privacy.onScreensChanged = { changes += 1 }
    privacy.enable()
    factory.screenHandler?()
    #expect(factory.made.count == 1 && changes == 0 && factory.events == ["front 101"])
}

@Test @MainActor func newCoversAreUpBeforeTheOldOnesComeDown() {
    let factory = CoverFactory(screens: [firstScreen])
    factory.privacy.enable()
    factory.screens = [firstScreen, secondScreen]
    factory.screenHandler?()
    #expect(factory.events == ["front 101", "front 102", "front 103", "out 101"])
}

@Test @MainActor func aCaptureThatHasEndedIsStartedAnewRatherThanReconfigured() async throws {
    let factory = CoverFactory(screens: [firstScreen])
    let power = TestPower()
    let session = makeSession(privacy: factory.privacy, power: power)
    var started = 0
    session.startStream = { _, _, _, _, _, _, _ in started += 1 }
    session.reconfigureStream = { _, _, _, _, _, _, _ in throw MediaBridgeError.captureStopped }
    try await session.startDesktop(reconfigure: false, displayID: 1, encodeWidth: 640, encodeHeight: 360,
                                   bitrateBps: 1_000_000)
    session.captureRunningForTests = false
    try await session.startDesktop(reconfigure: true, displayID: 2, encodeWidth: 640, encodeHeight: 360,
                                   bitrateBps: 1_000_000)
    #expect(started == 2)
    await session.stop()
}

@Test func exclusionPicksOnlyTheWindowsMatchingTheCovers() {
    struct Window: Equatable { let id: CGWindowID; let title: String }
    let listed = [
        Window(id: 1, title: "desktop"),
        Window(id: 50, title: "cover on display 1"),
        Window(id: 2, title: "menu bar"),
        Window(id: 51, title: "cover on display 2"),
    ]
    #expect(PrivacyWindowListing.select(listed, covering: [50, 51], windowID: \.id)?.map(\.id) == [50, 51])
    #expect(PrivacyWindowListing.select(listed, covering: [50, 52], windowID: \.id) == nil)
    #expect(PrivacyWindowListing.select(listed, covering: [], windowID: \.id) == [])
}

@Test func listingIsRetriedBrieflyBeforeGivingUp() async {
    #expect(PrivacyWindowListing.listingAttempts > 1)
    #expect(PrivacyWindowListing.listingPause <= .seconds(1))

    var pauses = 0
    var calls = 0
    let found = await PrivacyWindowListing.until(attempts: 4, pause: { pauses += 1 }) { () -> PrivacyWindowListing.Outcome<Int> in
        calls += 1
        return calls == 3 ? .done(42) : .again(PrivacyScreenError.windowsNotListed([1]))
    }
    if case let .done(value) = found {
        #expect(value == 42)
    } else {
        Issue.record("expected the third listing to succeed")
    }
    #expect(calls == 3 && pauses == 2)

    pauses = 0
    calls = 0
    let missing = await PrivacyWindowListing.until(attempts: 3, pause: { pauses += 1 }) { () -> PrivacyWindowListing.Outcome<Int> in
        calls += 1
        return .again(PrivacyScreenError.windowsNotListed([7]))
    }
    if case let .again(error) = missing {
        #expect(error as? PrivacyScreenError == .windowsNotListed([7]))
    } else {
        Issue.record("expected the cover windows to stay missing")
    }
    #expect(calls == 3 && pauses == 2)
}

@Test @MainActor func aSleepingDisplayIsWaitedForWithoutBlocking() async {
    var clock = ContinuousClock.now
    var checks = 0
    var seen: [CGDirectDisplayID] = []
    var pauses: [Duration] = []
    let awake = await DisplayWake.waitUntilAwake(
        displayID: 9,
        timeout: .seconds(3),
        poll: .milliseconds(100),
        isAsleep: { id in
            seen.append(id)
            checks += 1
            return checks < 4
        },
        now: { clock },
        pause: { duration in
            pauses.append(duration)
            clock = clock.advanced(by: duration)
        }
    )
    #expect(awake)
    #expect(seen.allSatisfy { $0 == 9 })
    #expect(pauses == [.milliseconds(100), .milliseconds(100), .milliseconds(100)])
}

@Test @MainActor func waitingForAnAsleepDisplayStopsAfterAFewSeconds() async {
    var clock = ContinuousClock.now
    var pauses: [Duration] = []
    let awake = await DisplayWake.waitUntilAwake(
        displayID: 3,
        timeout: .seconds(3),
        poll: .milliseconds(100),
        isAsleep: { _ in true },
        now: { clock },
        pause: { duration in
            pauses.append(duration)
            clock = clock.advanced(by: duration)
        }
    )
    #expect(!awake)
    let waited = pauses.reduce(Duration.zero, +)
    #expect(waited == .seconds(3))
    #expect(waited <= DisplayWake.timeout)
    #expect(pauses.count == 30)
    #expect(DisplayWake.timeout <= .seconds(5))
}

@Test @MainActor func anAwakeDisplayNeedsNoWait() async {
    var pauses = 0
    let awake = await DisplayWake.waitUntilAwake(
        displayID: 4,
        isAsleep: { _ in false },
        now: { ContinuousClock.now },
        pause: { _ in pauses += 1 }
    )
    #expect(awake && pauses == 0)
}

@Test @MainActor func aCancelledWakeWaitEnds() async {
    let awake = await DisplayWake.waitUntilAwake(
        displayID: 5,
        timeout: .seconds(3),
        poll: .milliseconds(100),
        isAsleep: { _ in true },
        now: { ContinuousClock.now },
        pause: { _ in throw CancellationError() }
    )
    #expect(!awake)
}

@Test @MainActor func desktopCaptureWakesTheTargetBeforeAskingForContent() async throws {
    let factory = CoverFactory(screens: [])
    let power = TestPower()
    let session = makeSession(privacy: factory.privacy, power: power)
    var steps: [String] = []
    power.onDeclare = { steps.append("wake") }
    session.waitForDisplayAwake = { displayID in
        steps.append("wait \(displayID)")
        return true
    }
    session.startStream = { _, _, _, _, _, _, _ in steps.append("start") }

    try await session.startDesktop(reconfigure: false, displayID: 4, encodeWidth: 640, encodeHeight: 360,
                                   bitrateBps: 1_000_000)
    #expect(steps == ["wake", "wait 4", "start"])

    steps = []
    session.captureRunningForTests = true
    session.reconfigureStream = { _, _, _, _, _, _, _ in steps.append("reconfigure") }
    try await session.startDesktop(reconfigure: true, displayID: 4, encodeWidth: 640, encodeHeight: 360,
                                   bitrateBps: 1_000_000)
    #expect(steps == ["wake", "wait 4", "reconfigure"])
    #expect(power.declared == 2)
    await session.stop()
}
