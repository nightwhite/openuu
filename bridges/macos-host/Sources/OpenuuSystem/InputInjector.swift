import AppKit
import CoreGraphics
import Foundation
import OpenuuBridgeCore

@MainActor
public final class InputInjector {
    private var pressedButtons: Set<BridgeMouseButton> = []
    private var pressedKeys: Set<UInt16> = []
    private var lastPoint: CGPoint = .zero
    private var lastClickTime: TimeInterval?
    private var lastClickLocation: CGPoint?
    private var lastClickButton: BridgeMouseButton?
    private var clickState: Int64 = 1
    private var scrollRemainder = CGSize.zero
    private let emit: (CGEvent) -> Void

    public init(emit: @escaping (CGEvent) -> Void = { $0.post(tap: .cghidEventTap) }) {
        self.emit = emit
    }

    /// The modifiers the controller holds. Stamped on pointer events, which are made before the window
    /// server has taken in the key events that pressed them.
    private var modifierFlags: CGEventFlags {
        pressedKeys.reduce(into: []) { flags, code in
            switch code {
            case 0x38, 0x3C: flags.insert(.maskShift)
            case 0x3B, 0x3E: flags.insert(.maskControl)
            case 0x3A, 0x3D: flags.insert(.maskAlternate)
            case 0x37, 0x36: flags.insert(.maskCommand)
            default: break
            }
        }
    }

    public func move(to point: CGPoint) {
        lastPoint = point
        let active: BridgeMouseButton? = if pressedButtons.contains(.left) {
            .left
        } else if pressedButtons.contains(.right) {
            .right
        } else if pressedButtons.contains(.middle) {
            .middle
        } else {
            nil
        }
        let evType = PointerMath.eventTypeForMove(activeButton: active)
        let cgBtn: CGMouseButton = switch active {
        case .right: .right
        case .middle: .center
        default: .left
        }
        if let ev = CGEvent(mouseEventSource: nil, mouseType: evType, mouseCursorPosition: point, mouseButton: cgBtn) {
            ev.flags = modifierFlags
            emit(ev)
        }
    }

    /// `clicks` is the controller's own count. Older controllers send none, and arrival times decide.
    public func mouseButton(_ button: BridgeMouseButton, down: Bool, at point: CGPoint, clicks: Int64? = nil) {
        lastPoint = point
        let cgBtn: CGMouseButton = switch button {
        case .left: .left
        case .right: .right
        case .middle: .center
        }
        let evType: CGEventType
        if down {
            pressedButtons.insert(button)
            let now = ProcessInfo.processInfo.systemUptime
            let prevCount = (lastClickButton == button) ? clickState : 0
            clickState = PointerMath.nextClickState(
                previousCount: prevCount,
                previousLocation: lastClickButton == button ? lastClickLocation : nil,
                previousTime: lastClickButton == button ? lastClickTime : nil,
                currentLocation: point,
                currentTime: now,
                doubleClickInterval: NSEvent.doubleClickInterval
            )
            lastClickTime = now
            lastClickLocation = point
            lastClickButton = button
            evType = switch button {
            case .left: .leftMouseDown
            case .right: .rightMouseDown
            case .middle: .otherMouseDown
            }
        } else {
            pressedButtons.remove(button)
            evType = switch button {
            case .left: .leftMouseUp
            case .right: .rightMouseUp
            case .middle: .otherMouseUp
            }
        }
        if let clicks { clickState = clicks }
        if let ev = CGEvent(mouseEventSource: nil, mouseType: evType, mouseCursorPosition: point, mouseButton: cgBtn) {
            ev.setIntegerValueField(.mouseEventClickState, value: clickState)
            ev.flags = modifierFlags
            emit(ev)
        }
    }

    public func scroll(dx: Double, dy: Double, precise: Bool) {
        // Fractions of a pixel are carried over, or slow scrolling rounds away to nothing.
        func pixels(_ delta: Double, _ remainder: inout CGFloat) -> Int32 {
            let total = delta.isFinite ? delta + remainder : remainder
            remainder = total - total.rounded()
            return PointerMath.clampedWheelDelta(total)
        }
        let units: CGScrollEventUnit = precise ? .pixel : .line
        if let ev = CGEvent(
            scrollWheelEvent2Source: nil,
            units: units,
            wheelCount: 2,
            wheel1: precise ? pixels(dy, &scrollRemainder.height) : PointerMath.wheelLines(dy),
            wheel2: precise ? pixels(dx, &scrollRemainder.width) : PointerMath.wheelLines(dx),
            wheel3: 0
        ) {
            ev.flags = modifierFlags
            emit(ev)
        }
    }

    public func key(keyCode: UInt16, modifiers: UInt64, down: Bool) {
        if down {
            pressedKeys.insert(keyCode)
        } else {
            pressedKeys.remove(keyCode)
        }
        if let ev = CGEvent(keyboardEventSource: nil, virtualKey: keyCode, keyDown: down) {
            ev.flags = CGEventFlags(rawValue: modifiers)
            emit(ev)
        }
    }

    public func commitUnicodeText(_ text: String) {
        for chunk in PointerMath.utf16Chunks(from: text) {
            for down in [true, false] {
                if let event = Self.textEvent(chunk, down: down) { emit(event) }
            }
        }
    }

