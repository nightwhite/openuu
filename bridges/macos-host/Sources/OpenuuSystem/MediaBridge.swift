@preconcurrency import AVFoundation
@preconcurrency import CoreMedia
import Foundation
import os
@preconcurrency import ScreenCaptureKit
@preconcurrency import VideoToolbox

public enum MediaBridgeError: Error {
    case osStatus(String, OSStatus)
    case missingHardwareEncoder
    case displayNotFound(CGDirectDisplayID)
    case captureStopped
}

private func checkOSStatus(_ status: OSStatus, _ label: String) throws {
    guard status == noErr else { throw MediaBridgeError.osStatus(label, status) }
}

/// AVCC → Annex-B conversion with exactly ONE copy of the frame payload.
///
/// Copy accounting (zero-copy audit, see PR):
///   * `CMBlockBufferGetDataPointer` exposes the encoder's AVCC bytes in place —
///     no copy. Non-contiguous block buffers fall back to
///     `CMBlockBufferCreateContiguous` (one extra copy, counted in metrics;
///     VideoToolbox H.264 output is contiguous in practice).
///   * The output must be one contiguous buffer because (a) the IPC schema
///     carries a single base64 blob and (b) IDR frames need SPS/PPS prepended
///     ahead of the slice data, which does not exist contiguously anywhere.
///     One copy is therefore the floor imposed by the current IPC schema.
///   * In-place rewriting of the length prefixes to start codes inside VT's
///     own block buffer was considered and rejected: the mutation is not
///     contractually safe (the block buffer is shared with the encoder) and it
///     still cannot satisfy the IDR contiguity requirement.
///   * Exact output size is known up front: annexB = totalAVCCBytes +
///     (IDR ? 4 + sps + 4 + pps : 0). The 4-byte length prefix is replaced
///     1:1 by the 4-byte start code, so no length scan is needed for sizing.
///
/// `usedContiguousCopy` is set true when the block buffer was not contiguous
/// and the rare extra copy path was taken (for metrics).
func convertSampleToAnnexB(
    _ sample: CMSampleBuffer,
    usedContiguousCopy: UnsafeMutablePointer<Bool>? = nil
) throws -> Data {
    usedContiguousCopy?.pointee = false
    guard let format = sample.formatDescription, let block = sample.dataBuffer else {
        throw MediaBridgeError.osStatus("Missing H.264 sample", -1)
    }
    var nalHeaderLength: Int32 = 0
    var parameterCount = 0
    try checkOSStatus(
        CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
            format,
            parameterSetIndex: 0,
            parameterSetPointerOut: nil,
            parameterSetSizeOut: nil,
            parameterSetCountOut: &parameterCount,
            nalUnitHeaderLengthOut: &nalHeaderLength
        ),
        "H.264 format config"
    )
    guard nalHeaderLength == 4 else {
        throw MediaBridgeError.osStatus("Unexpected H.264 NAL length", -1)
    }

    let attachments = CMSampleBufferGetSampleAttachmentsArray(sample, createIfNecessary: false)
        as? [[String: Any]]
    let isSync = attachments?.first?[kCMSampleAttachmentKey_NotSync as String] as? Bool != true

    // Gather parameter sets for IDR frames without copying them yet.
    var paramSets: [(ptr: UnsafePointer<UInt8>, size: Int)] = []
    var paramBytes = 0
    if isSync {
        for idx in 0..<parameterCount {
            var ptr: UnsafePointer<UInt8>?
            var size = 0
            try checkOSStatus(
                CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                    format,
                    parameterSetIndex: idx,
                    parameterSetPointerOut: &ptr,
                    parameterSetSizeOut: &size,
                    parameterSetCountOut: nil,
                    nalUnitHeaderLengthOut: nil
                ),
                "H.264 parameter set"
            )
            if let ptr, size > 0 {
                paramSets.append((ptr, size))
                paramBytes += 4 + size
            }
        }
    }

    // Zero-copy access to the encoder's AVCC bytes when the block buffer is
    // contiguous (the common case); contiguous copy otherwise.
    let totalLen = CMBlockBufferGetDataLength(block)
    var contiguousBlock: CMBlockBuffer?
    var dataPtr: UnsafeMutablePointer<Int8>?
    var lengthAtOffset = 0
    var status = CMBlockBufferGetDataPointer(block, atOffset: 0, lengthAtOffsetOut: &lengthAtOffset, totalLengthOut: nil, dataPointerOut: &dataPtr)
    if status != kCMBlockBufferNoErr || lengthAtOffset < totalLen {
        var created: CMBlockBuffer?
        guard CMBlockBufferCreateContiguous(
            allocator: nil,
            sourceBuffer: block,
            blockAllocator: nil,
            customBlockSource: nil,
            offsetToData: 0,
            dataLength: 0,
            flags: 0,
            blockBufferOut: &created
        ) == kCMBlockBufferNoErr, let created else {
            throw MediaBridgeError.osStatus("CMBlockBufferCreateContiguous", -2)
        }
        contiguousBlock = created
        usedContiguousCopy?.pointee = true
        lengthAtOffset = 0
        status = CMBlockBufferGetDataPointer(created, atOffset: 0, lengthAtOffsetOut: &lengthAtOffset, totalLengthOut: nil, dataPointerOut: &dataPtr)
        guard status == kCMBlockBufferNoErr, lengthAtOffset >= totalLen else {
            throw MediaBridgeError.osStatus("CMBlockBufferGetDataPointer", status)
        }
    }
    guard let src = dataPtr else {
        throw MediaBridgeError.osStatus("CMBlockBufferGetDataPointer", -3)
    }

    // Single allocation, exact size: one copy of the payload plus the tiny
    // parameter-set preamble on IDR frames. Allocated per frame — reusing
    // scratch across frames would silently corrupt data in the hands of any
    // consumer that reads it after the next frame converts, and malloc of a
    // few tens of KB is nanoseconds against a millisecond-scale encode.
    let outSize = paramBytes + totalLen
    guard let backing = NSMutableData(length: outSize) else {
        throw MediaBridgeError.osStatus("AnnexB allocation", -4)
    }
    let dstBase = backing.mutableBytes.assumingMemoryBound(to: UInt8.self)

    src.withMemoryRebound(to: UInt8.self, capacity: totalLen) { srcBytes in
        var dst = 0
        for ps in paramSets {
            dstBase[dst] = 0; dstBase[dst + 1] = 0; dstBase[dst + 2] = 0; dstBase[dst + 3] = 1
            dst += 4
            memcpy(dstBase.advanced(by: dst), ps.ptr, ps.size)
            dst += ps.size
        }
        memcpy(dstBase.advanced(by: dst), srcBytes, totalLen)
        // Rewrite each 4-byte NAL length prefix in place to the Annex-B start
        // code — same length, so no further copying — while validating lengths.
        var offset = dst
        let end = dst + totalLen
        while offset + 4 <= end {
            let len = (Int(dstBase[offset]) << 24) | (Int(dstBase[offset + 1]) << 16)
                | (Int(dstBase[offset + 2]) << 8) | Int(dstBase[offset + 3])
            dstBase[offset] = 0; dstBase[offset + 1] = 0; dstBase[offset + 2] = 0; dstBase[offset + 3] = 1
            offset += 4
            guard len > 0, len <= end - offset else {
                // Malformed length: mark the frame unusable by zeroing the
                // output length; the caller treats empty output as an error.
                backing.length = 0
                return
            }
            offset += len
        }
        if offset != end {
            backing.length = 0
        }
    }
    if backing.length == 0 {
        throw MediaBridgeError.osStatus("Invalid H.264 NAL size", -5)
    }
    // Read keeps the contiguous fallback buffer alive until after the copy —
    // ARC may otherwise release it early, invalidating the source memory.
    _ = contiguousBlock
    return backing as Data
}

