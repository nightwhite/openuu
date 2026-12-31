import AVFoundation
import CoreVideo
@preconcurrency import CoreMedia
import NativeShell
import UIKit
#if canImport(OpenuuIOSCore)
import OpenuuIOSCore
#endif
import WebRTC

@MainActor
public final class OpenuuVideoRegistry {
    public static let shared = OpenuuVideoRegistry()
    private var views: [String: WeakViewBox] = [:]
    private var activeTracks: [String: RTCVideoTrack] = [:]
    /// The session that shows a stream's lossless picture hears when video is shown and when the view that shows it changes.
    private var pictureListeners: [String: PictureListener] = [:]

    struct PictureListener {
        let videoShown: () -> Void
        let targetChanged: () -> Void
    }

    private struct WeakViewBox {
        weak var view: OpenuuVideoView?
    }

    public func register(view: OpenuuVideoView, streamId: String) {
        guard !streamId.isEmpty else { return }
        // A view shows one stream at a time: leaving it in another stream's track and map would let frames
        // of the old stream arrive labelled with the new stream's id.
        for (otherId, box) in views where otherId != streamId && box.view === view {
            views.removeValue(forKey: otherId)
            activeTracks[otherId]?.remove(view)
            view.hidePicture()
            pictureTargetChanged(streamId: otherId)
        }
        view.noteNewPicture()
        if let previous = views[streamId]?.view {
            guard previous !== view else { return }
            activeTracks[streamId]?.remove(previous)
        }
        views[streamId] = WeakViewBox(view: view)
        activeTracks[streamId]?.add(view)
        pictureTargetChanged(streamId: streamId)
    }

