import CoreVideo
import Foundation
import IOSurface
import os

/// Buffers for pictures of the lossless screen stream, which arrive as BGRA in sRGB. Core
/// Animation shows them as they are, and a buffer is reused once it is off the screen.
final class ScreenPictures: @unchecked Sendable {
    static let shared = ScreenPictures()

    private struct State {
        var pool: CVPixelBufferPool?
        var width = 0
        var height = 0
    }

    private let state = OSAllocatedUnfairLock(uncheckedState: State())

    /// A copy of `pixels`, `width * height` words.
    func buffer(copying pixels: UnsafePointer<UInt32>, width: Int, height: Int) -> CVPixelBuffer? {
        guard width > 0, height > 0, width <= 16_384, height <= 16_384 else { return nil }
        let pool = state.withLockUnchecked { current -> CVPixelBufferPool? in
            if current.pool == nil || current.width != width || current.height != height {
                let attributes: [CFString: Any] = [
                    kCVPixelBufferPixelFormatTypeKey: kCVPixelFormatType_32BGRA,
                    kCVPixelBufferWidthKey: width,
                    kCVPixelBufferHeightKey: height,
                    kCVPixelBufferIOSurfacePropertiesKey: [String: Any](),
                ]
                var made: CVPixelBufferPool?
                CVPixelBufferPoolCreate(nil, nil, attributes as CFDictionary, &made)
                current = State(pool: made, width: width, height: height)
            }
            return current.pool
        }
        var made: CVPixelBuffer?
        guard let pool, CVPixelBufferPoolCreatePixelBuffer(nil, pool, &made) == kCVReturnSuccess,
              let buffer = made, CVPixelBufferLockBaseAddress(buffer, []) == kCVReturnSuccess else { return nil }
        defer { CVPixelBufferUnlockBaseAddress(buffer, []) }
        guard let base = CVPixelBufferGetBaseAddress(buffer) else { return nil }
        let stride = CVPixelBufferGetBytesPerRow(buffer)
        for row in 0..<height {
            memcpy(base + row * stride, pixels + row * width, width * 4)
        }
        if let surface = CVPixelBufferGetIOSurface(buffer)?.takeUnretainedValue(),
           let space = CGColorSpace(name: CGColorSpace.sRGB)?.copyPropertyList() {
            IOSurfaceSetValue(surface, kIOSurfaceColorSpace, space)
        }
        return buffer
    }
}

/// Where a picture waits for the main queue. Only the newest waits: a main queue that is held up
/// holds one picture, and not every one that arrived meanwhile.
final class PictureLine: @unchecked Sendable {
    private struct State {
        var waiting: CVPixelBuffer?
        var place = 0
    }

    private let state = OSAllocatedUnfairLock(uncheckedState: State())

    /// Leaves a picture in place of the one that waited, and returns its place in line.
    func leave(_ picture: CVPixelBuffer) -> Int {
        state.withLockUnchecked { current in
            current.place += 1
            current.waiting = picture
            return current.place
        }
    }

    /// The picture left at `place`, unless a newer one took its place or it was taken already.
    func take(_ place: Int) -> CVPixelBuffer? {
        state.withLockUnchecked { current in
            guard current.place == place else { return nil }
            defer { current.waiting = nil }
            return current.waiting
        }
    }
}
