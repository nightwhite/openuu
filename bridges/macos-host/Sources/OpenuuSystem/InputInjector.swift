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
        let whole = precise ? PointerMath.clampedWheelDelta : PointerMath.wheelLines
        let ev = CGEvent(
            scrollWheelEvent2Source: nil,
            units: units,
            wheelCount: 2,
            wheel1: whole(dy),
            wheel2: whole(dx),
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
            for var chunk in PointerMath.utf16Chunks(from: text) {
                let down = CGEvent(keyboardEventSource: nil, virtualKey: 0, keyDown: true)
                let up = CGEvent(keyboardEventSource: nil, virtualKey: 0, keyDown: false)
                down?.flags = []
                up?.flags = []
                down?.keyboardSetUnicodeString(stringLength: chunk.count, unicodeString: &chunk)
                up?.keyboardSetUnicodeString(stringLength: chunk.count, unicodeString: &chunk)
                try post(down, up)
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
