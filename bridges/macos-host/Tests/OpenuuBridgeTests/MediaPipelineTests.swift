import CoreMedia
import CoreVideo
import Foundation
import os
import Testing
@testable import OpenuuSystem

// MARK: - StaticFrameGate

@Test func gateEncodesCompleteFrames() {
    let gate = StaticFrameGate()
    #expect(gate.evaluate(statusRaw: 0, hasPixels: true, forceEncode: false) == .encode)
}

@Test func gateSkipsIdleBlankSuspended() {
    let gate = StaticFrameGate()
    // raw values: idle=1, blank=2, suspended=3
    #expect(gate.evaluate(statusRaw: 1, hasPixels: true, forceEncode: false) == .skipNoNewContent)
    #expect(gate.evaluate(statusRaw: 2, hasPixels: true, forceEncode: false) == .skipNoNewContent)
    #expect(gate.evaluate(statusRaw: 3, hasPixels: true, forceEncode: false) == .skipNoNewContent)
}

@Test func gateForceEncodeOverridesContentSkipButNotMissingPixels() {
    let gate = StaticFrameGate()
    // Keyframe requests beat the content skip…
    #expect(gate.evaluate(statusRaw: 1, hasPixels: true, forceEncode: true) == .encode)
    // …but never fabricate pixels that don't exist.
    #expect(gate.evaluate(statusRaw: 1, hasPixels: false, forceEncode: true) == .skipNoPixels)
}

@Test func gateFailsOpenOnUnknownStatus() {
    let gate = StaticFrameGate()
    // Unknown/future statuses and missing attachments must encode — dropping
    // real content is worse than encoding static content.
    #expect(gate.evaluate(statusRaw: 99, hasPixels: true, forceEncode: false) == .encode)
    #expect(gate.evaluate(statusRaw: nil, hasPixels: true, forceEncode: false) == .encode)
}

@Test func reconfiguringAStoppedStreamDoesNotBeginAnImplicitCapture() async {
    let media = MediaBridge(
        onVideoFrame: { _, _ in Issue.record("unexpected video") },
        onAudioPcm: { _, _ in Issue.record("unexpected audio") },
        onError: { _ in Issue.record("unexpected callback") }
    )
    await media.stop()
    do {
        try await media.reconfigure(displayID: .max, encodeWidth: 800, encodeHeight: 600)
        Issue.record("a resize cannot start stopped capture")
    } catch MediaBridgeError.captureStopped {
        #expect(!media.isCapturing)
    } catch {
        Issue.record("unexpected resize error: \(error)")
    }
}

@Test func thePictureLeavesOutAPointerTheControllerDraws() {
    let media = MediaBridge(onVideoFrame: { _, _ in }, onAudioPcm: { _, _ in }, onError: { _ in })
    #expect(media.makeStreamConfig(width: 640, height: 480, fps: 60).showsCursor)
    media.showsPointer = false
    #expect(!media.makeStreamConfig(width: 640, height: 480, fps: 60).showsCursor)
}

@Test @MainActor func largerDesktopsGetMoreBitrateWithinLimits() {
    #expect(MediaSession.desktopBitrate(width: 1512, height: 982) == 4_000_000)
    #expect(MediaSession.desktopBitrate(width: 2388, height: 1668) == 5_974_776)
    #expect(MediaSession.desktopBitrate(width: 3024, height: 1964) == 8_000_000)
}

@Test func keyframeRefeedPolicyDefersOnlyWithinTwoFrameIntervals() {
    #expect(KeyframeRefeedPolicy.delayNs(elapsedNs: 0, targetFPS: 60) == 33_333_332)
    #expect(KeyframeRefeedPolicy.delayNs(elapsedNs: 33_333_331, targetFPS: 60) == 1)
    #expect(KeyframeRefeedPolicy.delayNs(elapsedNs: 33_333_332, targetFPS: 60) == 0)
    #expect(KeyframeRefeedPolicy.delayNs(elapsedNs: 0, targetFPS: 30) == 66_666_666)
    #expect(KeyframeRefeedPolicy.delayNs(elapsedNs: 1_000_000_000, targetFPS: 60) == 0)
    // A zero/negative FPS hint must not divide by zero or stall recovery.
    #expect(KeyframeRefeedPolicy.delayNs(elapsedNs: 0, targetFPS: 0) == 2_000_000_000)
    #expect(KeyframeRefeedPolicy.delayNs(elapsedNs: 0, targetFPS: -1) == 2_000_000_000)
}

