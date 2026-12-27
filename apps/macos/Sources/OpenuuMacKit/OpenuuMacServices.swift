import AppKit
import AVFoundation
import CoreMedia
import Foundation
import LocalAuthentication
import OpenuuMacCore

@MainActor
public final class NativeH264DisplayView: NSView {
    public private(set) var displayLayer = AVSampleBufferDisplayLayer()

    /// Called for every input event captured in this view.
    ///
    /// Pointer coordinates are normalized to the rendered video rectangle
    /// (`0...1`), which is the space the host maps back onto the remote
    /// window.
    public var onInput: ((RemoteViewInput) -> Void)?
    /// Called for every composed text event (IME commit) captured in this view.
    public var onText: ((String) -> Void)?

    private var capturesInput = false
    private var heldKeys = Set<UInt16>()
    private var heldButtons = Set<RemoteViewButton>()

    private var acceptsInput: Bool {
        capturesInput && window?.isKeyWindow == true && window?.attachedSheet == nil
            && !isHiddenOrHasHiddenAncestor
    }

    var hasInputFocus: Bool { acceptsInput && window?.firstResponder === self }

    /// The last pointer position inside the picture.
    private var lastPointer: CGPoint?

    public override init(frame frameRect: NSRect) {
        super.init(frame: frameRect)
        wantsLayer = true
        layer?.backgroundColor = CGColor(red: 0.071, green: 0.082, blue: 0.122, alpha: 1.0)
        displayLayer.videoGravity = .resizeAspect
        layer?.addSublayer(displayLayer)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("init(coder:) has not been implemented")
    }

    public override var acceptsFirstResponder: Bool { capturesInput }

    public func enableInputCapture() {
        capturesInput = true
        attachInputIfReady()
    }

    func disableInputCapture() {
        releaseHeldInput()
        capturesInput = false
        if window?.firstResponder === self { window?.makeFirstResponder(nil) }
    }

    /// The window list took the keyboard, search field and all, and does not give it back to a view
    /// that nsh did not make.
    func takeKeyboard() {
        guard capturesInput, let window else { return }
        window.makeFirstResponder(self)
    }

    private func attachInputIfReady() {
        guard capturesInput, let window else { return }
        // The native view and its callbacks can be installed in either order.
        window.acceptsMouseMovedEvents = true
        if !(window.firstResponder is NSTextView) { window.makeFirstResponder(self) }
    }

    public override func viewWillMove(toWindow newWindow: NSWindow?) {
        if let old = window {
            releaseHeldInput()
            NotificationCenter.default.removeObserver(self, name: NSWindow.didResignKeyNotification, object: old)
        }
        super.viewWillMove(toWindow: newWindow)
    }

