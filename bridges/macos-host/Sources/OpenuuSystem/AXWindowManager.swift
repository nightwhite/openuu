import AppKit
import ApplicationServices
import CoreGraphics
import Foundation
import OpenuuBridgeCore

public struct WindowInfo: Codable, Equatable, Sendable {
    public let windowID: UInt32
    public let pid: Int32
    public let appName: String
    public let title: String
    public let x: Double
    public let y: Double
    public let width: Double
    public let height: Double
    public let wasFullscreen: Bool
    public let wasMinimized: Bool
    public let isOnVirtualDisplay: Bool
}

public struct WindowRestoreSpec: Codable, Equatable, Sendable {
    public let pid: Int32
    public let windowID: UInt32
    public let origX: Double
    public let origY: Double
    public let origW: Double
    public let origH: Double
    public let wasFullscreen: Bool
    public let wasMinimized: Bool
}

@MainActor
public final class AXWindowManager {
    public init() {}

    /// Whether a window counts as being on the virtual display.
    ///
    /// The window's **centre** decides. A window that cannot be made to fit
    /// (a fixed-size window larger than the display, or an app that refuses
    /// the accessibility resize) overhangs the display edge, so requiring the
    /// whole window to lie inside would report it as *not* on the display —
    /// and the controller gates its window-switch confirmation on this flag,
    /// so such a window would never confirm even though the switch
    /// succeeded. A couple of points of slack absorb the rounding between
    /// the display bounds and the window bounds.
    nonisolated static func isOnVirtualDisplay(
        windowBounds: CGRect,
        virtualBounds: CGRect?
    ) -> Bool {
        guard let virtualBounds else { return false }
        let tolerance = virtualBounds.insetBy(dx: -2, dy: -2)
        return tolerance.contains(CGPoint(x: windowBounds.midX, y: windowBounds.midY))
    }

    public func listWindows(virtualDisplayID: CGDirectDisplayID?) -> [WindowInfo] {
        let virtualBounds = virtualDisplayID.map { CGDisplayBounds($0) }
        guard let list = CGWindowListCopyWindowInfo([.optionOnScreenOnly, .excludeDesktopElements], kCGNullWindowID)
            as? [[String: Any]]
        else {
            return []
        }

        let ownPID = ProcessInfo.processInfo.processIdentifier
        var result: [WindowInfo] = []
        for entry in list {
            guard let layer = entry[kCGWindowLayer as String] as? Int, layer == 0,
                  let wid = entry[kCGWindowNumber as String] as? UInt32,
                  let pid = entry[kCGWindowOwnerPID as String] as? Int32,
                  pid != ownPID,
                  let boundsDict = entry[kCGWindowBounds as String] as? NSDictionary,
                  let bounds = CGRect(dictionaryRepresentation: boundsDict),
                  bounds.width >= 80, bounds.height >= 80
            else { continue }

            let owner = (entry[kCGWindowOwnerName as String] as? String) ?? "App"
            let title = (entry[kCGWindowName as String] as? String) ?? ""
            let onVirtual = AXWindowManager.isOnVirtualDisplay(
                windowBounds: bounds,
                virtualBounds: virtualBounds
            )
            let axWin = findAXWindow(pid: pid, targetWindowID: wid)
            let isFs = axWin.flatMap { boolAttr($0, attribute: "AXFullScreen") } ?? false
            let isMin = axWin.flatMap { boolAttr($0, attribute: kAXMinimizedAttribute as String) } ?? false
            result.append(
                WindowInfo(
                    windowID: wid,
                    pid: pid,
                    appName: owner,
                    title: title,
                    x: Double(bounds.origin.x),
                    y: Double(bounds.origin.y),
                    width: Double(bounds.width),
                    height: Double(bounds.height),
                    wasFullscreen: isFs,
                    wasMinimized: isMin,
                    isOnVirtualDisplay: onVirtual
                )
            )
        }
        return result
    }

