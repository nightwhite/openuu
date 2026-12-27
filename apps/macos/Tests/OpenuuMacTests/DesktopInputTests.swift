import AppKit
import Testing
@testable import OpenuuMacKit

// Exercise the regular app's native component without posting any system events.
@MainActor private final class TestViewerWindow: NSWindow {
    var keyForTest = true
    override var isKeyWindow: Bool { keyForTest }
    // A key nothing handles would sound the alert.
    override func keyDown(with event: NSEvent) {}
}

@MainActor
@Test func commandShortcutsGoToTheOtherMacAndNothingStaysHeld() throws {
    _ = NSApplication.shared
    let window = TestViewerWindow(contentRect: NSRect(x: 0, y: 0, width: 640, height: 400),
                                  styleMask: [.titled], backing: .buffered, defer: false)
    window.isReleasedWhenClosed = false
    defer { window.close() }
    let view = NativeH264DisplayView(frame: NSRect(x: 0, y: 0, width: 640, height: 400))
    window.contentView?.addSubview(view)
    view.inputMethod = { _ in false } // Never this Mac's own.
    var keys: [String] = []
    view.onInput = { if case .key(let code, _, let down, _) = $0 { keys.append("\(code) \(down ? "down" : "up")") } }
    view.enableInputCapture()
    #expect(window.firstResponder === view)
    let shortcuts = ShortcutInterceptor()
    shortcuts.forwarding = true
    func key(_ type: NSEvent.EventType, _ code: UInt16, command: Bool) throws -> NSEvent {
        try #require(NSEvent.keyEvent(with: type, location: .zero, modifierFlags: command ? .command : [],
                                      timestamp: 1, windowNumber: window.windowNumber, context: nil,
                                      characters: "", charactersIgnoringModifiers: "", isARepeat: false, keyCode: code))
    }
    // ⌘S goes over, past this app's menu, and is released although ⌘ was let go first.
    #expect(shortcuts.handle(try key(.keyDown, 1, command: true)) == nil)
    view.keyUp(with: try key(.keyUp, 1, command: false))
    // Space pressed alone and lifted with ⌘ held: AppKit keeps such a release from the view.
    view.keyDown(with: try key(.keyDown, 49, command: false))
    #expect(shortcuts.handle(try key(.keyUp, 49, command: true)) == nil)
    // Held when another window takes over.
    _ = shortcuts.handle(try key(.keyDown, 8, command: true))
    NotificationCenter.default.post(name: NSWindow.didResignKeyNotification, object: window)
    // Held when the forwarding is turned off: the release still goes over, nothing new does.
    _ = shortcuts.handle(try key(.keyDown, 13, command: true))
    shortcuts.forwarding = false
    let stays = try key(.keyDown, 1, command: true)
    #expect(shortcuts.handle(stays) === stays)
    view.keyDown(with: stays)
    _ = shortcuts.handle(try key(.keyUp, 13, command: true))
    #expect(keys == ["1 down", "1 up", "49 down", "49 up", "8 down", "8 up", "13 down", "13 up"])
}

@MainActor
@Test func thePictureTakesTheKeyboardBackFromASearchField() async throws {
    _ = NSApplication.shared
    let window = TestViewerWindow(contentRect: NSRect(x: 0, y: 0, width: 640, height: 400),
                                  styleMask: [.titled], backing: .buffered, defer: false)
    window.isReleasedWhenClosed = false
    let handle = try #require(openuu_mac_video_view_create())
    let address = try #require(openuu_mac_video_view_get_nsview(handle))
    let view = Unmanaged<NativeH264DisplayView>.fromOpaque(address).takeUnretainedValue()
    defer {
        view.disableInputCapture()
        window.close()
        openuu_mac_video_view_destroy(handle)
    }
    func settle() async {
        await withCheckedContinuation { continuation in DispatchQueue.main.async { continuation.resume() } }
    }
    window.contentView?.addSubview(view)
    openuu_mac_video_view_set_input_handler(handle, { _, _, _, _, _, _, _, _, _, _, _, _, _, _ in },
                                            { _, _, _ in }, nil)
    await settle()
    // The window list's search field, as typed into.
    let search = NSTextField(frame: NSRect(x: 0, y: 0, width: 200, height: 24))
    window.contentView?.addSubview(search)
    window.makeFirstResponder(search)
    #expect(window.firstResponder is NSTextView)
    openuu_mac_video_view_take_keyboard(handle)
    await settle()
    #expect(window.firstResponder === view)
    search.removeFromSuperview()
    #expect(window.firstResponder === view)

    // A view that takes no input leaves the keyboard where it is.
    openuu_mac_video_view_set_input_handler(handle, nil, nil, nil)
    await settle()
    window.contentView?.addSubview(search)
    window.makeFirstResponder(search)
    openuu_mac_video_view_take_keyboard(handle)
    await settle()
    #expect(window.firstResponder is NSTextView)
}

