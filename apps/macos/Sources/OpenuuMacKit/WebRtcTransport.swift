import AVFoundation
import CoreMedia
import Foundation
import OpenuuMacCore

/// Hardware-backed Annex-B H.264 decoder feeder pushing AVCC CMSampleBuffers directly into `NativeH264DisplayView`.
@MainActor
public final class H264SampleBufferAssembler {
    private var sps: Data?
    private var pps: Data?
    private var formatDesc: CMVideoFormatDescription?

    public init() {}

    @discardableResult
    public func ingestAnnexBFrame(_ annexB: Data, ptsSeconds: Double, into view: NativeH264DisplayView) -> Bool {
        let nalus = AnnexBNaluParser.splitUnits(annexB)
        var sliceNalus: [Data] = []
        var paramsUpdated = false

        for nalu in nalus {
            guard let header = nalu.first else { continue }
            let naluType = header & 0x1F
            switch naluType {
            case 7:
                sps = nalu
                paramsUpdated = true
            case 8:
                pps = nalu
                paramsUpdated = true
            case 1, 5:
                sliceNalus.append(nalu)
            default:
                break
            }
        }

        if paramsUpdated, let sps, let pps {
            formatDesc = Self.makeFormatDescription(sps: sps, pps: pps)
        }

        guard let formatDesc, !sliceNalus.isEmpty,
              let sample = Self.makeSampleBuffer(nalus: sliceNalus, formatDesc: formatDesc, ptsSeconds: ptsSeconds)
        else { return false }
        view.enqueue(sample)
        return true
    }

    private static func makeFormatDescription(sps: Data, pps: Data) -> CMVideoFormatDescription? {
        var desc: CMVideoFormatDescription?
        let status: OSStatus = sps.withUnsafeBytes { spsBuf in
            pps.withUnsafeBytes { ppsBuf in
                guard let spsPtr = spsBuf.baseAddress?.assumingMemoryBound(to: UInt8.self),
                      let ppsPtr = ppsBuf.baseAddress?.assumingMemoryBound(to: UInt8.self)
                else { return kCMFormatDescriptionError_InvalidParameter }
                let pointers: [UnsafePointer<UInt8>] = [spsPtr, ppsPtr]
                let sizes: [Int] = [sps.count, pps.count]
                return pointers.withUnsafeBufferPointer { ptrBuf in
                    sizes.withUnsafeBufferPointer { sizeBuf in
                        CMVideoFormatDescriptionCreateFromH264ParameterSets(
                            allocator: kCFAllocatorDefault,
                            parameterSetCount: 2,
                            parameterSetPointers: ptrBuf.baseAddress!,
                            parameterSetSizes: sizeBuf.baseAddress!,
                            nalUnitHeaderLength: 4,
                            formatDescriptionOut: &desc
                        )
                    }
                }
            }
        }
        return status == noErr ? desc : nil
    }

    private static func makeSampleBuffer(
        nalus: [Data],
        formatDesc: CMVideoFormatDescription,
        ptsSeconds: Double
    ) -> CMSampleBuffer? {
        var totalSize = 0
        for nalu in nalus { totalSize += 4 + nalu.count }
        var avccData = Data(capacity: totalSize)
        for nalu in nalus {
            var lengthBE = UInt32(nalu.count).bigEndian
            withUnsafeBytes(of: &lengthBE) { avccData.append(contentsOf: $0) }
            avccData.append(nalu)
        }

        var blockBuffer: CMBlockBuffer?
        let allocStatus = CMBlockBufferCreateWithMemoryBlock(
            allocator: kCFAllocatorDefault,
            memoryBlock: nil,
            blockLength: avccData.count,
            blockAllocator: kCFAllocatorDefault,
            customBlockSource: nil,
            offsetToData: 0,
            dataLength: avccData.count,
            flags: 0,
            blockBufferOut: &blockBuffer
        )
        guard allocStatus == noErr, let blockBuffer else { return nil }

        let copyStatus = avccData.withUnsafeBytes { rawBuf -> OSStatus in
            guard let base = rawBuf.baseAddress else { return kCMBlockBufferBadLengthParameterErr }
            return CMBlockBufferReplaceDataBytes(
                with: base,
                blockBuffer: blockBuffer,
                offsetIntoDestination: 0,
                dataLength: avccData.count
            )
        }
        guard copyStatus == noErr else { return nil }

        var sampleSize = avccData.count
        var timing = CMSampleTimingInfo(
            duration: CMTime(value: 1, timescale: 60),
            presentationTimeStamp: CMTime(seconds: ptsSeconds, preferredTimescale: 90_000),
            decodeTimeStamp: .invalid
        )
        var sampleBuffer: CMSampleBuffer?
        let sbStatus = CMSampleBufferCreateReady(
            allocator: kCFAllocatorDefault,
            dataBuffer: blockBuffer,
            formatDescription: formatDesc,
            sampleCount: 1,
            sampleTimingEntryCount: 1,
            sampleTimingArray: &timing,
            sampleSizeEntryCount: 1,
            sampleSizeArray: &sampleSize,
            sampleBufferOut: &sampleBuffer
        )
        return sbStatus == noErr ? sampleBuffer : nil
    }
}

/// Manages P2P-first WebRTC configuration state; only switches to `.relay` after direct probe failure.
@MainActor
public final class WebRtcTransportCoordinator {
    public private(set) var activePolicy: IceTransportPolicyMode = .all
    public private(set) var currentConfiguration: WebRtcIceConfiguration
    private let stunUrls: [String]
    private let turnUrls: [String]

    public init(stunUrls: [String], turnUrls: [String]) {
        self.stunUrls = stunUrls
        self.turnUrls = turnUrls
        self.currentConfiguration = WebRtcConfigurationBuilder.build(
            policy: .all,
            stunUrls: stunUrls,
            turnUrls: turnUrls
        )
    }

    public func switchToExplicitRelayAfterDirectFailure() {
        activePolicy = .relay
        currentConfiguration = WebRtcConfigurationBuilder.build(
            policy: .relay,
            stunUrls: stunUrls,
            turnUrls: turnUrls
        )
    }
}
