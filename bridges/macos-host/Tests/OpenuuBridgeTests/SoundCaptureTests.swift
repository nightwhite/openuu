import Foundation
import ScreenCaptureKit
import Testing
@testable import OpenuuSystem

/// Stands for ScreenCaptureKit: tests do not record the Mac.
@MainActor
private final class FakeMac {
    /// The running copies of OpenUU, and those of them that macOS lists for leaving out.
    var copies: Set<pid_t> = []
    var unlisted: Set<pid_t> = []
    var failures = 0
    /// Every look: the stream that took it and the display it was for.
    var looks: [(stream: Int, display: CGDirectDisplayID)] = []
    var ended: [Int] = []
    let sent = Sent()
    var streams: [FakeSound] = []
    var time = ContinuousClock.now
    private var sound: SoundCapture?
    /// Makes a look take until `letGo()`.
    var holds = false
    fileprivate var held: CheckedContinuation<Void, Never>?
    func letGo() {
        holds = false
        held?.resume()
        held = nil
    }

    func capture() -> SoundCapture {
        let sound = SoundCapture(
            now: { self.time },
            copies: { self.copies },
            open: { onSound, onEnd in
                let stream = FakeSound(number: self.streams.count, mac: self, onSound: onSound, onEnd: onEnd)
                self.streams.append(stream)
                return stream
            },
            onSound: { [sent] data, _ in sent.add(data) }
        )
        self.sound = sound
        return sound
    }

    /// Waits for what has been begun, however slow the machine is.
    func settled() async {
        await until { self.sound?.changing != true || self.held != nil }
    }
}

private final class Sent: @unchecked Sendable {
    private let lock = NSLock()
    private var packets: [Data] = []
    /// Keeps whoever hands over a packet waiting until it is signalled.
    var busy: DispatchSemaphore?
    func add(_ data: Data) {
        lock.withLock { packets.append(data) }
        _ = busy?.wait(timeout: .now() + 20)
    }
    var all: [Data] { lock.withLock { packets } }
}

private final class FakeSound: SoundStream {
    let number: Int
    let mac: FakeMac
    let onSound: @Sendable (Data, Int64) -> Void
    let onEnd: @Sendable (Error) -> Void
    init(number: Int, mac: FakeMac, onSound: @escaping @Sendable (Data, Int64) -> Void, onEnd: @escaping @Sendable (Error) -> Void) {
        (self.number, self.mac, self.onSound, self.onEnd) = (number, mac, onSound, onEnd)
    }
    func listen(beside displayID: CGDirectDisplayID, without processes: Set<pid_t>) async throws -> Set<pid_t> {
        try await mac.look(number, displayID).intersection(processes)
    }
    func end() async {
        try? await Task.sleep(for: .milliseconds(20))
        await mac.end(number)
    }
}

extension FakeMac {
    fileprivate func look(_ stream: Int, _ display: CGDirectDisplayID) async throws -> Set<pid_t> {
        looks.append((stream, display))
        if holds { await withCheckedContinuation { held = $0 } }
        if failures > 0 { failures -= 1; throw MediaBridgeError.displayNotFound(display) }
        return copies.subtracting(unlisted)
    }
    fileprivate func end(_ stream: Int) { ended.append(stream) }
}

/// For tests that are not about sound.
@MainActor func noSound() -> SoundCapture { FakeMac().capture() }

@MainActor private func until(_ done: () -> Bool) async {
    let deadline = ContinuousClock.now + .seconds(20)
    repeat { try? await Task.sleep(for: .milliseconds(2)) } while !done() && ContinuousClock.now < deadline
}

@Test @MainActor func openUUThatRunsAlreadyIsLeftOutOfTheSound() async {
    let mac = FakeMac()
    mac.copies = [11]
    let sound = mac.capture()
    sound.follow(1)
    await mac.settled()
    #expect(sound.unheard == [11])
    mac.time += .seconds(5)
    sound.check()
    await mac.settled()
    #expect(mac.looks.count == 1)
}

