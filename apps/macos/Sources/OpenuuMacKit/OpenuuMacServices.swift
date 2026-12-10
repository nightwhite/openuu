import AppKit
import AVFoundation
import CoreMedia
import Foundation
import LocalAuthentication
import OpenuuMacCore

@MainActor
public final class NativeH264DisplayView: NSView {
    public let displayLayer = AVSampleBufferDisplayLayer()

    /// Called for every input event captured in this view.
    ///
    /// Pointer coordinates are normalized to the rendered video rectangle
    /// (`0...1`), which is the space the host maps back onto the remote
    /// window.
    public var onInput: ((RemoteViewInput) -> Void)?
    /// Called for every composed text event (IME commit) captured in this view.
    public var onText: ((String) -> Void)?

    /// True when this view owns the window's keyboard focus.
    ///
    /// Only a remote-application window does: there the keyboard belongs to
    /// the remote application, not to the Mac.
    private var capturesInput = false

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

    public override var acceptsFirstResponder: Bool { true }

    /// Starts capturing keyboard input for this view.
    ///
    /// The view must be the window's first responder to receive key events,
    /// which the remote-application window hands over entirely to the remote
    /// application.
    public func enableInputCapture() {
        capturesInput = true
        // The remote application owns the pointer, so hovering must reach it
        // even before the user clicks.
        window?.acceptsMouseMovedEvents = true
        window?.makeFirstResponder(self)
    }

    public override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        if capturesInput {
            window?.makeFirstResponder(self)
        }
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

    public func enqueue(_ sampleBuffer: CMSampleBuffer) {
        if let description = CMSampleBufferGetFormatDescription(sampleBuffer) {
            let dimensions = CMVideoFormatDescriptionGetDimensions(description)
            if dimensions.width > 0, dimensions.height > 0 {
                videoSize = CGSize(width: Int(dimensions.width), height: Int(dimensions.height))
            }
        }
        if displayLayer.status == .failed {
            displayLayer.flush()
        }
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
        switch event {
        case .pointerMove(let x, let y):
            lastPointer = CGPoint(x: x, y: y)
        case .button(let x, let y, _, _):
            lastPointer = CGPoint(x: x, y: y)
        case .wheel, .key:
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
        report(.wheel(
            dx: Double(event.scrollingDeltaX),
            dy: Double(event.scrollingDeltaY),
            precise: event.hasPreciseScrollingDeltas
        ))
    }

    public override func keyDown(with event: NSEvent) {
        report(.key(keyCode: event.keyCode, modifiers: UInt64(event.modifierFlags.rawValue), down: true))
    }

    public override func keyUp(with event: NSEvent) {
        report(.key(keyCode: event.keyCode, modifiers: UInt64(event.modifierFlags.rawValue), down: false))
    }

    public override func flagsChanged(with event: NSEvent) {
        // Modifier-only presses carry no key code of their own; the following
        // key event already carries the updated modifier mask.
    }

    public override func insertText(_ insertString: Any) {
        guard let text = insertString as? String else { return }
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

@MainActor
public final class ShortcutInterceptor {
    private var monitor: Any?
    public var passthroughEnabled = true

    public init() {}

    public func start(
        viewerWindow: NSWindow,
        onForwardedKey: @escaping @MainActor (UInt16, UInt64, Bool) -> Void
    ) {
        stop()
        monitor = NSEvent.addLocalMonitorForEvents(matching: [.keyDown, .keyUp]) { [weak self, weak viewerWindow] event in
            guard let self, let viewerWindow else { return event }
            let cmdHeld = event.modifierFlags.contains(.command)
            let isKey = viewerWindow.isKeyWindow
            if ShortcutPassthroughFilter.shouldForwardSystemShortcut(
                keyCode: event.keyCode,
                commandHeld: cmdHeld,
                viewerIsKeyWindow: isKey,
                passthroughEnabled: self.passthroughEnabled
            ) {
                let down = event.type == .keyDown
                onForwardedKey(event.keyCode, UInt64(event.modifierFlags.rawValue), down)
                return nil
            }
            return event
        }
    }

    public func stop() {
        if let monitor {
            NSEvent.removeMonitor(monitor)
            self.monitor = nil
        }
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
