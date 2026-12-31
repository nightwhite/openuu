import CoreMedia
import CoreVideo
import Foundation
import os
import Testing
@testable import OpenuuSystem

private func blankPicture(width: Int, height: Int) throws -> CVPixelBuffer {
    var buffer: CVPixelBuffer?
    CVPixelBufferCreate(
        nil, width, height, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
        [kCVPixelBufferIOSurfacePropertiesKey: [:]] as CFDictionary, &buffer
    )
    return try #require(buffer)
}

/// Faint grain: every picture differs, and how much of it is kept depends on the bitrate.
private func grainPicture(width: Int, height: Int) throws -> CVPixelBuffer {
    let buffer = try blankPicture(width: width, height: height)
    CVPixelBufferLockBaseAddress(buffer, [])
    defer { CVPixelBufferUnlockBaseAddress(buffer, []) }
    let luma = try #require(CVPixelBufferGetBaseAddressOfPlane(buffer, 0)?.assumingMemoryBound(to: UInt8.self))
    let count = CVPixelBufferGetBytesPerRowOfPlane(buffer, 0) * height
    arc4random_buf(luma, count)
    for index in 0..<count { luma[index] = 112 + luma[index] & 31 }
    let chroma = try #require(CVPixelBufferGetBaseAddressOfPlane(buffer, 1))
    memset(chroma, 128, CVPixelBufferGetBytesPerRowOfPlane(buffer, 1) * height / 2)
    return buffer
}

/// A picture that the encoder skips goes out a little later.
private func soon(_ done: () -> Bool) -> Bool {
    let deadline = Date.now + 1
    while !done(), Date.now < deadline { usleep(5_000) }
    return done()
}

/// One at a time: the first encoder makes macOS load its camera support, which never finishes while
/// other tests waiting for an encoder occupy every test thread.
@Suite(.serialized) struct HardwareEncoderTests {
    /// The lossless stream takes over only once every video frame is out.
    @Test func theEncoderIsIdleOnlyOnceItsPicturesAreOut() throws {
        let encoder = try VideoToolboxH264Encoder(
            width: 320, height: 240, fps: 60, bitrateBps: 2_000_000,
            onFrame: { _, _ in }, onError: { err in Issue.record("encoder error: \(err)") }
        )
        #expect(encoder.idle)
        encoder.encode(pixelBuffer: try blankPicture(width: 320, height: 240),
                       pts: CMTime(value: 16_666, timescale: 1_000_000), forceKeyframe: true)
        #expect(!encoder.idle)
        try encoder.flush()
        #expect(soon { encoder.idle })
    }