@Test func keyframeRefeedPolicyRejectsStaleEncodersAndConsumedRequests() {
    let retainedObject = NSObject()
    let activeObject = NSObject()
    let staleObject = NSObject()
    let retained = ObjectIdentifier(retainedObject)
    let active = ObjectIdentifier(activeObject)
    let stale = ObjectIdentifier(staleObject)
    #expect(!KeyframeRefeedPolicy.canRefeed(
        retainedEncoder: retained, activeEncoder: active,
        requirePendingKeyframe: true, hasPendingKeyframe: true
    ))
    #expect(!KeyframeRefeedPolicy.canRefeed(
        retainedEncoder: active, activeEncoder: active,
        requirePendingKeyframe: true, hasPendingKeyframe: false
    ))
    #expect(KeyframeRefeedPolicy.canRefeed(
        retainedEncoder: active, activeEncoder: active,
        requirePendingKeyframe: true, hasPendingKeyframe: true
    ))
    #expect(!KeyframeRefeedPolicy.canRefeed(
        retainedEncoder: stale, activeEncoder: active,
        requirePendingKeyframe: false, hasPendingKeyframe: false
    ))
    #expect(!KeyframeRefeedPolicy.canRefeed(
        retainedEncoder: active, activeEncoder: active,
        expectedEncoder: stale,
        requirePendingKeyframe: true, hasPendingKeyframe: true
    ))
}

@Test func keyframeRefeedPtsStayStrictlyMonotonic() {
    #expect(KeyframeRefeedPolicy.refeedPtsUs(nowUs: 1_000, lastSubmittedPtsUs: 500) == 1_000)
    #expect(KeyframeRefeedPolicy.refeedPtsUs(nowUs: 1_000, lastSubmittedPtsUs: 1_000) == 1_001)
    #expect(KeyframeRefeedPolicy.refeedPtsUs(nowUs: 500, lastSubmittedPtsUs: 1_000) == 1_001)
}

// MARK: - Annex-B conversion helpers

private func makeH264FormatDescription() throws -> CMFormatDescription {
    // Minimal SPS/PPS pair (baseline profile, valid enough for format creation).
    let sps: [UInt8] = [0x67, 0x42, 0x00, 0x1f, 0x95, 0xa8, 0x28, 0x0f, 0x00, 0x44, 0xfc, 0xb8, 0x08, 0x80]
    let pps: [UInt8] = [0x68, 0xce, 0x3c, 0x80]
    var format: CMFormatDescription?
    let status = sps.withUnsafeBufferPointer { spsBuf -> OSStatus in
        pps.withUnsafeBufferPointer { ppsBuf -> OSStatus in
            let ptrs: [UnsafePointer<UInt8>] = [spsBuf.baseAddress!, ppsBuf.baseAddress!]
            let sizes = [spsBuf.count, ppsBuf.count]
            return ptrs.withUnsafeBufferPointer { ptrsBuf in
                sizes.withUnsafeBufferPointer { sizesBuf in
                    CMVideoFormatDescriptionCreateFromH264ParameterSets(
                        allocator: nil,
                        parameterSetCount: 2,
                        parameterSetPointers: ptrsBuf.baseAddress!,
                        parameterSetSizes: sizesBuf.baseAddress!,
                        nalUnitHeaderLength: 4,
                        formatDescriptionOut: &format
                    )
                }
            }
        }
    }
    #expect(status == noErr)
    return try #require(format)
}

private func makeSampleBuffer(format: CMFormatDescription, avccBytes: [UInt8], markNonSync: Bool) throws -> CMSampleBuffer {
    var block: CMBlockBuffer?
    let createStatus = CMBlockBufferCreateWithMemoryBlock(
        allocator: nil,
        memoryBlock: nil,
        blockLength: avccBytes.count,
        blockAllocator: nil,
        customBlockSource: nil,
        offsetToData: 0,
        dataLength: avccBytes.count,
        flags: 0,
        blockBufferOut: &block
    )
    #expect(createStatus == kCMBlockBufferNoErr)
    let blk = try #require(block)
    let replaceStatus = avccBytes.withUnsafeBytes { raw in
        CMBlockBufferReplaceDataBytes(with: raw.baseAddress!, blockBuffer: blk, offsetIntoDestination: 0, dataLength: avccBytes.count)
    }
    #expect(replaceStatus == kCMBlockBufferNoErr)

    var sample: CMSampleBuffer?
    var timing = CMSampleTimingInfo(
        duration: CMTime(value: 1, timescale: 60),
        presentationTimeStamp: CMTime(value: 1000, timescale: 1_000_000),
        decodeTimeStamp: .invalid
    )
    var sizeArray = [avccBytes.count]
    let sampleStatus = CMSampleBufferCreateReady(
        allocator: nil,
        dataBuffer: blk,
        formatDescription: format,
        sampleCount: 1,
        sampleTimingEntryCount: 1,
        sampleTimingArray: &timing,
        sampleSizeEntryCount: 1,
        sampleSizeArray: &sizeArray,
        sampleBufferOut: &sample
    )
    #expect(sampleStatus == noErr)
    let s = try #require(sample)

    if markNonSync, let arr = CMSampleBufferGetSampleAttachmentsArray(s, createIfNecessary: true), CFArrayGetCount(arr) > 0 {
        let dict = unsafeBitCast(CFArrayGetValueAtIndex(arr, 0), to: NSMutableDictionary.self)
        dict[kCMSampleAttachmentKey_NotSync] = true
    }
    return s
}

