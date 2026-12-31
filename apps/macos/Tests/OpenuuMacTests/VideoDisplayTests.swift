import AppKit
import CoreMedia
import Testing
@testable import OpenuuMacKit

/// Pictures are fed when they are due. Holding them for their timestamps would only add delay.
@MainActor
@Test func picturesShowAsSoonAsTheyArrive() throws {
    var pixels: CVPixelBuffer?
    CVPixelBufferCreate(nil, 64, 64, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
                        [kCVPixelBufferIOSurfacePropertiesKey: [:]] as CFDictionary, &pixels)
    let image = try #require(pixels)
    var format: CMVideoFormatDescription?
    CMVideoFormatDescriptionCreateForImageBuffer(allocator: nil, imageBuffer: image, formatDescriptionOut: &format)
    var timing = CMSampleTimingInfo(duration: .invalid, presentationTimeStamp: CMTime(value: 1, timescale: 30),
                                    decodeTimeStamp: .invalid)
    var sample: CMSampleBuffer?
    CMSampleBufferCreateReadyWithImageBuffer(allocator: nil, imageBuffer: image, formatDescription: try #require(format),
                                             sampleTiming: &timing, sampleBufferOut: &sample)
    let picture = try #require(sample)

    NativeH264DisplayView(frame: .zero).enqueue(picture)

    let attachments = CMSampleBufferGetSampleAttachmentsArray(picture, createIfNecessary: false) as? [[String: Any]]
    #expect(attachments?.first?[kCMSampleAttachmentKey_DisplayImmediately as String] as? Bool == true)
}

private func screenPicture() throws -> CVPixelBuffer {
    var pixels = [UInt32](repeating: 0xFF20_4060, count: 64 * 64)
    return try #require(ScreenPictures.shared.buffer(copying: &pixels, width: 64, height: 64))
}

/// A main queue that is held up must hold one picture, not every one that arrived meanwhile.
@Test func onlyTheNewestWaitingPictureIsKept() throws {
    let line = PictureLine()
    let first = line.leave(try screenPicture())
    let second = line.leave(try screenPicture())
    #expect(line.take(first) == nil)
    #expect(line.take(second) != nil)
    #expect(line.take(second) == nil)
}

/// The sender is told, and sends the picture again, instead of taking a picture nobody saw for shown.
@Test func aPictureThatCannotBeShownIsReported() {
    var pixels = [UInt32](repeating: 0, count: 4)
    #expect(!openuu_mac_video_view_show_bgra(nil, &pixels, 2, 2))
}

@MainActor
@Test func aLosslessPictureStaysUntilNewerVideoArrives() async throws {
    var pixels: CVPixelBuffer?
    CVPixelBufferCreate(nil, 64, 64, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
                        [kCVPixelBufferIOSurfacePropertiesKey: [:]] as CFDictionary, &pixels)
    let image = try #require(pixels)
    var format: CMVideoFormatDescription?
    CMVideoFormatDescriptionCreateForImageBuffer(allocator: nil, imageBuffer: image, formatDescriptionOut: &format)
    func video() throws -> CMSampleBuffer {
        var timing = CMSampleTimingInfo(duration: .invalid, presentationTimeStamp: CMTime(value: 1, timescale: 30),
                                        decodeTimeStamp: .invalid)
        var sample: CMSampleBuffer?
        CMSampleBufferCreateReadyWithImageBuffer(allocator: nil, imageBuffer: image, formatDescription: try #require(format),
                                                 sampleTiming: &timing, sampleBufferOut: &sample)
        return try #require(sample)
    }
    let view = NativeH264DisplayView(frame: NSRect(x: 0, y: 0, width: 64, height: 64))
    let wait = Duration.seconds(NativeH264DisplayView.pictureStays * 3)

    view.show(picture: try screenPicture())
    view.enqueue(try video())
    // The picture that follows is newer than that video frame.
    view.show(picture: try screenPicture())
    try await Task.sleep(for: wait)
    #expect(!view.pictureLayer.isHidden)

    view.enqueue(try video())
    try await Task.sleep(for: wait)
    #expect(view.pictureLayer.isHidden)
}
