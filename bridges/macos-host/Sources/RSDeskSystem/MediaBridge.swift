@preconcurrency import AVFoundation
@preconcurrency import CoreMedia
import Foundation
import os
@preconcurrency import ScreenCaptureKit
@preconcurrency import VideoToolbox

private let annexBPrefix: [UInt8] = [0, 0, 0, 1]

public enum MediaBridgeError: Error {
    case osStatus(String, OSStatus)
    case missingHardwareEncoder
    case displayNotFound(CGDirectDisplayID)
}

private func checkOSStatus(_ status: OSStatus, _ label: String) throws {
    guard status == noErr else { throw MediaBridgeError.osStatus(label, status) }
}

private final class OnceGate: @unchecked Sendable {
    private let state = OSAllocatedUnfairLock(initialState: false)
    private let sem: DispatchSemaphore

    init(_ sem: DispatchSemaphore) {
        self.sem = sem
    }

    func release() {
        let shouldSignal = state.withLock { released -> Bool in
            if released { return false }
            released = true
            return true
        }
        if shouldSignal { sem.signal() }
    }
}

private func convertSampleToAnnexB(_ sample: CMSampleBuffer) throws -> Data {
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

    var output = Data()
    let attachments = CMSampleBufferGetSampleAttachmentsArray(sample, createIfNecessary: false)
        as? [[String: Any]]
    if attachments?.first?[kCMSampleAttachmentKey_NotSync as String] as? Bool != true {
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
            guard let ptr else { continue }
            output.append(contentsOf: annexBPrefix)
            output.append(ptr, count: size)
        }
    }

    let totalLen = CMBlockBufferGetDataLength(block)
    var avcc = Data(count: totalLen)
    try checkOSStatus(
        avcc.withUnsafeMutableBytes { raw in
            guard let addr = raw.baseAddress else { return kCMBlockBufferBadPointerParameterErr }
            return CMBlockBufferCopyDataBytes(block, atOffset: 0, dataLength: totalLen, destination: addr)
        },
        "CMBlockBufferCopyDataBytes"
    )

    var offset = 0
    while offset + 4 <= avcc.count {
        let len = avcc[offset..<(offset + 4)].reduce(0) { ($0 << 8) | Int($1) }
        offset += 4
        guard len > 0, len <= avcc.count - offset else {
            throw MediaBridgeError.osStatus("Invalid H.264 NAL size", -1)
        }
        output.append(contentsOf: annexBPrefix)
        output.append(avcc[offset..<(offset + len)])
        offset += len
    }
    return output
}

public final class VideoToolboxH264Encoder: @unchecked Sendable {
    private let session: VTCompressionSession
    private let fps: Int32
    private let onFrame: @Sendable (Data, Int64) -> Void
    private let onError: @Sendable (Error) -> Void
    private let slot = DispatchSemaphore(value: 1)

    public init(
        width: Int32,
        height: Int32,
        fps: Int32 = 30,
        bitrateBps: Int = 4_000_000,
        onFrame: @escaping @Sendable (Data, Int64) -> Void,
        onError: @escaping @Sendable (Error) -> Void
    ) throws {
        self.fps = fps
        self.onFrame = onFrame
        self.onError = onError

        var session: VTCompressionSession?
        let spec: [CFString: Any] = [
            kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder: true,
        ]
        try checkOSStatus(
            VTCompressionSessionCreate(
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
            ),
            "VTCompressionSessionCreate"
        )
        guard let session else { throw MediaBridgeError.missingHardwareEncoder }
        let props: [(CFString, CFTypeRef)] = [
            (kVTCompressionPropertyKey_RealTime, kCFBooleanTrue),
            (kVTCompressionPropertyKey_AllowFrameReordering, kCFBooleanFalse),
            (kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality, kCFBooleanTrue),
            (kVTCompressionPropertyKey_ProfileLevel, kVTProfileLevel_H264_ConstrainedBaseline_AutoLevel),
            (kVTCompressionPropertyKey_ExpectedFrameRate, NSNumber(value: fps)),
            (kVTCompressionPropertyKey_AverageBitRate, NSNumber(value: bitrateBps)),
            (kVTCompressionPropertyKey_MaxKeyFrameInterval, NSNumber(value: fps * 2)),
            (kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration, NSNumber(value: 2)),
        ]
        for (k, v) in props {
            try checkOSStatus(VTSessionSetProperty(session, key: k, value: v), "VTSessionSetProperty")
        }
        try checkOSStatus(VTCompressionSessionPrepareToEncodeFrames(session), "PrepareToEncodeFrames")
        self.session = session
    }

    deinit {
        VTCompressionSessionInvalidate(session)
    }