private func avccBytes(for nalPayloads: [[UInt8]]) -> [UInt8] {
    var avcc = [UInt8]()
    for payload in nalPayloads {
        let len = UInt32(payload.count)
        avcc.append(UInt8((len >> 24) & 0xFF))
        avcc.append(UInt8((len >> 16) & 0xFF))
        avcc.append(UInt8((len >> 8) & 0xFF))
        avcc.append(UInt8(len & 0xFF))
        avcc.append(contentsOf: payload)
    }
    return avcc
}

@Test func annexBConversionProducesStartCodesAndParamSetsOnSyncFrame() throws {
    let format = try makeH264FormatDescription()
    let slice: [UInt8] = [0x65, 0x11, 0x22, 0x33, 0x44]
    let sample = try makeSampleBuffer(format: format, avccBytes: avccBytes(for: [slice]), markNonSync: false)
    let out = try convertSampleToAnnexB(sample)
    let bytes = [UInt8](out)

    // Layout: 00 00 00 01 SPS(14) 00 00 00 01 PPS(4) 00 00 00 01 slice
    #expect(bytes.count == 4 + 14 + 4 + 4 + 4 + slice.count)
    #expect(Array(bytes[0..<4]) == [0, 0, 0, 1])
    #expect(bytes[4] == 0x67) // SPS nal header
    #expect(Array(bytes[18..<22]) == [0, 0, 0, 1])
    #expect(bytes[22] == 0x68) // PPS nal header
    #expect(Array(bytes[26..<30]) == [0, 0, 0, 1])
    #expect(Array(bytes[30...]) == slice)
}

@Test func annexBConversionOmitsParamSetsOnNonSyncFrame() throws {
    let format = try makeH264FormatDescription()
    let slice: [UInt8] = [0x41, 0x9a, 0xbb]
    let sample = try makeSampleBuffer(format: format, avccBytes: avccBytes(for: [slice]), markNonSync: true)
    let out = try convertSampleToAnnexB(sample)
    let bytes = [UInt8](out)
    // No parameter sets: just start code + slice.
    #expect(bytes.count == 4 + slice.count)
    #expect(Array(bytes[0..<4]) == [0, 0, 0, 1])
    #expect(Array(bytes[4...]) == slice)
}

@Test func annexBConversionHandlesMultipleNALs() throws {
    let format = try makeH264FormatDescription()
    let slice: [UInt8] = [0x41, 0x9a, 0xbb]
    let sample = try makeSampleBuffer(
        format: format,
        avccBytes: avccBytes(for: [slice, [0x01, 0x02], slice]),
        markNonSync: true
    )
    let out = try convertSampleToAnnexB(sample)
    let bytes = [UInt8](out)
    let expectedLen = (4 + slice.count) + (4 + 2) + (4 + slice.count)
    #expect(bytes.count == expectedLen)
    // Start codes at fixed positions.
    #expect(Array(bytes[0..<4]) == [0, 0, 0, 1])
    #expect(Array(bytes[7..<11]) == [0, 0, 0, 1])
    #expect(Array(bytes[13..<17]) == [0, 0, 0, 1])
}

@Test func annexBConversionRejectsMalformedLengths() throws {
    let format = try makeH264FormatDescription()
    // First NAL length field claims 0xFF bytes but only 2 follow.
    let malformed: [UInt8] = [0x00, 0x00, 0x00, 0xFF, 0x41, 0x42]
    let sample = try makeSampleBuffer(format: format, avccBytes: malformed, markNonSync: true)
    #expect(throws: (any Error).self) {
        _ = try convertSampleToAnnexB(sample)
    }
}

// MARK: - Encoder integration