    public func moveAndFillWindow(
        pid: Int32,
        windowID: UInt32,
        displayID: CGDirectDisplayID,
        bottomSafeInset: CGFloat,
        fontSteps: Int
    ) -> Bool {
        guard let axWindow = findAXWindow(pid: pid, targetWindowID: windowID, diagnostics: true) else {
            NSLog("openuu: target accessibility window unavailable")
            return false
        }
        let bounds = CGDisplayBounds(displayID)
        let menuBarHeight: CGFloat = 24
        let targetOrigin = CGPoint(x: bounds.minX, y: bounds.minY + menuBarHeight)
        let targetSize = CGSize(width: bounds.width, height: max(200, bounds.height - menuBarHeight - bottomSafeInset))

        let okPos = setPosition(axWindow, origin: targetOrigin)
        let okSize = setSize(axWindow, size: targetSize)
        _ = setPosition(axWindow, origin: targetOrigin)
        guard okPos || okSize else {
            NSLog("openuu: target window rejected position and size changes")
            return false
        }

        if let app = NSRunningApplication(processIdentifier: pid) {
            app.activate(options: [.activateAllWindows])
        }
        AXUIElementPerformAction(axWindow, kAXRaiseAction as CFString)

        return fontSteps == 0 || sendFontDelta(pid: pid, windowID: windowID, steps: fontSteps)
    }

    @discardableResult
    public func sendFontDelta(pid: Int32, windowID: UInt32? = nil, steps: Int) -> Bool {
        let codes = FontShortcutPlanner.keyCodes(forDelta: steps)
        guard !codes.isEmpty else { return true }
        guard let app = NSRunningApplication(processIdentifier: pid),
              let wid = windowID,
              let target = findAXWindow(pid: pid, targetWindowID: wid)
        else { return false }
        app.activate(options: [])
        guard AXUIElementPerformAction(target, kAXRaiseAction as CFString) == .success else { return false }
        var events: [(CGEvent, CGEvent)] = []
        for code in codes {
            guard let down = CGEvent(keyboardEventSource: nil, virtualKey: code, keyDown: true),
                  let up = CGEvent(keyboardEventSource: nil, virtualKey: code, keyDown: false)
            else { return false }
            down.flags = .maskCommand
            up.flags = .maskCommand
            events.append((down, up))
        }
        for (down, up) in events {
            down.postToPid(pid)
            up.postToPid(pid)
        }
        return true
    }

    public func restoreWindow(_ spec: WindowRestoreSpec) -> Bool {
        guard let axWindow = findAXWindow(pid: spec.pid, targetWindowID: spec.windowID) else {
            return false
        }
        let origin = CGPoint(x: spec.origX, y: spec.origY)
        let size = CGSize(width: spec.origW, height: spec.origH)
        _ = setPosition(axWindow, origin: origin)
        let okSize = setSize(axWindow, size: size)
        let okPos = setPosition(axWindow, origin: origin)
        var okState = true
        if spec.wasFullscreen {
            let value: CFTypeRef = kCFBooleanTrue
            okState = AXUIElementSetAttributeValue(axWindow, "AXFullScreen" as CFString, value) == .success
        }
        if spec.wasMinimized {
            let value: CFTypeRef = kCFBooleanTrue
            okState = (AXUIElementSetAttributeValue(axWindow, kAXMinimizedAttribute as CFString, value) == .success) && okState
        }
        return okPos && okSize && okState
    }

    // Pair mode requires a positive AX response. The desktop listing's best-effort
    // defaults cannot distinguish a minimized window from an inaccessible one.
    private func pairWindow(_ spec: PairWindowSpec) throws -> AXUIElement {
        guard let window = findAXWindow(pid: spec.pid, targetWindowID: spec.windowID),
              boolAttr(window, attribute: kAXMinimizedAttribute as String) == false,
              boolAttr(window, attribute: "AXFullScreen") != true
        else { throw WindowPairError.windowUnavailable(spec.windowID) }
        return window
    }