/// Real-time H.264 hardware encoder for interactive remote desktop.
///
/// Parameter rationale (each choice documented; sources: Apple
/// VTCompressionProperties.h header recommendations for "ultra-low-latency
/// conferencing and cloud gaming", and reference/Sunshine
/// src/platform/macos/vt_encoder.mm):
///
///  * EnableLowLatencyRateControl — Apple's header (VTCompressionProperties.h
///    ~L62) lists it first for conferencing/cloud gaming "where every
///    millisecond counts". It enforces infinite GOP, no reordering, High
///    profile, temporal layers (VTCompressionProperties.h ~L1191). Sunshine
///    tries it first and falls back if the session cannot be created
///    (vt_encoder.mm:64-72). Sunshine additionally omits DataRateLimits under
///    LLRC because a hard byte window makes VT drop complex frames
///    (vt_encoder.mm:99-106) — a drop costs far more latency than a byte
///    overshoot does.
///  * RealTime — required for live capture per Apple; already set before.
///  * AllowFrameReordering=false — B frames add a full reorder buffer of
///    latency; also enforced by LLRC. Already set before.
///  * PrioritizeEncodingSpeedOverQuality — recommended by Apple for
///    ultra-low-latency (VTCompressionProperties.h ~L65).
///  * ProfileLevel High_AutoLevel — better compression than Constrained
///    Baseline at equal bitrate (CABAC, 8x8 transform). LLRC forces High
///    anyway (header ~L1194); Sunshine uses High for H.264
///    (vt_encoder.mm:90). NOTE: the hostd SDP currently advertises
///    profile-level-id=42e01f (constrained baseline) — see PR follow-ups.
///  * EnableLTR=false — low-latency sessions otherwise mark frames as
///    long-term references by default and some hardware decoders freeze on
///    them (vt_encoder.mm:78-80). We also never implement the LTR
///    acknowledgement protocol the API contract expects.
///  * MaxKeyFrameInterval=INT_MAX — LLRC implies infinite GOP; mirrored for
///    the fallback path per Sunshine (vt_encoder.mm:114). Recovery instead
///    comes from explicit ForceKeyFrame requests (stream start and client RTCP
///    PLI forwarded by hostd).
///  * ExpectedFrameRate — frame-pacing hint for rate control; capped to the
///    H.264 level 5.2 macroblock rate (Sunshine vt_encoder.mm:540-550).
///  * Colorspace tagging (709 primaries/transfer/matrix) — without tags the
///    decoder guesses; wrong guesses cost either quality or an extra
///    conversion pass downstream (Sunshine apply_colorspace vt_encoder.mm:299).
///  * MaximizePowerEfficiency — deliberately unset (==false): Apple's header
///    scopes it to background offline transcode; interactive sessions are
///    latency-first. Static-frame skipping is the power lever instead.
public final class VideoToolboxH264Encoder: @unchecked Sendable {
    private struct Picture: @unchecked Sendable {
        let image: CVPixelBuffer
        var pts: CMTime
        var number = 0
    }

    private struct Line {
        var newest = 0
        var waiting: Picture?
        var encoding: Int?
        /// Skipped pictures that are still to be handed in again.
        var retries = 0
        var retired = false
    }

    private let session: VTCompressionSession
    /// The size of the pictures it puts out. Larger ones handed in are scaled to it.
    let size: (width: Int, height: Int)
    private let fps: Int32
    private let onFrame: @Sendable (Data, Int64) -> Void
    private let onError: @Sendable (Error) -> Void
    private let line = OSAllocatedUnfairLock(initialState: Line())
    /// VideoToolbox returns only once a picture is encoded when both its sides are multiples of 16.
    /// On a large screen that is 20 ms, and capture must not wait for it.
    private let submitQueue = DispatchQueue(label: "dev.openuu.encoder", qos: .userInteractive)
    private let lowLatencyRateControl: Bool
    /// Pipeline counters for this encoder. Shared with MediaBridge in
    /// production; standalone in benchmarks. Read-only snapshot access.
    public let metrics: MediaPipelineMetrics
    /// Keyframe requests live inside the encoder so a busy-drop does not
    /// consume them (previously MediaBridge's flag was cleared before the
    /// submission attempt, losing the request).
    private let keyframeState = OSAllocatedUnfairLock(initialState: true)
    /// Frames submitted minus frames completed — the real encoder queue depth.
    private let pendingCount = OSAllocatedUnfairLock(initialState: 0)
    /// Tracks parameter-set changes on non-keyframe output: clients only ever
    /// receive SPS/PPS prepended to IDR frames, so a mid-stream format change
    /// must trigger a forced keyframe or the new parameter sets never arrive
    /// (Sunshine vt_encoder.mm:220-227).
    private let lastFormat = OSAllocatedUnfairLock<CMFormatDescription?>(initialState: nil)

    public static func cappedFrameRate(width: Int, height: Int, fps: Int32) -> Int32 {
        // H.264 level 5.2 MaxMBPS, ITU-T H.264 Table A-1: 2,073,600
        // macroblocks/second (Sunshine vt_encoder.mm:545-549).
        let maxMBPS = 2_073_600
        let mbPerFrame = max(1, ((width + 15) / 16) * ((height + 15) / 16))
        let levelLimit = max(1, maxMBPS / mbPerFrame)
        return min(fps, Int32(levelLimit))
    }

    /// The largest size up to the requested one, in the same shape, that hardware encodes as H.264.
    /// Past 4096 pixels or level 5.2's 36,864 macroblocks, Apple silicon takes every frame and returns
    /// none. Intel's driver refuses the session, also above a height of 4080 (read from the driver, not
    /// measured on an Intel Mac).
    static func encodableSize(width: Int, height: Int) -> (width: Int, height: Int) {
        var size = (width: width / 2 * 2, height: height / 2 * 2)
        while size.width > 4096 || size.height > 4080
            || ((size.width + 15) / 16) * ((size.height + 15) / 16) > 36_864 {
            size.width = (size.width - 1) / 16 * 16
            size.height = Int((Double(size.width * height) / Double(width * 2)).rounded()) * 2
        }
        return (max(2, size.width), max(2, size.height))
    }

