import AVFoundation
@preconcurrency import CoreMedia
import NativeShell
import UIKit
import WebRTC

@MainActor
public final class OpenuuVideoRegistry {
    public static let shared = OpenuuVideoRegistry()
    private var views: [String: WeakViewBox] = [:]
    private var activeTracks: [String: RTCVideoTrack] = [:]

    private struct WeakViewBox {
        weak var view: OpenuuVideoView?
    }

    public func register(view: OpenuuVideoView, streamId: String) {
        guard !streamId.isEmpty else { return }
        if let previous = views[streamId]?.view {
            guard previous !== view else { return }
            activeTracks[streamId]?.remove(previous)
        }
        views[streamId] = WeakViewBox(view: view)
        activeTracks[streamId]?.add(view)
    }

    func replaceView(for id: String, with view: OpenuuVideoView?) -> OpenuuVideoView? {
        let old = views[id]?.view
        if let view {
            register(view: view, streamId: id)
        } else if let previous = views.removeValue(forKey: id)?.view {
            activeTracks[id]?.remove(previous)
        }
        return old
    }

    public func attach(track: RTCVideoTrack, streamId: String) {
        if let old = activeTracks[streamId] {
            guard !old.isEqual(track) else { return }
            if let view = views[streamId]?.view { old.remove(view) }
        }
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
public final class OpenuuVideoView: UIView, NshComponent, RTCVideoRenderer {
    public var view: UIView { self }
    private var streamId: String = ""

    public override class var layerClass: AnyClass {
        AVSampleBufferDisplayLayer.self
    }

    public var displayLayer: AVSampleBufferDisplayLayer {
        layer as! AVSampleBufferDisplayLayer
    }

    public convenience init(context _: NshComponentContext) {
        self.init(frame: .zero)
    }

    public override init(frame: CGRect) {
        super.init(frame: frame)
        backgroundColor = UIColor(red: 0.071, green: 0.082, blue: 0.122, alpha: 1.0)
        displayLayer.videoGravity = .resizeAspect
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("init(coder:) has not been implemented")
    }

    private(set) var videoSize: CGSize = .zero

    public func setProp(_ name: String, _ value: Any?) {
        if name == "streamId", let id = value as? String {
            streamId = id
            OpenuuVideoRegistry.shared.register(view: self, streamId: id)
        }
    }

    nonisolated public func setSize(_ size: CGSize) {
        Task { @MainActor [weak self] in self?.videoSize = size }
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
        let size = CMVideoFormatDescriptionGetPresentationDimensions(formatDesc, usePixelAspectRatio: true, useCleanAperture: true)

        DispatchQueue.main.async { [weak self] in
            guard let self else { return }
            if self.videoSize != size { self.videoSize = size }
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