    /// A key event that types `chunk`. No modifier applies to it, and it rides on Space: an app that reads
    /// the key instead of the text sees a space, and some input methods drop events on key code 0.
    private static func textEvent(_ chunk: [UniChar], down: Bool) -> CGEvent? {
        let event = CGEvent(keyboardEventSource: nil, virtualKey: 0x31, keyDown: down)
        event?.flags = []
        var chunk = chunk
        event?.keyboardSetUnicodeString(stringLength: chunk.count, unicodeString: &chunk)
        return event
    }

    /// The pair path never uses the desktop button/key state or a global event tap.
    func sendPairAction(_ action: PairAction, to target: PairWindowSpec, in workspace: CGRect,
                        ax: AXWindowManager, isActive: () -> Bool) async throws {
        guard CGPreflightPostEventAccess(), !SecurityAndPermissions.isScreenLocked() else {
            throw WindowPairError.inactiveTarget
        }
        var bounds = try ax.validatePairWindow(target, in: workspace)
        if case .tap = action {
            try await ax.raiseForTap(target)
            bounds = try ax.pairBounds(target, in: workspace)
        }

        func verify(_ point: CGPoint?) throws {
            try ax.requirePairFocus(target, hitAt: point)
            guard isActive() else { throw WindowPairError.inactiveTarget }
        }

        func post(_ down: CGEvent?, _ up: CGEvent?, at point: CGPoint? = nil) throws {
            guard let down, let up else { throw WindowPairError.eventCreationFailed }
            if point != nil {
                for event in [down, up] {
                    event.setIntegerValueField(.mouseEventClickState, value: 1)
                    event.setIntegerValueField(.mouseEventWindowUnderMousePointer, value: Int64(target.windowID))
                    event.setIntegerValueField(.mouseEventWindowUnderMousePointerThatCanHandleThisEvent, value: Int64(target.windowID))
                }
            }
            try verify(point)
            down.postToPid(target.pid)
            up.postToPid(target.pid)
        }

        switch action {
        case let .tap(x, y, button):
            let point = try WindowPair.point(x: x, y: y, in: bounds)
            let mouse: CGMouseButton = button == .right ? .right : .left
            try post(CGEvent(mouseEventSource: nil, mouseType: mouse == .right ? .rightMouseDown : .leftMouseDown,
                             mouseCursorPosition: point, mouseButton: mouse),
                     CGEvent(mouseEventSource: nil, mouseType: mouse == .right ? .rightMouseUp : .leftMouseUp,
                             mouseCursorPosition: point, mouseButton: mouse), at: point)
        case let .key(code, modifiers):
            let down = CGEvent(keyboardEventSource: nil, virtualKey: code, keyDown: true)
            let up = CGEvent(keyboardEventSource: nil, virtualKey: code, keyDown: false)
            down?.flags = CGEventFlags(rawValue: modifiers)
            up?.flags = CGEventFlags(rawValue: modifiers)
            try post(down, up)
        case let .text(text):
            // iPad commits its own IME composition. Recheck focus for *every* chunk,
            // even if the newly focused window belongs to the same process.
            for chunk in PointerMath.utf16Chunks(from: text) {
                try post(Self.textEvent(chunk, down: true), Self.textEvent(chunk, down: false))
            }
        case let .scroll(dx, dy):
            let point = CGPoint(x: bounds.midX, y: bounds.midY)
            guard let event = CGEvent(scrollWheelEvent2Source: nil, units: .pixel, wheelCount: 2,
                                      wheel1: PointerMath.clampedWheelDelta(dy),
                                      wheel2: PointerMath.clampedWheelDelta(dx), wheel3: 0)
            else { throw WindowPairError.eventCreationFailed }
            event.location = point
            try verify(point)
            event.postToPid(target.pid)
        }
    }

    public func releaseAll() {
        for btn in pressedButtons {
            let cgBtn: CGMouseButton = switch btn {
            case .left: .left
            case .right: .right
            case .middle: .center
            }
            let evType: CGEventType = switch btn {
            case .left: .leftMouseUp
            case .right: .rightMouseUp
            case .middle: .otherMouseUp
            }
            if let ev = CGEvent(mouseEventSource: nil, mouseType: evType, mouseCursorPosition: lastPoint,
                                mouseButton: cgBtn) {
                ev.flags = modifierFlags
                emit(ev)
            }
        }
        pressedButtons.removeAll()

        for code in pressedKeys {
            if let ev = CGEvent(keyboardEventSource: nil, virtualKey: code, keyDown: false) {
                ev.flags = []
                emit(ev)
            }
        }
        pressedKeys.removeAll()
    }

    /// Releases standard mouse buttons and modifier keys unconditionally after an abrupt daemon crash.
    public func releaseAllModifiersAndMouseAtStartup() {
        let pos = CGEvent(source: nil)?.location ?? lastPoint
        let buttons: [(CGEventType, CGMouseButton)] = [
            (.leftMouseUp, .left),
            (.rightMouseUp, .right),
            (.otherMouseUp, .center),
        ]
        for (evType, cgBtn) in buttons {
            if let ev = CGEvent(mouseEventSource: nil, mouseType: evType, mouseCursorPosition: pos, mouseButton: cgBtn) {
                emit(ev)
            }
        }
        let modifierKeyCodes: [UInt16] = [0x37, 0x36, 0x38, 0x3C, 0x3B, 0x3E, 0x3A, 0x3D]
        for code in modifierKeyCodes {
            if let ev = CGEvent(keyboardEventSource: nil, virtualKey: code, keyDown: false) {
                ev.flags = []
                emit(ev)
            }
        }
        pressedButtons.removeAll()
        pressedKeys.removeAll()
    }
}