    public init(
        width: Int32,
        height: Int32,
        fps: Int32 = 60,
        bitrateBps: Int = 4_000_000,
        legacy: Bool = false,
        standardRateControl: Bool = false,
        metrics: MediaPipelineMetrics? = nil,
        onFrame: @escaping @Sendable (Data, Int64) -> Void,
        onError: @escaping @Sendable (Error) -> Void
    ) throws {
        self.size = (Int(width), Int(height))
        self.fps = fps
        self.onFrame = onFrame
        self.onError = onError
        let resolvedMetrics = metrics ?? MediaPipelineMetrics()
        self.metrics = resolvedMetrics

        // Sunshine probes a low-latency-rate-control session first and falls
        // back to standard rate control when unsupported (vt_encoder.mm:64-72).
        // `legacy` skips LLRC entirely: it exists to reproduce the pre-change
        // configuration in the A/B benchmark harness. Tests pass `standardRateControl`
        // to run the fallback of an encoder without LLRC.
        var session: VTCompressionSession?
        var usedLowLatency = false
        if !legacy, !standardRateControl {
            if let llSession = VideoToolboxH264Encoder.createSession(
                width: width, height: height, lowLatency: true
            ) {
                session = llSession
                usedLowLatency = true
            }
        }
        if session == nil {
            session = VideoToolboxH264Encoder.createSession(width: width, height: height, lowLatency: false)
        }
        guard let session else { throw MediaBridgeError.missingHardwareEncoder }
        self.lowLatencyRateControl = usedLowLatency

        if legacy {
            // Exact pre-change property set, for benchmark comparison only.
            let legacyProps: [(CFString, CFTypeRef)] = [
                (kVTCompressionPropertyKey_RealTime, kCFBooleanTrue),
                (kVTCompressionPropertyKey_AllowFrameReordering, kCFBooleanFalse),
                (kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality, kCFBooleanTrue),
                (kVTCompressionPropertyKey_ProfileLevel, kVTProfileLevel_H264_ConstrainedBaseline_AutoLevel),
                (kVTCompressionPropertyKey_ExpectedFrameRate, NSNumber(value: fps)),
                (kVTCompressionPropertyKey_AverageBitRate, NSNumber(value: bitrateBps)),
                (kVTCompressionPropertyKey_MaxKeyFrameInterval, NSNumber(value: fps * 2)),
                (kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration, NSNumber(value: 2)),
            ]
            for (k, v) in legacyProps {
                _ = VTSessionSetProperty(session, key: k, value: v)
            }
        } else {
            // Correctness-critical properties: a silent failure here would
            // break the latency model or the stream, so failures throw.
            let mandatory: [(CFString, CFTypeRef)] = [
                // Apple's ultra-low-latency conferencing/cloud-gaming set
                // (VTCompressionProperties.h recommendations).
                (kVTCompressionPropertyKey_RealTime, kCFBooleanTrue),
                // B frames add a full reorder buffer of latency; also enforced
                // by LLRC (header ~L1192).
                (kVTCompressionPropertyKey_AllowFrameReordering, kCFBooleanFalse),
                // Infinite GOP: keyframes only on demand (Sunshine
                // vt_encoder.mm:114; LLRC enforces this regardless).
                (kVTCompressionPropertyKey_MaxKeyFrameInterval, NSNumber(value: Int32.max)),
                // Frame-rate hint for rate control, capped at the H.264 level
                // 5.2 macroblock rate (Sunshine vt_encoder.mm:540-550).
                (kVTCompressionPropertyKey_ExpectedFrameRate, NSNumber(value: Self.cappedFrameRate(width: Int(width), height: Int(height), fps: fps))),
                (kVTCompressionPropertyKey_AverageBitRate, NSNumber(value: bitrateBps)),
            ]
            for (k, v) in mandatory {
                try checkOSStatus(VTSessionSetProperty(session, key: k, value: v), "VTSessionSetProperty \(k)")
            }
            // Best-effort properties: valuable but optional; individual
            // encoders/session modes reject some of them. Notably
            // PrioritizeEncodingSpeedOverQuality — which Apple's header lists
            // for ultra-low-latency — is REJECTED (-12900) on LLRC sessions
            // (measured on this machine; consistent with Sunshine not setting
            // it at all), so it is only attempted on the fallback path.
            var bestEffort: [(CFString, CFTypeRef)] = [
                // No LTR: client never acknowledges LTR frames and some hw
                // decoders freeze on them (Sunshine vt_encoder.mm:78-80).
                // Best-effort rather than mandatory: encoders that do not know
                // the key would otherwise fail the whole session init, and
                // Sunshine treats it as non-fatal too (vt_encoder.mm:80).
                (kVTCompressionPropertyKey_EnableLTR, kCFBooleanFalse),
                // High profile: better bitrate efficiency than constrained
                // baseline; forced by LLRC anyway (Sunshine vt_encoder.mm:90).
                (kVTCompressionPropertyKey_ProfileLevel, kVTProfileLevel_H264_High_AutoLevel),
                // Tag colorspace so the decoder doesn't guess wrong and pay a
                // conversion pass (Sunshine apply_colorspace, vt_encoder.mm:299-328).
                (kVTCompressionPropertyKey_ColorPrimaries, kCVImageBufferColorPrimaries_ITU_R_709_2),
                (kVTCompressionPropertyKey_TransferFunction, kCVImageBufferTransferFunction_ITU_R_709_2),
                (kVTCompressionPropertyKey_YCbCrMatrix, kCVImageBufferYCbCrMatrix_ITU_R_709_2),
            ]
            if !usedLowLatency {
                bestEffort.append((kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality, kCFBooleanTrue))
                // Standard rate control treats AverageBitRate as a long-term
                // target only; bound each second to the bitrate so bursts
                // don't queue network delay (Sunshine vt_encoder.mm:103-107).
                // Under LLRC this is deliberately omitted — a hard window
                // makes VT drop complex frames, which costs more latency
                // than an overshoot (vt_encoder.mm:99-102).
                bestEffort.append((kVTCompressionPropertyKey_DataRateLimits, Self.secondLimit(bitrateBps)))
            }
            for (k, v) in bestEffort {
                _ = VTSessionSetProperty(session, key: k, value: v)
            }
        }
        try checkOSStatus(VTCompressionSessionPrepareToEncodeFrames(session), "PrepareToEncodeFrames")
        self.session = session
    }

    private static func createSession(width: Int32, height: Int32, lowLatency: Bool) -> VTCompressionSession? {
        var spec: [CFString: Any] = [
            kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder: true,
        ]
        if lowLatency {
            spec[kVTVideoEncoderSpecification_EnableLowLatencyRateControl] = true
        }
        var session: VTCompressionSession?
        let status = VTCompressionSessionCreate(
            allocator: nil,
            width: width,
            height: height,
            codecType: kCMVideoCodecType_H264,
            encoderSpecification: spec as CFDictionary,
            imageBufferAttributes: nil,
            compressedDataAllocator: nil,
            outputCallback: nil,
            refcon: nil,
            compressionSessionOut: &session
        )
        guard status == noErr else { return nil }
        return session
    }

    deinit {
        // The output callback can hold the last reference, and invalidating inside it never returns.
        nonisolated(unsafe) let session = session
        submitQueue.async { VTCompressionSessionInvalidate(session) }
    }

    public var usesLowLatencyRateControl: Bool { lowLatencyRateControl }
    var framesInFlight: Int { pendingCount.withLock { $0 } }

    private static func secondLimit(_ bps: Int) -> CFArray {
        [NSNumber(value: bps / 8), NSNumber(value: 1)] as CFArray
    }

    /// Takes effect with the next picture. The session stays, so no keyframe is due.
    public func setBitrate(_ bps: Int) {
        submitQueue.async { [weak self] in
            guard let self else { return }
            _ = VTSessionSetProperty(session, key: kVTCompressionPropertyKey_AverageBitRate, value: NSNumber(value: bps))
            if !lowLatencyRateControl {
                _ = VTSessionSetProperty(session, key: kVTCompressionPropertyKey_DataRateLimits, value: Self.secondLimit(bps))
            }
        }
    }

    /// Tells the encoder how many pictures a second to budget for.
    func setFrameRate(_ fps: Int32) {
        submitQueue.async { [weak self] in
            guard let self else { return }
            _ = VTSessionSetProperty(session, key: kVTCompressionPropertyKey_ExpectedFrameRate, value: NSNumber(value: fps))
        }
    }

    /// Another encoder takes over the stream. A late picture of the old size from this one would break it.
    func retire() {
        line.withLock {
            $0.retired = true
            $0.waiting = nil
        }
    }

    /// Takes back the pictures that have not begun to be encoded: something else shows what they
    /// hold. The one being encoded still comes out.
    func withdraw() {
        line.withLock {
            // A skipped picture about to be handed in again is no longer the newest.
            $0.newest += 1
            $0.waiting = nil
        }
    }

    public func requestKeyframe() {
        keyframeState.withLock { $0 = true }
    }

    /// True while a keyframe request is waiting for its frame. Capture-side
    /// static gating must let frames through while this holds, otherwise a
    /// request arriving during a static screen would never be served.
    public var hasPendingKeyframeRequest: Bool {
        keyframeState.withLock { $0 }
    }

    /// Hand in the newest picture. Latency-first policy: at most one frame in
    /// flight. While the encoder is busy only the newest picture waits, so
    /// nothing queues up and arrives stale. The last one always goes out,
    /// because the screen may not change again after it.
    public func encode(pixelBuffer: CVPixelBuffer, pts: CMTime, forceKeyframe: Bool) {
        if forceKeyframe { requestKeyframe() }
        handIn(Picture(image: pixelBuffer, pts: pts))
    }

    private func handIn(_ picture: Picture, retry: Bool = false) {
        let replaced = line.withLock { line -> Bool in
            if retry { line.retries -= 1 }
            if line.retired || (retry && picture.number != line.newest) { return false }
            let replaced = line.waiting != nil
            line.newest += 1
            line.waiting = picture
            line.waiting?.number = line.newest
            return replaced
        }
        if replaced { metrics.recordDropBusy() }
        submitQueue.async { [weak self] in self?.submitNext() }
    }

    private func finish(_ picture: Picture) {
        line.withLock { if $0.encoding == picture.number { $0.encoding = nil } }
        submitQueue.async { [weak self] in self?.submitNext() }
    }

