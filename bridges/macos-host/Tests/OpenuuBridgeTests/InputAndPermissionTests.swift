import CoreGraphics
import Testing
@testable import OpenuuBridgeCore
@testable import OpenuuSystem

@Test func aPasswordIsTypedOnALockScreenAndNowhereElse() {
    let mayType = { (onlyLocked: Bool?, down: Bool?, locked: Bool) in
        SecurityAndPermissions.mayType(onlyLocked: onlyLocked, down: down, locked: locked)
    }
    // The password has no `down`; Return behind it goes down and up.
    for down in [nil, true] {
        #expect(mayType(true, down, true))
        #expect(!mayType(true, down, false))
    }
    // A key that is down is let go on a desktop too.
    #expect(mayType(true, false, false))
    // Everything else goes where the person sees it.
    for onlyLocked in [nil, false] {
        #expect(mayType(onlyLocked, true, false) && mayType(onlyLocked, nil, false))
    }
}

@Test func dragMoveSynthesizesDraggedEventType() {
    #expect(PointerMath.eventTypeForMove(activeButton: .left) == .leftMouseDragged)
    #expect(PointerMath.eventTypeForMove(activeButton: .right) == .rightMouseDragged)
    #expect(PointerMath.eventTypeForMove(activeButton: .middle) == .otherMouseDragged)
    #expect(PointerMath.eventTypeForMove(activeButton: nil) == .mouseMoved)
}

@Test func clickStateIncrementsWithinDoubleClickWindow() {
    let p1 = CGPoint(x: 100, y: 200)
    let c1 = PointerMath.nextClickState(
        previousCount: 0,
        previousLocation: nil,
        previousTime: nil,
        currentLocation: p1,
        currentTime: 10.0,
        doubleClickInterval: 0.5
    )
    #expect(c1 == 1)

    let c2 = PointerMath.nextClickState(
        previousCount: c1,
        previousLocation: p1,
        previousTime: 10.2,
        currentLocation: CGPoint(x: 102, y: 201),
        currentTime: 10.35,
        doubleClickInterval: 0.5
    )
    #expect(c2 == 2)

    let cReset = PointerMath.nextClickState(
        previousCount: c2,
        previousLocation: CGPoint(x: 102, y: 201),
        previousTime: 10.35,
        currentLocation: CGPoint(x: 150, y: 201),
        currentTime: 10.45,
        doubleClickInterval: 0.5
    )
    #expect(cReset == 1)
}

@Test func unicodeCommitSplitsIntoValidUtf16Chunks() {
    let text = "你好openuu远程桌面"
    let chunks = PointerMath.utf16Chunks(from: text, maxUnitsPerChunk: 5)
    let flattened = chunks.flatMap { $0 }
    #expect(String(utf16CodeUnits: flattened, count: flattened.count) == text)
    #expect(chunks.allSatisfy { $0.count <= 5 })
}

@Test func clampedWheelDeltaBoundsExtremeAndNonFiniteInputs() {
    #expect(PointerMath.clampedWheelDelta(1e30) == 10_000)
    #expect(PointerMath.clampedWheelDelta(-1e30) == -10_000)
    #expect(PointerMath.clampedWheelDelta(Double.nan) == 0)
    #expect(PointerMath.clampedWheelDelta(Double.infinity) == 0)
    #expect(PointerMath.clampedWheelDelta(3.6) == 4)
}

@Test func aSlowWheelNotchStillScrolls() {
    #expect(PointerMath.wheelLines(0.1) == 1)
    #expect(PointerMath.wheelLines(-0.1) == -1)
    #expect(PointerMath.wheelLines(0) == 0)
    #expect(PointerMath.wheelLines(2.4) == 2)
    #expect(PointerMath.wheelLines(Double.nan) == 0)
}

/// An injector that collects its events. Nothing is posted to the system.
@MainActor private final class Recorder {
    var events: [CGEvent] = []
    var plainLayout = true
    lazy var injector = InputInjector(emit: { [unowned self] in events.append($0) },
                                      plainLayout: { [unowned self] in plainLayout })

    func take() -> [CGEvent] {
        defer { events = [] }
        return events
    }
}

private let modifierMask: CGEventFlags = [.maskShift, .maskControl, .maskAlternate, .maskCommand]

private func typed(_ event: CGEvent) -> String {
    var length = 0
    var units = [UniChar](repeating: 0, count: 64)
    event.keyboardGetUnicodeString(maxStringLength: units.count, actualStringLength: &length, unicodeString: &units)
    return String(utf16CodeUnits: units, count: length)
}

@MainActor
@Test func typedTextRidesOnSpaceWithNoModifiers() {
    let recorder = Recorder()
    recorder.injector.key(keyCode: 0x37, modifiers: CGEventFlags.maskCommand.rawValue, down: true)
    _ = recorder.take()
    let text = "openuu 远程桌面👋 a long commit that needs several events"
    recorder.injector.commitUnicodeText(text)
    let events = recorder.take()
    #expect(events.count > 2)
    #expect(events.allSatisfy { $0.getIntegerValueField(.keyboardEventKeycode) == 0x31 && $0.flags == [] })
    for type in [CGEventType.keyDown, .keyUp] {
        #expect(events.filter { $0.type == type }.map(typed).joined() == text)
    }
}

private func codes(_ events: [CGEvent]) -> [Int64] {
    events.map { $0.getIntegerValueField(.keyboardEventKeycode) }
}