    public override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        guard let window else { return }
        NotificationCenter.default.addObserver(self, selector: #selector(windowLostFocus(_:)),
                                               name: NSWindow.didResignKeyNotification, object: window)
        attachInputIfReady()
    }

    public override func resetCursorRects() {
        super.resetCursorRects()
        addCursorRect(visibleRect, cursor: .arrow)
    }

    public override func resignFirstResponder() -> Bool {
        releaseHeldInput()
        return super.resignFirstResponder()
    }

    @objc private func windowLostFocus(_ notification: Notification) {
        releaseHeldInput()
    }

    private func releaseHeldInput() {
        for code in heldKeys { onInput?(.key(keyCode: code, modifiers: 0, down: false)) }
        if let point = lastPointer {
            for button in heldButtons {
                onInput?(.button(x: point.x, y: point.y, button: button, down: false))
            }
        }
        heldKeys.removeAll()
        heldButtons.removeAll()
        lastPointer = nil
    }

    public override func layout() {
        super.layout()
        displayLayer.frame = bounds
    }

    /// Size of the video currently displayed, used to map a click onto the
    /// rendered picture rather than onto the letterboxed view.
    private var videoSize: CGSize = .zero

    /// The rectangle the video occupies inside the view.
    ///
    /// The display layer renders with `.resizeAspect`, so the picture is
    /// centred and scaled to fit; the host maps `0...1` back onto the remote
    /// window, so a click has to be expressed relative to this rectangle.
    private var renderedVideoRect: CGRect {
        RemoteVideoLayout.aspectFitRect(videoSize: videoSize, in: bounds)
    }

    // A retry may keep the same NSView. Never display the previous stream's
    // picture or use its dimensions to target the new desktop.
    func resetVideo() {
        releaseHeldInput()
        videoSize = .zero
        displayLayer.removeFromSuperlayer()
        displayLayer = AVSampleBufferDisplayLayer()
        displayLayer.videoGravity = .resizeAspect
        displayLayer.frame = bounds
        layer?.addSublayer(displayLayer)
    }

    var decoderFailed: Bool {
        let renderer = displayLayer.sampleBufferRenderer
        return renderer.status == .failed || renderer.requiresFlushToResumeDecoding
    }

    var pictureReady: Bool {
        guard window != nil, !displayLayer.bounds.isEmpty, !decoderFailed else { return false }
        if #available(macOS 14.4, *) { return displayLayer.isReadyForDisplay }
        return displayLayer.sampleBufferRenderer.status == .rendering
    }

    public func enqueue(_ sampleBuffer: CMSampleBuffer) {
        if let description = CMSampleBufferGetFormatDescription(sampleBuffer) {
            let dimensions = CMVideoFormatDescriptionGetDimensions(description)
            if dimensions.width > 0, dimensions.height > 0 {
                videoSize = CGSize(width: Int(dimensions.width), height: Int(dimensions.height))
            }
        }
        // A picture is fed when it is due, and its RTP time has no clock to be scheduled against.
        let attachments = CMSampleBufferGetSampleAttachmentsArray(sampleBuffer, createIfNecessary: true)
        (attachments as? [NSMutableDictionary])?.first?[kCMSampleAttachmentKey_DisplayImmediately as String] = true
        displayLayer.sampleBufferRenderer.enqueue(sampleBuffer)
    }

    // MARK: - Input capture

    /// Maps a window-space point onto the rendered video rectangle.
    ///
    /// The host maps `0...1` back onto the remote window, so the click must be
    /// expressed relative to the video, not to the letterboxed view. A point
    /// outside the video (the black bars) has no remote position and is
    /// dropped.
    ///
    /// The view is not flipped, so its coordinates are bottom-up; the
    /// conversion flips the vertical axis so the normalized point is
    /// top-down, like the host's display rectangle.
    private func normalizedVideoPoint(_ event: NSEvent) -> CGPoint? {
        let point = convert(event.locationInWindow, from: nil)
        return RemoteVideoLayout.normalizedPoint(point, in: renderedVideoRect)
    }

    private func report(_ event: RemoteViewInput) {
        guard acceptsInput else { return }
        switch event {
        case .pointerMove(let x, let y):
            lastPointer = CGPoint(x: x, y: y)
        case .button(let x, let y, let button, let down):
            if down {
                guard window?.makeFirstResponder(self) == true else { return }
                heldButtons.insert(button)
            } else if heldButtons.remove(button) == nil { return }
            lastPointer = CGPoint(x: x, y: y)
        case .key(let code, _, let down):
            guard hasInputFocus else { return }
            if down { heldKeys.insert(code) }
            else if heldKeys.remove(code) == nil { return }
        case .wheel:
            break
        }
        onInput?(event)
    }

    /// The last pointer position that was inside the picture.
    ///
    /// A button released outside the picture (on a letterbox bar, or outside
    /// the window) still has to reach the host: dropping the release would
    /// leave the remote button held down.
    private func releasePoint(_ event: NSEvent) -> CGPoint? {
        if let point = normalizedVideoPoint(event) { return point }
        return lastPointer
    }

    public override func mouseDown(with event: NSEvent) {
        guard let point = normalizedVideoPoint(event) else { return }
        report(.button(x: point.x, y: point.y, button: .left, down: true))
    }

    public override func mouseMoved(with event: NSEvent) {
        guard let point = normalizedVideoPoint(event) else { return }
        report(.pointerMove(x: point.x, y: point.y))
    }

    public override func mouseDragged(with event: NSEvent) {
        guard let point = normalizedVideoPoint(event) else { return }
        report(.pointerMove(x: point.x, y: point.y))
    }

    public override func mouseUp(with event: NSEvent) {
        guard let point = releasePoint(event) else { return }
        report(.button(x: point.x, y: point.y, button: .left, down: false))
    }

    public override func rightMouseDown(with event: NSEvent) {
        guard let point = normalizedVideoPoint(event) else { return }
        report(.button(x: point.x, y: point.y, button: .right, down: true))
    }

    public override func rightMouseDragged(with event: NSEvent) {
        guard let point = normalizedVideoPoint(event) else { return }
        report(.pointerMove(x: point.x, y: point.y))
    }

    public override func rightMouseUp(with event: NSEvent) {
        guard let point = releasePoint(event) else { return }
        report(.button(x: point.x, y: point.y, button: .right, down: false))
    }

    public override func scrollWheel(with event: NSEvent) {
        guard normalizedVideoPoint(event) != nil else { return }
        report(.wheel(
            dx: Double(event.scrollingDeltaX),
            dy: Double(event.scrollingDeltaY),
            precise: event.hasPreciseScrollingDeltas
        ))
    }

    public override func keyDown(with event: NSEvent) {
        // ⌘ combinations go over only through ShortcutInterceptor. Otherwise they stay on this Mac.
        guard !event.modifierFlags.contains(.command) else { return super.keyDown(with: event) }
        forwardKey(event, down: true)
    }

    public override func keyUp(with event: NSEvent) {
        forwardKey(event, down: false)
    }

    func forwardKey(_ event: NSEvent, down: Bool) {
        report(.key(keyCode: event.keyCode, modifiers: UInt64(event.modifierFlags.rawValue), down: down))
    }

    public override func flagsChanged(with event: NSEvent) {
        // Modifier-only presses carry no key code of their own; the following
        // key event already carries the updated modifier mask.
    }

    public override func insertText(_ insertString: Any) {
        guard hasInputFocus, let text = insertString as? String else { return }
        onText?(text)
    }
}