    /// Low-latency rate control skips pictures to make up for a large keyframe. It counts pictures,
    /// not time, so on a still screen only handing in the same one again gets it out.
    private func retry(_ picture: Picture) {
        metrics.recordDropVideoToolbox()
        let delayNs = Int(KeyframeRefeedPolicy.delayNs(elapsedNs: 0, targetFPS: fps))
        var again = picture
        again.pts = picture.pts + CMTime(value: CMTimeValue(delayNs), timescale: 1_000_000_000)
        line.withLock { $0.retries += 1 }
        submitQueue.asyncAfter(deadline: .now() + .nanoseconds(delayNs)) { [weak self, again] in
            self?.handIn(again, retry: true)
        }
    }

    private func submitNext() {
        let next = line.withLock { line -> Picture? in
            guard line.encoding == nil, let next = line.waiting else { return nil }
            line.waiting = nil
            line.encoding = next.number
            return next
        }
        guard let picture = next else { return }

        // Consume the keyframe request only now that the frame will really be
        // submitted — a replaced picture must not lose it.
        let wantKeyframe = keyframeState.withLock { requested -> Bool in
            let was = requested
            if was { requested = false }
            return was
        }

        var infoFlags = VTEncodeInfoFlags()
        let frameProps = wantKeyframe ? ([kVTEncodeFrameOptionKey_ForceKeyFrame: true] as CFDictionary) : nil
        pendingCount.withLock { $0 += 1 }
        let submitTimeUs = MediaPipelineMetrics.nowUs()
        let status = VTCompressionSessionEncodeFrame(
            session,
            imageBuffer: picture.image,
            presentationTimeStamp: picture.pts,
            // Duration invalid: static-frame gating makes the input cadence
            // variable, and VT accepts kCMTimeInvalid (Sunshine passes it too,
            // vt_encoder.mm:159).
            duration: .invalid,
            frameProperties: frameProps,
            infoFlagsOut: &infoFlags
        ) { [self] cbStatus, flags, sample in
            defer { finish(picture) }
            let doneUs = MediaPipelineMetrics.nowUs()
            pendingCount.withLock { $0 -= 1 }
            metrics.recordQueueDepth(pendingCount.withLock { $0 })
            guard cbStatus == noErr, let sample, !flags.contains(.frameDropped) else {
                // No output will carry the keyframe request, so restore it.
                if wantKeyframe { keyframeState.withLock { $0 = true } }
                // A skipped picture goes in again. A failed one would only fail again.
                if cbStatus == noErr { retry(picture) }
                return
            }
            do {
                let attachments = CMSampleBufferGetSampleAttachmentsArray(sample, createIfNecessary: false)
                    as? [[String: Any]]
                let sync = attachments?.first?[kCMSampleAttachmentKey_NotSync as String] as? Bool != true

                // Parameter-set changes on non-keyframe output must force an
                // IDR — clients only receive SPS/PPS on keyframes
                // (Sunshine vt_encoder.mm:220-227).
                let formatChanged = lastFormat.withLock { last -> Bool in
                    defer { last = sample.formatDescription }
                    guard !sync, let prev = last, let cur = sample.formatDescription else { return false }
                    return !CFEqual(prev, cur)
                }
                if formatChanged {
                    keyframeState.withLock { $0 = true }
                }

                var usedContiguous = false
                let annexB = try convertSampleToAnnexB(sample, usedContiguousCopy: &usedContiguous)
                if usedContiguous {
                    metrics.recordNonContiguous()
                }
                let micros = CMTimeConvertScale(sample.presentationTimeStamp, timescale: 1_000_000, method: .default).value
                metrics.recordEncoded(
                    bytes: annexB.count,
                    encodeLatencyUs: doneUs &- submitTimeUs,
                    keyframe: sync
                )
                if !line.withLock({ $0.retired }) { onFrame(annexB, micros) }
            } catch {
                metrics.recordAnnexBError()
                onError(error)
            }
        }
        if status != noErr {
            pendingCount.withLock { $0 -= 1 }
            // Submission failed: the keyframe request must not be lost.
            if wantKeyframe { keyframeState.withLock { $0 = true } }
            onError(MediaBridgeError.osStatus("VTCompressionSessionEncodeFrame", status))
            finish(picture)
        } else if infoFlags.contains(.frameDropped) {
            // Dropped synchronously: no output callback will arrive.
            pendingCount.withLock { $0 -= 1 }
            if wantKeyframe { keyframeState.withLock { $0 = true } }
            retry(picture)
            finish(picture)
        }
    }

    /// No picture waits, is being encoded, or is about to be handed in again.
    var idle: Bool {
        line.withLock { $0.waiting == nil && $0.encoding == nil && $0.retries == 0 }
    }

    public func flush() throws {
        // The picture being encoded, then the one that waits.
        for _ in 0..<2 {
            submitQueue.sync {}
            try checkOSStatus(
                VTCompressionSessionCompleteFrames(session, untilPresentationTimeStamp: .invalid),
                "VTCompressionSessionCompleteFrames"
            )
        }
    }

    public static func runHardwareSelfTest() throws -> Int {
        let result = OSAllocatedUnfairLock<(Int, Error?)>(initialState: (0, nil))
        let enc = try VideoToolboxH264Encoder(
            width: 960,
            height: 540,
            onFrame: { data, _ in result.withLock { $0.0 = data.count } },
            onError: { err in result.withLock { $0.1 = err } }
        )
        var buffer: CVPixelBuffer?
        try checkOSStatus(
            CVPixelBufferCreate(
                nil,
                960,
                540,
                kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
                [kCVPixelBufferIOSurfacePropertiesKey: [:]] as CFDictionary,
                &buffer
            ),
            "CVPixelBufferCreate"
        )
        if let buffer {
            enc.encode(pixelBuffer: buffer, pts: .zero, forceKeyframe: true)
            try enc.flush()
        }
        let (bytes, failure) = result.withLock { $0 }
        if let failure { throw failure }
        return bytes
    }

    /// The first encoder a process makes takes well over a second while the hardware encoder loads; the
    /// later ones take a few milliseconds. Making one at launch, off the main thread, keeps that load out of
    /// the first picture. Best effort: a session that fails here fails again, with its error, when used.
    public static func warmUp() {
        _ = try? VideoToolboxH264Encoder(width: 320, height: 240, onFrame: { _, _ in }, onError: { _ in })
    }
}

/// Pure refeed decisions kept outside `MediaBridge` so the hosted CI profile
/// can verify them without constructing a hardware encoder.
enum KeyframeRefeedPolicy {
    static func delayNs(elapsedNs: UInt64, targetFPS: Int32) -> UInt64 {
        let minIdleNs = 2 * (1_000_000_000 / UInt64(max(targetFPS, 1)))
        return elapsedNs >= minIdleNs ? 0 : minIdleNs - elapsedNs
    }

    static func canRefeed(
        retainedEncoder: ObjectIdentifier,
        activeEncoder: ObjectIdentifier,
        expectedEncoder: ObjectIdentifier? = nil,
        requirePendingKeyframe: Bool,
        hasPendingKeyframe: Bool
    ) -> Bool {
        retainedEncoder == activeEncoder
            && (expectedEncoder == nil || expectedEncoder == activeEncoder)
            && (!requirePendingKeyframe || hasPendingKeyframe)
    }

    static func refeedPtsUs(nowUs: Int64, lastSubmittedPtsUs: Int64) -> Int64 {
        max(nowUs, lastSubmittedPtsUs + 1)
    }
}

public final class MediaBridge: NSObject, SCStreamOutput, SCStreamDelegate, @unchecked Sendable {
    private struct Captured {
        let image: CVPixelBuffer
        let pts: CMTime
        var encoder: VideoToolboxH264Encoder
        let entryUs: UInt64
    }

    private struct MutableState {
        var stream: SCStream?
        var config: SCStreamConfiguration?
        var encoder: VideoToolboxH264Encoder?
        var windowOnly = false
        var displayID: CGDirectDisplayID?
        var filter: SCContentFilter?
        var endedBySystem = false
        var videoWidth: Int?
    }

