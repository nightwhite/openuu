/// How the pictures give way when the link is short. The person watching chooses.
public enum VideoMode: String, Sendable, CaseIterable {
    case auto, sharp, standard, smooth

    /// Whether the desktop goes through the lossless stream when the controller reads it. The other modes promise a
    /// smaller picture, which only video gives, and with it a film at the rate it plays.
    var isLossless: Bool { self == .auto || self == .sharp }
}

/// What one step of a mode shows: the picture's scale and its frames a second.
struct VideoProfile: Equatable, Sendable {
    let scale: Double
    let fps: Int32
}

/// Which step of a mode fits the link.
struct VideoLadder {
    /// A scrolling screen of text keeps its frame rate above about this many bits a second for each
    /// pixel, at 30 frames a second as at 60. Below it Apple's low-latency encoder skips most pictures:
    /// 3024x1964 showed 4 a second at 2 Mbit/s and 45 at 4, 2268x1472 showed 60 at 2.
    static let bitsPerPixelSecond = 0.6
    /// A step up needs this much more than it takes, so that it does not fall right back.
    static let headroom = 1.3
    static let holdDown = Duration.seconds(2)
    static let holdUp = Duration.seconds(3)
    /// A larger size costs a keyframe, which a short link takes a while to carry.
    static let holdSizeUp = Duration.seconds(8)
    /// Pictures that take under half the link this long are of a screen that stands still. It sends too
    /// little to raise the estimate, so once that has not fallen for `holdSteady` a step up is tried.
    static let holdStill = Duration.seconds(5)
    static let holdSteady = Duration.seconds(10)
    /// A try the link does not carry doubles the wait for the next, up to this.
    static let longestPatience = Duration.seconds(160)

    private(set) var mode: VideoMode
    /// Windows keep their size: only their frame rate gives way.
    var resizes = true
    private(set) var step = 0
    private var link: Int?
    /// Until the link is cut once, a low estimate only means that it is still being learnt.
    private var cut = false
    private var changedAt: ContinuousClock.Instant?
    private var fellAt: ContinuousClock.Instant?
    private var seen: (total: UInt64, at: ContinuousClock.Instant)?
    private var stillSince: ContinuousClock.Instant?
    private var triedAt: ContinuousClock.Instant?
    private var patience = Self.holdSteady

    init(mode: VideoMode = .auto) { self.mode = mode }

    /// The person chose another way to give way. What is known about the link stays.
    mutating func choose(_ mode: VideoMode) {
        self.mode = mode
        step = 0
        changedAt = nil
    }

    private var shapes: [VideoProfile] {
        switch mode {
        case .auto:
            [VideoProfile(scale: 1, fps: 60), VideoProfile(scale: 0.75, fps: 60),
             VideoProfile(scale: 0.5, fps: 60), VideoProfile(scale: 0.5, fps: 30)]
        case .sharp: [VideoProfile(scale: 1, fps: 60), VideoProfile(scale: 1, fps: 30)]
        case .standard: [VideoProfile(scale: 0.75, fps: 30), VideoProfile(scale: 0.5, fps: 30)]
        case .smooth: [VideoProfile(scale: 0.5, fps: 60)]
        }
    }

    private var steps: [VideoProfile] {
        guard !resizes else { return shapes }
        var rates: [VideoProfile] = []
        for shape in shapes where rates.last?.fps != shape.fps { rates.append(VideoProfile(scale: 1, fps: shape.fps)) }
        return rates
    }

    var profile: VideoProfile { steps[min(step, steps.count - 1)] }

    /// The most one picture may use in this mode.
    var ceiling: Int? { mode == .standard ? 3_000_000 : nil }

    mutating func measured(_ bps: Int, now: ContinuousClock.Instant = .now) {
        if let link, bps < link {
            cut = true
            fellAt = now
            if let triedAt, triedAt.duration(to: now) < Self.holdSteady {
                patience = min(patience * 2, Self.longestPatience)
                self.triedAt = nil
            }
        }
        link = bps
    }

    /// `total` counts the bytes the encoders have put out. Other pictures count from zero again.
    mutating func encoded(total: UInt64, now: ContinuousClock.Instant) {
        if let link, let seen, total >= seen.total,
           Double(total - seen.total) * 8 < Double(link) / 2 * (seen.at.duration(to: now) / .seconds(1)) {
            stillSince = stillSince ?? now
        } else {
            stillSince = nil
        }
        seen = (total, now)
    }

    /// Goes down to what fits at once, as each change of size costs a keyframe, and up one step at a
    /// time. `pixels` counts all pictures at full size. Returns whether it moved.
    mutating func advance(pixels: Int, now: ContinuousClock.Instant) -> Bool {
        guard let link else { return false }
        let steps = steps
        let current = min(step, steps.count - 1)
        func fits(_ index: Int, margin: Double = 1) -> Bool {
            let scale = steps[index].scale
            return Double(link) >= Double(pixels) * scale * scale * Self.bitsPerPixelSecond * margin
        }
        func held(_ hold: Duration) -> Bool {
            changedAt.map { $0.duration(to: now) >= hold } ?? true
        }
        var next = current
        if cut, !fits(current), current + 1 < steps.count, held(Self.holdDown) {
            next = (current + 1..<steps.count).first { fits($0) } ?? steps.count - 1
        } else if current > 0,
                  held(steps[current - 1].scale == steps[current].scale ? Self.holdUp : Self.holdSizeUp) {
            if fits(current - 1, margin: Self.headroom) {
                next = current - 1
                patience = Self.holdSteady
                triedAt = nil
            } else if let stillSince, stillSince.duration(to: now) >= Self.holdStill,
                      fellAt.map({ $0.duration(to: now) >= patience }) ?? true {
                next = current - 1
                // Forgotten until the estimate falls again, or the picture would drop straight back.
                cut = false
                triedAt = now
            }
        }
        step = next
        guard next != current else { return false }
        changedAt = now
        return true
    }
}