@Test @MainActor func openUUOpenedDuringTheSessionIsLeftOutToo() async {
    let mac = FakeMac()
    let sound = mac.capture()
    sound.follow(1)
    await mac.settled()
    #expect(sound.unheard.isEmpty)

    mac.copies = [12]
    sound.check()
    await mac.settled()
    #expect(sound.unheard == [12])
    #expect(mac.looks.map(\.stream) == [0, 0])

    mac.copies = [13]
    sound.check()
    await mac.settled()
    #expect(sound.unheard == [13])
}

@Test @MainActor func aCopyNotListedYetIsLookedForAgainAfterAPause() async {
    let mac = FakeMac()
    mac.copies = [12]
    mac.unlisted = [12]
    let sound = mac.capture()
    sound.follow(1)
    await mac.settled()
    mac.time += .seconds(4)
    sound.check()
    await mac.settled()
    #expect(mac.looks.count == 1)

    mac.unlisted = []
    mac.time += .seconds(1)
    sound.check()
    await mac.settled()
    #expect(mac.looks.count == 2)
    #expect(sound.unheard == [12])
}

@Test @MainActor func theSoundGoesOnWhenTheDesktopMovesToAnotherDisplay() async {
    let mac = FakeMac()
    let sound = mac.capture()
    sound.follow(1)
    await mac.settled()
    sound.follow(1)
    sound.follow(2)
    await mac.settled()
    #expect(mac.looks.map(\.display) == [1, 2])
    #expect(mac.streams.count == 1)
    #expect(mac.ended.isEmpty)
}

@Test @MainActor func nothingIsSentOnceTheCaptureIsOver() async {
    let mac = FakeMac()
    let sound = mac.capture()
    sound.follow(1)
    await mac.settled()
    mac.streams[0].onSound(Data([1]), 0)
    sound.follow(nil)
    mac.streams[0].onSound(Data([2]), 0)
    #expect(mac.sent.all == [Data([1])])
    await mac.settled()
    #expect(mac.ended == [0])
}

@Test @MainActor func aReceiverThatTakesItsTimeHoldsUpNothingElse() async {
    let mac = FakeMac()
    let sound = mac.capture()
    sound.follow(1)
    await mac.settled()
    let busy = DispatchSemaphore(value: 0)
    mac.sent.busy = busy
    let stream = mac.streams[0]
    let sending = Task.detached { stream.onSound(Data([1]), 0) }
    await until { !mac.sent.all.isEmpty }
    let asked = ContinuousClock.now
    sound.follow(nil)
    #expect(ContinuousClock.now - asked < .seconds(10))
    busy.signal()
    await sending.value
    await mac.settled()
}

@Test @MainActor func aDesktopGoneBeforeItsSoundHasStartedLeavesNoSoundOpen() async {
    let mac = FakeMac()
    mac.holds = true
    let sound = mac.capture()
    sound.follow(1)
    await mac.settled()
    sound.follow(nil)
    mac.letGo()
    await mac.settled()
    #expect(mac.ended == [0])
    mac.time += .seconds(5)
    sound.check()
    await mac.settled()
    #expect(mac.looks.count == 1)
}

/// The desktop is still shown then: only the person can mean the sound to end.
@Test @MainActor func soundThatEndsByItselfIsTakenUpAgainUnlessThePersonStoppedIt() async {
    let mac = FakeMac()
    // Left out by a stream that runs, and so by none after it.
    mac.copies = [11]
    let sound = mac.capture()
    sound.follow(1)
    await mac.settled()
    // Stopped by the system, the sound did not start, the sound did not stop, and one of another kind.
    let troubles = [-3821, -3818, -3819].map { NSError(domain: SCStreamErrorDomain, code: $0) }
        + [NSError(domain: NSOSStatusErrorDomain, code: -50)]
    for (number, trouble) in troubles.enumerated() {
        mac.streams[number].onEnd(trouble)
        await until { sound.unheard.isEmpty }
        mac.time += .seconds(5)
        sound.check()
        await mac.settled()
        #expect(mac.streams.count == number + 2, "\(trouble)")
        guard mac.streams.count == number + 2 else { return }
    }
    let last = mac.streams.count
    mac.streams[last - 1].onEnd(NSError(domain: SCStreamErrorDomain, code: SCStreamError.Code.userStopped.rawValue))
    await until { sound.unheard.isEmpty }
    mac.time += .seconds(5)
    sound.check()
    await mac.settled()
    #expect(mac.streams.count == last)
}