    public let metrics = MediaPipelineMetrics()
    private let state = OSAllocatedUnfairLock(initialState: MutableState())
    private let videoQueue = DispatchQueue(label: "dev.openuu.capture.video", qos: .userInteractive)
    private let onVideoFrame: @Sendable (Data, Int64) -> Void
    private let onError: @Sendable (Error) -> Void
    /// Static-frame gating: ScreenCaptureKit frame-status driven, zero pixel
    /// reads. See StaticFrameGate for why CPU pixel-diffing was measured and
    /// rejected (~3.7ms per lock on live capture IOSurfaces).
    private let staticGate = StaticFrameGate()
    /// Zero-copy retained last complete frame plus a 1 Hz re-feed timer.
    /// Rationale (reference/crossdesk screen_capturer_sck_impl.mm:1064-1075,
    /// `kIdleRefreshInterval`): when the screen is static SCK delivers nothing
    /// at all, so a keyframe request (packet-loss recovery) or a joining
    /// client would wait indefinitely for content to change. Re-submitting
    /// the retained frame once a second costs a tiny skip-macroblock P-frame
    /// in the common case, and gives forced keyframes a frame to ride on.
    /// The retain is pointer-only — no copy (the pool depth of 8 absorbs the
    /// one extra held surface).
    private var lastFrame: (image: CVPixelBuffer, encoder: VideoToolboxH264Encoder)?
    private var lastEncodeUptimeNs: UInt64 = 0
    private var lastSubmittedPtsUs: Int64 = 0
    private var idleTimer: DispatchSourceTimer?
    /// Re-feed interval. 1s matches crossdesk's kIdleRefreshInterval; it is a
    /// bandwidth/power tradeoff knob, not a latency path. Instance-settable
    /// before start() — the benchmark harness uses small values to exercise
    /// the mechanism on machines whose screens never go fully idle.
    public var idleRefeedIntervalNs: UInt64 = 1_000_000_000
    /// Whether desktop pictures include the pointer. Takes effect at the next start or reconfigure.
    var showsPointer = true
    /// Whether the controller reads the lossless screen stream (`ScreenStream`). Desktop only.
    private(set) var screenCodec = false
    private let onScreenFrame: @Sendable (Data, Int64) -> Void
    /// Only on `videoQueue`.
    private var screen: ScreenStream?
    private var screenTimer: DispatchSourceTimer?
    /// How often the lossless stream is ticked besides by its own events. Set before the capture starts.
    var screenTickInterval: DispatchTimeInterval = .milliseconds(30)
    /// The newest captured picture the lossless stream has yet to take, with all that changed since
    /// the last one it took. Only on `videoQueue`.
    private var captured: Captured?
    private var takesCaptured = false
    /// The size the desktop is captured at for the lossless stream, which shows it as it is, while
    /// the video may be smaller. Set before the capture starts or changes.
    var fullSize: (width: Int, height: Int)?
    /// Capture+encode frame-rate target. Configurable for the benchmark.
    public private(set) var targetFPS: Int32 = 60

    public init(
        onVideoFrame: @escaping @Sendable (Data, Int64) -> Void,
        onError: @escaping @Sendable (Error) -> Void,
        onScreenFrame: @escaping @Sendable (Data, Int64) -> Void = { _, _ in }
    ) {
        self.onScreenFrame = onScreenFrame
        self.onVideoFrame = onVideoFrame
        self.onError = onError
        super.init()
    }

    public func setBitrate(_ bps: Int) {
        state.withLock { $0.encoder }?.setBitrate(bps)
    }

    /// The size of the pictures now captured.
    var pictureSize: (width: Int, height: Int)? {
        state.withLock { current in current.config.map { ($0.width, $0.height) } }
    }

    /// The width of the video that went out last. Nil when none has gone to this controller yet.
    var lastVideoWidth: Int? { state.withLock { $0.videoWidth } }

    func noteVideo(width: Int?) { state.withLock { $0.videoWidth = width } }

    /// The size of the video now sent.
    var videoSize: (width: Int, height: Int)? {
        state.withLock { $0.encoder?.size }
    }

    /// Sends the video at another size while the capture stays as it is: the encoder scales the
    /// pictures. Costs a keyframe, but no pause in the capture.
    func resizeVideo(width: Int, height: Int, bitrateBps: Int) throws {
        let size = VideoToolboxH264Encoder.encodableSize(width: width, height: height)
        let next = try VideoToolboxH264Encoder(
            width: Int32(size.width), height: Int32(size.height), fps: targetFPS,
            bitrateBps: bitrateBps, metrics: metrics, onFrame: onVideoFrame, onError: onError
        )
        try state.withLock { current in
            guard current.stream != nil else { throw MediaBridgeError.captureStopped }
            current.encoder?.retire()
            current.encoder = next
        }
        next.requestKeyframe()
        videoQueue.async {
            // The retained picture is of the capture's size, which any encoder takes.
            if let frame = self.lastFrame { self.lastFrame = (frame.image, next) }
            self.refeedLastFrameOnVideoQueue(expectedEncoder: next, requirePendingKeyframe: true, recordAsIdle: false)
        }
    }

    /// Sends more or fewer pictures a second. The size stays, so no keyframe is due.
    func setFrameRate(_ fps: Int32) async throws {
        let running = state.withLock { current -> (SCStream, SCStreamConfiguration, VideoToolboxH264Encoder?)? in
            guard let stream = current.stream, let config = current.config else { return nil }
            return (stream, config, current.encoder)
        }
        guard let (stream, config, encoder) = running, fps != targetFPS else { return }
        config.minimumFrameInterval = Self.frameInterval(fps)
        try await stream.updateConfiguration(config)
        targetFPS = fps
        encoder?.setFrameRate(fps)
    }

    public func requestKeyframe() {
        let encoder = state.withLock { $0.encoder }
        guard let encoder else { return }
        encoder.requestKeyframe()
        // When the screen is static, ScreenCaptureKit delivers no new frames;
        // re-submit the retained surface on videoQueue right away instead of
        // waiting for the 1 Hz idle timer. On an actively updating screen,
        // defer by ~2 frame intervals so the imminent live frame carries the
        // IDR with fresh pixels (avoiding a redundant stale IDR), while a
        // screen that just went static still recovers in ~33 ms.
        videoQueue.async { [weak self] in
            guard let self else { return }
            let now = DispatchTime.now().uptimeNanoseconds
            let elapsedNs = now >= self.lastEncodeUptimeNs ? now - self.lastEncodeUptimeNs : 0
            let delayNs = KeyframeRefeedPolicy.delayNs(elapsedNs: elapsedNs, targetFPS: self.targetFPS)
            if delayNs == 0 {
                self.refeedLastFrameOnVideoQueue(
                    expectedEncoder: encoder,
                    requirePendingKeyframe: true,
                    recordAsIdle: false
                )
            } else {
                self.videoQueue.asyncAfter(deadline: .now() + .nanoseconds(Int(delayNs))) { [weak self] in
                    self?.refeedLastFrameOnVideoQueue(
                        expectedEncoder: encoder,
                        requirePendingKeyframe: true,
                        recordAsIdle: false
                    )
                }
            }
        }
    }

    /// Must execute on `videoQueue`. Re-submits the retained last captured
    /// surface with a strictly advancing PTS, only if it belongs to the
    /// currently active encoder.
    private func refeedLastFrameOnVideoQueue(
        expectedEncoder: VideoToolboxH264Encoder? = nil,
        requirePendingKeyframe: Bool,
        recordAsIdle: Bool
    ) {
        // While the lossless stream works it is the only picture, and video never goes out.
        if let screen, !screen.failed { return }
        guard let frame = lastFrame,
              let encoder = state.withLock({ $0.encoder })
        else { return }
        guard KeyframeRefeedPolicy.canRefeed(
            retainedEncoder: ObjectIdentifier(frame.encoder),
            activeEncoder: ObjectIdentifier(encoder),
            expectedEncoder: expectedEncoder.map(ObjectIdentifier.init),
            requirePendingKeyframe: requirePendingKeyframe,
            hasPendingKeyframe: encoder.hasPendingKeyframeRequest
        ) else { return }
        encodeRetained(frame.image, with: encoder)
        if recordAsIdle {
            metrics.recordIdleRefeed()
        }
    }

