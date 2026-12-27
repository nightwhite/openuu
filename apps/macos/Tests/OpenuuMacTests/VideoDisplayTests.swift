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
