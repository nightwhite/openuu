@preconcurrency import AVFoundation
import CoreMedia
import os

/// Compresses captured sound into Opus packets of 20 ms. Not for concurrent use.
final class OpusEncoder: @unchecked Sendable {
    private static let packetUs: Int64 = 20_000
    private let output = AVAudioFormat(settings: [
        AVFormatIDKey: kAudioFormatOpus, AVSampleRateKey: 48_000, AVNumberOfChannelsKey: 2,
    ])
    private var converter: AVAudioConverter?
    private var nextPtsUs: Int64?

    /// The layout comes with each sample. ScreenCaptureKit keeps the two channels apart instead of
    /// alternating them, and mixing that up doubles the pitch.
    func encode(_ sample: CMSampleBuffer) -> [(data: Data, ptsUs: Int64)] {
        let frames = AVAudioFrameCount(sample.numSamples)
        guard let output, let description = sample.formatDescription, frames > 0 else { return [] }
        let input = AVAudioFormat(cmAudioFormatDescription: description)
        if converter?.inputFormat != input { converter = AVAudioConverter(from: input, to: output) }
        guard let converter, let pcm = AVAudioPCMBuffer(pcmFormat: input, frameCapacity: frames) else { return [] }
        pcm.frameLength = frames
        guard CMSampleBufferCopyPCMDataIntoAudioBufferList(
            sample, at: 0, frameCount: Int32(frames), into: pcm.mutableAudioBufferList
        ) == noErr else { return [] }

        let packets = AVAudioCompressedBuffer(format: output, packetCapacity: 8, maximumPacketSize: converter.maximumOutputPacketSize)
        let fed = OSAllocatedUnfairLock(initialState: false)
        converter.convert(to: packets, error: nil) { _, status in
            let again = fed.withLock { fed in defer { fed = true }; return fed }
            status.pointee = again ? .noDataNow : .haveData
            return again ? nil : pcm
        }
        guard let layout = packets.packetDescriptions else { return [] }

        // Samples need not be 20 ms long, so packets keep their own clock until capture skips ahead.
        let capturedUs = CMTimeConvertScale(sample.presentationTimeStamp, timescale: 1_000_000, method: .default).value
        var ptsUs = nextPtsUs ?? capturedUs
        if abs(capturedUs - ptsUs) > 2 * Self.packetUs { ptsUs = capturedUs }
        defer { nextPtsUs = ptsUs }
        return (0..<Int(packets.packetCount)).map { index in
            defer { ptsUs += Self.packetUs }
            return (Data(bytes: packets.data + Int(layout[index].mStartOffset), count: Int(layout[index].mDataByteSize)), ptsUs)
        }
    }
}