    /// Must execute on `videoQueue`. A synthetic, monotonically advancing pts: downstream converts
    /// pts deltas into RTP timestamps, so a picture sent again must not reuse its original pts (a
    /// zero delta would look like a duplicate). Only deltas matter, never the absolute epoch.
    private func encodeRetained(_ image: CVPixelBuffer, with encoder: VideoToolboxH264Encoder) {
        let now = DispatchTime.now().uptimeNanoseconds
        let ptsUs = KeyframeRefeedPolicy.refeedPtsUs(nowUs: Int64(now / 1_000), lastSubmittedPtsUs: lastSubmittedPtsUs)
        let pts = CMTime(value: ptsUs, timescale: 1_000_000)
        encoder.encode(pixelBuffer: image, pts: pts, forceKeyframe: false)
        noteVideo(width: encoder.size.width)
        lastEncodeUptimeNs = now
        lastSubmittedPtsUs = ptsUs
    }

    /// Sends the lossless screen stream beside the video, or stops. The capture changes to BGRA,
    /// which the codec reads; the video encoder takes either. The codec takes pictures only once the
    /// capture delivers BGRA, and a change that the capture refuses leaves the stream as it was.
    func setScreenCodec(_ enabled: Bool) async throws {
        guard enabled != screenCodec else { return }
        let running = state.withLock { current -> (SCStream, SCStreamConfiguration)? in
            guard !current.windowOnly, let stream = current.stream, let config = current.config else { return nil }
            return (stream, config)
        }
        guard let (stream, config) = running else {
            screenCodec = enabled
            videoQueue.async { self.installScreenStream(false) }
            return
        }
        if enabled {
            Self.setPixels(of: config, lossless: true)
            do {
                try await stream.updateConfiguration(config)
            } catch {
                Self.setPixels(of: config, lossless: false)
                throw error
            }
            screenCodec = true
            videoQueue.async { self.installScreenStream(true, size: (config.width, config.height)) }
        } else {
            screenCodec = false
            videoQueue.async { self.installScreenStream(false) }
            Self.setPixels(of: config, lossless: false)
            do {
                try await stream.updateConfiguration(config)
            } catch {
                // The capture is still BGRA, which the video encoder takes too.
                Self.setPixels(of: config, lossless: true)
                throw error
            }
        }
    }

    /// What the controller received of the lossless stream.
    func screenAcknowledged(_ seq: UInt32) {
        videoQueue.async {
            guard let screen = self.screen else { return }
            screen.acknowledged(seq, now: Self.seconds())
            self.tickScreen()
        }
    }

    /// The controller lacks these frames of the lossless stream.
    func screenResend(first: UInt32, last: UInt32) {
        videoQueue.async {
            self.screen?.resend(first: first, last: last)
            self.tickScreen()
        }
    }

    /// The controller can make nothing of the lossless stream as it is.
    func screenRestart() {
        videoQueue.async {
            self.screen?.refresh()
            self.tickScreen()
        }
    }

    private static func seconds() -> Double {
        Double(DispatchTime.now().uptimeNanoseconds) / 1e9
    }

    private static func setPixels(of config: SCStreamConfiguration, lossless: Bool) {
        if lossless {
            // sRGB on both ends: the codec carries the values as they are.
            config.pixelFormat = kCVPixelFormatType_32BGRA
            config.colorSpaceName = CGColorSpace.sRGB
        } else {
            // NV12 video-range: what VideoToolbox encodes natively — capture hands
            // the buffer straight to the encoder with no format conversion.
            config.pixelFormat = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
        }
    }

    /// Must execute on `videoQueue`.
    private func installScreenStream(_ install: Bool, size: (width: Int, height: Int)? = nil) {
        screenTimer?.cancel()
        screenTimer = nil
        screen = nil
        captured = nil
        guard install else { return }
        let onScreenFrame = onScreenFrame
        let stream = ScreenStream { data in
            onScreenFrame(data, Int64(DispatchTime.now().uptimeNanoseconds / 1_000))
        }
        if let size { stream.prepare(width: size.width, height: size.height) }
        screen = stream
        let timer = DispatchSource.makeTimerSource(queue: videoQueue)
        timer.schedule(deadline: .now() + screenTickInterval, repeating: screenTickInterval)
        timer.setEventHandler { [weak self] in self?.tickScreen() }
        screenTimer = timer
        timer.resume()
        // The capture may have given its first picture for the codec before this, and it went as video. On a screen at
        // rest no other comes.
        if let last = lastFrame?.image, !stream.picture(last) { tickScreen() }
    }

    /// Must execute on `videoQueue`.
    private func takeCaptured() {
        takesCaptured = false
        guard let picture = captured else { return }
        captured = nil
        // The lossless stream takes the change first, and says whether video must carry it too.
        if let screen, !screen.picture(picture.image) {
            lastFrame = (picture.image, picture.encoder)
            lastEncodeUptimeNs = DispatchTime.now().uptimeNanoseconds
            // Made at once: the codec's tick comes up to a whole interval later.
            tickScreen()
            return
        }
        submit(picture.image, pts: picture.pts, to: picture.encoder, entryUs: picture.entryUs)
    }

    /// Must execute on `videoQueue`.
    private func submit(_ image: CVPixelBuffer, pts: CMTime, to encoder: VideoToolboxH264Encoder, entryUs: UInt64) {
        encoder.encode(pixelBuffer: image, pts: pts, forceKeyframe: false)
        noteVideo(width: encoder.size.width)
        metrics.recordSubmit(captureToSubmitUs: MediaPipelineMetrics.nowUs() &- entryUs)
        // Retain for idle/PLI re-feed (pointer-only, no copy) tagged
        // with its encoder and stamp liveness for the timer. All live
        // on videoQueue — no lock.
        lastFrame = (image, encoder)
        lastEncodeUptimeNs = DispatchTime.now().uptimeNanoseconds
        lastSubmittedPtsUs = max(lastSubmittedPtsUs,
                                 CMTimeConvertScale(pts, timescale: 1_000_000, method: .default).value)
    }

    /// Must execute on `videoQueue`.
    private func tickScreen() {
        guard let image = screen?.tick(now: Self.seconds()),
              let encoder = state.withLock({ $0.encoder }) else { return }
        encodeRetained(image, with: encoder)
    }

    /// Says what a captured picture holds. The capture is BGRA only as sRGB, and the video encoder
    /// keeps the tones only of a picture that says so: untagged, mid greys come out lighter.
    static func tagCaptured(_ image: CVPixelBuffer) {
        guard CVPixelBufferGetPixelFormatType(image) == kCVPixelFormatType_32BGRA,
              let space = CGColorSpace(name: CGColorSpace.sRGB) else { return }
        CVBufferSetAttachment(image, kCVImageBufferCGColorSpaceKey, space, .shouldPropagate)
    }

    /// Whether the static-frame gate must encode a picture although the screen is static: a pending video
    /// keyframe asks for it only when video is what goes out.
    static func forcesEncode(keyframeRequested: Bool, takenByLossless: Bool) -> Bool {
        keyframeRequested && !takenByLossless
    }

    /// Tests: the lossless stream begins on a running capture.
    func beginScreenStreamForTests(width: Int, height: Int) {
        videoQueue.async { self.installScreenStream(true, size: (width, height)) }
    }

    /// Tests: a picture the capture hands over, as `didOutputSampleBuffer` hands it on.
    func handOverCaptureForTests(_ image: CVPixelBuffer, encoder: VideoToolboxH264Encoder) {
        beginScreenStreamForTests(width: CVPixelBufferGetWidth(image), height: CVPixelBufferGetHeight(image))
        nonisolated(unsafe) let image = image
        videoQueue.async {
            self.captured = Captured(image: image, pts: .zero, encoder: encoder, entryUs: 0)
            self.takeCaptured()
        }
    }

    /// Tests: the capture has changed, as at the end of `reconfigure`, while `waiting` waits to be taken.
    func goOnForTests(with encoder: VideoToolboxH264Encoder, newSize: (width: Int, height: Int)?,
                      waiting: CVPixelBuffer? = nil) {
        state.withLock { $0.encoder = encoder }
        videoQueue.sync {
            self.captured = waiting.map { Captured(image: $0, pts: .zero, encoder: encoder, entryUs: 0) }
            self.goOn(with: encoder, newSize: newSize)
            self.takeCaptured()
        }
    }