@MainActor
@Test func desktopViewerBindsInputBeforeOrAfterJoiningItsWindow() async throws {
    _ = NSApplication.shared
    #expect(Bundle.main.object(forInfoDictionaryKey: "OpenuuRemoteApp") == nil)
    for attachFirst in [true, false] {
        let window = TestViewerWindow(contentRect: NSRect(x: 0, y: 0, width: 640, height: 400),
                                      styleMask: [.titled], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        let handle = try #require(openuu_mac_video_view_create())
        let address = try #require(openuu_mac_video_view_get_nsview(handle))
        let view = Unmanaged<NativeH264DisplayView>.fromOpaque(address).takeUnretainedValue()
        view.frame = NSRect(x: 0, y: 0, width: 640, height: 400)
        let record = UnsafeMutablePointer<[UInt32]>.allocate(capacity: 1)
        record.initialize(to: [])
        defer {
            view.disableInputCapture()
            view.onInput = nil
            view.onText = nil
            window.close()
            openuu_mac_video_view_destroy(handle)
            record.deinitialize(count: 1)
            record.deallocate()
        }
        if attachFirst { window.contentView?.addSubview(view) }
        openuu_mac_video_view_set_input_handler(handle, { kind, _, _, _, _, _, _, _, _, _, clicks, _, _, context in
            // A second click in a row is recorded as 22: the count crosses the C boundary.
            context?.assumingMemoryBound(to: [UInt32].self).pointee.append(clicks > 1 ? kind * 10 + clicks : kind)
        }, { _, _, context in
            context?.assumingMemoryBound(to: [UInt32].self).pointee.append(5)
        }, record)
        await withCheckedContinuation { continuation in DispatchQueue.main.async { continuation.resume() } }
        if !attachFirst { window.contentView?.addSubview(view) }
        #expect(window.acceptsMouseMovedEvents)
        func mouse(_ type: NSEvent.EventType, _ x: CGFloat = 320, clicks: Int = 1) throws -> NSEvent {
            try #require(NSEvent.mouseEvent(with: type, location: NSPoint(x: x, y: 200), modifierFlags: [],
                                          timestamp: 1, windowNumber: window.windowNumber, context: nil,
                                          eventNumber: 1, clickCount: clicks, pressure: 1))
        }
        view.mouseMoved(with: try mouse(.mouseMoved))
        view.mouseDown(with: try mouse(.leftMouseDown))
        #expect(window.firstResponder === view)
        view.mouseDragged(with: try mouse(.leftMouseDragged, 420))
        view.mouseUp(with: try mouse(.leftMouseUp, 700))
        view.rightMouseDown(with: try mouse(.rightMouseDown))
        view.rightMouseUp(with: try mouse(.rightMouseUp))
        let key = try #require(NSEvent.keyEvent(with: .keyDown, location: .zero, modifierFlags: [],
                                                timestamp: 2, windowNumber: window.windowNumber, context: nil,
                                                characters: "\r", charactersIgnoringModifiers: "\r", isARepeat: false, keyCode: 36))
        view.keyDown(with: key)
        view.keyUp(with: key)
        view.insertText("你好", replacementRange: NSRange(location: NSNotFound, length: 0))
        // Construct a local wheel event without posting it to WindowServer.
        let wheel = try #require(CGEvent(scrollWheelEvent2Source: nil, units: .pixel, wheelCount: 1,
                                         wheel1: 8, wheel2: 0, wheel3: 0))
        let top = try #require(NSScreen.screens.first).frame.maxY
        wheel.location = CGPoint(x: 320, y: top - 200)
        view.scrollWheel(with: try #require(NSEvent(cgEvent: wheel)))
        wheel.location = CGPoint(x: 800, y: top - 200)
        view.scrollWheel(with: try #require(NSEvent(cgEvent: wheel)))
        view.mouseDown(with: try mouse(.leftMouseDown, 800))
        let events = record.pointee
        #expect(events == [1, 2, 1, 2, 2, 2, 4, 4, 5, 3])
        window.keyForTest = false
        view.mouseMoved(with: try mouse(.mouseMoved))
        view.keyDown(with: key)
        view.insertText("忽略", replacementRange: NSRange(location: NSNotFound, length: 0))
        #expect(record.pointee == events)
        window.keyForTest = true
        view.mouseDown(with: try mouse(.leftMouseDown))
        view.keyDown(with: key)
        window.makeFirstResponder(nil)
        // Releases: the button first, then the key.
        #expect(record.pointee == events + [2, 4, 2, 4])
        view.keyDown(with: key)
        view.insertText("失焦", replacementRange: NSRange(location: NSNotFound, length: 0))
        #expect(record.pointee == events + [2, 4, 2, 4])
        record.pointee = events
        view.rightMouseDown(with: try mouse(.rightMouseDown))
        view.keyDown(with: key)
        window.keyForTest = false
        NotificationCenter.default.post(name: NSWindow.didResignKeyNotification, object: window)
        window.keyForTest = true
        view.keyUp(with: key)
        view.rightMouseUp(with: try mouse(.rightMouseUp))
        #expect(record.pointee == events + [2, 4, 2, 4])
        record.pointee = events
        view.mouseDown(with: try mouse(.leftMouseDown, clicks: 2))
        view.mouseUp(with: try mouse(.leftMouseUp, clicks: 2))
        #expect(record.pointee == events + [22, 22])
        record.pointee = events
        openuu_mac_video_view_set_input_handler(handle, nil, nil, nil)
        await withCheckedContinuation { continuation in DispatchQueue.main.async { continuation.resume() } }
        view.mouseDown(with: try mouse(.leftMouseDown))
        #expect(record.pointee == events)
    }
}