    func pairBounds(_ spec: PairWindowSpec, in workspace: CGRect? = nil) throws -> CGRect {
        guard let info = CGWindowListCopyWindowInfo(.optionIncludingWindow, spec.windowID) as? [[String: Any]],
              let entry = info.first,
              spec.matches(pid: entry[kCGWindowOwnerPID as String] as? Int32,
                           windowID: entry[kCGWindowNumber as String] as? UInt32),
              entry[kCGWindowLayer as String] as? Int == 0,
              entry[kCGWindowIsOnscreen as String] as? Bool == true,
              let dict = entry[kCGWindowBounds as String] as? NSDictionary,
              let bounds = CGRect(dictionaryRepresentation: dict), !bounds.isEmpty, !bounds.isInfinite
        else { throw WindowPairError.windowUnavailable(spec.windowID) }
        if let workspace, !workspace.contains(bounds) {
            throw WindowPairError.windowOutsideWorkspace(spec.windowID)
        }
        return bounds
    }

    func positionPair(_ pair: WindowPair, in workspace: CGRect) throws {
        // Resolve both identities before mutating either window. Rust owns restoration.
        let elements = try pair.windows.map { spec in
            _ = try pairBounds(spec)
            return try pairWindow(spec)
        }
        for (spec, element) in zip(pair.windows, elements) {
            let frame = spec.placement(in: workspace)
            _ = setPosition(element, origin: frame.origin)
            let resized = setSize(element, size: frame.size)
            _ = setPosition(element, origin: frame.origin)
            let actual = try pairBounds(spec, in: workspace)
            guard resized || actual.size == frame.size else { throw WindowPairError.windowUnavailable(spec.windowID) }
        }
    }

    func validatePairWindow(_ spec: PairWindowSpec, in workspace: CGRect) throws -> CGRect {
        _ = try pairWindow(spec)
        return try pairBounds(spec, in: workspace)
    }

    func raiseForTap(_ spec: PairWindowSpec) async throws {
        let window = try pairWindow(spec)
        guard let app = NSRunningApplication(processIdentifier: spec.pid), app.isActive || app.activate(options: [])
        else { throw WindowPairError.focusMismatch(spec.windowID) }
        AXUIElementSetAttributeValue(window, kAXMainAttribute as CFString, kCFBooleanTrue)
        guard AXUIElementPerformAction(window, kAXRaiseAction as CFString) == .success
        else { throw WindowPairError.focusMismatch(spec.windowID) }
        // Activation is asynchronous. Only a tap may wait for or change focus.
        for _ in 0..<12 {
            if hasPairFocus(spec) { return }
            try await Task.sleep(for: .milliseconds(15))
        }
        throw WindowPairError.focusMismatch(spec.windowID)
    }

    private func elementAttr(_ element: AXUIElement, _ attribute: String) -> AXUIElement? {
        var value: CFTypeRef?
        guard AXUIElementCopyAttributeValue(element, attribute as CFString, &value) == .success,
              let value, CFGetTypeID(value) == AXUIElementGetTypeID() else { return nil }
        return (value as! AXUIElement)
    }

    private func hasPairFocus(_ spec: PairWindowSpec) -> Bool {
        var pid: pid_t = 0
        guard let app = elementAttr(AXUIElementCreateSystemWide(), kAXFocusedApplicationAttribute as String),
              AXUIElementGetPid(app, &pid) == .success, pid == spec.pid,
              let window = elementAttr(app, kAXFocusedWindowAttribute as String),
              boolAttr(window, attribute: kAXMinimizedAttribute as String) == false
        else { return false }
        return spec.matches(pid: pid, windowID: cgWindowID(for: window))
    }