    internal func seedForKeyframeRefeedTest(
        encoder: VideoToolboxH264Encoder,
        lastFrame: CVPixelBuffer,
        lastPtsUs: Int64,
        lastEncodeAgeNs: UInt64 = 1_000_000_000
    ) {
        state.withLock { $0.encoder = encoder }
        videoQueue.sync {
            let now = DispatchTime.now().uptimeNanoseconds
            self.lastFrame = (lastFrame, encoder)
            self.lastEncodeUptimeNs = now > lastEncodeAgeNs ? now - lastEncodeAgeNs : 0
            self.lastSubmittedPtsUs = lastPtsUs
        }
    }

    public func start(displayID: CGDirectDisplayID, encodeWidth: Int, encodeHeight: Int, bitrateBps: Int = 4_000_000, fps: Int32 = 60, excludingWindowIDs: [CGWindowID] = []) async throws {
        await stop()
        targetFPS = fps
        // The content list is a round trip to ScreenCaptureKit, and the encoder is made meanwhile.
        async let content = Self.desktopFilter(displayID: displayID, excludingWindowIDs: excludingWindowIDs)
        let (config, video) = desktopConfig(encodeWidth: encodeWidth, encodeHeight: encodeHeight, fps: fps)
        let encoder = try makeEncoder(size: video, fps: fps, bitrateBps: bitrateBps)
        let filter = try await content
        try await startCapture(filter: filter, config: config, encoder: encoder, displayID: displayID)
    }

    /// The filter for a desktop capture, leaving out the privacy screen covers. ScreenCaptureKit can
    /// list a new window a moment after it is ordered on screen, so a missing one is looked for
    /// again briefly; covers that never appear are an error, never a capture with them in it.
    private static func desktopFilter(displayID: CGDirectDisplayID, excludingWindowIDs: [CGWindowID]) async throws -> SCContentFilter {
        let coverIDs = excludingWindowIDs
        let attempts = coverIDs.isEmpty ? 1 : PrivacyWindowListing.listingAttempts
        let outcome: PrivacyWindowListing.Outcome<(SCDisplay, [SCWindow])> = await PrivacyWindowListing.until(
            attempts: attempts,
            pause: { try? await Task.sleep(for: PrivacyWindowListing.listingPause) }
        ) { () -> PrivacyWindowListing.Outcome<(SCDisplay, [SCWindow])> in
            do {
                let content = try await SCShareableContent.excludingDesktopWindows(false, onScreenWindowsOnly: false)
                guard let display = content.displays.first(where: { $0.displayID == displayID }) else {
                    return .again(MediaBridgeError.displayNotFound(displayID))
                }
                guard let excluded = PrivacyWindowListing.select(content.windows, covering: coverIDs, windowID: \.windowID) else {
                    return .again(PrivacyScreenError.windowsNotListed(coverIDs))
                }
                return .done((display, excluded))
            } catch {
                return .again(coverIDs.isEmpty ? error : PrivacyScreenError.exclusionUnavailable("\(error)"))
            }
        }
        switch outcome {
        case let .done((display, excluded)):
            return SCContentFilter(display: display, excludingWindows: excluded)
        case let .again(error):
            throw error
        }
    }

    func startWindow(_ window: SCWindow, bitrateBps: Int, fps: Int32 = 60) async throws {
        targetFPS = fps
        let filter = SCContentFilter(desktopIndependentWindow: window)
        let size = try WindowPair.pixels(for: window.frame, scale: CGFloat(filter.pointPixelScale))
        let video = VideoToolboxH264Encoder.encodableSize(width: size.width, height: size.height)
        let config = makeStreamConfig(width: video.width, height: video.height, fps: targetFPS)
        Self.setPixels(of: config, lossless: false)
        config.ignoreShadowsSingleWindow = true
        config.captureResolution = .best
        // Keep the whole normalized input rectangle mapped to the window even
        // when NV12 rounding trims one pixel from the destination.
        config.preservesAspectRatio = false
        if #available(macOS 14.2, *) { config.includeChildWindows = false }
        let encoder = try makeEncoder(size: (config.width, config.height), fps: targetFPS, bitrateBps: bitrateBps)
        try await startCapture(filter: filter, config: config, encoder: encoder)
    }

    /// `encoder` is made for the video, which is the size of the pictures unless the capture is larger.
    private func makeEncoder(size: (width: Int, height: Int), fps: Int32, bitrateBps: Int) throws -> VideoToolboxH264Encoder {
        try VideoToolboxH264Encoder(
            width: Int32(size.width), height: Int32(size.height), fps: fps,
            bitrateBps: bitrateBps, metrics: metrics, onFrame: onVideoFrame, onError: onError
        )
    }

    private func startCapture(filter: SCContentFilter, config: SCStreamConfiguration,
                              encoder: VideoToolboxH264Encoder, displayID: CGDirectDisplayID? = nil) async throws {
        let stream = SCStream(filter: filter, configuration: config, delegate: self)
        try stream.addStreamOutput(self, type: .screen, sampleHandlerQueue: videoQueue)
        let next = MutableState(stream: stream, config: config, encoder: encoder, windowOnly: filter.style == .window, displayID: displayID, filter: filter)
        // A static window can deliver its only complete frame before startCapture returns.
        encoder.requestKeyframe()
        let lossless = screenCodec && filter.style != .window
        videoQueue.async { self.installScreenStream(lossless, size: lossless ? (config.width, config.height) : nil) }
        state.withLock { $0 = next }
        do {
            try await stream.startCapture()
            startIdleRefeedTimer()
        } catch {
            await stop()
            throw error
        }
    }

    /// Arm the 1 Hz idle re-feed on the capture queue. Fires only when no
    /// frame has been encoded for a full interval — i.e. exactly when the
    /// screen is static and the pipeline would otherwise go silent — or while a
    /// keyframe request is still pending.
    private func startIdleRefeedTimer() {
        videoQueue.async {
            self.idleTimer?.cancel()
            if self.lastFrame == nil {
                self.lastEncodeUptimeNs = DispatchTime.now().uptimeNanoseconds
            }
            let timer = DispatchSource.makeTimerSource(queue: self.videoQueue)
            timer.schedule(
                deadline: .now() + .nanoseconds(Int(self.idleRefeedIntervalNs)),
                repeating: .nanoseconds(Int(self.idleRefeedIntervalNs))
            )
            timer.setEventHandler { [weak self] in
                guard let self else { return }
                let now = DispatchTime.now().uptimeNanoseconds
                let elapsedNs = now >= self.lastEncodeUptimeNs ? now - self.lastEncodeUptimeNs : 0
                let isIdle = elapsedNs >= self.idleRefeedIntervalNs
                self.refeedLastFrameOnVideoQueue(
                    requirePendingKeyframe: !isIdle,
                    recordAsIdle: isIdle
                )
            }
            self.idleTimer = timer
            timer.resume()
        }
    }

    public func reconfigure(displayID: CGDirectDisplayID, encodeWidth: Int, encodeHeight: Int, bitrateBps: Int = 4_000_000, fps: Int32 = 60, excludingWindowIDs: [CGWindowID] = []) async throws {
        guard let existing = state.withLock({ $0.stream }) else { throw MediaBridgeError.captureStopped }
        async let content = Self.desktopFilter(displayID: displayID, excludingWindowIDs: excludingWindowIDs)
        let (config, video) = desktopConfig(encodeWidth: encodeWidth, encodeHeight: encodeHeight, fps: fps)
        let nextEncoder = try makeEncoder(size: video, fps: fps, bitrateBps: bitrateBps)
        let filter = try await content
        let previous = state.withLock { $0.filter }
        let size = (width: config.width, height: config.height)
        let resized = pictureSize.map { $0 != size } ?? false
        try await existing.updateContentFilter(filter)
        do {
            try await existing.updateConfiguration(config)
        } catch {
            // The new filter stays only with the configuration it goes with.
            if let previous { try? await existing.updateContentFilter(previous) }
            throw error
        }
        try state.withLock { current in
            guard current.stream === existing else { throw MediaBridgeError.captureStopped }
            current.encoder?.retire()
            current.encoder = nextEncoder
            current.config = config
            current.displayID = displayID
            current.filter = filter
        }
        targetFPS = fps
        nextEncoder.requestKeyframe()
        // Drop the retained buffer promptly; encoder identity tagging on
        // `lastFrame` already prevents refeed from feeding it to `nextEncoder`
        // before this block executes.
        videoQueue.async { self.goOn(with: nextEncoder, newSize: resized ? size : nil) }
    }

