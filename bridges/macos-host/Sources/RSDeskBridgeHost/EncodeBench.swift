import CoreMedia
import CoreVideo
import Foundation
import os
import RSDeskSystem

/// Encode-latency benchmark harness, driven by `rsdesk-bridge-host --encode-bench`.
///
/// Methodology (written down so the numbers can be trusted):
///  * Input frames are NV12 IOSurface-backed CVPixelBuffers — the same backing
///    the ScreenCaptureKit path produces, so encoder memory access patterns
///    match production.
///  * Content: xorshift noise, pre-rendered into a small ring of buffers once
///    before timing starts. Noise is the encoder's worst case (screen content
///    compresses far better), so absolute latencies are an upper bound; the
///    meaningful output is the legacy-vs-tuned comparison under identical
///    input. Pre-rendering keeps frame production out of the measured path —
///    a 3 MB noise fill per frame would otherwise dominate the budget.
///  * Submission is paced at the target fps through the encoder's normal
///    drop-if-busy path, exactly like capture. Per-frame latency is
///    submit→output-callback wall time, matched exactly via the presentation
///    timestamp. Dropped frames are counted, not measured.
///  * One configuration per process run: the harness runs either legacy or
///    tuned, never both in one process, so power/thermal state can't cross-
///    contaminate the comparison. The invoking script runs the binary twice.
struct EncodeBench {
    struct Result {
        var config: String
        var width: Int
        var height: Int
        var fps: Int
        var lowLatencyRateControl = false
        var submitted = 0
        var encoded = 0
        var droppedBusy = 0
        var totalBytes = 0
        var latenciesUs: [UInt64] = []
        var firstKeyframeBytes = 0
        var droppedByVideoToolbox: UInt64 = 0

        func report() -> String {
            let sorted = latenciesUs.sorted()
            func pct(_ p: Double) -> UInt64 {
                guard !sorted.isEmpty else { return 0 }
                return sorted[min(sorted.count - 1, Int((Double(sorted.count) * p).rounded(.up)) - 1)]
            }
            let avg = sorted.isEmpty ? 0.0 : Double(sorted.reduce(0, +)) / Double(sorted.count)
            let seconds = Double(max(1, submitted)) / Double(max(1, fps))
            let kbps = seconds > 0 ? Double(totalBytes) * 8.0 / seconds / 1000.0 : 0
            return """
            config=\(config) \(width)x\(height)@\(fps)fps llrc=\(lowLatencyRateControl)
              submitted=\(submitted) encoded=\(encoded) dropped_busy=\(droppedBusy) dropped_by_vt=\(droppedByVideoToolbox)
              encode_latency_us avg=\(Int(avg.rounded())) p50=\(pct(0.50)) p95=\(pct(0.95)) max=\(sorted.last ?? 0)
              avg_bitrate_kbps=\(Int(kbps.rounded())) total_bytes=\(totalBytes) first_keyframe_bytes=\(firstKeyframeBytes)
            """
        }
    }

    /// Content models. `noise` is the incompressible worst case — useful as
    /// an upper bound but NOT representative: no bitrate target can be met
    /// and rate control behavior degenerates (LLRC drops nearly every frame).
    /// `screen` emulates real desktop use: a static fine-textured background
    /// with a localized region repainted per frame — compressible, with
    /// realistic inter-frame delta.
    enum Content: String {
        case noise
        case screen
    }

