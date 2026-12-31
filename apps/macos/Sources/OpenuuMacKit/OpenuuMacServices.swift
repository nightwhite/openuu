import AppKit
import AVFoundation
import CoreMedia
import Foundation
import LocalAuthentication
import OpenuuMacCore
import os

@MainActor
public final class NativeH264DisplayView: NSView {
    public private(set) var displayLayer = AVSampleBufferDisplayLayer()
    /// Shows the lossless screen stream over the video, while it is the newer of the two.
    let pictureLayer = CALayer()
    private var shownPicture: CVPixelBuffer?
    /// Counts pictures, so that a video frame only hides the picture it came after.
    private var pictureCount = 0
    /// Video takes a few milliseconds to reach the screen; the newer picture stays until it has.
    static let pictureStays = 0.04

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

    let composition = CompositionLabel(labelWithString: "")
    var markedText = ""
    var markedSelection = NSRange()
    var discardingMarkedText = false
    /// What the input method inserts while it handles a key.
    var insertedByKey: String?
    /// Set when the input method hands a key back, as a Korean one does after committing on Return.
    private var passedOn = false
    /// Stands in for this Mac's input method in tests.
    var inputMethod: ((NSEvent) -> Bool)?
    /// The last click inside the picture. Composed text is drawn there.
    private var lastClick: CGPoint?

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
        displayLayer.zPosition = -1 // Below the composed text.
        layer?.addSublayer(displayLayer)
        pictureLayer.contentsGravity = .resizeAspect
        pictureLayer.zPosition = -0.5
        pictureLayer.isHidden = true
        // Pictures replace one another at once, without Core Animation's fade.
        pictureLayer.actions = ["contents": NSNull(), "hidden": NSNull(), "bounds": NSNull(), "position": NSNull()]
        layer?.addSublayer(pictureLayer)
        composition.drawsBackground = true
        composition.backgroundColor = .textBackgroundColor
        composition.isHidden = true
        addSubview(composition)
        // Holding a letter repeats it on the other Mac instead of offering accents here.
        UserDefaults.standard.register(defaults: ["ApplePressAndHoldEnabled": false])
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
        discardMarkedText()
        if let point = lastPointer {
            for button in heldButtons {
                onInput?(.button(x: point.x, y: point.y, button: button, down: false, clicks: nil))
            }
        }
        // Modifiers come up after the buttons, so a modifier-drag ends as what it was.
        for code in heldKeys { onInput?(.key(keyCode: code, modifiers: 0, down: false)) }
        heldKeys.removeAll()
        heldButtons.removeAll()
        lastPointer = nil
    }

    public override func layout() {
        super.layout()
        displayLayer.frame = bounds
        pictureLayer.frame = bounds
        composition.frame = compositionFrame
    }

    /// Composed text sits at the last click, or at the bottom of the picture before there was one.
    var compositionFrame: NSRect {
        let picture = renderedVideoRect
        let anchor = lastClick.map {
            CGPoint(x: picture.minX + $0.x * picture.width, y: picture.maxY - $0.y * picture.height)
        } ?? CGPoint(x: picture.midX, y: picture.minY + 24)
        let size = composition.intrinsicContentSize
        return NSRect(x: max(bounds.minX, min(anchor.x, bounds.maxX - size.width)),
                      y: max(bounds.minY, anchor.y - size.height / 2), width: size.width, height: size.height)
    }

    /// Size of the video currently displayed, used to map a click onto the
    /// rendered picture rather than onto the letterboxed view.
    var videoSize: CGSize = .zero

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
        lastClick = nil
        videoSize = .zero
        hidePicture()
        displayLayer.removeFromSuperlayer()
        displayLayer = AVSampleBufferDisplayLayer()
        displayLayer.videoGravity = .resizeAspect
        displayLayer.zPosition = -1
        displayLayer.frame = bounds
        layer?.addSublayer(displayLayer)
    }

    var decoderFailed: Bool {
        let renderer = displayLayer.sampleBufferRenderer
        return renderer.status == .failed || renderer.requiresFlushToResumeDecoding
    }

    var pictureReady: Bool {
        guard window != nil, !displayLayer.bounds.isEmpty, !decoderFailed else { return false }
        if !pictureLayer.isHidden { return true }
        if #available(macOS 14.4, *) { return displayLayer.isReadyForDisplay }
        return displayLayer.sampleBufferRenderer.status == .rendering
    }

    /// A picture of the lossless screen stream: newer than any video frame so far.
    func show(picture: CVPixelBuffer) {
        pictureCount += 1
        shownPicture = picture
        videoSize = CGSize(width: CVPixelBufferGetWidth(picture), height: CVPixelBufferGetHeight(picture))
        pictureLayer.contents = CVPixelBufferGetIOSurface(picture)?.takeUnretainedValue()
        pictureLayer.isHidden = false
    }

    private func hidePicture() {
        pictureCount += 1
        pictureLayer.isHidden = true
        pictureLayer.contents = nil
        shownPicture = nil
    }

    private func hidePictureSoon() {
        guard !pictureLayer.isHidden else { return }
        let count = pictureCount
        DispatchQueue.main.asyncAfter(deadline: .now() + Self.pictureStays) { [weak self] in
            MainActor.assumeIsolated {
                if let self, self.pictureCount == count { self.hidePicture() }
            }
        }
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
        hidePictureSoon()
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

    /// The same, held at the picture's edge for what began inside it.
    private func clampedVideoPoint(_ event: NSEvent) -> CGPoint? {
        let point = convert(event.locationInWindow, from: nil)
        return RemoteVideoLayout.clampedPoint(point, in: renderedVideoRect)
    }

    private func report(_ event: RemoteViewInput) {
        guard acceptsInput else { return }
        switch event {
        case .pointerMove(let x, let y):
            lastPointer = CGPoint(x: x, y: y)
        case .button(let x, let y, let button, let down, _):
            if down {
                heldButtons.insert(button)
            } else if heldButtons.remove(button) == nil { return }
            lastPointer = CGPoint(x: x, y: y)
        case .key(let code, _, let down, _):
            guard hasInputFocus else { return }
            if down { heldKeys.insert(code) }
            else if heldKeys.remove(code) == nil { return }
        case .wheel:
            break
        }
        onInput?(event)
    }

    private func buttonDown(_ button: RemoteViewButton, _ event: NSEvent) {
        guard let point = normalizedVideoPoint(event), acceptsInput,
              window?.makeFirstResponder(self) == true else { return }
        commitMarkedText()
        syncModifiers(event.modifierFlags)
        lastClick = point
        report(.button(x: point.x, y: point.y, button: button, down: true, clicks: event.clickCount))
    }

    private func drag(_ event: NSEvent) {
        guard let point = heldButtons.isEmpty ? normalizedVideoPoint(event) : clampedVideoPoint(event) else { return }
        report(.pointerMove(x: point.x, y: point.y))
    }

    /// A release outside the picture (or the window) still has to reach the host:
    /// dropping it would leave the remote button held down.
    private func buttonUp(_ button: RemoteViewButton, _ event: NSEvent) {
        guard let point = clampedVideoPoint(event) ?? lastPointer else { return }
        report(.button(x: point.x, y: point.y, button: button, down: false, clicks: event.clickCount))
    }

    public override func mouseDown(with event: NSEvent) { buttonDown(.left, event) }
    public override func mouseDragged(with event: NSEvent) { drag(event) }
    public override func mouseUp(with event: NSEvent) { buttonUp(.left, event) }
    public override func rightMouseDown(with event: NSEvent) { buttonDown(.right, event) }
    public override func rightMouseDragged(with event: NSEvent) { drag(event) }
    public override func rightMouseUp(with event: NSEvent) { buttonUp(.right, event) }

    public override func otherMouseDown(with event: NSEvent) {
        if event.buttonNumber == 2 { buttonDown(.middle, event) }
    }

    public override func otherMouseDragged(with event: NSEvent) { drag(event) }

    public override func otherMouseUp(with event: NSEvent) {
        if event.buttonNumber == 2 { buttonUp(.middle, event) }
    }

    public override func mouseMoved(with event: NSEvent) {
        guard let point = normalizedVideoPoint(event) else { return }
        report(.pointerMove(x: point.x, y: point.y))
    }

    public override func scrollWheel(with event: NSEvent) {
        guard normalizedVideoPoint(event) != nil else { return }
        syncModifiers(event.modifierFlags)
        report(.wheel(
            dx: Double(event.scrollingDeltaX),
            dy: Double(event.scrollingDeltaY),
            precise: event.hasPreciseScrollingDeltas
        ))
    }

    // MARK: - Keys

    private func reportKey(_ code: UInt16, _ flags: NSEvent.ModifierFlags, down: Bool, text: String? = nil) {
        report(.key(keyCode: code, modifiers: UInt64(flags.rawValue), down: down, text: text))
    }

    private func interpret(_ event: NSEvent) -> Bool {
        inputMethod?(event) ?? inputContext?.handleEvent(event) ?? false
    }

    /// Whether these are characters to type. Return, Tab, Esc, Delete, arrows and function keys are not.
    private static func isText(_ text: String) -> Bool {
        !text.isEmpty && text.unicodeScalars.allSatisfy {
            $0.value >= 0x20 && $0.value != 0x7F && !(0xF700...0xF8FF).contains($0.value)
        }
    }

    public override func keyDown(with event: NSEvent) {
        // ⌘ combinations go over only through ShortcutInterceptor. Otherwise they stay on this Mac.
        guard !event.modifierFlags.contains(.command) else { return super.keyDown(with: event) }
        guard hasInputFocus else { return }
        let flags = event.modifierFlags
        let characters = event.characters ?? ""
        if !hasMarkedText(), flags.contains(.control)
            || (flags.contains(.option) && !characters.isEmpty) // An Option dead key composes here.
            || (!characters.isEmpty && !Self.isText(characters)) {
            forwardKey(event, down: true)
        } else {
            compose(event)
        }
    }

    /// Gives a typing key to this Mac's input method. What it composes stays here, what it makes of a
    /// key is sent as text, and a key it only passes through, or has no use for, goes to the other Mac
    /// as a key: it can be held there, and a game or a virtual machine sees which one it is.
    private func compose(_ event: NSEvent) {
        let composing = hasMarkedText()
        insertedByKey = ""
        passedOn = false
        let handled = interpret(event)
        let text = insertedByKey ?? ""
        insertedByKey = nil
        if composing || hasMarkedText() {
            if !text.isEmpty { onText?(text) }
            if passedOn, !hasMarkedText() { forwardKey(event, down: true) }
        } else if Self.isText(text), !(event.keyCode == 0x31 && text == " ") {
            // One key carries at most 32 bytes.
            if text == event.characters, text.utf8.count <= 32 {
                forwardKey(event, down: true, text: text)
            } else {
                onText?(text)
            }
        } else if !handled || !text.isEmpty {
            forwardKey(event, down: true) // A plain space too, without text.
        }
    }

    public override func keyUp(with event: NSEvent) {
        forwardKey(event, down: false)
    }

    func forwardKey(_ event: NSEvent, down: Bool, text: String? = nil) {
        reportKey(event.keyCode, event.modifierFlags, down: down, text: text)
    }

    /// Overriding this also stops the beep for a command nothing here performs.
    public override func doCommand(by selector: Selector) { passedOn = true }

    private static let modifierKeys: [(flag: NSEvent.ModifierFlags, codes: [UInt16])] = [
        (.shift, [0x38, 0x3C]), (.control, [0x3B, 0x3E]), (.option, [0x3A, 0x3D]), (.command, [0x37, 0x36]),
    ]

    /// Brings the other Mac's modifier keys in line with `flags`. `changed` is the key a flags event names.
    /// Pressed alone they stay here: only the pointer needs them there, and a bare Shift switches its input method.
    private func syncModifiers(_ flags: NSEvent.ModifierFlags, changed: UInt16? = nil) {
        for (flag, codes) in Self.modifierKeys {
            let held = codes.filter(heldKeys.contains)
            let named = changed.flatMap { codes.contains($0) ? $0 : nil }
            if !flags.contains(flag) {
                for code in held { reportKey(code, flags, down: false) }
            } else if let named, held.contains(named) {
                reportKey(named, flags, down: false) // The other key of the pair still holds it.
            } else if named != nil || held.isEmpty, changed == nil || !held.isEmpty || !heldButtons.isEmpty {
                reportKey(named ?? codes[0], flags, down: true)
            }
        }
    }

    public override func flagsChanged(with event: NSEvent) {
        guard hasInputFocus else { return }
        _ = interpret(event) // Some input methods switch language on Shift.
        syncModifiers(event.modifierFlags, changed: event.keyCode)
    }
}

