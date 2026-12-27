import Foundation
import IOKit.pwr_mgt

/// Keeps this Mac from sleeping while it is shared. macOS drops what a process held when it ends.
@MainActor
public final class PowerAssertions {
    private var held: [String: IOPMAssertionID] = [:]
    private let create: (String) -> IOPMAssertionID?
    private let release: (IOPMAssertionID) -> Void

    public init(create: @escaping (String) -> IOPMAssertionID? = { type in
        var id = IOPMAssertionID()
        let made = IOPMAssertionCreateWithName(type as CFString, IOPMAssertionLevel(kIOPMAssertionLevelOn),
                                               "OpenUU is sharing this Mac" as CFString, &id)
        return made == kIOReturnSuccess ? id : nil
    }, release: @escaping (IOPMAssertionID) -> Void = { IOPMAssertionRelease($0) }) {
        self.create = create
        self.release = release
    }

    /// No sleep on mains power. On battery macOS ignores this kind of hold.
    public func keepSystemAwake(_ on: Bool) { hold(kIOPMAssertionTypePreventSystemSleep, on) }

    /// An idle display would lock, and whoever watches would be shut out.
    func keepDisplayAwake(_ on: Bool) { hold(kIOPMAssertionTypePreventUserIdleDisplaySleep, on) }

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