    public func encode(pixelBuffer: CVPixelBuffer, pts: CMTime, forceKeyframe: Bool) {
        guard slot.wait(timeout: .now()) == .success else { return }
        let gate = OnceGate(slot)

        var infoFlags = VTEncodeInfoFlags()
        let frameProps = forceKeyframe ? ([kVTEncodeFrameOptionKey_ForceKeyFrame: true] as CFDictionary) : nil
        let status = VTCompressionSessionEncodeFrame(
            session,
            imageBuffer: pixelBuffer,
            presentationTimeStamp: pts,
            duration: CMTime(value: 1, timescale: fps),
            frameProperties: frameProps,
            infoFlagsOut: &infoFlags
        ) { [self] status, flags, sample in
            defer { gate.release() }
            guard status == noErr, !flags.contains(.frameDropped), let sample else { return }
            do {
                let annexB = try convertSampleToAnnexB(sample)
                let micros = CMTimeConvertScale(sample.presentationTimeStamp, timescale: 1_000_000, method: .default).value
                onFrame(annexB, micros)
            } catch {
                onError(error)
            }
        }
        if status != noErr || infoFlags.contains(.frameDropped) {
            gate.release()
        }
    }

    public func flush() throws {
        try checkOSStatus(
            VTCompressionSessionCompleteFrames(session, untilPresentationTimeStamp: .invalid),
            "VTCompressionSessionCompleteFrames"
        )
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
                kCVPixelFormatType_32BGRA,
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
}

public final class MediaBridge: NSObject, SCStreamOutput, SCStreamDelegate, @unchecked Sendable {
    private struct MutableState {
        var stream: SCStream?
        var encoder: VideoToolboxH264Encoder?
        var opusConverter: AVAudioConverter?
        var opusInFormat: AVAudioFormat?
        var opusOutFormat: AVAudioFormat?
        var forceNextKeyframe = true
    }

    private let state = OSAllocatedUnfairLock(initialState: MutableState())
    private let videoQueue = DispatchQueue(label: "dev.rsdesk.capture.video", qos: .userInteractive)
    private let audioQueue = DispatchQueue(label: "dev.rsdesk.capture.audio", qos: .userInteractive)
    private let onVideoFrame: @Sendable (Data, Int64) -> Void
    private let onAudioPcm: @Sendable (Data, Int64) -> Void
    private let onError: @Sendable (Error) -> Void

    public init(
        onVideoFrame: @escaping @Sendable (Data, Int64) -> Void,
        onAudioPcm: @escaping @Sendable (Data, Int64) -> Void,
        onError: @escaping @Sendable (Error) -> Void
    ) {
        self.onVideoFrame = onVideoFrame
        self.onAudioPcm = onAudioPcm
        self.onError = onError
        super.init()
    }

    public func requestKeyframe() {
        state.withLock { $0.forceNextKeyframe = true }
    }

    public func start(displayID: CGDirectDisplayID, encodeWidth: Int, encodeHeight: Int, bitrateBps: Int = 4_000_000) async throws {
        await stop()
        let content = try await SCShareableContent.excludingDesktopWindows(false, onScreenWindowsOnly: false)
        guard let display = content.displays.first(where: { $0.displayID == displayID }) else {
            throw MediaBridgeError.displayNotFound(displayID)
        }
        let filter = SCContentFilter(display: display, excludingWindows: [])
        let config = makeStreamConfig(width: encodeWidth, height: encodeHeight)
        let newEncoder = try VideoToolboxH264Encoder(
            width: Int32(encodeWidth),
            height: Int32(encodeHeight),
            bitrateBps: bitrateBps,
            onFrame: onVideoFrame,
            onError: onError
        )
        let inFmt = AVAudioFormat(commonFormat: .pcmFormatFloat32, sampleRate: 48_000, channels: 2, interleaved: false)
        let outFmt = AVAudioFormat(settings: [
            AVFormatIDKey: kAudioFormatOpus,
            AVSampleRateKey: 48_000,
            AVNumberOfChannelsKey: 2,
            AVEncoderBitRateKey: 64_000,
        ])
        let converter = (inFmt != nil && outFmt != nil) ? AVAudioConverter(from: inFmt!, to: outFmt!) : nil
        let stream = SCStream(filter: filter, configuration: config, delegate: self)
        try stream.addStreamOutput(self, type: .screen, sampleHandlerQueue: videoQueue)
        try stream.addStreamOutput(self, type: .audio, sampleHandlerQueue: audioQueue)
        try await stream.startCapture()
        state.withLock {
            $0.encoder = newEncoder
            $0.opusConverter = converter
            $0.opusInFormat = inFmt
            $0.opusOutFormat = outFmt
            $0.stream = stream
            $0.forceNextKeyframe = true
        }
    }