    /// Render the `screen` content model: static background texture plus a
    /// moving updated patch. Called per submission; cost is small (only the
    /// patch is rewritten) and outside the latency measurement.
    static func renderScreenFrame(_ buffer: CVPixelBuffer, frameIndex: Int) {
        CVPixelBufferLockBaseAddress(buffer, [])
        defer { CVPixelBufferUnlockBaseAddress(buffer, []) }
        let width = CVPixelBufferGetWidth(buffer)
        let height = CVPixelBufferGetHeight(buffer)
        guard let yBase = CVPixelBufferGetBaseAddressOfPlane(buffer, 0),
              let uvBase = CVPixelBufferGetBaseAddressOfPlane(buffer, 1) else { return }
        let yStride = CVPixelBufferGetBytesPerRowOfPlane(buffer, 0)
        let uvStride = CVPixelBufferGetBytesPerRowOfPlane(buffer, 1)
        let yPtr = yBase.assumingMemoryBound(to: UInt8.self)
        let uvPtr = uvBase.assumingMemoryBound(to: UInt8.self)

        if frameIndex == 0 {
            // One-time background: deterministic fine texture (compresses to a
            // realistic keyframe size, unlike pure noise).
            var rng: UInt64 = 0x123456789abcdef
            for row in 0..<height {
                let rowPtr = yPtr.advanced(by: row * yStride)
                for col in 0..<width {
                    rng ^= rng << 13; rng ^= rng >> 7; rng ^= rng << 17
                    // Mostly smooth with occasional sharp detail — text-like.
                    let fine = (col / 8 + row / 8) % 2 == 0 ? UInt8(200) : UInt8(120)
                    rowPtr[col] = fine &+ UInt8(truncatingIfNeeded: rng >> 56) / 32
                }
            }
            for row in 0..<height / 2 {
                let rowPtr = uvPtr.advanced(by: row * uvStride)
                for col in 0..<width { rowPtr[col] = 128 }
            }
        }

        // Per-frame localized update: a fixed 25%x25% region repainted with
        // fresh content every frame — a video playing in a window, the classic
        // desktop workload. Fixed position keeps content statistics stable so
        // legacy and tuned runs measure identical input.
        let patchW = min(240, width / 4)
        let patchH = min(180, height / 4)
        let px = width / 3
        let py = height / 3
        var rng: UInt64 = UInt64(frameIndex &+ 1) &* 6364136223846793005 &+ 1
        for row in py..<(py + patchH) {
            let rowPtr = yPtr.advanced(by: row * yStride)
            for col in px..<(px + patchW) {
                rng ^= rng << 13; rng ^= rng >> 7; rng ^= rng << 17
                rowPtr[col] = UInt8(truncatingIfNeeded: rng >> 32)
            }
        }
        let cpy = py / 2, cph = patchH / 2, cpx = px / 2, cpw = patchW / 2
        for row in cpy..<(cpy + cph) {
            let rowPtr = uvPtr.advanced(by: row * uvStride)
            for col in cpx..<(cpx + cpw) {
                rng ^= rng << 13; rng ^= rng >> 7; rng ^= rng << 17
                rowPtr[col * 2] = UInt8(truncatingIfNeeded: rng >> 32)
                rowPtr[col * 2 + 1] = UInt8(truncatingIfNeeded: rng >> 40)
            }
        }
    }

    /// Fill a buffer with deterministic xorshift noise (once, pre-timing).
    static func fillNoise(_ buffer: CVPixelBuffer, seed: UInt64) {
        CVPixelBufferLockBaseAddress(buffer, [])
        defer { CVPixelBufferUnlockBaseAddress(buffer, []) }
        var rng = seed &* 6364136223846793005 &+ 1442695040888963407
        let planes = CVPixelBufferGetPlaneCount(buffer)
        for plane in 0..<planes {
            guard let base = CVPixelBufferGetBaseAddressOfPlane(buffer, plane) else { continue }
            let height = CVPixelBufferGetHeightOfPlane(buffer, plane)
            let bytesPerRow = CVPixelBufferGetBytesPerRowOfPlane(buffer, plane)
            let width = CVPixelBufferGetWidthOfPlane(buffer, plane)
            // NV12 chroma rows carry width*2 meaningful bytes (interleaved UV).
            let fillWidth = plane == 0 ? width : width * 2
            let ptr = base.assumingMemoryBound(to: UInt8.self)
            for row in 0..<height {
                let rowPtr = ptr.advanced(by: row * bytesPerRow)
                var col = 0
                // Fill 8 bytes at a time from the RNG state.
                while col + 8 <= fillWidth {
                    rng ^= rng << 13
                    rng ^= rng >> 7
                    rng ^= rng << 17
                    rowPtr[col] = UInt8(truncatingIfNeeded: rng)
                    rowPtr[col + 1] = UInt8(truncatingIfNeeded: rng >> 8)
                    rowPtr[col + 2] = UInt8(truncatingIfNeeded: rng >> 16)
                    rowPtr[col + 3] = UInt8(truncatingIfNeeded: rng >> 24)
                    rowPtr[col + 4] = UInt8(truncatingIfNeeded: rng >> 32)
                    rowPtr[col + 5] = UInt8(truncatingIfNeeded: rng >> 40)
                    rowPtr[col + 6] = UInt8(truncatingIfNeeded: rng >> 48)
                    rowPtr[col + 7] = UInt8(truncatingIfNeeded: rng >> 56)
                    col += 8
                }
            }
        }
    }

