@preconcurrency import AVFoundation
import CoreMedia
import os
import Testing
@testable import OpenuuSystem

/// A captured sample with 440 Hz on the left and 660 Hz on the right.
private func capturedSound(from start: Int, frames: Int, interleaved: Bool) throws -> CMSampleBuffer {
    let format = try #require(AVAudioFormat(
        commonFormat: .pcmFormatFloat32, sampleRate: 48_000, channels: 2, interleaved: interleaved
    ))
    let pcm = try #require(AVAudioPCMBuffer(pcmFormat: format, frameCapacity: AVAudioFrameCount(frames)))
    pcm.frameLength = AVAudioFrameCount(frames)
    for (channel, hertz) in [440.0, 660.0].enumerated() {
        for frame in 0..<frames {
            let value = Float(0.5 * sin(2 * .pi * hertz * Double(start + frame) / 48_000))
            pcm.floatChannelData![channel][frame * pcm.stride] = value
        }
    }
    var sample: CMSampleBuffer?
    var timing = CMSampleTimingInfo(
        duration: CMTime(value: 1, timescale: 48_000),
        presentationTimeStamp: CMTime(value: CMTimeValue(start), timescale: 48_000),
        decodeTimeStamp: .invalid
    )
    CMSampleBufferCreate(
        allocator: nil, dataBuffer: nil, dataReady: false, makeDataReadyCallback: nil, refcon: nil,
        formatDescription: format.formatDescription, sampleCount: frames, sampleTimingEntryCount: 1,
        sampleTimingArray: &timing, sampleSizeEntryCount: 0, sampleSizeArray: nil, sampleBufferOut: &sample
    )
    let captured = try #require(sample)
    let stored = CMSampleBufferSetDataBufferFromAudioBufferList(
        captured, blockBufferAllocator: nil, blockBufferMemoryAllocator: nil, flags: 0, bufferList: pcm.audioBufferList
    )
    #expect(stored == noErr)
    return captured
}

/// The pitch of each channel after decoding the packets one by one, as a controller does.
private func pitches(of packets: [Data]) throws -> [Double] {
    let opus = try #require(AVAudioFormat(settings: [
        AVFormatIDKey: kAudioFormatOpus, AVSampleRateKey: 48_000, AVNumberOfChannelsKey: 2,
    ]))
    let pcm = try #require(AVAudioFormat(standardFormatWithSampleRate: 48_000, channels: 2))
    let decoder = try #require(AVAudioConverter(from: opus, to: pcm))
    var channels: [[Float]] = [[], []]
    for packet in packets {
        let input = AVAudioCompressedBuffer(format: opus, packetCapacity: 1, maximumPacketSize: packet.count)
        packet.copyBytes(to: input.data.assumingMemoryBound(to: UInt8.self), count: packet.count)
        input.byteLength = UInt32(packet.count)
        input.packetCount = 1
        input.packetDescriptions?.pointee = .init(
            mStartOffset: 0, mVariableFramesInPacket: 0, mDataByteSize: UInt32(packet.count)
        )
        let output = try #require(AVAudioPCMBuffer(pcmFormat: pcm, frameCapacity: 5_760))
        let fed = OSAllocatedUnfairLock(initialState: false)
        decoder.convert(to: output, error: nil) { _, status in
            let again = fed.withLock { fed in defer { fed = true }; return fed }
            status.pointee = again ? .noDataNow : .haveData
            return again ? nil : input
        }
        for channel in 0..<2 {
            channels[channel] += UnsafeBufferPointer(
                start: output.floatChannelData![channel], count: Int(output.frameLength)
            )
        }
    }
    return channels.map { samples in
        let settled = Array(samples.dropFirst(4_800))
        let rises = zip(settled, settled.dropFirst()).filter { $0 < 0 && $1 >= 0 }.count
        return Double(rises) * 48_000 / Double(max(settled.count, 1))
    }
}

@Test(arguments: [true, false], [480, 960, 1_024, 4_096])
func capturedSoundKeepsItsPitchAndTiming(interleaved: Bool, frames: Int) throws {
    let encoder = OpusEncoder()
    var packets: [(data: Data, ptsUs: Int64)] = []
    for start in stride(from: 0, to: 96_000, by: frames) {
        packets += encoder.encode(try capturedSound(from: start, frames: frames, interleaved: interleaved))
    }
    #expect((95...103).contains(packets.count), "\(packets.count)")
    #expect(zip(packets, packets.dropFirst()).allSatisfy { $1.ptsUs - $0.ptsUs == 20_000 })
    let pitch = try pitches(of: packets.map(\.data))
    #expect(abs(pitch[0] - 440) < 10 && abs(pitch[1] - 660) < 10, "\(pitch)")
}

@Test func soundTimingFollowsCaptureAfterAGap() throws {
    let encoder = OpusEncoder()
    let before = encoder.encode(try capturedSound(from: 0, frames: 4_800, interleaved: false))
    let after = encoder.encode(try capturedSound(from: 480_000, frames: 4_800, interleaved: false))
    #expect(try #require(before.last).ptsUs < 100_000)
    #expect(try #require(after.first).ptsUs == 10_000_000)
}