    public func reconfigure(displayID: CGDirectDisplayID, encodeWidth: Int, encodeHeight: Int, bitrateBps: Int = 4_000_000) async throws {
        let existing = state.withLock { $0.stream }
        guard let existing else {
            try await start(displayID: displayID, encodeWidth: encodeWidth, encodeHeight: encodeHeight, bitrateBps: bitrateBps)
            return
        }
        let content = try await SCShareableContent.excludingDesktopWindows(false, onScreenWindowsOnly: false)
        guard let display = content.displays.first(where: { $0.displayID == displayID }) else {
            throw MediaBridgeError.displayNotFound(displayID)
        }
        let filter = SCContentFilter(display: display, excludingWindows: [])
        let config = makeStreamConfig(width: encodeWidth, height: encodeHeight)
        let nextEncoder = try VideoToolboxH264Encoder(
            width: Int32(encodeWidth),
            height: Int32(encodeHeight),
            bitrateBps: bitrateBps,
            onFrame: onVideoFrame,
            onError: onError
        )
        try await existing.updateContentFilter(filter)
        try await existing.updateConfiguration(config)
        state.withLock {
            $0.encoder = nextEncoder
            $0.forceNextKeyframe = true
        }
    }

    public func stop() async {
        let active = state.withLock { s -> SCStream? in
            let prev = s.stream
            s.stream = nil
            s.encoder = nil
            return prev
        }
        if let active {
            try? await active.stopCapture()
        }
    }

    private func makeStreamConfig(width: Int, height: Int) -> SCStreamConfiguration {
        let config = SCStreamConfiguration()
        config.width = max(2, (width / 2) * 2)
        config.height = max(2, (height / 2) * 2)
        config.scalesToFit = true
        config.pixelFormat = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
        config.minimumFrameInterval = CMTime(value: 1, timescale: 30)
        config.showsCursor = true
        config.capturesAudio = true
        config.sampleRate = 48_000
        config.channelCount = 2
        config.queueDepth = 4
        return config
    }

    public func stream(_ stream: SCStream, didStopWithError error: Error) {
        onError(error)
    }

    public func stream(_ stream: SCStream, didOutputSampleBuffer sample: CMSampleBuffer, of type: SCStreamOutputType) {
        switch type {
        case .screen:
            guard let image = sample.imageBuffer,
                  let attachments = CMSampleBufferGetSampleAttachmentsArray(sample, createIfNecessary: false)
                    as? [[SCStreamFrameInfo: Any]],
                  attachments.first?[.status] as? Int == SCFrameStatus.complete.rawValue
            else { return }
            let (force, activeEncoder) = state.withLock { s -> (Bool, VideoToolboxH264Encoder?) in
                let f = s.forceNextKeyframe
                s.forceNextKeyframe = false
                return (f, s.encoder)
            }
            activeEncoder?.encode(pixelBuffer: image, pts: sample.presentationTimeStamp, forceKeyframe: force)
        case .audio:
            guard let block = sample.dataBuffer else { return }
            let len = CMBlockBufferGetDataLength(block)
            guard len > 0 else { return }
            let micros = CMTimeConvertScale(sample.presentationTimeStamp, timescale: 1_000_000, method: .default).value
            let (conv, inFmt, outFmt) = state.withLock { ($0.opusConverter, $0.opusInFormat, $0.opusOutFormat) }
            if let conv, let inFmt, let outFmt {
                let frameCount = AVAudioFrameCount(len / (MemoryLayout<Float>.size * 2))
                if frameCount > 0, let pcmBuf = AVAudioPCMBuffer(pcmFormat: inFmt, frameCapacity: frameCount) {
                    pcmBuf.frameLength = frameCount
                    if let abList = UnsafeMutableAudioBufferListPointer(pcmBuf.mutableAudioBufferList) as UnsafeMutableAudioBufferListPointer?,
                       abList.count == 2,
                       let ch0 = abList[0].mData?.assumingMemoryBound(to: Float.self),
                       let ch1 = abList[1].mData?.assumingMemoryBound(to: Float.self) {
                        var rawBytes = [Float](repeating: 0, count: Int(frameCount) * 2)
                        let copied = rawBytes.withUnsafeMutableBytes { dst in
                            CMBlockBufferCopyDataBytes(block, atOffset: 0, dataLength: len, destination: dst.baseAddress!)
                        }
                        if copied == noErr {
                            for i in 0..<Int(frameCount) {
                                ch0[i] = rawBytes[i * 2]
                                ch1[i] = rawBytes[i * 2 + 1]
                            }
                            let outBuf = AVAudioCompressedBuffer(format: outFmt, packetCapacity: 8, maximumPacketSize: 4000)
                            let fedLock = OSAllocatedUnfairLock(initialState: false)
                            var err: NSError?
                            let st = conv.convert(to: outBuf, error: &err) { _, status in
                                let alreadyFed = fedLock.withLock { fed in
                                    let prev = fed
                                    fed = true
                                    return prev
                                }
                                if alreadyFed {
                                    status.pointee = .noDataNow
                                    return nil
                                }
                                status.pointee = .haveData
                                return pcmBuf
                            }
                            if (st == .haveData || st == .inputRanDry) && outBuf.byteLength > 0 {
                                let opusData = Data(bytes: outBuf.data, count: Int(outBuf.byteLength))
                                onAudioPcm(opusData, micros)
                            }
                        }
                    }
                }
            }
        default:
            break
        }
    }
}
