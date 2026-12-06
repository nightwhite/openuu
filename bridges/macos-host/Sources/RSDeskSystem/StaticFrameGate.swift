import CoreVideo
import Foundation

/// Static-screen gating based on ScreenCaptureKit frame metadata — zero
/// pixel reads, zero cost per frame.
///
/// Why not pixel-diffing: it was implemented and measured first (git history,
/// FNV-1a over row-strided contiguous reads). On this machine (Apple Silicon,
/// macOS 26) `CVPixelBufferLockBaseAddress` on a live ScreenCaptureKit
/// IOSurface costs a median of 3.7 ms per frame — not the hashing, the LOCK
/// (measured: lock p50=3712µs vs stride-8 hash p50=43µs over 100 live
/// frames). CPU access to GPU-owned capture surfaces forces the very
/// synchronization/decompression the zero-copy pipeline exists to avoid:
/// hardware VideoToolbox reads these surfaces GPU-side and never pays it.
/// Spending ~22% of a core (3.7ms × 60fps) to save hardware-encoder power is
/// net-negative, so pixel diffing was removed. A GPU-side diff (Metal compute
/// against the previous encoder input, pixels never leaving the GPU) is the
/// correct future direction and is tracked as a follow-up.
///
/// What remains — and it is genuinely useful:
///   * `.blank`/`.suspended` frames occur during screen lock and display
///     sleep, exactly the long static periods where bandwidth and power matter
///     most. They carry no new content; skipping them is free and correct.
///   * `.idle` frames are defined by Apple as containing no new content —
///     when they carry pixels they are a repeat of the previous frame.
///     Skipping a repeat is safe by construction.
///   * Unchanged-pixel `.complete` frames DO get delivered (measured: a third
///     of frames on a semi-static desktop were content-identical), but their
///     encoded P-frames are tiny skip-macroblock frames — the bandwidth cost
///     of not detecting them is small, unlike the CPU cost of detecting them.
public struct StaticFrameGate: Sendable {
    public enum Verdict: Equatable, Sendable {
        case encode
        case skipNoNewContent
        case skipNoPixels
    }

    public init() {}

    /// Pure decision function — independently unit-testable.
    /// - Parameters:
    ///   - statusRaw: raw value of SCFrameStatus from the frame's attachment.
    ///   - hasPixels: whether the sample buffer carries an image buffer.
    ///   - forceEncode: a pending keyframe request; beats content skipping but
    ///     never fabricates pixels that do not exist.
    public func evaluate(statusRaw: Int?, hasPixels: Bool, forceEncode: Bool) -> Verdict {
        guard hasPixels else { return .skipNoPixels }
        guard let statusRaw else { return .encode }
        if forceEncode { return .encode }
        // SCFrameStatus raw values: complete=0, idle=1, blank=2, suspended=3.
        // Compared as raw ints so the gate stays testable without
        // constructing SCStream attachments.
        switch statusRaw {
        case 1, 2, 3: // .idle / .blank / .suspended — no new content by definition
            return .skipNoNewContent
        default: // .complete and unknown future statuses: fail open (encode)
            return .encode
        }
    }
}
