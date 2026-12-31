import Foundation

/// What the lossless picture wants done after a turn.
struct ScreenTurn {
    /// The view is to be given the picture now.
    var gave: Bool
    /// Only for a Mac that sends the picture over the video track.
    var keyframe: Bool
    /// Every frame up to this one is here.
    var ack: UInt32?
    /// These frames are missing.
    var resend: (first: UInt32, last: UInt32)?
    /// Nothing can be made of the stream as it is: it has to start over.
    var restart: Bool
}

/// This end of the Mac's lossless picture (`crates/openuu-screen`, linked as a static library): it puts the frames
/// together, keeps the picture and knows what is missing. Only `ScreenStream` uses it, on its queue, which is the only
/// queue that may use the handle. Times are seconds on a clock that never goes back.
final class ScreenSide {
    private let handle: OpaquePointer

    init?(now: Double) {
        guard let handle = openuu_screen_side_new(now) else { return nil }
        self.handle = handle
    }

    deinit { openuu_screen_side_free(handle) }

    /// Takes a message of the "screen" channel, in any order. Whether it completed a frame.
    func message(_ data: Data) -> Bool {
        guard !data.isEmpty else { return false }
        return data.withUnsafeBytes { bytes in
            openuu_screen_side_message(handle, bytes.baseAddress?.assumingMemoryBound(to: UInt8.self), bytes.count) == 1
        }
    }

    /// The view shows video now, which is newer than every frame so far.
    func videoShown() { openuu_screen_side_video_shown(handle) }

    /// `viewLost`: the view shows nothing of what it was given. `repairs`: the Mac sends missing frames again.
    func turn(viewLost: Bool, repairs: Bool, now: Double) -> ScreenTurn {
        var action = OpenuuScreenAction()
        _ = openuu_screen_side_turn(handle, viewLost, repairs, now, &action)
        return ScreenTurn(
            gave: action.gave != 0,
            keyframe: action.keyframe != 0,
            ack: action.ack != 0 ? action.ack_seq : nil,
            resend: action.resend != 0 ? (first: action.resend_first, last: action.resend_last) : nil,
            restart: action.restart != 0
        )
    }

    /// Seconds until a turn is due even if nothing arrives, or nil when none is.
    func next(after now: Double) -> Double? {
        let delay = openuu_screen_side_next(handle, now)
        return delay < 0 ? nil : delay
    }

    /// The picture as BGRA words, `width * height` of them, rows without gaps. It holds until the next call on this side.
    func picture() -> (words: UnsafePointer<UInt32>, width: Int, height: Int)? {
        var width: UInt32 = 0
        var height: UInt32 = 0
        guard let words = openuu_screen_side_picture(handle, &width, &height), width > 0, height > 0 else { return nil }
        return (words, Int(width), Int(height))
    }
}
