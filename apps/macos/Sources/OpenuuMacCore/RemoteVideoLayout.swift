import CoreGraphics
import Foundation

/// Layout of the remote picture inside the controller's video view.
///
/// The display layer scales the picture to fit (`.resizeAspect`), so the
/// rendered rectangle can be smaller than the view. A click is expressed
/// relative to that rectangle, because the host maps `0...1` back onto the
/// remote window; a click in the letterbox bars has no remote position and
/// is dropped, while a drag into them stays on the picture's edge.
///
/// The normalized point uses the host's convention: `y = 0` is the top of
/// the picture and `y = 1` the bottom, matching every host's top-left-origin
/// display rectangle.
public enum RemoteVideoLayout {
    /// The rectangle a video of `videoSize` occupies inside `bounds`.
    ///
    /// An unknown video size or an empty box falls back to the box itself.
    public static func aspectFitRect(videoSize: CGSize, in bounds: CGRect) -> CGRect {
        guard videoSize.width > 0, videoSize.height > 0,
              bounds.width > 0, bounds.height > 0
        else {
            return bounds
        }
        let scale = min(bounds.width / videoSize.width, bounds.height / videoSize.height)
        let size = CGSize(width: videoSize.width * scale, height: videoSize.height * scale)
        return CGRect(
            x: bounds.minX + (bounds.width - size.width) / 2,
            y: bounds.minY + (bounds.height - size.height) / 2,
            width: size.width,
            height: size.height
        )
    }

    /// Maps a point in view coordinates onto the rendered picture.
    ///
    /// The view is not flipped, so its coordinate space is bottom-up: `y`
    /// grows upwards and `y = 0` is the **bottom** of the picture. The
    /// hosts map the normalized y top-down (`cy = target.y + ny *
    /// target.height` on a top-left-origin display rectangle), so the ratio
    /// is flipped here and the returned point has `y = 0` at the **top** of
    /// the picture.
    ///
    /// Returns nil for points outside the picture (the letterbox bars).
    public static func normalizedPoint(_ point: CGPoint, in videoRect: CGRect) -> CGPoint? {
        guard videoRect.width > 0, videoRect.height > 0 else { return nil }
        let x = (point.x - videoRect.minX) / videoRect.width
        // Bottom-up ratio: 0 at the bottom of the picture, 1 at the top.
        let bottomUpY = (point.y - videoRect.minY) / videoRect.height
        guard x >= 0, x <= 1, bottomUpY >= 0, bottomUpY <= 1 else { return nil }
        return CGPoint(x: x, y: 1 - bottomUpY)
    }

    /// Like `normalizedPoint`, but a point outside the picture maps to its nearest edge.
    public static func clampedPoint(_ point: CGPoint, in videoRect: CGRect) -> CGPoint? {
        guard videoRect.width > 0, videoRect.height > 0 else { return nil }
        let x = (point.x - videoRect.minX) / videoRect.width
        let bottomUpY = (point.y - videoRect.minY) / videoRect.height
        return CGPoint(x: min(max(x, 0), 1), y: 1 - min(max(bottomUpY, 0), 1))
    }
}