/// The view in a window that counts as key, recording what would go to the other Mac.
@MainActor private final class Viewer {
    let window: TestViewerWindow
    let view = NativeH264DisplayView(frame: NSRect(x: 0, y: 0, width: 640, height: 400))
    var sent: [String] = []
    var modifiers: [UInt64] = []

    init() {
        _ = NSApplication.shared
        window = TestViewerWindow(contentRect: NSRect(x: 0, y: 0, width: 640, height: 400),
                                  styleMask: [.titled], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.contentView?.addSubview(view)
        view.onInput = { [unowned self] input in
            switch input {
            case .pointerMove(let x, let y): sent.append(String(format: "move %.2f %.2f", x, y))
            case .button(let x, let y, let button, let down, let clicks):
                sent.append(String(format: "\(button) \(down ? "down" : "up") %.2f %.2f x\(clicks ?? 0)", x, y))
            case .key(let code, let flags, let down, let text):
                sent.append("key \(code) \(down ? "down" : "up")" + (text.map { " \($0)" } ?? ""))
                modifiers.append(flags)
            case .wheel: sent.append("wheel")
            }
        }
        view.onText = { [unowned self] in sent.append("text \($0)") }
        view.inputMethod = { _ in false } // Never this Mac's own.
        view.enableInputCapture()
    }

    func close() {
        view.disableInputCapture()
        window.close()
    }

    func event(_ type: NSEvent.EventType, _ code: UInt16, _ characters: String,
               _ flags: NSEvent.ModifierFlags = []) throws -> NSEvent {
        try #require(NSEvent.keyEvent(with: type, location: .zero, modifierFlags: flags, timestamp: 1,
                                      windowNumber: window.windowNumber, context: nil, characters: characters,
                                      charactersIgnoringModifiers: characters, isARepeat: false, keyCode: code))
    }

    /// A key pressed and let go.
    func type(_ code: UInt16, _ characters: String, _ flags: NSEvent.ModifierFlags = []) throws {
        view.keyDown(with: try event(.keyDown, code, characters, flags))
        view.keyUp(with: try event(.keyUp, code, characters, flags))
    }

    func modifier(_ code: UInt16, _ flags: NSEvent.ModifierFlags) throws {
        view.flagsChanged(with: try event(.flagsChanged, code, "", flags))
    }

    func mouse(_ type: NSEvent.EventType, _ x: CGFloat = 320, _ y: CGFloat = 200,
               _ flags: NSEvent.ModifierFlags = [], clicks: Int = 1) throws -> NSEvent {
        try #require(NSEvent.mouseEvent(with: type, location: NSPoint(x: x, y: y), modifierFlags: flags, timestamp: 1,
                                        windowNumber: window.windowNumber, context: nil, eventNumber: 1,
                                        clickCount: clicks, pressure: 1))
    }

    func insert(_ text: String) {
        view.insertText(text, replacementRange: NSRange(location: NSNotFound, length: 0))
    }

    func compose(_ text: String) {
        view.setMarkedText(text, selectedRange: NSRange(location: text.utf16.count, length: 0),
                           replacementRange: NSRange(location: NSNotFound, length: 0))
    }
}

