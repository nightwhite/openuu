import AVFoundation
@preconcurrency import CoreMedia
import NativeShell
import UIKit
import WebRTC

@MainActor
public final class RSDeskVideoRegistry {
    public static let shared = RSDeskVideoRegistry()
    private var views: [String: WeakViewBox] = [:]
    private var activeTracks: [String: RTCVideoTrack] = [:]

    private struct WeakViewBox {
        weak var view: RSDeskVideoView?
    }

    public func register(view: RSDeskVideoView, streamId: String) {
        guard !streamId.isEmpty else { return }
        views[streamId] = WeakViewBox(view: view)
        if let track = activeTracks[streamId] {
            track.add(view)
        }
    }

    public func attach(track: RTCVideoTrack, streamId: String) {
        activeTracks[streamId] = track
        if let view = views[streamId]?.view {
            track.add(view)
        }
    }

    public func detach(streamId: String) {
        if let track = activeTracks.removeValue(forKey: streamId),
           let view = views[streamId]?.view {
            track.remove(view)
        }
    }
}

@MainActor
public final class RSDeskVideoView: UIView, NshComponent, RTCVideoRenderer {
    public var view: UIView { self }
    private var streamId: String = ""

    public override class var layerClass: AnyClass {
        AVSampleBufferDisplayLayer.self
    }

    public var displayLayer: AVSampleBufferDisplayLayer {
        layer as! AVSampleBufferDisplayLayer
    }

    public init(context _: NshComponentContext) {
        super.init(frame: .zero)
        backgroundColor = UIColor(red: 0.071, green: 0.082, blue: 0.122, alpha: 1.0)
        displayLayer.videoGravity = .resizeAspect
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("init(coder:) has not been implemented")
    }

    public override func layoutSubviews() {
        super.layoutSubviews()
        displayLayer.frame = bounds
    }

    public func setProp(_ name: String, _ value: Any?) {
        if name == "streamId", let id = value as? String {
            streamId = id
            RSDeskVideoRegistry.shared.register(view: self, streamId: id)
        }
    }

    nonisolated public func setSize(_ size: CGSize) {
        _ = size
    }

    nonisolated public func renderFrame(_ frame: RTCVideoFrame?) {
        guard let frame,
              let cvWrapper = frame.buffer as? RTCCVPixelBuffer else {
            return
        }
        let pixelBuffer = cvWrapper.pixelBuffer
        let pts = CMTime(value: frame.timeStampNs, timescale: 1_000_000_000)

        var formatDesc: CMVideoFormatDescription?
        let fmtStatus = CMVideoFormatDescriptionCreateForImageBuffer(
            allocator: kCFAllocatorDefault,
            imageBuffer: pixelBuffer,
            formatDescriptionOut: &formatDesc
        )
        guard fmtStatus == noErr, let formatDesc else { return }

        var timing = CMSampleTimingInfo(
            duration: .invalid,
            presentationTimeStamp: pts,
            decodeTimeStamp: .invalid
        )
        var sampleBuffer: CMSampleBuffer?
        let sbStatus = CMSampleBufferCreateReadyWithImageBuffer(
            allocator: kCFAllocatorDefault,
            imageBuffer: pixelBuffer,
            formatDescription: formatDesc,
            sampleTiming: &timing,
            sampleBufferOut: &sampleBuffer
        )
        guard sbStatus == noErr, let sampleBuffer else { return }

        struct SendableSampleBuffer: @unchecked Sendable {
            let buffer: CMSampleBuffer
        }
        let box = SendableSampleBuffer(buffer: sampleBuffer)

        DispatchQueue.main.async { [weak self] in
            guard let self else { return }
            if self.displayLayer.status == .failed {
                self.displayLayer.flush()
            }
            if #available(iOS 17.0, *) {
                self.displayLayer.sampleBufferRenderer.enqueue(box.buffer)
            } else {
                self.displayLayer.enqueue(box.buffer)
            }
        }
    }
}
