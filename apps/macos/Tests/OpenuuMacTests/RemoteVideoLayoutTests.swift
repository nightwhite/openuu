import CoreGraphics
import Foundation
import Testing
@testable import OpenuuMacCore

@Test func aspectFitRectCentersALetterboxedPicture() {
    let bounds = CGRect(x: 0, y: 0, width: 1000, height: 500)
    // A 16:9 picture inside a twice-as-wide box leaves bars on the sides.
    let rect = RemoteVideoLayout.aspectFitRect(
        videoSize: CGSize(width: 1920, height: 1080),
        in: bounds
    )
    #expect(rect.height == 500)
    #expect(abs(rect.width - 500 * 1920 / 1080) < 0.001)
    #expect(abs(rect.midX - bounds.midX) < 0.001)
    #expect(abs(rect.midY - bounds.midY) < 0.001)
}

@Test func aspectFitRectFallsBackToTheBoxWithoutAVideoSize() {
    let bounds = CGRect(x: 10, y: 20, width: 300, height: 200)
    #expect(RemoteVideoLayout.aspectFitRect(videoSize: .zero, in: bounds) == bounds)
    #expect(
        RemoteVideoLayout.aspectFitRect(
            videoSize: CGSize(width: 100, height: 100),
            in: .zero
        ) == .zero
    )
}

@Test func normalizedPointMapsOntoThePictureAndRejectsTheBars() {
    let video = CGRect(x: 250, y: 0, width: 500, height: 500)
    let center = RemoteVideoLayout.normalizedPoint(
        CGPoint(x: 500, y: 250),
        in: video
    )
    #expect(center == CGPoint(x: 0.5, y: 0.5))

    // The bottom-left corner in the view's bottom-up coordinates.
    let corner = RemoteVideoLayout.normalizedPoint(
        CGPoint(x: 250, y: 0),
        in: video
    )
    #expect(corner == CGPoint(x: 0, y: 1))

    // A click in the letterbox bar has no position on the remote window.
    #expect(
        RemoteVideoLayout.normalizedPoint(CGPoint(x: 100, y: 250), in: video) == nil
    )
    #expect(
        RemoteVideoLayout.normalizedPoint(CGPoint(x: 500, y: 600), in: video) == nil
    )
}

@Test func normalizedPointIsTopDownWhileTheViewIsBottomUp() {
    let video = CGRect(x: 250, y: 0, width: 500, height: 500)

    // The view is not flipped, so the top of the picture is the *largest* y.
    let top = RemoteVideoLayout.normalizedPoint(CGPoint(x: 500, y: 500), in: video)
    #expect(top != nil)
    #expect(abs((top?.x ?? -1) - 0.5) < 0.0001)
    #expect(abs((top?.y ?? -1) - 0.0) < 0.0001)

    let bottom = RemoteVideoLayout.normalizedPoint(CGPoint(x: 500, y: 0), in: video)
    #expect(bottom != nil)
    #expect(abs((bottom?.x ?? -1) - 0.5) < 0.0001)
    #expect(abs((bottom?.y ?? -1) - 1.0) < 0.0001)

    // The host maps the normalized y top-down, so the picture must not be
    // mirrored: clicking the top of the picture is y = 0.
    let quarter = RemoteVideoLayout.normalizedPoint(CGPoint(x: 500, y: 375), in: video)
    #expect(abs((quarter?.y ?? -1) - 0.25) < 0.0001)
}

@Test func normalizedPointRejectsPointsOutsideThePicture() {
    let video = CGRect(x: 250, y: 0, width: 500, height: 500)

    // Left and right letterbox bars.
    #expect(RemoteVideoLayout.normalizedPoint(CGPoint(x: 100, y: 250), in: video) == nil)
    #expect(RemoteVideoLayout.normalizedPoint(CGPoint(x: 900, y: 250), in: video) == nil)
    // Below and above the picture.
    #expect(RemoteVideoLayout.normalizedPoint(CGPoint(x: 500, y: -10), in: video) == nil)
    #expect(RemoteVideoLayout.normalizedPoint(CGPoint(x: 500, y: 600), in: video) == nil)
    // An empty rectangle has no picture to hit.
    #expect(RemoteVideoLayout.normalizedPoint(CGPoint(x: 0, y: 0), in: .zero) == nil)
}

@Test func normalizedPointKeepsTheHorizontalAxisUnchanged() {
    let video = CGRect(x: 250, y: 0, width: 500, height: 500)

    let left = RemoteVideoLayout.normalizedPoint(CGPoint(x: 250, y: 250), in: video)
    #expect(abs((left?.x ?? -1) - 0.0) < 0.0001)

    let right = RemoteVideoLayout.normalizedPoint(CGPoint(x: 750, y: 250), in: video)
    #expect(abs((right?.x ?? -1) - 1.0) < 0.0001)
}

@Test func clampedPointHoldsADragAtThePictureEdge() {
    let picture = CGRect(x: 0, y: 100, width: 640, height: 200)
    #expect(RemoteVideoLayout.clampedPoint(CGPoint(x: 700, y: 390), in: picture) == CGPoint(x: 1, y: 0))
    #expect(RemoteVideoLayout.clampedPoint(CGPoint(x: -5, y: 0), in: picture) == CGPoint(x: 0, y: 1))
    #expect(RemoteVideoLayout.clampedPoint(CGPoint(x: 160, y: 150), in: picture) == CGPoint(x: 0.25, y: 0.75))
    #expect(RemoteVideoLayout.clampedPoint(.zero, in: .zero) == nil)
}
