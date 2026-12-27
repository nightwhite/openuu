import Foundation
import os

/// Rolling-window counters for the capture→encode pipeline.
///
/// Design: cumulative counters plus a per-second tumbling-bucket rate meter.
/// All mutation happens on the capture/encoder callback threads; reads (IPC
/// `media_stats`) may happen on any thread, so everything funnels through one
/// unfair lock. Cost per frame is a handful of integer increments — no
/// allocation, no I/O.
public final class MediaPipelineMetrics: @unchecked Sendable {
    public struct Snapshot: Codable, Sendable {
        // cumulative counters since encoder/session creation
        public var capturedFrames: UInt64 = 0
        public var submittedToEncoder: UInt64 = 0
        public var droppedEncoderBusy: UInt64 = 0
        public var droppedByVideoToolbox: UInt64 = 0
        public var skippedStaticFrames: UInt64 = 0
        public var skippedIdleStatusFrames: UInt64 = 0
        public var encodedFrames: UInt64 = 0
        public var encodedBytes: UInt64 = 0
        public var keyframes: UInt64 = 0
        public var nonContiguousBlockBuffers: UInt64 = 0
        public var annexBErrors: UInt64 = 0
        public var idleRefeeds: UInt64 = 0
        // per-second rates (last completed 1s bucket)
        public var capturedPerSec: Double = 0
        public var encodedPerSec: Double = 0
        public var encodedBytesPerSec: Double = 0
        public var skippedStaticPerSec: Double = 0
        // latency, microseconds, over the ring of the last 128 encoded frames
        public var encodeLatencyAvgUs: Double = 0
        public var encodeLatencyMaxUs: Double = 0
        public var encodeLatencyP95Us: Double = 0
        // capture-callback entry → handed to the encoder, same ring basis
        public var captureToSubmitAvgUs: Double = 0
        // frames pending inside VideoToolbox right now (submitted - completed)
        public var encoderQueueDepth: Int = 0
        public var uptimeSeconds: Double = 0
    }

    private struct Ring {
        var values: [UInt64]
        var index = 0
        var count = 0

        init(capacity: Int) {
            values = [UInt64](repeating: 0, count: capacity)
        }

        mutating func push(_ v: UInt64) {
            values[index] = v
            index = (index + 1) % values.count
            count = min(count + 1, values.count)
        }

        var avg: Double {
            guard count > 0 else { return 0 }
            var sum: UInt64 = 0
            for i in 0..<count { sum += values[i] }
            return Double(sum) / Double(count)
        }

        var max: UInt64 {
            var m: UInt64 = 0
            for i in 0..<count { m = Swift.max(m, values[i]) }
            return m
        }

        var p95: UInt64 {
            guard count > 0 else { return 0 }
            var sorted = Array(values[0..<count])
            sorted.sort()
            return sorted[min(count - 1, Int((Double(count) * 0.95).rounded(.up)) - 1)]
        }
    }

    private struct State {
        var snapshot = Snapshot()
        var encodeLatRing = Ring(capacity: 128)
        var submitLatRing = Ring(capacity: 128)
        // tumbling 1s buckets: counts accrue into the current bucket and roll
        // into the rate fields when a second boundary crosses.
        var bucketStart: UInt64 = 0
        var bucketCaptured: UInt64 = 0
        var bucketEncoded: UInt64 = 0
        var bucketEncodedBytes: UInt64 = 0
        var bucketSkippedStatic: UInt64 = 0
        var startTime: UInt64 = 0
    }

    private let state = OSAllocatedUnfairLock(initialState: State())

    public init() {
        let now = MediaPipelineMetrics.nowUs()
        state.withLock {
            $0.startTime = now
            $0.bucketStart = now
        }
    }

    public static func nowUs() -> UInt64 {
        var ts = timespec()
        clock_gettime(CLOCK_MONOTONIC_RAW, &ts)
        return UInt64(ts.tv_sec) * 1_000_000 + UInt64(ts.tv_nsec) / 1_000
    }

    private func rollBuckets(now: UInt64) {
        state.withLock { s in
            let elapsed = now &- s.bucketStart
            guard elapsed >= 1_000_000 else { return }
            let seconds = Double(elapsed) / 1_000_000
            s.snapshot.capturedPerSec = Double(s.bucketCaptured) / seconds
            s.snapshot.encodedPerSec = Double(s.bucketEncoded) / seconds
            s.snapshot.encodedBytesPerSec = Double(s.bucketEncodedBytes) / seconds
            s.snapshot.skippedStaticPerSec = Double(s.bucketSkippedStatic) / seconds
            s.bucketCaptured = 0
            s.bucketEncoded = 0
            s.bucketEncodedBytes = 0
            s.bucketSkippedStatic = 0
            s.bucketStart = now
        }
    }

    public func recordCapture() {
        let now = MediaPipelineMetrics.nowUs()
        rollBuckets(now: now)
        state.withLock {
            $0.snapshot.capturedFrames &+= 1
            $0.bucketCaptured &+= 1
        }
    }

    public func recordSkipStatic() {
        state.withLock {
            $0.snapshot.skippedStaticFrames &+= 1
            $0.bucketSkippedStatic &+= 1
        }
    }

    public func recordSkipIdleStatus() {
        state.withLock { $0.snapshot.skippedIdleStatusFrames &+= 1 }
    }

    public func recordIdleRefeed() {
        state.withLock { $0.snapshot.idleRefeeds &+= 1 }
    }

    public func recordSubmit(captureToSubmitUs: UInt64) {
        state.withLock {
            $0.snapshot.submittedToEncoder &+= 1
            $0.submitLatRing.push(captureToSubmitUs)
        }
    }

    public func recordDropBusy() {
        state.withLock { $0.snapshot.droppedEncoderBusy &+= 1 }
    }

    public func recordDropVideoToolbox() {
        state.withLock {
            $0.snapshot.droppedByVideoToolbox &+= 1
        }
    }

    public func recordEncoded(bytes: Int, encodeLatencyUs: UInt64, keyframe: Bool) {
        let now = MediaPipelineMetrics.nowUs()
        rollBuckets(now: now)
        state.withLock {
            $0.snapshot.encodedFrames &+= 1
            $0.snapshot.encodedBytes &+= UInt64(bytes)
            $0.bucketEncoded &+= 1
            $0.bucketEncodedBytes &+= UInt64(bytes)
            if keyframe { $0.snapshot.keyframes &+= 1 }
            $0.encodeLatRing.push(encodeLatencyUs)
        }
    }

    public func recordNonContiguous() {
        state.withLock { $0.snapshot.nonContiguousBlockBuffers &+= 1 }
    }

    public func recordAnnexBError() {
        state.withLock { $0.snapshot.annexBErrors &+= 1 }
    }

    public func recordQueueDepth(_ depth: Int) {
        state.withLock { $0.snapshot.encoderQueueDepth = depth }
    }

    public func snapshot() -> Snapshot {
        let now = MediaPipelineMetrics.nowUs()
        rollBuckets(now: now)
        return state.withLock { s in
            var out = s.snapshot
            out.encodeLatencyAvgUs = s.encodeLatRing.avg
            out.encodeLatencyMaxUs = Double(s.encodeLatRing.max)
            out.encodeLatencyP95Us = Double(s.encodeLatRing.p95)
            out.captureToSubmitAvgUs = s.submitLatRing.avg
            out.uptimeSeconds = Double(now &- s.startTime) / 1_000_000
            return out
        }
    }
}