// VideoToolbox's first session creation initializes AVFoundation/CoreMediaIO.
// Concurrent first-time initialization can deadlock on hosted macOS runners, so
// serialize only session construction; frame encoding remains concurrent.
private let encoderInitializationLock = NSLock()

private func makeHardwareEncoder(
    width: Int32,
    height: Int32,
    fps: Int32 = 60,
    bitrateBps: Int,
    metrics: MediaPipelineMetrics? = nil,
    onFrame: @escaping @Sendable (Data, Int64) -> Void,
    onError: @escaping @Sendable (Error) -> Void
) throws -> VideoToolboxH264Encoder {
    try encoderInitializationLock.withLock {
        try VideoToolboxH264Encoder(
            width: width,
            height: height,
            fps: fps,
            bitrateBps: bitrateBps,
            metrics: metrics,
            onFrame: onFrame,
            onError: onError
        )
    }
}

@Test func encoderEmitsValidAnnexBWithSPSOnFirstFrame() throws {
    final class Box: @unchecked Sendable { var frames: [Data] = [] }
    let box = Box()
    let encoder = try makeHardwareEncoder(
        width: 320,
        height: 240,
        fps: 60,
        bitrateBps: 2_000_000,
        onFrame: { data, _ in box.frames.append(data) },
        onError: { err in Issue.record("encoder error: \(err)") }
    )

    var buffer: CVPixelBuffer?
    CVPixelBufferCreate(
        nil, 320, 240, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
        [kCVPixelBufferIOSurfacePropertiesKey: [:]] as CFDictionary, &buffer
    )
    let buf = try #require(buffer)
    for i in 0..<6 {
        encoder.encode(pixelBuffer: buf, pts: CMTime(value: CMTimeValue(i + 1) * 16_666, timescale: 1_000_000), forceKeyframe: i == 0)
        usleep(20_000)
    }
    try encoder.flush()

    #expect(box.frames.count >= 1)
    let first = [UInt8](box.frames[0])
    #expect(first.count > 30)
    #expect(Array(first[0..<4]) == [0, 0, 0, 1])
    #expect(first[4] & 0x1F == 7) // SPS first on keyframe
}

@Test func encoderUsesLowLatencyRateControlWhenAvailable() throws {
    let encoder = try makeHardwareEncoder(
        width: 320, height: 240, fps: 60, bitrateBps: 1_000_000,
        onFrame: { _, _ in },
        onError: { _ in }
    )
    // On Apple Silicon with the hardware H.264 encoder LLRC is expected
    // (macOS 11.3+). False would mean the standard-RC fallback engaged.
    #expect(encoder.usesLowLatencyRateControl == true)
    try encoder.flush()
}

@Test func keyframeRequestSurvivesBusyDrop() throws {
    final class Box: @unchecked Sendable { var keyframeFlags: [Bool] = [] }
    let box = Box()
    let encoder = try makeHardwareEncoder(
        width: 320, height: 240, fps: 60, bitrateBps: 1_000_000,
        onFrame: { data, _ in
            // Keyframe outputs carry SPS as the first NAL after the start code.
            let bytes = [UInt8](data)
            let isKeyframe = bytes.count > 5 && bytes[4] & 0x1F == 7
            box.keyframeFlags.append(isKeyframe)
        },
        onError: { _ in }
    )
    var buffer: CVPixelBuffer?
    CVPixelBufferCreate(
        nil, 320, 240, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
        [kCVPixelBufferIOSurfacePropertiesKey: [:]] as CFDictionary, &buffer
    )
    let buf = try #require(buffer)

    // Drain the initial keyframe with a first frame.
    encoder.encode(pixelBuffer: buf, pts: CMTime(value: 1, timescale: 1_000_000), forceKeyframe: false)
    try encoder.flush()

    // Request a keyframe and blast submissions; busy-drops are likely. Either
    // way the first frame actually encoded after the request must be the
    // keyframe, and there must be exactly one.
    encoder.requestKeyframe()
    let beforeCount = box.keyframeFlags.count
    for i in 0..<10 {
        encoder.encode(pixelBuffer: buf, pts: CMTime(value: CMTimeValue(100 + i), timescale: 1_000_000), forceKeyframe: false)
    }
    try encoder.flush()
    let after = Array(box.keyframeFlags.dropFirst(beforeCount))
    #expect(after.count >= 1)
    #expect(after[0] == true)
    #expect(after.dropFirst().allSatisfy { $0 == false })
}

