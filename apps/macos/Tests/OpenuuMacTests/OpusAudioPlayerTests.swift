@preconcurrency import AVFoundation
import Testing
@testable import OpenuuMacKit

/// 20 ms Opus packets of a 440 Hz tone.
private func tonePackets(_ count: Int) throws -> [Data] {
    let pcm = try #require(AVAudioFormat(standardFormatWithSampleRate: 48_000, channels: 2))
    let opus = try #require(AVAudioFormat(settings: [
        AVFormatIDKey: kAudioFormatOpus, AVSampleRateKey: 48_000, AVNumberOfChannelsKey: 2,
    ]))
    let converter = try #require(AVAudioConverter(from: pcm, to: opus))
    let second = try #require(AVAudioPCMBuffer(pcmFormat: pcm, frameCapacity: 48_000))
    second.frameLength = 48_000
    for frame in 0..<48_000 {
        let value = Float(0.5 * sin(2 * .pi * 440 * Double(frame) / 48_000))
        second.floatChannelData![0][frame] = value
        second.floatChannelData![1][frame] = value
    }
    let packets = AVAudioCompressedBuffer(
        format: opus, packetCapacity: AVAudioPacketCount(count), maximumPacketSize: converter.maximumOutputPacketSize
    )
    converter.convert(to: packets, error: nil) { _, status in
        status.pointee = .haveData
        return second
    }
    let layout = try #require(packets.packetDescriptions)
    return (0..<Int(packets.packetCount)).map {
        Data(bytes: packets.data + Int(layout[$0].mStartOffset), count: Int(layout[$0].mDataByteSize))
    }
}

/// Renders into memory, so nothing is heard and the Mac needs no sound output.
@Test func remoteSoundKeepsUpWithThePictureAndResumesAfterTheOutputStops() throws {
    let format = try #require(AVAudioFormat(standardFormatWithSampleRate: 48_000, channels: 2))
    let engine = AVAudioEngine()
    try engine.enableManualRenderingMode(.offline, format: format, maximumFrameCount: 4_800)
    let player = try #require(OpusAudioPlayer(engine: engine))
    let packets = try tonePackets(100)
    #expect(packets.count == 100)

    func render(seconds: Double) throws -> (heard: Double, hertz: Double) {
        let buffer = try #require(AVAudioPCMBuffer(pcmFormat: format, frameCapacity: 4_800))
        var samples: [Float] = []
        while Double(samples.count) < seconds * 48_000 {
            #expect(try engine.renderOffline(4_800, to: buffer) == .success)
            samples += UnsafeBufferPointer(start: buffer.floatChannelData![0], count: Int(buffer.frameLength))
        }
        let loud = samples.indices.filter { abs(samples[$0]) > 0.05 }
        guard let first = loud.first, let last = loud.last else { return (0, 0) }
        let heard = Double(last - first) / 48_000
        let rises = (first..<last).filter { samples[$0] < 0 && samples[$0 + 1] >= 0 }.count
        return (heard, Double(rises) / heard)
    }

    for _ in 0..<2 {
        packets.forEach(player.feed)
        player.queue.sync {}
        let sound = try render(seconds: 1)
        #expect((0.07...0.11).contains(sound.heard), "\(sound)")
        #expect((420...460).contains(sound.hertz), "\(sound)")
        engine.stop()
    }
}

/// The host sends nothing while nothing plays on it, so packets stop and start again.
@Test func soundAfterASilenceOfNoPacketsPlaysAtOnce() throws {
    let format = try #require(AVAudioFormat(standardFormatWithSampleRate: 48_000, channels: 2))
    let engine = AVAudioEngine()
    try engine.enableManualRenderingMode(.offline, format: format, maximumFrameCount: 4_800)
    let player = try #require(OpusAudioPlayer(engine: engine))
    let packets = try tonePackets(8)

    /// When the first audible sample of the next stretch comes, in seconds.
    func firstSound(rendering seconds: Double) throws -> Double? {
        let buffer = try #require(AVAudioPCMBuffer(pcmFormat: format, frameCapacity: 4_800))
        var samples: [Float] = []
        while Double(samples.count) < seconds * 48_000 {
            #expect(try engine.renderOffline(4_800, to: buffer) == .success)
            samples += UnsafeBufferPointer(start: buffer.floatChannelData![0], count: Int(buffer.frameLength))
        }
        return samples.firstIndex { abs($0) > 0.05 }.map { Double($0) / 48_000 }
    }

    packets[..<4].forEach(player.feed)
    player.queue.sync {}
    #expect(try firstSound(rendering: 1) != nil)
    #expect(try firstSound(rendering: 2) == nil)
    packets[4...].forEach(player.feed)
    player.queue.sync {}
    let after = try #require(try firstSound(rendering: 1))
    #expect(after < 0.05, "\(after)")
}