    /// Must execute on `videoQueue`, once the running capture has changed. What is kept of it shows an earlier size or
    /// filter and never goes out again. Only a picture of the new size is kept: it can come before the change is
    /// through, and on a screen at rest no other comes.
    private func goOn(with encoder: VideoToolboxH264Encoder, newSize: (width: Int, height: Int)?) {
        func isNew(_ image: CVPixelBuffer?) -> Bool {
            guard let image, let newSize else { return false }
            return (CVPixelBufferGetWidth(image), CVPixelBufferGetHeight(image)) == newSize
        }
        lastEncodeUptimeNs = DispatchTime.now().uptimeNanoseconds
        if isNew(captured?.image) { captured?.encoder = encoder } else { captured = nil }
        if isNew(lastFrame?.image) {
            lastFrame?.encoder = encoder
            refeedLastFrameOnVideoQueue(expectedEncoder: encoder, requirePendingKeyframe: true, recordAsIdle: false)
        } else {
            lastFrame = nil
            screen?.forget()
        }
    }

    /// Changes which windows the running desktop capture leaves out. Window captures keep their
    /// own filter and are not touched.
    func updateExclusion(_ windowIDs: [CGWindowID]) async throws {
        let current = state.withLock { current -> (SCStream, CGDirectDisplayID)? in
            guard let stream = current.stream, !current.windowOnly, let displayID = current.displayID else {
                return nil
            }
            return (stream, displayID)
        }
        guard let (existing, displayID) = current else { throw MediaBridgeError.captureStopped }
        let filter = try await Self.desktopFilter(displayID: displayID, excludingWindowIDs: windowIDs)
        guard state.withLock({ $0.stream === existing && !$0.windowOnly }) else {
            throw MediaBridgeError.captureStopped
        }
        try await existing.updateContentFilter(filter)
        state.withLock { if $0.stream === existing { $0.filter = filter } }
        videoQueue.async {
            self.lastFrame = nil
            self.captured = nil
            self.screen?.forget()
            self.lastEncodeUptimeNs = DispatchTime.now().uptimeNanoseconds
        }
        requestKeyframe()
    }

    var isCapturing: Bool { state.withLock { $0.stream != nil } }
    /// The last capture was ended by trouble in the system: nobody stopped it.
    var endedBySystem: Bool { state.withLock { $0.stream == nil && $0.endedBySystem } }

    // Both explicit stops and macOS ending sharing must retire the encoder
    // and cached frame. A late callback must leave a newer stream alone.
    private func detachStream(matching expected: SCStream? = nil) -> SCStream? {
        state.withLock { s in
            if let expected, s.stream !== expected { return nil }
            let previous = s.stream
            s.encoder?.retire()
            s = MutableState()
            videoQueue.async {
                self.idleTimer?.cancel()
                self.idleTimer = nil
                self.installScreenStream(false)
                self.lastFrame = nil
                self.lastSubmittedPtsUs = 0
            }
            return previous
        }
    }

    public func stop() async {
        if let active = detachStream() { try? await active.stopCapture() }
    }

    /// Slightly below the exact interval: an interval of exactly 1/fps beats against WindowServer's
    /// delivery clock and suppresses frames that arrive marginally early (Sunshine sc_capture.mm:269-272).
    static func frameInterval(_ fps: Int32) -> CMTime {
        CMTime(value: 9, timescale: fps * 10)
    }

    /// A capture of the desktop and the size of the video made from it. The lossless stream shows the desktop at its full
    /// size, and only the video is held to what hardware encodes.
    func desktopConfig(encodeWidth: Int, encodeHeight: Int, fps: Int32) -> (config: SCStreamConfiguration, video: (width: Int, height: Int)) {
        let video = VideoToolboxH264Encoder.encodableSize(width: encodeWidth, height: encodeHeight)
        let captured = fullSize ?? video
        return (makeStreamConfig(width: captured.width, height: captured.height, fps: fps), video)
    }

    func makeStreamConfig(width: Int, height: Int, fps: Int32) -> SCStreamConfiguration {
        let config = SCStreamConfiguration()
        config.width = width
        config.height = height
        config.scalesToFit = true
        Self.setPixels(of: config, lossless: screenCodec)
        config.minimumFrameInterval = Self.frameInterval(fps)
        config.showsCursor = showsPointer
        // WindowServer only delivers while it has a free surface, so the pool
        // must exceed what the pipeline holds at once (in-flight capture frame
        // + the buffer VT retains while encoding). 8 is the documented maximum
        // (Sunshine sc_capture.mm:273-277); 4 was marginal once VT pipelining
        // is enabled.
        config.queueDepth = 8
        return config
    }

    public func stream(_ stream: SCStream, didStopWithError error: Error) {
        guard detachStream(matching: stream) != nil else { return }
        let system = Self.endedBySystem(error)
        state.withLock { if $0.stream == nil { $0.endedBySystem = system } }
        onError(error)
    }

    /// Only the codes of trouble in the system. Any other, the person's own stop among them,
    /// counts as meant.
    static func endedBySystem(_ error: Error) -> Bool {
        let error = error as NSError
        guard error.domain == SCStreamErrorDomain else { return false }
        // Connection to the capture service invalid or interrupted, internal error, no display
        // list, capture source gone, stream stopped by the system (SCError.h, -3821 is macOS 15's).
        return [-3804, -3805, -3811, -3814, -3815, -3821].contains(error.code)
    }

    /// The person's own stop. A window pair's stream also ends when its window does, so unlike a
    /// desktop capture it takes no other code to be meant.
    static func stoppedByUser(_ error: Error) -> Bool {
        let error = error as NSError
        return error.domain == SCStreamErrorDomain && error.code == SCStreamError.Code.userStopped.rawValue
    }

    public func stream(_ stream: SCStream, didOutputSampleBuffer sample: CMSampleBuffer, of type: SCStreamOutputType) {
        switch type {
        case .screen:
            guard let attachments = CMSampleBufferGetSampleAttachmentsArray(sample, createIfNecessary: false)
                    as? [[SCStreamFrameInfo: Any]],
                  let statusRaw = attachments.first?[.status] as? Int
            else { return }
            let (encoder, windowOnly) = state.withLock { current in
                (current.stream === stream ? current.encoder : nil, current.windowOnly)
            }
            guard let activeEncoder = encoder else { return }
            if windowOnly, statusRaw != SCFrameStatus.complete.rawValue {
                // Blank/suspended frames often have no image buffer. A PLI or idle
                // timer must not re-feed the last visible contents of that window.
                if statusRaw != SCFrameStatus.idle.rawValue { lastFrame = nil }
                return
            }
            guard let image = sample.imageBuffer else { return }
            metrics.recordCapture()
            let captureEntryUs = MediaPipelineMetrics.nowUs()

            // Static-screen gating on SCK frame status — no pixel reads.
            // A pending keyframe request overrides content skipping (but never
            // fabricates pixels that do not exist).
            let verdict = staticGate.evaluate(
                statusRaw: statusRaw,
                hasPixels: true, // image non-nil already guaranteed above
                forceEncode: Self.forcesEncode(keyframeRequested: activeEncoder.hasPendingKeyframeRequest,
                                               takenByLossless: screen?.failed == false && !windowOnly)
            )
            switch verdict {
            case .skipNoNewContent:
                metrics.recordSkipIdleStatus()
                return
            case .skipNoPixels:
                return
            case .encode:
                break
            }

            Self.tagCaptured(image)
            if screen != nil, !windowOnly {
                // A lossless frame can take longer to make than the next picture takes to come, and
                // the pictures that came meanwhile wait in this queue. Each of them only replaces
                // this one, so that the frame is made of the newest.
                captured = Captured(image: image, pts: sample.presentationTimeStamp,
                                    encoder: activeEncoder, entryUs: captureEntryUs)
                if !takesCaptured {
                    takesCaptured = true
                    videoQueue.async { [weak self] in self?.takeCaptured() }
                }
                return
            }
            submit(image, pts: sample.presentationTimeStamp, to: activeEncoder, entryUs: captureEntryUs)
        default:
            break
        }
    }
}