private func taps(_ codes: UInt16...) -> [String] {
    codes.flatMap { ["key \($0) down", "key \($0) up"] }
}

@MainActor
@Test func composingOnThisMacSendsOnlyWhatIsCommitted() throws {
    let viewer = Viewer()
    defer { viewer.close() }
    let view = viewer.view
    // A pinyin input method: letters compose, space takes the candidate, Return the letters themselves.
    var pinyin = ""
    view.inputMethod = { event in
        if event.type == .flagsChanged { return false }
        switch event.characters {
        case " ": viewer.insert("中国"); pinyin = ""
        case "\r": viewer.insert(pinyin); pinyin = ""
        case "\u{7F}": pinyin.removeLast(); viewer.compose(pinyin)
        case "\u{1B}": pinyin = ""; viewer.compose(pinyin)
        case let letter? where letter.first?.isLetter == true: pinyin += letter; viewer.compose(pinyin)
        default: break // Arrows, Tab and digits move among the candidates.
        }
        return true
    }
    for letter in "zhongguo" { try viewer.type(0, String(letter)) }
    try viewer.type(125, "\u{F701}")
    try viewer.type(48, "\t")
    try viewer.type(19, "2")
    try viewer.modifier(56, .shift)
    try viewer.modifier(56, [])
    #expect(viewer.sent == [])
    #expect(view.hasMarkedText() && view.markedRange() == NSRange(location: 0, length: 8))
    #expect(!view.composition.isHidden && view.composition.stringValue == "zhongguo")

    try viewer.type(49, " ")
    #expect(viewer.sent == ["text 中国"])
    #expect(!view.hasMarkedText() && view.composition.isHidden)

    viewer.sent = []
    for letter in "ni" { try viewer.type(0, String(letter)) }
    try viewer.type(36, "\r")
    #expect(viewer.sent == ["text ni"])

    // A Korean input method commits the syllable and hands Return back: both arrive, in that order.
    viewer.sent = []
    view.inputMethod = { event in
        if event.keyCode != 36 { viewer.compose("한") } else {
            viewer.insert("한")
            view.doCommand(by: #selector(NSResponder.insertNewline(_:)))
        }
        return true
    }
    try viewer.type(5, "ㅎ")
    try viewer.type(36, "\r")
    #expect(viewer.sent == ["text 한"] + taps(36))
    view.inputMethod = { event in
        if event.type == .flagsChanged { return false }
        switch event.characters {
        case "\u{7F}": pinyin.removeLast(); viewer.compose(pinyin)
        case "\u{1B}": pinyin = ""; viewer.compose(pinyin)
        default: pinyin += event.characters ?? ""; viewer.compose(pinyin)
        }
        return true
    }

    viewer.sent = []
    try viewer.type(0, "a")
    try viewer.type(51, "\u{7F}") // Deletes the composed letter, not anything on the other Mac.
    try viewer.type(0, "b")
    try viewer.type(53, "\u{1B}")
    #expect(viewer.sent == [] && !view.hasMarkedText())
    try viewer.type(51, "\u{7F}")
    #expect(viewer.sent == taps(51))

    // Option-E is a dead key: the accent composes here and arrives with its letter.
    viewer.sent = []
    view.inputMethod = { event in
        if event.characters == "" { viewer.compose("´") } else { viewer.insert("é") }
        return true
    }
    try viewer.type(14, "", .option)
    try viewer.type(14, "e")
    #expect(viewer.sent == ["text é"])
}

@MainActor
@Test func keysThatDoNotComposeStillGoAsKeys() throws {
    let viewer = Viewer()
    defer { viewer.close() }
    let view = viewer.view
    var asked: [UInt16] = []
    view.inputMethod = { event in
        asked.append(event.keyCode)
        switch event.keyCode {
        case 102: return true // Switches the input method's mode, types nothing.
        case 10: return false // No use for it.
        case 43: viewer.insert("，") // Full-width punctuation.
        default: viewer.insert(event.characters ?? "")
        }
        return true
    }
    try viewer.type(36, "\r")
    try viewer.type(53, "\u{1B}")
    try viewer.type(48, "\t")
    try viewer.type(51, "\u{7F}")
    try viewer.type(123, "\u{F702}")
    try viewer.type(122, "\u{F704}")
    try viewer.type(8, "\u{3}", .control)
    try viewer.type(8, "ç", .option)
    #expect(viewer.sent == taps(36, 53, 48, 51, 123, 122, 8, 8))
    #expect(viewer.modifiers[12] == UInt64(NSEvent.ModifierFlags.control.rawValue))
    #expect(asked.isEmpty)

    // A key the input method only passes through goes over as that key, with what it types here.
    viewer.sent = []
    viewer.modifiers = []
    view.keyDown(with: try viewer.event(.keyDown, 0, "a"))
    view.keyDown(with: try viewer.event(.keyDown, 0, "a")) // Held: a game over there sees it held.
    view.keyUp(with: try viewer.event(.keyUp, 0, "a"))
    try viewer.type(11, "B", .shift)
    view.keyDown(with: try viewer.event(.keyDown, 49, " "))
    view.keyDown(with: try viewer.event(.keyDown, 49, " ")) // Held: it repeats.
    view.keyUp(with: try viewer.event(.keyUp, 49, " "))
    try viewer.type(43, ",")
    try viewer.type(102, "")
    try viewer.type(10, "§")
    viewer.insert("👋") // Dictation or the character viewer, with no key.
    let syllables = String(repeating: "क", count: 11) // 33 bytes, more than one key carries.
    try viewer.type(12, syllables)
    // A space goes as the bare key.
    #expect(viewer.sent == ["key 0 down a", "key 0 down a", "key 0 up", "key 11 down B", "key 11 up",
                            "key 49 down", "key 49 down", "key 49 up", "text ，"]
                + taps(10) + ["text 👋", "text \(syllables)"])
    #expect(viewer.modifiers[3] == UInt64(NSEvent.ModifierFlags.shift.rawValue))
}

