import Foundation

/// Only the newest item waits for a hand-off: a receiver that is held up holds one item, not a queue of them.
public final class IOSNewestSlot<Item>: @unchecked Sendable {
    private let lock = NSLock()
    private var waiting: Item?
    private var handOffPending = false

    public init() {}

    /// Puts `item` in place of any that waits. True when the caller must start the hand-off that takes it.
    public func leave(_ item: Item) -> Bool {
        lock.lock()
        defer { lock.unlock() }
        waiting = item
        guard !handOffPending else { return false }
        handOffPending = true
        return true
    }

    /// The newest item that waits, or nil when a hand-off found nothing. Each hand-off takes once.
    public func take() -> Item? {
        lock.lock()
        defer { lock.unlock() }
        handOffPending = false
        defer { waiting = nil }
        return waiting
    }
}

/// Which way the host sends the lossless picture, from the version it answers a `screen_codec` with (contract C3).
public enum IOSScreenWay: Equatable, Sendable {
    /// The frames come over the "screen" data channel, which this app reads.
    case channel
    /// The frames come over the video track, which WebRTC does not hand to this app: the stream is turned off.
    case videoTrack
    /// The host speaks neither: video only.
    case none

    public static func answered(_ version: Int, channel: Int, exchange: Int) -> IOSScreenWay {
        if version >= channel { return .channel }
        if version >= exchange { return .videoTrack }
        return .none
    }
}
