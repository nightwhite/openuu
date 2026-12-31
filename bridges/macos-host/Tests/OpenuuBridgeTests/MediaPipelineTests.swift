import CoreMedia
import CoreVideo
import Foundation
import os
import ScreenCaptureKit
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

@Test func onlySystemTroubleEndsACaptureWithoutSomeoneMeaningTo() {
    let error = { (code: Int) in NSError(domain: SCStreamErrorDomain, code: code) }
    for code in [-3804, -3805, -3811, -3814, -3815, -3821] {
        #expect(MediaBridge.endedBySystem(error(code)), "\(code)")
    }
    // The person's own stop, a declined permission and a code unknown here count as meant.
    for code in [-3817, -3801, -3899] {
        #expect(!MediaBridge.endedBySystem(error(code)), "\(code)")
    }
    #expect(!MediaBridge.endedBySystem(NSError(domain: NSCocoaErrorDomain, code: -3805)))
}

@Test func onlyThePersonsOwnStopCountsForAWindowPair() {
    let error = { (code: Int) in NSError(domain: SCStreamErrorDomain, code: code) }
    #expect(MediaBridge.stoppedByUser(error(-3817)))
    // What a closed window gives is not known, so no other code may pass for the person.
    for code in [-3801, -3813, -3815, -3816, -3821, -3899] {
        #expect(!MediaBridge.stoppedByUser(error(code)), "\(code)")
    }
    #expect(!MediaBridge.stoppedByUser(NSError(domain: NSCocoaErrorDomain, code: -3817)))
}

@Test func aWindowPairRemembersAStopFromEitherStream() {
    let output = MediaDelivery(pair: true, screenLocked: { false })
    output.close(error: NSError(domain: SCStreamErrorDomain, code: -3815))
    #expect(!output.stoppedByUser)
    // The pair is closed by then.
    output.close(error: NSError(domain: SCStreamErrorDomain, code: -3817))
    #expect(output.stoppedByUser)
}

@Test func nothingThatEndsAtALockedMacWasStoppedByAnyone() {
    let output = MediaDelivery(pair: true, screenLocked: { true })
    output.close(error: NSError(domain: SCStreamErrorDomain, code: -3817))
    #expect(!output.stoppedByUser)
}

@Test func thePictureLeavesOutAPointerTheControllerDraws() {
    let media = MediaBridge(onVideoFrame: { _, _ in }, onError: { _ in })
    #expect(media.makeStreamConfig(width: 640, height: 480, fps: 60).showsCursor)
    media.showsPointer = false
    #expect(!media.makeStreamConfig(width: 640, height: 480, fps: 60).showsCursor)
}

@Test func largeScreensAreScaledDownToWhatHardwareEncodes() {
    func encoded(_ width: Int, _ height: Int) -> [Int] {
        let size = VideoToolboxH264Encoder.encodableSize(width: width, height: height)
        return [size.width, size.height]
    }
    #expect(encoded(3600, 2338) == [3600, 2338])
    #expect(encoded(4096, 2304) == [4096, 2304])
    #expect(encoded(1513, 983) == [1512, 982])
    #expect(encoded(4480, 2520) == [4096, 2304])
    #expect(encoded(5120, 2880) == [4096, 2304])
    #expect(encoded(6144, 3840) == [3872, 2420])
    #expect(encoded(2160, 4320) == [2032, 4064])
    #expect(encoded(1, 1) == [2, 2])
    for width in stride(from: 640, through: 8192, by: 214) {
        for height in stride(from: 640, through: 8192, by: 214) {
            let size = encoded(width, height)
            #expect(size[0] <= min(width, 4096) && size[1] <= min(height, 4080))
            #expect((size[0] + 15) / 16 * ((size[1] + 15) / 16) <= 36_864)
            #expect(size[0] % 2 == 0 && size[1] % 2 == 0)
            let stretch = Double(size[0] * height) / Double(size[1] * width)
            #expect(abs(stretch - 1) < 0.005, "\(width)x\(height) became \(size)")
        }
    }
}