/// One input event captured from a remote-application video view.
public enum RemoteViewInput {
    case pointerMove(x: Double, y: Double)
    case button(x: Double, y: Double, button: RemoteViewButton, down: Bool, clicks: Int?)
    case wheel(dx: Double, dy: Double, precise: Bool)
    /// `text` is what this Mac's keyboard layout types for the key, when it is typing.
    case key(keyCode: UInt16, modifiers: UInt64, down: Bool, text: String? = nil)
}

/// The mouse buttons a remote-application window can report.
public enum RemoteViewButton: UInt32 {
    case left = 0
    case right = 1
    case middle = 2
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
        if down { view.commitMarkedText() } // What is being composed arrives first.
        view.forwardKey(event, down: down)
        return nil
    }
}

public enum MacOwnerBiometrics {
    public static func authorize(reason: String) async -> Bool {
        // The prompt can open behind another window, and the switch that asked waits for it.
        nonisolated(unsafe) let prompt = LAContext()
        return await answer(within: 120, giveUp: { prompt.invalidate() }) { reply in
            var err: NSError?
            guard prompt.canEvaluatePolicy(.deviceOwnerAuthentication, error: &err) else { return reply(false) }
            prompt.evaluatePolicy(.deviceOwnerAuthentication, localizedReason: reason) { ok, _ in reply(ok) }
        }
    }

    /// What `ask` replies, or no after `seconds`, when `giveUp` closes the prompt. Both call the
    /// system's authentication service, so the limit waits for neither.
    static func answer(within seconds: TimeInterval, giveUp: @escaping @Sendable () -> Void,
                       ask: @escaping @Sendable (@escaping @Sendable (Bool) -> Void) -> Void) async -> Bool {
        await withCheckedContinuation { cont in
            let waiting = OSAllocatedUnfairLock(initialState: CheckedContinuation<Bool, Never>?.some(cont))
            // Only the first answer counts.
            let take: @Sendable () -> CheckedContinuation<Bool, Never>? = {
                waiting.withLock { state in
                    defer { state = nil }
                    return state
                }
            }
            DispatchQueue.global().asyncAfter(deadline: .now() + seconds) {
                guard let cont = take() else { return }
                cont.resume(returning: false)
                giveUp()
            }
            DispatchQueue.global().async { ask { approved in take()?.resume(returning: approved) } }
        }
    }
}