    /// The lossless stream needs the desktop captured at full size, and the video beside it may be
    /// smaller: the encoder scales what it is handed.
    @Test func aLargerPictureComesOutAtTheVideosSize() throws {
        let frames = OSAllocatedUnfairLock(initialState: [Data]())
        let encoder = try VideoToolboxH264Encoder(
            width: 320, height: 240, fps: 60, bitrateBps: 2_000_000,
            onFrame: { data, _ in frames.withLock { $0.append(data) } },
            onError: { Issue.record("encoder error: \($0)") }
        )
        #expect(encoder.size == (320, 240))
        var buffer: CVPixelBuffer?
        CVPixelBufferCreate(nil, 640, 480, kCVPixelFormatType_32BGRA,
                            [kCVPixelBufferIOSurfacePropertiesKey: [:]] as CFDictionary, &buffer)
        encoder.encode(pixelBuffer: try #require(buffer), pts: CMTime(value: 1, timescale: 60), forceKeyframe: true)
        try encoder.flush()
        #expect(soon { frames.withLock { !$0.isEmpty } })
        let first = [UInt8](try #require(frames.withLock { $0.first }))
        // The parameter sets of the keyframe say what size the receiver decodes.
        var units: [[UInt8]] = []
        var start = 4
        for at in 4..<first.count - 3 where first[at..<at + 4] == [0, 0, 0, 1] {
            units.append(Array(first[start..<at]))
            start = at + 4
        }
        units.append(Array(first[start...]))
        let sps = try #require(units.first { $0.first.map { $0 & 0x1F } == 7 })
        let pps = try #require(units.first { $0.first.map { $0 & 0x1F } == 8 })
        var description: CMFormatDescription?
        sps.withUnsafeBufferPointer { sps in
            pps.withUnsafeBufferPointer { pps in
                let sets = [sps.baseAddress!, pps.baseAddress!]
                _ = CMVideoFormatDescriptionCreateFromH264ParameterSets(
                    allocator: nil, parameterSetCount: 2, parameterSetPointers: sets,
                    parameterSetSizes: [sps.count, pps.count], nalUnitHeaderLength: 4,
                    formatDescriptionOut: &description)
            }
        }
        let size = CMVideoFormatDescriptionGetDimensions(try #require(description))
        #expect(size.width == 320 && size.height == 240)
    }

    /// A whole lossless picture shows what the waiting video pictures hold. They are taken back, so
    /// that the encoder is empty as soon as the one it is busy with is out.
    @Test func picturesThatHaveNotBegunAreTakenBack() throws {
        let sent = OSAllocatedUnfairLock(initialState: [Int64]())
        let encoder = try VideoToolboxH264Encoder(
            width: 3840, height: 2160, bitrateBps: 8_000_000,
            onFrame: { _, ptsUs in sent.withLock { $0.append(ptsUs / 1_000_000) } },
            onError: { Issue.record("encoder error: \($0)") }
        )
        let picture = try blankPicture(width: 3840, height: 2160)
        // Every 1 ms, the encoder is still busy with the first picture when the last comes.
        for second in 1...8 {
            encoder.encode(pixelBuffer: picture, pts: CMTime(value: CMTimeValue(second), timescale: 1), forceKeyframe: false)
            usleep(1_000)
        }
        encoder.withdraw()
        #expect(soon { encoder.idle })
        usleep(100_000)
        #expect(!sent.withLock { $0 }.contains(8))
        // It takes pictures as before.
        encoder.encode(pixelBuffer: picture, pts: CMTime(value: 9, timescale: 1), forceKeyframe: false)
        #expect(soon { sent.withLock { $0.last } == 9 })
    }

    /// The encoder hands a picture it skipped in again a little later, unless it was taken back.
    @Test func aSkippedPictureThatIsTakenBackStaysBack() throws {
        // Pictures are ten seconds apart, so that one handed in again still tells which it is.
        let sent = OSAllocatedUnfairLock(initialState: [Int64]())
        // At two pictures a second a skipped one waits a second, which leaves time to take it back.
        let encoder = try VideoToolboxH264Encoder(
            width: 3840, height: 2160, fps: 2, bitrateBps: 500_000,
            onFrame: { _, ptsUs in sent.withLock { $0.append(ptsUs / 10_000_000) } },
            onError: { Issue.record("encoder error: \($0)") }
        )
        let picture = try grainPicture(width: 3840, height: 2160)
        func skips() -> UInt64 { encoder.metrics.snapshot().droppedByVideoToolbox }
        var skipped: Int64?
        // Grain makes a keyframe far above what the link takes: the encoder skips what follows.
        for number in Int64(1)...20 where skipped == nil {
            let before = skips()
            let handedIn = Date.now
            encoder.encode(pixelBuffer: picture, pts: CMTime(value: number * 10, timescale: 1), forceKeyframe: number == 1)
            while skips() == before, !sent.withLock({ $0.contains(number) }), Date.now < handedIn + 2 { usleep(2_000) }
            guard skips() > before else { continue }
            encoder.withdraw()
            try #require(Date.now < handedIn + 0.9, "too slow to take the picture back in time")
            skipped = number
        }
        let number = try #require(skipped, "the encoder skipped no picture: \(sent.withLock { $0 })")
        let deadline = Date.now + 3
        while !encoder.idle, Date.now < deadline { usleep(5_000) }
        #expect(encoder.idle)
        usleep(200_000)
        #expect(!sent.withLock { $0 }.contains(number))
    }

    @Test func encoderEmitsValidAnnexBWithSPSOnFirstFrame() throws {
        final class Box: @unchecked Sendable { var frames: [Data] = [] }
        let box = Box()
        let encoder = try VideoToolboxH264Encoder(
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

    @Test(arguments: [[5120, 2880], [6144, 3840], [2160, 4320]])
    func largeScreensKeepShowingChanges(screen: [Int]) throws {
        let video = VideoToolboxH264Encoder.encodableSize(width: screen[0], height: screen[1])
        let sent = DispatchSemaphore(value: 0)
        let encoder = try VideoToolboxH264Encoder(
            width: Int32(video.width), height: Int32(video.height), bitrateBps: 8_000_000,
            onFrame: { _, _ in sent.signal() },
            onError: { Issue.record("encoder error: \($0)") }
        )
        // The capture is of the whole screen, which is larger than the video: each picture is scaled down.
        let picture = try blankPicture(width: screen[0], height: screen[1])
        for change in 1...3 {
            encoder.encode(pixelBuffer: picture, pts: CMTime(value: CMTimeValue(change), timescale: 1), forceKeyframe: false)
            #expect(sent.wait(timeout: .now()) == .timedOut, "capture waited for the encoder")
            #expect(sent.wait(timeout: .now() + 1) == .success, "change \(change) never went out")
        }
    }

    /// Every 1 ms, the encoder is still busy with the first picture. Every 20 ms, it skips some.
    @Test(arguments: [1_000, 20_000])
    func theNewestPictureGoesOutLast(everyUs: UInt32) throws {
        let sent = OSAllocatedUnfairLock(initialState: [Int64]())
        let encoder = try VideoToolboxH264Encoder(
            width: 3840, height: 2160, bitrateBps: 8_000_000,
            onFrame: { _, ptsUs in sent.withLock { $0.append(ptsUs / 1_000_000) } },
            onError: { Issue.record("encoder error: \($0)") }
        )
        let picture = try blankPicture(width: 3840, height: 2160)
        for second in 1...8 {
            encoder.encode(pixelBuffer: picture, pts: CMTime(value: CMTimeValue(second), timescale: 1), forceKeyframe: false)
            usleep(everyUs)
        }
        #expect(soon { sent.withLock { $0.last } == 8 }, "\(sent.withLock { $0 })")
        usleep(100_000)
        let order = sent.withLock { $0 }
        #expect(order == order.sorted())
    }

    @Test func aSkippedPictureStillAnswersAKeyframeRequest() throws {
        let sent = OSAllocatedUnfairLock(initialState: [Bool]())
        let encoder = try VideoToolboxH264Encoder(
            width: 3840, height: 2160, bitrateBps: 8_000_000,
            onFrame: { data, _ in sent.withLock { $0.append(data[4] & 0x1F == 7) } },
            onError: { Issue.record("encoder error: \($0)") }
        )
        let picture = try blankPicture(width: 3840, height: 2160)
        for request in 1...3 {
            encoder.encode(pixelBuffer: picture, pts: CMTime(value: CMTimeValue(request), timescale: 1), forceKeyframe: true)
            #expect(soon { sent.withLock { $0 } == Array(repeating: true, count: request) }, "\(sent.withLock { $0 })")
        }
        #expect(!encoder.hasPendingKeyframeRequest)
    }

    /// The link changes while a session runs. The same encoder follows both ways, without a keyframe.
    @Test(arguments: [false, true])
    func theBitrateFollowsTheLink(standardRateControl: Bool) throws {
        let sent = OSAllocatedUnfairLock(initialState: [(picture: Int, bytes: Int, keyframe: Bool)]())
        let encoder = try VideoToolboxH264Encoder(
            width: 1280, height: 720, fps: 30, bitrateBps: 800_000, standardRateControl: standardRateControl,
            onFrame: { data, ptsUs in
                let picture = Int((Double(ptsUs) * 30 / 1_000_000).rounded())
                sent.withLock { $0.append((picture, data.count, data[4] & 0x1F == 7)) }
            },
            onError: { Issue.record("encoder error: \($0)") }
        )
        let pictures = try (0..<6).map { _ in try grainPicture(width: 1280, height: 720) }
        /// The bytes of one second at a bitrate, without the third in which the encoder gets there.
        func bytes(at bitrate: Int, from first: Int) throws -> Int {
            encoder.setBitrate(bitrate)
            for number in first..<first + 30 {
                encoder.encode(pixelBuffer: pictures[number % 6], pts: CMTime(value: CMTimeValue(number), timescale: 30), forceKeyframe: false)
                try encoder.flush()
            }
            return sent.withLock { $0.filter { (first + 10..<first + 30).contains($0.picture) }.reduce(0) { $0 + $1.bytes } }
        }
        let slow = try bytes(at: 800_000, from: 0)
        let fast = try bytes(at: 8_000_000, from: 30)
        let slowAgain = try bytes(at: 800_000, from: 60)
        #expect(fast > 4 * slow && fast > 4 * slowAgain, "\(slow), \(fast), \(slowAgain)")
        #expect(encoder.usesLowLatencyRateControl != standardRateControl)
        #expect(!sent.withLock { $0.dropFirst().contains { $0.keyframe } })
    }

    @Test func encoderUsesLowLatencyRateControlWhenAvailable() throws {
        let encoder = try VideoToolboxH264Encoder(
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
        let encoder = try VideoToolboxH264Encoder(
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
            onError: { err in Issue.record("media error: \(err)") }
        )

        let encoder = try VideoToolboxH264Encoder(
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

    @Test func aReplacedEncoderTakesNoMorePictures() throws {
        let frames = OSAllocatedUnfairLock(initialState: 0)
        let encoder = try VideoToolboxH264Encoder(
            width: 320, height: 240, onFrame: { _, _ in frames.withLock { $0 += 1 } }, onError: { _ in }
        )
        let picture = try blankPicture(width: 320, height: 240)
        encoder.encode(pixelBuffer: picture, pts: .zero, forceKeyframe: true)
        try encoder.flush()
        encoder.retire()
        encoder.encode(pixelBuffer: picture, pts: CMTime(value: 1, timescale: 30), forceKeyframe: true)
        try encoder.flush()
        #expect(frames.withLock { $0 } == 1)

        // Retired while a picture is inside it: that one does not go out either.
        let late = OSAllocatedUnfairLock(initialState: 0)
        let large = try VideoToolboxH264Encoder(
            width: 2560, height: 1440, onFrame: { _, _ in late.withLock { $0 += 1 } }, onError: { _ in }
        )
        large.encode(pixelBuffer: try blankPicture(width: 2560, height: 1440), pts: .zero, forceKeyframe: true)
        let deadline = ContinuousClock.now + .seconds(1)
        while large.framesInFlight == 0, ContinuousClock.now < deadline { usleep(100) }
        large.retire()
        try large.flush()
        #expect(large.metrics.snapshot().encodedFrames == 1)
        #expect(late.withLock { $0 } == 0)
    }

    /// An iPad turning or another window replaces the encoder while a picture is still in it.
    @Test func replacingAnEncoderWithAPictureInItLeavesNothingStuck() throws {
        nonisolated(unsafe) let pictures = try [blankPicture(width: 1668, height: 2388), blankPicture(width: 2388, height: 1668)]
        let made = OSAllocatedUnfairLock(initialState: 0), done = DispatchSemaphore(value: 0)
        // A stuck encoder never goes away, and after about 16 of them no new one can be made.
        Thread.detachNewThread {
            for turn in 0..<40 {
                let picture = pictures[turn % 2]
                let encoder = try? VideoToolboxH264Encoder(
                    width: Int32(CVPixelBufferGetWidth(picture)), height: Int32(CVPixelBufferGetHeight(picture)),
                    onFrame: { _, _ in }, onError: { _ in }
                )
                guard let encoder else { break }
                encoder.encode(pixelBuffer: picture, pts: .zero, forceKeyframe: true)
                made.withLock { $0 += 1 }
                usleep(5_000)
            }
            done.signal()
        }
        #expect(done.wait(timeout: .now() + 30) == .success, "stuck after \(made.withLock { $0 }) encoders")
        #expect(made.withLock { $0 } == 40)
    }

    /// A picture the capture hands over goes out as lossless at once. The tick is so far off here that
    /// only a hand-over that encodes at once can have the frame out in time.
    @Test func aPictureIsMadeLosslessAtOnceNotAtTheNextTick() async throws {
        let frames = OSAllocatedUnfairLock(initialState: [Data]())
        let bridge = MediaBridge(
            onVideoFrame: { _, _ in },
            onError: { _ in },
            onScreenFrame: { data, _ in frames.withLock { $0.append(data) } }
        )
        bridge.screenTickInterval = .seconds(60)
        let encoder = try VideoToolboxH264Encoder(width: 256, height: 256, onFrame: { _, _ in }, onError: { _ in })
        bridge.handOverCaptureForTests(buffer(width: 256, height: 256), encoder: encoder)
        let deadline = ContinuousClock.now + .seconds(30)
        while frames.withLock({ $0.isEmpty }), ContinuousClock.now < deadline {
            try await Task.sleep(for: .milliseconds(2))
        }
        #expect(!frames.withLock { $0.isEmpty })
        #expect(ContinuousClock.now < deadline)
        await bridge.stop()
    }

    /// The capture can give its first picture for the codec before the stream is there, and that one goes as video. On a
    /// screen at rest no other comes. One made for the video alone is not the codec's to read.
    @Test func aPictureThatCameBeforeTheStreamIsSentByIt() async throws {
        let frames = OSAllocatedUnfairLock(initialState: [Data]())
        let bridge = MediaBridge(
            onVideoFrame: { _, _ in },
            onError: { _ in },
            onScreenFrame: { data, _ in frames.withLock { $0.append(data) } }
        )
        bridge.screenTickInterval = .seconds(60)
        let encoder = try VideoToolboxH264Encoder(width: 256, height: 256, onFrame: { _, _ in }, onError: { _ in })
        func begin(after picture: CVPixelBuffer) {
            bridge.seedForKeyframeRefeedTest(encoder: encoder, lastFrame: picture, lastPtsUs: 0)
            bridge.beginScreenStreamForTests(width: 256, height: 256)
            // Waits for what was queued before it.
            bridge.seedForKeyframeRefeedTest(encoder: encoder, lastFrame: picture, lastPtsUs: 0)
        }
        begin(after: try blankPicture(width: 256, height: 256))
        #expect(frames.withLock { $0.isEmpty })
        begin(after: buffer(width: 256, height: 256))
        #expect(frames.withLock { $0.count } == 1)
        await bridge.stop()
    }

    /// The first picture of a new size can come before the change is through, and on a screen at rest no other comes. One of
    /// an earlier size never goes out again, and none does when the size has stayed: it may show what is left out now.
    @Test func theFirstPictureOfANewSizeIsKept() async throws {
        let video = OSAllocatedUnfairLock(initialState: 0), lossless = OSAllocatedUnfairLock(initialState: 0)
        let bridge = MediaBridge(
            onVideoFrame: { _, _ in },
            onError: { _ in },
            onScreenFrame: { _, _ in lossless.withLock { $0 += 1 } }
        )
        bridge.screenTickInterval = .seconds(60)
        let old = try VideoToolboxH264Encoder(width: 128, height: 128, onFrame: { _, _ in }, onError: { _ in })
        func videoSent(newSize: (width: Int, height: Int)?) throws -> Int {
            let next = try VideoToolboxH264Encoder(
                width: 256, height: 256, onFrame: { _, _ in video.withLock { $0 += 1 } }, onError: { _ in }
            )
            next.requestKeyframe()
            let picture = try blankPicture(width: 256, height: 256)
            bridge.seedForKeyframeRefeedTest(encoder: old, lastFrame: picture, lastPtsUs: 0)
            let before = video.withLock { $0 }
            bridge.goOnForTests(with: next, newSize: newSize)
            try next.flush()
            return video.withLock { $0 } - before
        }
        #expect(try videoSent(newSize: (256, 256)) == 1)
        #expect(try videoSent(newSize: (128, 128)) == 0)
        #expect(try videoSent(newSize: nil) == 0)

        /// The stream has taken the picture, or has yet to. In the end it starts over with the one it has, if any.
        func losslessSent(newSize: (width: Int, height: Int)?, taken: Bool) throws -> Int {
            let picture = buffer(width: 256, height: 256)
            if taken {
                bridge.handOverCaptureForTests(picture, encoder: old)
            } else {
                bridge.beginScreenStreamForTests(width: 256, height: 256)
            }
            bridge.goOnForTests(with: old, newSize: newSize, waiting: taken ? nil : picture)
            let before = lossless.withLock { $0 }
            bridge.screenRestart()
            // Waits for what was queued before it.
            bridge.seedForKeyframeRefeedTest(encoder: old, lastFrame: try blankPicture(width: 256, height: 256), lastPtsUs: 0)
            return lossless.withLock { $0 } - before
        }
        for taken in [true, false] {
            #expect(try losslessSent(newSize: (256, 256), taken: taken) == 1, "taken \(taken)")
            #expect(try losslessSent(newSize: (128, 128), taken: taken) == 0, "taken \(taken)")
            #expect(try losslessSent(newSize: nil, taken: taken) == 0, "taken \(taken)")
        }
        await bridge.stop()
    }
}