    func replaceView(for id: String, with view: OpenuuVideoView?) -> OpenuuVideoView? {
        let old = views[id]?.view
        if let view {
            register(view: view, streamId: id)
        } else if let previous = views.removeValue(forKey: id)?.view {
            previous.noteNewPicture()
            previous.hidePicture()
            activeTracks[id]?.remove(previous)
            pictureTargetChanged(streamId: id)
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

    /// Frames still on their way when a session ended belong to nothing on screen.
    func shows(_ view: OpenuuVideoView) -> Bool {
        views.contains { id, box in box.view === view && activeTracks[id] != nil }
    }

    public func detach(streamId: String) {
        if let track = activeTracks.removeValue(forKey: streamId),
           let view = views[streamId]?.view {
            track.remove(view)
        }
        // The session's picture ends with it, as the video does.
        if let view = views[streamId]?.view {
            view.noteNewPicture()
            view.hidePicture()
        }
        pictureTargetChanged(streamId: streamId)
    }

    func listenForPictures(streamId: String, _ listener: PictureListener) {
        pictureListeners[streamId] = listener
    }

    func stopListeningForPictures(streamId: String) {
        pictureListeners.removeValue(forKey: streamId)
    }

    /// Every video frame shown, so that a picture made before it cannot be shown over it.
    func videoShown(streamId: String) { pictureListeners[streamId]?.videoShown() }

    func pictureTargetChanged(streamId: String) { pictureListeners[streamId]?.targetChanged() }

    /// The view that shows a stream's lossless picture, while it is in a window.
    func pictureTarget(streamId: String) -> OpenuuVideoView? {
        guard let view = views[streamId]?.view, view.window != nil, view.showsPictures else { return nil }
        return view
    }
}

@MainActor
public final class OpenuuVideoView: UIView, NshComponent, RTCVideoRenderer {
    public var view: UIView { self }
    /// Bumped whenever which stream this view shows changes; frames on their way from before it are dropped.
    /// Read off the main thread (WebRTC calls renderFrame on its own queue), so it is guarded by a lock.
    private let frameLock = NSLock()
    private nonisolated(unsafe) var frameGeneration: UInt64 = 0

    nonisolated private func currentFrameGeneration() -> UInt64 {
        frameLock.lock()
        defer { frameLock.unlock() }
        return frameGeneration
    }

    func noteNewPicture() {
        frameLock.lock()
        frameGeneration &+= 1
        frameLock.unlock()
    }
    private var streamId: String = ""
    /// A session's picture is on screen, or it has another size, in pixels.
    var onPicture: ((_ streamId: String, _ size: CGSize) -> Void)?
    /// A mouse wheel or a trackpad moved over the picture, in points. `leaving` is how fast it still moved, in points
    /// a second, as the fingers left the trackpad.
    var onScroll: ((_ delta: CGPoint, _ leaving: CGPoint?) -> Void)?
    /// A mouse or a trackpad is over the picture, in points, and maybe one of its buttons went down or up.
    var onMouse: ((_ at: CGPoint, _ button: (right: Bool, down: Bool)?) -> Void)?
    private lazy var pointing: [UIGestureRecognizer] = {
        let buttons = MouseButtonRecognizer(target: nil, action: nil)
        buttons.onButton = { [weak self] at, right, down in self?.onMouse?(at, (right, down)) }
        buttons.onMove = { [weak self] at in self?.onMouse?(at, nil) }
        return [
            UIHoverGestureRecognizer(target: self, action: #selector(hovered(_:))),
            buttons,
        ] + [UIScrollTypeMask.continuous, .discrete].map { type in
            let scroll = UIPanGestureRecognizer(target: self, action: #selector(scrolled(_:)))
            scroll.allowedScrollTypesMask = type
            scroll.allowedTouchTypes = []
            return scroll
        }
    }()

    public override class var layerClass: AnyClass {
        AVSampleBufferDisplayLayer.self
    }

    public var displayLayer: AVSampleBufferDisplayLayer {
        layer as! AVSampleBufferDisplayLayer
    }

    /// Lossless pictures are of the whole screen. A view of one window has the video alone.
    var showsPictures = true
    /// The Mac's lossless picture, over the video.
    private let pictureLayer = CALayer()
    /// The picture the layer shows. Held here, so that its pixel buffer is not reused while it is on screen.
    private var picture: CVPixelBuffer?

    public convenience init(context _: NshComponentContext) {
        self.init(frame: .zero)
    }

    public override init(frame: CGRect) {
        super.init(frame: frame)
        backgroundColor = UIColor(red: 0.071, green: 0.082, blue: 0.122, alpha: 1.0)
        displayLayer.videoGravity = .resizeAspect
        pictureLayer.contentsGravity = .resizeAspect
        // A video frame of another shape would show beside the picture.
        pictureLayer.backgroundColor = backgroundColor?.cgColor
        pictureLayer.isHidden = true
        layer.addSublayer(pictureLayer)
        // The display layer has a sublayer of its own for the video, and may put it on top later.
        pictureLayer.zPosition = 1
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("init(coder:) has not been implemented")
    }

    private(set) var videoSize: CGSize = .zero

    public func setProp(_ name: String, _ value: Any?) {
        guard name == "streamId", let id = value as? String, id != streamId else { return }
        streamId = id
        // The view outlives a session. The next picture is news even if it has the size of the last one.
        videoSize = .zero
        noteNewPicture()
        if #available(iOS 17.0, *) {
            displayLayer.sampleBufferRenderer.flush(removingDisplayedImage: true, completionHandler: nil)
        } else {
            displayLayer.flushAndRemoveImage()
        }
        hidePicture()
        OpenuuVideoRegistry.shared.register(view: self, streamId: id)
    }

    public override func layoutSubviews() {
        super.layoutSubviews()
        withoutAnimation {
            pictureLayer.frame = bounds
            // One picture pixel for one screen pixel: the layer's points are the screen's pixels at this scale.
            pictureLayer.contentsScale = contentScaleFactor
        }
    }

    /// Shows a lossless picture over the video. False when it has no surface to show.
    @discardableResult
    func showPicture(_ buffer: CVPixelBuffer) -> Bool {
        guard let surface = CVPixelBufferGetIOSurface(buffer)?.takeUnretainedValue() else { return false }
        withoutAnimation {
            pictureLayer.contents = surface
            pictureLayer.contentsScale = contentScaleFactor
            pictureLayer.isHidden = false
        }
        picture = buffer
        let size = CGSize(width: CVPixelBufferGetWidth(buffer), height: CVPixelBufferGetHeight(buffer))
        // A Mac from before goes by the video's width when a finger scrolls, so only another shape is news.
        if !sameShape(videoSize, size) { noteSize(size) }
        return true
    }

    func hidePicture() {
        picture = nil
        withoutAnimation {
            pictureLayer.contents = nil
            pictureLayer.isHidden = true
        }
    }

    private func withoutAnimation(_ change: () -> Void) {
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        change()
        CATransaction.commit()
    }

    /// Fingers are mapped to the Mac by the size of what is shown.
    private func noteSize(_ size: CGSize) {
        guard videoSize != size else { return }
        videoSize = size
        if !streamId.isEmpty { onPicture?(streamId, size) }
    }

    /// Fingers land on a view that lies over this one. UIKit sends a mouse there too, so listen on what holds both.
    public override func didMoveToWindow() {
        super.didMoveToWindow()
        if !streamId.isEmpty { OpenuuVideoRegistry.shared.pictureTargetChanged(streamId: streamId) }
        guard onMouse != nil else { return }
        for recognizer in pointing {
            if window == nil { recognizer.view?.removeGestureRecognizer(recognizer) }
            else { superview?.superview?.addGestureRecognizer(recognizer) }
        }
    }

    @objc private func hovered(_ gesture: UIHoverGestureRecognizer) {
        if [.began, .changed].contains(gesture.state) { onMouse?(gesture.location(in: self), nil) }
    }

    @objc private func scrolled(_ gesture: UIPanGestureRecognizer) {
        guard [.began, .changed, .ended].contains(gesture.state) else { return }
        let delta = gesture.translation(in: self)
        gesture.setTranslation(.zero, in: self)
        // A wheel stops where it stops. Only a trackpad is let go of.
        let leaving = gesture.state == .ended && gesture.allowedScrollTypesMask == .continuous
        onScroll?(delta, leaving ? gesture.velocity(in: self) : nil)
    }

    /// Each frame says its own size.
    nonisolated public func setSize(_ size: CGSize) {}

    nonisolated public func renderFrame(_ frame: RTCVideoFrame?) {
        let generation = currentFrameGeneration()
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
        showImmediately(sampleBuffer)

        struct SendableSampleBuffer: @unchecked Sendable {
            let buffer: CMSampleBuffer
        }
        let box = SendableSampleBuffer(buffer: sampleBuffer)
        let size = CMVideoFormatDescriptionGetPresentationDimensions(formatDesc, usePixelAspectRatio: true, useCleanAperture: true)

        DispatchQueue.main.async { [weak self] in
            guard let self, self.currentFrameGeneration() == generation, OpenuuVideoRegistry.shared.shows(self) else { return }
            self.noteSize(size)
            if self.displayLayer.status == .failed {
                self.displayLayer.flush()
            }
            if #available(iOS 17.0, *) {
                self.displayLayer.sampleBufferRenderer.enqueue(box.buffer)
            } else {
                self.displayLayer.enqueue(box.buffer)
            }
            // Video is newer than the picture that covers it, and the picture stream counts every frame shown.
            if !self.pictureLayer.isHidden { self.hidePicture() }
            OpenuuVideoRegistry.shared.videoShown(streamId: self.streamId)
        }
    }
}

/// Mouse or trackpad buttons from down to up; overlapping presses each release their own button.
private final class MouseButtonRecognizer: UIGestureRecognizer {
    var onButton: ((CGPoint, Bool, Bool) -> Void)?
    var onMove: ((CGPoint) -> Void)?
    private var ledger = ButtonPressLedger<ObjectIdentifier>()

    override init(target: Any?, action: Selector?) {
        super.init(target: target, action: action)
        allowedTouchTypes = [UITouch.TouchType.indirectPointer.rawValue as NSNumber]
    }

    private func isRight(_ event: UIEvent) -> Bool {
        event.buttonMask.contains(.secondary) || event.modifierFlags.contains(.control)
    }

    override func touchesBegan(_ touches: Set<UITouch>, with event: UIEvent) {
        let at = location(in: view)
        let right = isRight(event)
        let wasEmpty = ledger.isEmpty
        for touch in touches { ledger.down(ObjectIdentifier(touch), right: right) }
        for _ in touches { onButton?(at, right, true) }
        state = wasEmpty ? .began : .changed
    }

    override func touchesMoved(_ touches: Set<UITouch>, with event: UIEvent) {
        if !ledger.isEmpty { state = .changed }
        onMove?(location(in: view))
    }

    override func touchesEnded(_ touches: Set<UITouch>, with event: UIEvent) {
        let at = location(in: view)
        for touch in touches {
            if let right = ledger.release(ObjectIdentifier(touch)) { onButton?(at, right, false) }
        }
        state = ledger.isEmpty ? .ended : .changed
    }

    override func touchesCancelled(_ touches: Set<UITouch>, with event: UIEvent) {
        releaseAll()
        state = .cancelled
    }

    override func reset() {
        releaseAll()
        super.reset()
    }

    private func releaseAll() {
        let rights = ledger.drainUps()
        guard !rights.isEmpty else { return }
        let at = location(in: view)
        for right in rights { onButton?(at, right, false) }
    }
}
