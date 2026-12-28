import CoreGraphics
import Foundation
import IOKit.pwr_mgt

/// Keeps this Mac from sleeping while it is shared. macOS drops what a process held when it ends.
@MainActor
public final class PowerAssertions {
    private var held: [String: IOPMAssertionID] = [:]
    private var lastRemoteInput: ContinuousClock.Instant?
    private var userActivity = IOPMAssertionID(0)
    private let create: (String) -> IOPMAssertionID?
    private let release: (IOPMAssertionID) -> Void
    private let declareUserActivity: (IOPMAssertionID) -> IOPMAssertionID

    public init(create: @escaping (String) -> IOPMAssertionID? = { type in
        var id = IOPMAssertionID()
        let made = IOPMAssertionCreateWithName(type as CFString, IOPMAssertionLevel(kIOPMAssertionLevelOn),
                                               "OpenUU is sharing this Mac" as CFString, &id)
        return made == kIOReturnSuccess ? id : nil
    }, release: @escaping (IOPMAssertionID) -> Void = { IOPMAssertionRelease($0) },
       declareUserActivity: @escaping (IOPMAssertionID) -> IOPMAssertionID = { previous in
        var id = previous
        _ = IOPMAssertionDeclareUserActivity(
            "OpenUU is sharing this Mac" as CFString,
            kIOPMUserActiveLocal,
            &id
        )
        return id
    }) {
        self.create = create
        self.release = release
        self.declareUserActivity = declareUserActivity
    }

    /// No sleep on mains power. On battery macOS ignores this kind of hold.
    public func keepSystemAwake(_ on: Bool) { hold(kIOPMAssertionTypePreventSystemSleep, on) }

    /// An idle display would lock, and whoever watches would be shut out.
    func keepDisplayAwake(_ on: Bool) { hold(kIOPMAssertionTypePreventUserIdleDisplaySleep, on) }

    /// Powers the display on and postpones its sleep. Unlike holding an assertion, this wakes a
    /// display that is already asleep.
    func wakeDisplay() {
        // Passing the last one back renews it: without, every call leaves another behind.
        userActivity = declareUserActivity(userActivity)
    }

    /// An injected event does not wake a sleeping display as a real one does, so this says that
    /// someone is at this Mac. Once every couple of seconds is enough to keep the display on.
    public func noteRemoteInput(now: ContinuousClock.Instant = .now) {
        if let last = lastRemoteInput, now - last < .seconds(2) { return }
        lastRemoteInput = now
        wakeDisplay()
    }

    public func releaseAll() {
        keepSystemAwake(false)
        keepDisplayAwake(false)
    }

    private func hold(_ type: String, _ on: Bool) {
        if !on {
            if let id = held.removeValue(forKey: type) { release(id) }
        } else if held[type] == nil {
            held[type] = create(type)
        }
    }
}

/// Waits for a display that was asleep to wake, without blocking the main thread.
@MainActor
public enum DisplayWake {
    public static let timeout: Duration = .seconds(3)
    public static let poll: Duration = .milliseconds(100)

    public static func waitUntilAwake(
        displayID: CGDirectDisplayID,
        timeout: Duration = timeout,
        poll: Duration = poll,
        isAsleep: (CGDirectDisplayID) -> Bool = { CGDisplayIsAsleep($0) != 0 },
        now: () -> ContinuousClock.Instant = { .now },
        pause: (Duration) async throws -> Void = { try await Task.sleep(for: $0) }
    ) async -> Bool {
        guard isAsleep(displayID) else { return true }
        let deadline = now() + timeout
        while now() < deadline {
            do {
                try await pause(poll)
            } catch {
                return false
            }
            if !isAsleep(displayID) { return true }
        }
        return !isAsleep(displayID)
    }
}