@Test @MainActor func aStartThatFailsIsTriedAgain() async {
    let mac = FakeMac()
    mac.failures = 1
    let sound = mac.capture()
    sound.follow(1)
    await mac.settled()
    mac.time += .seconds(5)
    sound.check()
    await mac.settled()
    #expect(mac.streams.count == 2)
    #expect(mac.ended == [0])
    mac.streams[1].onSound(Data([3]), 0)
    #expect(mac.sent.all == [Data([3])])
}

@Test @MainActor func aStreamThatEndsDuringAChangeIsReplaced() async {
    let mac = FakeMac()
    let sound = mac.capture()
    sound.follow(1)
    await mac.settled()
    mac.holds = true
    sound.follow(2)
    await mac.settled()
    mac.streams[0].onEnd(NSError(domain: SCStreamErrorDomain, code: -3821))
    await mac.settled()
    mac.letGo()
    await mac.settled()
    mac.time += .seconds(5)
    sound.check()
    await mac.settled()
    #expect(mac.streams.count == 2)
    #expect(mac.looks.map(\.display) == [1, 2, 2])
}

/// A session whose pictures are fakes, with a Mac whose sound can be watched.
@MainActor private func desktopSession(_ mac: FakeMac) -> MediaSession {
    let session = MediaSession(
        displays: VirtualDisplayManager(helperURL: URL(fileURLWithPath: "/unused")),
        windows: AXWindowManager(), injector: InputInjector { _ in },
        power: PowerAssertions(create: { _ in nil }, release: { _ in }, declareUserActivity: { $0 }),
        sound: mac.capture(), onVideoFrame: { _, _, _ in }, onError: { _ in })
    session.waitForDisplayAwake = { _ in true }
    session.startStream = { _, _, _, _, _, _, _ in }
    session.reconfigureStream = { _, _, _, _, _, _, _ in }
    session.captureRunningForTests = true
    return session
}

@Test @MainActor func soundGoesWithTheDesktopThatIsShown() async throws {
    let mac = FakeMac()
    let session = desktopSession(mac)
    func show(_ displayID: UInt32, reconfigure: Bool) async throws {
        try await session.startDesktop(reconfigure: reconfigure, displayID: displayID, encodeWidth: 1920,
                                       encodeHeight: 1080, bitrateBps: 4_000_000)
        await mac.settled()
    }
    try await show(1, reconfigure: false)
    try await show(2, reconfigure: true)
    #expect(mac.looks.map(\.display) == [1, 2])
    #expect(mac.ended.isEmpty)
    // Whoever stops the session may leave right after: nothing may still be running then.
    await session.stop()
    #expect(mac.ended == [0])
}

@Test @MainActor func soundEndsWithAPictureThatEndsByItself() async throws {
    let mac = FakeMac()
    let session = desktopSession(mac)
    try await session.startDesktop(reconfigure: false, displayID: 1, encodeWidth: 1920, encodeHeight: 1080,
                                   bitrateBps: 4_000_000)
    await mac.settled()
    #expect(mac.ended.isEmpty)
    // Nobody tells the session here: it looks every second.
    session.captureRunningForTests = false
    await until { mac.ended == [0] }
    #expect(mac.ended == [0])
    await session.stop()
}

@Test @MainActor func aDesktopThatCannotBeShownIsNotHeard() async {
    let mac = FakeMac()
    let session = desktopSession(mac)
    session.startStream = { _, _, _, _, _, _, _ in throw MediaBridgeError.captureStopped }
    await #expect(throws: MediaBridgeError.self) {
        try await session.startDesktop(reconfigure: false, displayID: 1, encodeWidth: 1920, encodeHeight: 1080,
                                       bitrateBps: 4_000_000)
    }
    await mac.settled()
    #expect(mac.looks.isEmpty)
}