@MainActor
@Test func aTypingKeysTextCrossesToTheController() async throws {
    _ = NSApplication.shared
    let window = TestViewerWindow(contentRect: NSRect(x: 0, y: 0, width: 640, height: 400),
                                  styleMask: [.titled], backing: .buffered, defer: false)
    window.isReleasedWhenClosed = false
    let handle = try #require(openuu_mac_video_view_create())
    let address = try #require(openuu_mac_video_view_get_nsview(handle))
    let view = Unmanaged<NativeH264DisplayView>.fromOpaque(address).takeUnretainedValue()
    let record = UnsafeMutablePointer<[String]>.allocate(capacity: 1)
    record.initialize(to: [])
    defer {
        view.disableInputCapture()
        window.close()
        openuu_mac_video_view_destroy(handle)
        record.deinitialize(count: 1)
        record.deallocate()
    }
    window.contentView?.addSubview(view)
    openuu_mac_video_view_set_input_handler(handle, { kind, _, _, _, _, _, down, _, code, _, _, text, length, context in
        let typed = text.map { String(decoding: UnsafeRawBufferPointer(start: $0, count: length), as: UTF8.self) }
        context?.assumingMemoryBound(to: [String].self).pointee.append("\(kind) \(code) \(down) \(typed ?? "")")
    }, { _, _, _ in }, record)
    await withCheckedContinuation { continuation in DispatchQueue.main.async { continuation.resume() } }
    view.inputMethod = { _ in
        view.insertText("é", replacementRange: NSRange(location: NSNotFound, length: 0))
        return true
    }
    for type in [NSEvent.EventType.keyDown, .keyUp] {
        let key = try #require(NSEvent.keyEvent(with: type, location: .zero, modifierFlags: [], timestamp: 1,
                                                windowNumber: window.windowNumber, context: nil, characters: "é",
                                                charactersIgnoringModifiers: "é", isARepeat: false, keyCode: 19))
        if type == .keyDown { view.keyDown(with: key) } else { view.keyUp(with: key) }
    }
    #expect(record.pointee == ["4 19 1 é", "4 19 0 "])
}