@Test func requestKeyframeImmediatelyRefeedsRetainedFrameWhenStatic() throws {
    final class Box: @unchecked Sendable {
        let lock = OSAllocatedUnfairLock<[(isKeyframe: Bool, ptsUs: Int64)]>(initialState: [])
        let sem = DispatchSemaphore(value: 0)
    }
    let box = Box()
    let media = MediaBridge(
        onVideoFrame: { _, _ in },
        onAudioPcm: { _, _ in },
        onError: { err in Issue.record("media error: \(err)") }
    )

    let encoder = try makeHardwareEncoder(
        width: 320,
        height: 240,
        fps: 60,
        bitrateBps: 1_000_000,
        metrics: media.metrics,
        onFrame: { data, ptsUs in
            let bytes = [UInt8](data)
            let isKeyframe = bytes.count > 5 && bytes[4] & 0x1F == 7
            box.lock.withLock { $0.append((isKeyframe, ptsUs)) }
            box.sem.signal()
        },
        onError: { err in Issue.record("encoder error: \(err)") }
    )
    var buffer: CVPixelBuffer?
    CVPixelBufferCreate(
        nil, 320, 240, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
        [kCVPixelBufferIOSurfacePropertiesKey: [:]] as CFDictionary, &buffer
    )
    let buf = try #require(buffer)

    // Drain initial keyframe and one P-frame so the pipeline is in steady state.
    let initialPtsUs: Int64 = 100_000
    encoder.encode(pixelBuffer: buf, pts: CMTime(value: initialPtsUs, timescale: 1_000_000), forceKeyframe: false)
    try encoder.flush()
    _ = box.sem.wait(timeout: .now() + .seconds(2))

    let secondPtsUs: Int64 = 116_666
    encoder.encode(pixelBuffer: buf, pts: CMTime(value: secondPtsUs, timescale: 1_000_000), forceKeyframe: false)
    try encoder.flush()
    _ = box.sem.wait(timeout: .now() + .seconds(2))

    let beforeCount = box.lock.withLock { $0.count }
    #expect(beforeCount == 2)

    // Seed lastPtsUs above current host uptime so the refeed must take the
    // monotonic `lastSubmittedPtsUs + 1` branch rather than raw uptime, and
    // seed lastEncodeAgeNs past the live-stream threshold so recovery fires
    // immediately without waiting for any periodic timer (start() is not called).
    let futurePtsUs = Int64(DispatchTime.now().uptimeNanoseconds / 1_000) + 10_000_000
    media.seedForKeyframeRefeedTest(
        encoder: encoder,
        lastFrame: buf,
        lastPtsUs: futurePtsUs,
        lastEncodeAgeNs: 1_000_000_000
    )
    media.requestKeyframe()

    let waitResult = box.sem.wait(timeout: .now() + .seconds(2))
    #expect(waitResult == .success)

    let frames = box.lock.withLock { $0 }
    let recovered = try #require(frames.dropFirst(beforeCount).first)
    #expect(recovered.isKeyframe == true)
    #expect(recovered.ptsUs == futurePtsUs + 1)
    // PLI keyframe refeeds must not inflate static-screen idleRefeeds telemetry.
    #expect(media.metrics.snapshot().idleRefeeds == 0)
}

// MARK: - Metrics

@Test func metricsAccumulateAndSnapshot() {
    let m = MediaPipelineMetrics()
    m.recordCapture()
    m.recordCapture()
    m.recordSkipStatic()
    m.recordDropBusy()
    m.recordSubmit(captureToSubmitUs: 500)
    m.recordEncoded(bytes: 1000, encodeLatencyUs: 4000, keyframe: true)
    let snap = m.snapshot()
    #expect(snap.capturedFrames == 2)
    #expect(snap.skippedStaticFrames == 1)
    #expect(snap.droppedEncoderBusy == 1)
    #expect(snap.submittedToEncoder == 1)
    #expect(snap.encodedFrames == 1)
    #expect(snap.encodedBytes == 1000)
    #expect(snap.keyframes == 1)
    #expect(snap.encodeLatencyAvgUs == 4000)
    #expect(snap.encodeLatencyMaxUs == 4000)
    #expect(snap.captureToSubmitAvgUs == 500)
}

@Test func metricsSnapshotEncodesToJson() throws {
    let m = MediaPipelineMetrics()
    m.recordCapture()
    let data = try JSONEncoder().encode(m.snapshot())
    let obj = try JSONSerialization.jsonObject(with: data) as? [String: Any]
    #expect(obj?["capturedFrames"] as? Int == 1)
    #expect(obj?["encodeLatencyP95Us"] != nil)
}
