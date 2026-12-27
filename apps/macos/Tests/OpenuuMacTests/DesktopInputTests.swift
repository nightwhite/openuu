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
    var keys: [String] = []
    view.onInput = { if case .key(let code, _, let down) = $0 { keys.append("\(code) \(down ? "down" : "up")") } }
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
    openuu_mac_video_view_set_input_handler(handle, { _, _, _, _, _, _, _, _, _, _, _ in },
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
        openuu_mac_video_view_set_input_handler(handle, { kind, _, _, _, _, _, _, _, _, _, context in
            context?.assumingMemoryBound(to: [UInt32].self).pointee.append(kind)
        }, { _, _, context in
            context?.assumingMemoryBound(to: [UInt32].self).pointee.append(5)
        }, record)
        await withCheckedContinuation { continuation in DispatchQueue.main.async { continuation.resume() } }
        if !attachFirst { window.contentView?.addSubview(view) }
        #expect(window.acceptsMouseMovedEvents)
        func mouse(_ type: NSEvent.EventType, _ x: CGFloat = 320) throws -> NSEvent {
            try #require(NSEvent.mouseEvent(with: type, location: NSPoint(x: x, y: 200), modifierFlags: [],
                                          timestamp: 1, windowNumber: window.windowNumber, context: nil,
                                          eventNumber: 1, clickCount: 1, pressure: 1))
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
                                                characters: "a", charactersIgnoringModifiers: "a", isARepeat: false, keyCode: 0))
        view.keyDown(with: key)
        view.keyUp(with: key)
        view.insertText("你好")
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
        view.insertText("忽略")
        #expect(record.pointee == events)
        window.keyForTest = true
        view.mouseDown(with: try mouse(.leftMouseDown))
        view.keyDown(with: key)
        window.makeFirstResponder(nil)
        #expect(record.pointee == events + [2, 4, 4, 2])
        view.keyDown(with: key)
        view.insertText("失焦")
        #expect(record.pointee == events + [2, 4, 4, 2])
        record.pointee = events
        view.rightMouseDown(with: try mouse(.rightMouseDown))
        view.keyDown(with: key)
        window.keyForTest = false
        NotificationCenter.default.post(name: NSWindow.didResignKeyNotification, object: window)
        window.keyForTest = true
        view.keyUp(with: key)
        view.rightMouseUp(with: try mouse(.rightMouseUp))
        #expect(record.pointee == events + [2, 4, 4, 2])
        record.pointee = events
        openuu_mac_video_view_set_input_handler(handle, nil, nil, nil)
        await withCheckedContinuation { continuation in DispatchQueue.main.async { continuation.resume() } }
        view.mouseDown(with: try mouse(.leftMouseDown))
        #expect(record.pointee == events)
    }
}