@MainActor
@Test func modifierClicksAndDragsReachTheOtherMac() throws {
    let viewer = Viewer()
    defer { viewer.close() }
    let view = viewer.view
    view.inputMethod = { _ in true }
    view.videoSize = CGSize(width: 640, height: 200) // Bars above and below: the picture is 100...300.

    // A modifier tapped alone stays here, where Shift switches the input method.
    try viewer.modifier(56, .shift)
    try viewer.modifier(56, [])
    try viewer.modifier(55, .command)
    try viewer.modifier(55, [])
    #expect(viewer.sent == [])
    // Scrolling needs it on the other Mac.
    let wheel = try #require(CGEvent(scrollWheelEvent2Source: nil, units: .pixel, wheelCount: 1,
                                     wheel1: 8, wheel2: 0, wheel3: 0))
    wheel.flags = .maskCommand
    wheel.location = CGPoint(x: 320, y: try #require(NSScreen.screens.first).frame.maxY - 200)
    try viewer.modifier(55, .command)
    view.scrollWheel(with: try #require(NSEvent(cgEvent: wheel)))
    try viewer.modifier(55, [])
    #expect(viewer.sent == ["key 55 down", "wheel", "key 55 up"])
    viewer.sent = []
    view.mouseDown(with: try viewer.mouse(.leftMouseDown))
    try viewer.modifier(56, .shift) // Pressed during a drag, it must get there at once.
    #expect(viewer.sent == ["left down 0.50 0.50 x1", "key 56 down"])
    try viewer.modifier(56, [])
    view.mouseUp(with: try viewer.mouse(.leftMouseUp))
    viewer.sent = []

    try viewer.modifier(56, .shift)
    view.mouseDown(with: try viewer.mouse(.leftMouseDown, 320, 200, .shift, clicks: 2))
    view.mouseDragged(with: try viewer.mouse(.leftMouseDragged, 700, 390, .shift))
    try viewer.modifier(58, [.shift, .option]) // Pressed in the middle of the drag.
    view.mouseUp(with: try viewer.mouse(.leftMouseUp, -20, 20, [.shift, .option], clicks: 2))
    try viewer.modifier(58, .shift)
    try viewer.modifier(60, .shift) // The other Shift key, then both let go one by one.
    try viewer.modifier(56, .shift)
    try viewer.modifier(60, [])
    #expect(viewer.sent == [
        "key 56 down", "left down 0.50 0.50 x2", "move 1.00 0.00", "key 58 down", "left up 0.00 1.00 x2",
        "key 58 up", "key 60 down", "key 56 up", "key 60 up",
    ])

    viewer.sent = []
    view.mouseDown(with: try viewer.mouse(.leftMouseDown, 320, 50))
    view.mouseMoved(with: try viewer.mouse(.mouseMoved, 320, 50))
    #expect(viewer.sent == [], "a press or a hover on the bars has no place on the other Mac")

    // Command was down before the view had the focus, and its release is taken by a system overlay.
    view.rightMouseDown(with: try viewer.mouse(.rightMouseDown, 320, 200, .command))
    view.rightMouseUp(with: try viewer.mouse(.rightMouseUp, 320, 200, .command))
    view.mouseDown(with: try viewer.mouse(.leftMouseDown))
    view.mouseUp(with: try viewer.mouse(.leftMouseUp))
    #expect(viewer.sent == [
        "key 55 down", "right down 0.50 0.50 x1", "right up 0.50 0.50 x1",
        "key 55 up", "left down 0.50 0.50 x1", "left up 0.50 0.50 x1",
    ])

    viewer.sent = []
    let top = try #require(NSScreen.screens.first).frame.maxY
    for type in [CGEventType.otherMouseDown, .otherMouseDragged, .otherMouseUp] {
        let cg = try #require(CGEvent(mouseEventSource: nil, mouseType: type,
                                      mouseCursorPosition: CGPoint(x: 320, y: top - 200), mouseButton: .center))
        cg.setIntegerValueField(.mouseEventClickState, value: 1)
        let middle = try #require(NSEvent(cgEvent: cg))
        switch type {
        case .otherMouseDown: view.otherMouseDown(with: middle)
        case .otherMouseDragged: view.otherMouseDragged(with: middle)
        default: view.otherMouseUp(with: middle)
        }
    }
    #expect(viewer.sent == ["middle down 0.50 0.50 x1", "move 0.50 0.50", "middle up 0.50 0.50 x1"])
}