    private func belongsTo(_ spec: PairWindowSpec, element: AXUIElement) -> Bool {
        var pid: pid_t = 0
        guard AXUIElementGetPid(element, &pid) == .success, pid == spec.pid else { return false }
        // A modal sheet may report the selected parent as AXWindow even though
        // its own contents are excluded from desktopIndependentWindow capture.
        if let top = elementAttr(element, kAXTopLevelUIElementAttribute as String),
           cgWindowID(for: top) != spec.windowID { return false }
        let window = elementAttr(element, kAXWindowAttribute as String) ?? element
        return spec.matches(pid: pid, windowID: cgWindowID(for: window))
    }

    func requirePairFocus(_ spec: PairWindowSpec, hitAt point: CGPoint? = nil) throws {
        let system = AXUIElementCreateSystemWide()
        if let point {
            var hit: AXUIElement?
            guard AXUIElementCopyElementAtPosition(system, Float(point.x), Float(point.y), &hit) == .success,
                  let hit, belongsTo(spec, element: hit)
            else { throw WindowPairError.hitMismatch(spec.windowID) }
        } else {
            // A sheet or another window of this PID may own the actual keyboard responder.
            guard let focused = elementAttr(system, kAXFocusedUIElementAttribute as String),
                  belongsTo(spec, element: focused)
            else { throw WindowPairError.focusMismatch(spec.windowID) }
        }
        guard hasPairFocus(spec) else { throw WindowPairError.focusMismatch(spec.windowID) }
    }

    private func findAXWindow(pid: Int32, targetWindowID: UInt32, diagnostics: Bool = false) -> AXUIElement? {
        let appElem = AXUIElementCreateApplication(pid)
        var windowsRef: CFTypeRef?
        let status = AXUIElementCopyAttributeValue(appElem, kAXWindowsAttribute as CFString, &windowsRef)
        guard status == .success, let windows = windowsRef as? [AXUIElement] else {
            if diagnostics { NSLog("openuu: AX window enumeration failed with code \(status.rawValue)") }
            return nil
        }

        // Private _AXUIElementGetWindow symbol is standard macOS AX->CGWindowID lookup.
        var windowIDs: [CGWindowID] = []
        for win in windows {
            if let wid = cgWindowID(for: win) {
                if wid == targetWindowID { return win }
                if diagnostics { windowIDs.append(wid) }
            }
        }
        if diagnostics { NSLog("openuu: AX window \(targetWindowID) not found among \(windowIDs)") }
        return nil
    }

    private func boolAttr(_ element: AXUIElement, attribute: String) -> Bool? {
        var val: CFTypeRef?
        guard AXUIElementCopyAttributeValue(element, attribute as CFString, &val) == .success,
              let num = val as? NSNumber else {
            return nil
        }
        return num.boolValue
    }

    private typealias WindowIDLookup = @convention(c) (AXUIElement, UnsafeMutablePointer<CGWindowID>) -> AXError
    private static let windowIDLookup: WindowIDLookup? = {
        guard let handle = dlopen("/System/Library/Frameworks/ApplicationServices.framework/ApplicationServices", RTLD_LAZY),
              let sym = dlsym(handle, "_AXUIElementGetWindow")
        else { return nil }
        return unsafeBitCast(sym, to: WindowIDLookup.self)
    }()

    private func cgWindowID(for element: AXUIElement) -> CGWindowID? {
        guard let lookup = Self.windowIDLookup else { return nil }
        var wid: CGWindowID = 0
        return lookup(element, &wid) == .success ? wid : nil
    }

    private func setPosition(_ element: AXUIElement, origin: CGPoint) -> Bool {
        var pt = origin
        guard let val = AXValueCreate(.cgPoint, &pt) else { return false }
        return AXUIElementSetAttributeValue(element, kAXPositionAttribute as CFString, val) == .success
    }

    private func setSize(_ element: AXUIElement, size: CGSize) -> Bool {
        var sz = size
        guard let val = AXValueCreate(.cgSize, &sz) else { return false }
        return AXUIElementSetAttributeValue(element, kAXSizeAttribute as CFString, val) == .success
    }
}