    static func run(width: Int, height: Int, fps: Int32, bitrateBps: Int, frames: Int, legacy: Bool, content: Content) -> String {
        var result = Result(config: legacy ? "legacy" : "tuned", width: width, height: height, fps: Int(fps))

        // Buffer ring BEFORE creating the encoder or timing. A ring is
        // required because VT retains frames as references after encoding —
        // reusing one buffer per frame would corrupt reference content. With
        // one frame in flight and this retention, a depth-4 ring is safe.
        let ringCount = 4
        var ring: [CVPixelBuffer] = []
        for _ in 0..<ringCount {
            var buffer: CVPixelBuffer?
            let status = CVPixelBufferCreate(
                nil, width, height, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
                [kCVPixelBufferIOSurfacePropertiesKey: [:]] as CFDictionary,
                &buffer
            )
            guard status == kCVReturnSuccess, let buffer else {
                return "config=\(result.config) FAILED: CVPixelBufferCreate status=\(status)"
            }
            ring.append(buffer)
        }
        if content == .noise {
            for (i, buf) in ring.enumerated() { fillNoise(buf, seed: UInt64(i &+ 1)) }
        } else {
            // Pre-render the static background on every ring buffer outside
            // the timed loop; in-loop renders only repaint the moving patch.
            for buf in ring { renderScreenFrame(buf, frameIndex: 0) }
        }

        // pts(micros) → submission wall time. Exact matching: pts is passed in
        // microsecond timescale so the callback reports it unchanged.
        let submitTimes = OSAllocatedUnfairLock(initialState: [Int64: UInt64]())
        let latencies = OSAllocatedUnfairLock(initialState: [UInt64]())
        let bytesLock = OSAllocatedUnfairLock(initialState: (total: 0, keyBytes: 0, count: 0))

        do {
            let encoder = try VideoToolboxH264Encoder(
                width: Int32(width),
                height: Int32(height),
                fps: fps,
                bitrateBps: bitrateBps,
                legacy: legacy,
                onFrame: { data, ptsMicros in
                    let now = MediaPipelineMetrics.nowUs()
                    if let submit = submitTimes.withLock({ $0.removeValue(forKey: ptsMicros) }) {
                        latencies.withLock { $0.append(now &- submit) }
                    }
                    bytesLock.withLock { b in
                        b.total += data.count
                        b.count += 1
                        if b.count == 1 { b.keyBytes = data.count }
                    }
                },
                onError: { err in
                    FileHandle.standardError.write(Data("bench encoder error: \(err)\n".utf8))
                }
            )
            result.lowLatencyRateControl = encoder.usesLowLatencyRateControl

            let microsPerFrame = 1_000_000 / Int64(fps)
            let intervalNs = UInt64(1_000_000_000) / UInt64(fps)
            for frame in 0..<frames {
                let frameStart = DispatchTime.now().uptimeNanoseconds
                let buf = ring[frame % ringCount]
                if content == .screen {
                    // Never index 0 here: the background pass already ran.
                    renderScreenFrame(buf, frameIndex: frame + ringCount)
                }
                let ptsMicros = Int64(frame) * microsPerFrame + 1
                submitTimes.withLock { $0[ptsMicros] = MediaPipelineMetrics.nowUs() }
                let submitted = encoder.encode(
                    pixelBuffer: buf,
                    pts: CMTime(value: ptsMicros, timescale: 1_000_000),
                    forceKeyframe: frame == 0
                )
                if submitted {
                    result.submitted += 1
                } else {
                    result.droppedBusy += 1
                    submitTimes.withLock { _ = $0.removeValue(forKey: ptsMicros) }
                }
                let elapsed = DispatchTime.now().uptimeNanoseconds - frameStart
                if elapsed < intervalNs {
                    usleep(UInt32((intervalNs - elapsed) / 1000))
                }
            }
            try? encoder.flush()
            // Small grace period for any trailing async callback.
            usleep(150_000)

            result.latenciesUs = latencies.withLock { $0 }
            let b = bytesLock.withLock { $0 }
            result.encoded = b.count
            result.totalBytes = b.total
            result.firstKeyframeBytes = b.keyBytes
            result.droppedByVideoToolbox = encoder.metrics.snapshot().droppedByVideoToolbox
        } catch {
            return "config=\(result.config) FAILED to create encoder: \(error)"
        }
        return result.report()
    }
}