@MainActor
@Test func aClickCommitsTheCompositionAndLosingFocusDropsIt() throws {
    let viewer = Viewer()
    defer { viewer.close() }
    let view = viewer.view
    view.inputMethod = { _ in viewer.compose("ni"); return true }

    view.mouseDown(with: try viewer.mouse(.leftMouseDown, 100, 300))
    view.mouseUp(with: try viewer.mouse(.leftMouseUp, 100, 300))
    viewer.sent = []
    try viewer.type(0, "n")
    // Drawn where the click was, and the candidate window goes there too.
    #expect(view.composition.frame.minX == 100 && abs(view.composition.frame.midY - 300) <= 1)
    let candidates = view.firstRect(forCharacterRange: NSRange(), actualRange: nil)
    #expect(candidates.origin == viewer.window.convertToScreen(view.composition.frame).origin)

    view.mouseDown(with: try viewer.mouse(.leftMouseDown))
    view.mouseUp(with: try viewer.mouse(.leftMouseUp))
    #expect(viewer.sent == ["text ni", "left down 0.50 0.50 x1", "left up 0.50 0.50 x1"])
    #expect(!view.hasMarkedText() && view.composition.isHidden)

    viewer.sent = []
    view.resetVideo() // A retry's new video layer stays below the composed text too.
    #expect(view.displayLayer.zPosition < 0)
    try viewer.type(0, "n")
    viewer.window.keyForTest = false
    NotificationCenter.default.post(name: NSWindow.didResignKeyNotification, object: viewer.window)
    #expect(viewer.sent == [] && !view.hasMarkedText() && view.composition.isHidden)
}

@MainActor
@Test func aForwardedShortcutFollowsTheComposedText() throws {
    let viewer = Viewer()
    defer { viewer.close() }
    let view = viewer.view
    view.inputMethod = { _ in viewer.compose("ni"); return true }
    let shortcuts = ShortcutInterceptor()
    shortcuts.forwarding = true

    try viewer.type(0, "n")
    _ = shortcuts.handle(try viewer.event(.keyDown, 13, "w", .command))
    _ = shortcuts.handle(try viewer.event(.keyUp, 13, "w", .command))
    #expect(viewer.sent == ["text ni"] + taps(13))

    // Without forwarding the shortcut is this Mac's, and what is being composed stays.
    shortcuts.forwarding = false
    viewer.sent = []
    try viewer.type(0, "n")
    view.keyDown(with: try viewer.event(.keyDown, 13, "w", .command))
    #expect(viewer.sent == [] && view.hasMarkedText())
}

@MainActor
@Test func aHeldLetterRepeatsInsteadOfOfferingAccents() {
    _ = NativeH264DisplayView(frame: .zero)
    let defaults = UserDefaults.standard.volatileDomain(forName: UserDefaults.registrationDomain)
    #expect(defaults["ApplePressAndHoldEnabled"] as? Bool == false)
}
