import AppKit
import Testing
@testable import OpenuuMacKit

// Exercise the regular app's native component without posting any system events.
@MainActor private final class TestViewerWindow: NSWindow {
    var keyForTest = true
    override var isKeyWindow: Bool { keyForTest }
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
