import AppKit
import ApplicationServices
import CoreGraphics
import Foundation
import RSDeskBridgeCore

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
            let onVirtual = virtualBounds.map { $0.contains(CGPoint(x: bounds.midX, y: bounds.midY)) } ?? false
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
        guard let axWindow = findAXWindow(pid: pid, targetWindowID: windowID) else { return false }
        let bounds = CGDisplayBounds(displayID)
        let menuBarHeight: CGFloat = 24
        let targetOrigin = CGPoint(x: bounds.minX, y: bounds.minY + menuBarHeight)
        let targetSize = CGSize(width: bounds.width, height: max(200, bounds.height - menuBarHeight - bottomSafeInset))

        let okPos = setPosition(axWindow, origin: targetOrigin)
        let okSize = setSize(axWindow, size: targetSize)
        _ = setPosition(axWindow, origin: targetOrigin)
        guard okPos || okSize else { return false }

        if let app = NSRunningApplication(processIdentifier: pid) {
            app.activate(options: [.activateAllWindows])
        }
        AXUIElementPerformAction(axWindow, kAXRaiseAction as CFString)

        if fontSteps != 0 {
            sendFontDelta(pid: pid, windowID: windowID, steps: fontSteps)
        }
        return true
    }

    public func sendFontDelta(pid: Int32, windowID: UInt32? = nil, steps: Int) {
        let codes = FontShortcutPlanner.keyCodes(forDelta: steps)
        guard !codes.isEmpty else { return }
        if let app = NSRunningApplication(processIdentifier: pid) {
            app.activate(options: [])
        }
        if let wid = windowID, let target = findAXWindow(pid: pid, targetWindowID: wid) {
            AXUIElementPerformAction(target, kAXRaiseAction as CFString)
        }
        for code in codes {
            if let down = CGEvent(keyboardEventSource: nil, virtualKey: code, keyDown: true) {
                down.flags = .maskCommand
                down.postToPid(pid)
            }
            if let up = CGEvent(keyboardEventSource: nil, virtualKey: code, keyDown: false) {
                up.flags = .maskCommand
                up.postToPid(pid)
            }
        }
    }

    public func restoreWindow(_ spec: WindowRestoreSpec) -> Bool {
        guard let axWindow = findAXWindow(pid: spec.pid, targetWindowID: spec.windowID) else {
            return false
        }
        let origin = CGPoint(x: spec.origX, y: spec.origY)
        let size = CGSize(width: spec.origW, height: spec.origH)
        let okPos = setPosition(axWindow, origin: origin)
        let okSize = setSize(axWindow, size: size)
        if spec.wasFullscreen {
            let value: CFTypeRef = kCFBooleanTrue
            AXUIElementSetAttributeValue(axWindow, "AXFullScreen" as CFString, value)
        }
        if spec.wasMinimized {
            let value: CFTypeRef = kCFBooleanTrue
            AXUIElementSetAttributeValue(axWindow, kAXMinimizedAttribute as CFString, value)
        }
        return okPos && okSize
    }

    private func findAXWindow(pid: Int32, targetWindowID: UInt32) -> AXUIElement? {
        let appElem = AXUIElementCreateApplication(pid)
        var windowsRef: CFTypeRef?
        guard AXUIElementCopyAttributeValue(appElem, kAXWindowsAttribute as CFString, &windowsRef) == .success,
              let windows = windowsRef as? [AXUIElement]
        else { return nil }

        // Private _AXUIElementGetWindow symbol is standard macOS AX->CGWindowID lookup.
        for win in windows {
            if let wid = cgWindowID(for: win), wid == targetWindowID {
                return win
            }
        }
        return nil
    }

    private func boolAttr(_ element: AXUIElement, attribute: String) -> Bool {
        var val: CFTypeRef?
        guard AXUIElementCopyAttributeValue(element, attribute as CFString, &val) == .success,
              let num = val as? NSNumber else {
            return false
        }
        return num.boolValue
    }

    private func cgWindowID(for element: AXUIElement) -> CGWindowID? {
        typealias Fn = @convention(c) (AXUIElement, UnsafeMutablePointer<CGWindowID>) -> AXError
        guard let handle = dlopen("/System/Library/Frameworks/ApplicationServices.framework/ApplicationServices", RTLD_LAZY),
              let sym = dlsym(handle, "_AXUIElementGetWindow")
        else { return nil }
        let fn = unsafeBitCast(sym, to: Fn.self)
        var wid: CGWindowID = 0
        return fn(element, &wid) == .success ? wid : nil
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
