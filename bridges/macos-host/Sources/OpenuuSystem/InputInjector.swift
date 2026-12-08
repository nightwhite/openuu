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

    public init() {}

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
        CGEvent(mouseEventSource: nil, mouseType: evType, mouseCursorPosition: point, mouseButton: cgBtn)?
            .post(tap: .cghidEventTap)
    }

    public func mouseButton(_ button: BridgeMouseButton, down: Bool, at point: CGPoint) {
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
        if let ev = CGEvent(mouseEventSource: nil, mouseType: evType, mouseCursorPosition: point, mouseButton: cgBtn) {
            ev.setIntegerValueField(.mouseEventClickState, value: clickState)
            ev.post(tap: .cghidEventTap)
        }
    }

    public func scroll(dx: Double, dy: Double, precise: Bool) {
        let units: CGScrollEventUnit = precise ? .pixel : .line
        let ev = CGEvent(
            scrollWheelEvent2Source: nil,
            units: units,
            wheelCount: 2,
            wheel1: PointerMath.clampedWheelDelta(dy),
            wheel2: PointerMath.clampedWheelDelta(dx),
            wheel3: 0
        )
        ev?.post(tap: .cghidEventTap)
    }

    public func key(keyCode: UInt16, modifiers: UInt64, down: Bool) {
        if down {
            pressedKeys.insert(keyCode)
        } else {
            pressedKeys.remove(keyCode)
        }
        if let ev = CGEvent(keyboardEventSource: nil, virtualKey: keyCode, keyDown: down) {
            ev.flags = CGEventFlags(rawValue: modifiers)
            ev.post(tap: .cghidEventTap)
        }
    }

    public func commitUnicodeText(_ text: String) {
        for chunk in PointerMath.utf16Chunks(from: text) {
            var mutable = chunk
            if let down = CGEvent(keyboardEventSource: nil, virtualKey: 0, keyDown: true) {
                down.keyboardSetUnicodeString(stringLength: mutable.count, unicodeString: &mutable)
                down.post(tap: .cghidEventTap)
            }
            if let up = CGEvent(keyboardEventSource: nil, virtualKey: 0, keyDown: false) {
                up.keyboardSetUnicodeString(stringLength: mutable.count, unicodeString: &mutable)
                up.post(tap: .cghidEventTap)
            }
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
            CGEvent(mouseEventSource: nil, mouseType: evType, mouseCursorPosition: lastPoint, mouseButton: cgBtn)?
                .post(tap: .cghidEventTap)
        }
        pressedButtons.removeAll()

        for code in pressedKeys {
            CGEvent(keyboardEventSource: nil, virtualKey: code, keyDown: false)?
                .post(tap: .cghidEventTap)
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
            CGEvent(mouseEventSource: nil, mouseType: evType, mouseCursorPosition: pos, mouseButton: cgBtn)?
                .post(tap: .cghidEventTap)
        }
        let modifierKeyCodes: [UInt16] = [0x37, 0x36, 0x38, 0x3C, 0x3B, 0x3E, 0x3A, 0x3D]
        for code in modifierKeyCodes {
            if let ev = CGEvent(keyboardEventSource: nil, virtualKey: code, keyDown: false) {
                ev.flags = []
                ev.post(tap: .cghidEventTap)
            }
        }
        pressedButtons.removeAll()
        pressedKeys.removeAll()
    }
}