@MainActor
@Test func aTypingKeyStaysThatKeyOnAPlainLayout() {
    let recorder = Recorder()
    let shift = CGEventFlags.maskShift.rawValue
    // A German controller's Z, on the key a US layout calls Y.
    recorder.injector.key(keyCode: 0x10, modifiers: shift, down: true, text: "Z")
    recorder.injector.key(keyCode: 0x10, modifiers: shift, down: false)
    let events = recorder.take()
    #expect(codes(events) == [0x10, 0x10])
    #expect(events.map(\.type) == [.keyDown, .keyUp])
    #expect(events.first.map(typed) == "Z")
    #expect(events.allSatisfy { $0.flags.contains(.maskShift) })
}

@MainActor
@Test func anInputMethodGetsOnlyTheTextOfATypingKey() {
    let recorder = Recorder()
    recorder.plainLayout = false
    let injector = recorder.injector
    injector.key(keyCode: 0x2D, modifiers: 0, down: true, text: "n")
    injector.key(keyCode: 0x2D, modifiers: 0, down: true, text: "n") // Held: it repeats.
    injector.key(keyCode: 0x2D, modifiers: 0, down: false)
    let events = recorder.take()
    #expect(codes(events) == [0x31, 0x31, 0x31, 0x31])
    #expect(events.map(typed) == ["n", "n", "n", "n"])
    injector.releaseAll()
    #expect(recorder.take().isEmpty)

    // A key without text is no typing, or comes from an older controller: it goes as it is.
    injector.key(keyCode: 0x2D, modifiers: 0, down: true)
    injector.key(keyCode: 0x2D, modifiers: 0, down: false)
    #expect(codes(recorder.take()) == [0x2D, 0x2D])
}

@MainActor
@Test func aHeldKeyIsReleasedAlthoughAnInputMethodTookOver() {
    let recorder = Recorder()
    recorder.injector.key(keyCode: 0x0D, modifiers: 0, down: true, text: "w")
    recorder.plainLayout = false
    recorder.injector.key(keyCode: 0x0D, modifiers: 0, down: true, text: "w")
    _ = recorder.take()
    recorder.injector.key(keyCode: 0x0D, modifiers: 0, down: false)
    let released = recorder.take()
    #expect(codes(released) == [0x0D])
    #expect(released.map(\.type) == [.keyUp])
}

@MainActor
@Test func pointerEventsCarryTheModifiersTheControllerHolds() {
    let recorder = Recorder()
    let injector = recorder.injector
    let start = CGPoint(x: 10, y: 10), end = CGPoint(x: 90, y: 40)
    injector.key(keyCode: 0x38, modifiers: CGEventFlags.maskShift.rawValue, down: true)
    injector.key(keyCode: 0x3A, modifiers: CGEventFlags([.maskShift, .maskAlternate]).rawValue, down: true)
    _ = recorder.take()
    injector.mouseButton(.left, down: true, at: start)
    injector.move(to: end)
    injector.scroll(dx: 0, dy: 5, precise: true)
    #expect(recorder.take().map { $0.flags.intersection(modifierMask) }
        == Array(repeating: [.maskShift, .maskAlternate], count: 3))

    injector.releaseAll()
    let released = recorder.take()
    #expect(released.first?.type == .leftMouseUp)
    #expect(released.first?.flags.intersection(modifierMask) == [.maskShift, .maskAlternate])
    #expect(released.dropFirst().count == 2)
    #expect(released.dropFirst().allSatisfy { $0.flags.intersection(modifierMask) == [] })

    injector.mouseButton(.middle, down: true, at: end)
    #expect(recorder.take().first?.flags.intersection(modifierMask) == [])
}

@MainActor
@Test func theControllersClickCountBeatsArrivalTimes() {
    let recorder = Recorder()
    let point = CGPoint(x: 10, y: 10)
    func click(_ clicks: Int64?) -> [Int64] {
        recorder.injector.mouseButton(.left, down: true, at: point, clicks: clicks)
        recorder.injector.mouseButton(.left, down: false, at: point, clicks: nil)
        return recorder.take().map { $0.getIntegerValueField(.mouseEventClickState) }
    }
    #expect(click(1) == [1, 1])
    #expect(click(1) == [1, 1], "two single clicks stay single however close they arrive")
    #expect(click(2) == [2, 2])
    #expect(click(nil) == [3, 3], "a controller that sends no count is counted here")
}

@MainActor
@Test func slowScrollingIsNotRoundedAway() {
    let recorder = Recorder()
    for _ in 0..<10 {
        recorder.injector.scroll(dx: -0.3, dy: 0.3, precise: true)
    }
    let events = recorder.take()
    #expect(events.map { $0.getIntegerValueField(.scrollWheelEventPointDeltaAxis1) }.reduce(0, +) == 3)
    #expect(events.map { $0.getIntegerValueField(.scrollWheelEventPointDeltaAxis2) }.reduce(0, +) == -3)

    // A wheel notch still moves a whole line at once.
    recorder.injector.scroll(dx: 0, dy: -0.1, precise: false)
    #expect(recorder.take().map { $0.getIntegerValueField(.scrollWheelEventDeltaAxis1) } == [-1])
}

@MainActor
@Test func permissionRequestRebuildsTheEntryOnlyWithoutAccess() {
    for granted in [true, false, nil] {
        var steps: [String] = []
        PermissionRequest.list(
            quitHelper: { steps.append("quit helper") },
            granted: { steps.append("check"); return granted },
            forgetEntry: { steps.append("forget") },
            ask: { steps.append("ask") },
            waitForEntry: { steps.append("wait") }
        )
        // The check starts a new helper. Quitting that one again would make macOS delay the next by seconds.
        #expect(steps == ["quit helper", "check"] + (granted == false ? ["forget", "ask", "wait", "quit helper"] : []))
    }
}