/// The limit of hardware encoding is the video encoder's alone: the lossless stream keeps every pixel of a large screen.
@Test func aCaptureKeepsEveryPixelOfALargeScreen() {
    let media = MediaBridge(onVideoFrame: { _, _ in }, onError: { _ in })
    for (screen, encoded) in [([5120, 2880], [4096, 2304]), ([6144, 3840], [3872, 2420]), ([7680, 4320], [4096, 2304])] {
        func sizes() -> [[Int]] {
            let (config, video) = media.desktopConfig(encodeWidth: screen[0], encodeHeight: screen[1], fps: 60)
            return [[config.width, config.height], [video.width, video.height]]
        }
        media.fullSize = (screen[0], screen[1])
        #expect(sizes() == [screen, encoded])
        // For video alone, nothing larger is captured than is sent.
        media.fullSize = nil
        #expect(sizes() == [encoded, encoded])
    }
}

/// hostd asks for two pixels to a point, and a touch controller counts on them. A picture too large for hardware has
/// fewer, and so has a screen that is not Retina: it is captured as it is, not at twice its size.
@Test @MainActor func touchScrollingAllowsForAPictureWithFewerPixels() async throws {
    let session = MediaSession(
        displays: VirtualDisplayManager(helperURL: URL(fileURLWithPath: "/unused")),
        windows: AXWindowManager(), injector: InputInjector { _ in },
        power: PowerAssertions(create: { _ in nil }, release: { _ in }, declareUserActivity: { $0 }),
        sound: noSound(), onVideoFrame: { _, _, _ in }, onError: { _ in })
    session.waitForDisplayAwake = { _ in true }
    var captured: [Int] = []
    session.startStream = { bridge, _, width, height, _, _, _ in
        captured = bridge.fullSize.map { [$0.width, $0.height] } ?? [width, height]
    }
    func start(_ width: Int, _ height: Int, pixels: (width: Int, height: Int)? = nil) async throws -> [Int] {
        try await session.startDesktop(reconfigure: false, displayID: 1, encodeWidth: width, encodeHeight: height,
                                       pixels: pixels, bitrateBps: 8_000_000)
        return captured
    }
    #expect(try await start(3600, 2338, pixels: (3600, 2338)) == [3600, 2338])
    #expect(session.scrollScale == 1)
    #expect(try await start(5120, 2880) == [4096, 2304])
    #expect(session.scrollScale == 1.25)
    #expect(try await start(5120, 2880, pixels: (2560, 1440)) == [2560, 1440])
    #expect(session.scrollScale == 2)
    session.setScreenCodec(true)
    #expect(try await start(5120, 2880, pixels: (2560, 1440)) == [2560, 1440])
    #expect(try await start(5120, 2880) == [5120, 2880])
    session.setScreenCodec(false)
    // No more is captured than was asked for.
    #expect(try await start(1178, 2556, pixels: (2356, 5112)) == [1178, 2556])
    #expect(session.scrollScale == 1)
    // A Mac controller draws the pointer itself and sends its own trackpad's distances.
    session.showsPointer = false
    #expect(try await start(5120, 2880) == [4096, 2304])
    #expect(session.scrollScale == 1)
    await session.stop()
}

@Test @MainActor func picturesShareWhatTheLinkCarries() {
    #expect(MediaSession.share(of: 8_000_000, link: nil, among: 1) == 8_000_000)
    #expect(MediaSession.share(of: 8_000_000, link: 1_500_000, among: 1) == 1_500_000)
    // A fast link gives no picture more than its size calls for.
    #expect(MediaSession.share(of: 4_000_000, link: 12_000_000, among: 2) == 4_000_000)
    // Two windows split it.
    #expect(MediaSession.share(of: 4_000_000, link: 1_500_000, among: 2) == 750_000)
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