/// One input event captured from a remote-application video view.
public enum RemoteViewInput {
    case pointerMove(x: Double, y: Double)
    case button(x: Double, y: Double, button: RemoteViewButton, down: Bool)
    case wheel(dx: Double, dy: Double, precise: Bool)
    case key(keyCode: UInt16, modifiers: UInt64, down: Bool)
}

/// The mouse buttons a remote-application window can report.
public enum RemoteViewButton: UInt32 {
    case left = 0
    case right = 1
}

/// While `forwarding`, ⌘ combinations go to the other Mac instead of this app's menu. The view tracks
/// them like any other key, so whatever releases its keys releases these too.
@MainActor
public final class ShortcutInterceptor {
    private var monitor: Any?

    public var forwarding = false {
        didSet {
            // Once installed it stays: see `handle`.
            guard forwarding, monitor == nil else { return }
            monitor = NSEvent.addLocalMonitorForEvents(matching: [.keyDown, .keyUp]) { [weak self] event in
                guard let self else { return event }
                return self.handle(event)
            }
        }
    }

    public init() {}

    /// AppKit keeps the release of a key from the view while ⌘ is down. Those pass here also when
    /// forwarding is off, so nothing stays held on the other Mac.
    func handle(_ event: NSEvent) -> NSEvent? {
        let down = event.type == .keyDown
        guard event.modifierFlags.contains(.command), forwarding || !down,
              let view = event.window?.firstResponder as? NativeH264DisplayView, view.hasInputFocus
        else { return event }
        view.forwardKey(event, down: down)
        return nil
    }
}

public enum MacOwnerBiometrics {
    public static func authorize(reason: String) async -> Bool {
        let ctx = LAContext()
        var err: NSError?
        guard ctx.canEvaluatePolicy(.deviceOwnerAuthentication, error: &err) else {
            return false
        }
        return await withCheckedContinuation { cont in
            ctx.evaluatePolicy(.deviceOwnerAuthentication, localizedReason: reason) { ok, _ in
                cont.resume(returning: ok)
            }
        }
    }
}
