import AppKit
@preconcurrency import CGVirtualDisplayBridge
import CoreGraphics
import Foundation
import OpenuuBridgeCore

public enum VirtualDisplayError: Error {
    case creationFailed
    case neverOnline
    case helperFailed(Int32)
}

public enum DisplayModeNative {
    public static func currentPayload(for displayID: CGDirectDisplayID) -> SavedModePayload? {
        guard let mode = CGDisplayCopyDisplayMode(displayID) else { return nil }
        return SavedModePayload(
            displayID: displayID,
            width: mode.width,
            height: mode.height,
            pixelWidth: mode.pixelWidth,
            pixelHeight: mode.pixelHeight,
            refreshRate: mode.refreshRate,
            ioModeID: mode.ioDisplayModeID,
            permanently: false
        )
    }

    public static func onlineDisplayIDs() -> [CGDirectDisplayID] {
        var count: UInt32 = 0
        guard CGGetOnlineDisplayList(0, nil, &count) == .success, count > 0 else { return [] }
        var ids = Array<CGDirectDisplayID>(repeating: 0, count: Int(count))
        var actual: UInt32 = 0
        guard CGGetOnlineDisplayList(count, &ids, &actual) == .success else { return [] }
        return Array(ids.prefix(Int(actual)))
    }

    public static func apply(_ command: HelperCommand) -> Int32 {
        switch command {
        case let .setMode(displayID, width, height, hiDPI):
            let options = [kCGDisplayShowDuplicateLowResolutionModes: true] as CFDictionary
            let modes = (CGDisplayCopyAllDisplayModes(displayID, options) as? [CGDisplayMode]) ?? []
            guard let target = modes.first(where: { m in
                m.width == width && m.height == height && (!hiDPI || m.pixelWidth == 2 * width)
            }) else {
                let sameSize = modes.filter { $0.width == width && $0.height == height }
                    .map { "\($0.width)x\($0.height)@\($0.pixelWidth)x\($0.pixelHeight)" }
                NSLog("openuu-helper: requested \(width)x\(height) HiDPI=\(hiDPI) unavailable; modes=\(modes.count), sameSize=\(sameSize)")
                return -1
            }
            return completeConfiguration(displayID: displayID, mode: target, scope: .forSession)
        case let .restoreMode(saved):
            let options = [kCGDisplayShowDuplicateLowResolutionModes: true] as CFDictionary
            let modes = (CGDisplayCopyAllDisplayModes(saved.displayID, options) as? [CGDisplayMode]) ?? []
            let matching = modes.filter {
                $0.width == saved.width && $0.height == saved.height && $0.pixelWidth == saved.pixelWidth
            }
            guard let target = matching.first(where: { $0.ioDisplayModeID == saved.ioModeID })
                ?? matching.first(where: { $0.isUsableForDesktopGUI() })
                ?? matching.first
            else {
                return -1
            }
            let scope: CGConfigureOption = saved.permanently ? .permanently : .forSession
            return completeConfiguration(displayID: saved.displayID, mode: target, scope: scope)
        }
    }

    private static func completeConfiguration(
        displayID: CGDirectDisplayID,
        mode: CGDisplayMode,
        scope: CGConfigureOption
    ) -> Int32 {
        var config: CGDisplayConfigRef?
        let begin = CGBeginDisplayConfiguration(&config)
        guard begin == .success else {
            NSLog("openuu-helper: begin display configuration failed: \(begin.rawValue)")
            return begin.rawValue
        }
        let stage = CGConfigureDisplayWithDisplayMode(config, displayID, mode, nil)
        guard stage == .success else {
            NSLog("openuu-helper: stage display mode failed: \(stage.rawValue)")
            CGCancelDisplayConfiguration(config)
            return stage.rawValue
        }
        let done = CGCompleteDisplayConfiguration(config, scope)
        if done != .success {
            NSLog("openuu-helper: complete display configuration failed: \(done.rawValue); target usable=\(mode.isUsableForDesktopGUI()), size=\(mode.width)x\(mode.height)@\(mode.pixelWidth)x\(mode.pixelHeight)")
            CGCancelDisplayConfiguration(config)
            return done.rawValue
        }
        return 0
    }
}

@MainActor
public final class VirtualDisplayManager {
    private var displays: [CGDirectDisplayID: CGVirtualDisplay] = [:]
    private var pendingRetirement: Set<CGDirectDisplayID> = []
    private let helperURL: URL
    private let standbySerials: [UInt32] = [0x5253_0001, 0x5253_0002, 0x5253_0003]

    public init(helperURL: URL) {
        self.helperURL = helperURL
    }

    public func ownsDisplay(_ displayID: CGDirectDisplayID) -> Bool {
        displays[displayID] != nil || pendingRetirement.contains(displayID)
    }

    public func createDisplay(
        name: String,
        modesDescending: [DisplayModeSpec],
        targetWidth: Int,
        targetHeight: Int,
        maxPixelsWide: UInt32,
        maxPixelsHigh: UInt32
    ) async throws -> CGDirectDisplayID {
        var createdAny = false
        for serial in standbySerials {
            guard let displayID = registerDisplay(
                name: name,
                serial: serial,
                modesDescending: modesDescending,
                maxPixelsWide: maxPixelsWide,
                maxPixelsHigh: maxPixelsHigh
            ) else {
                continue
            }
            createdAny = true
            guard await waitOnline(displayID, online: true, timeoutSeconds: 6.0) else {
                _ = await retireDisplay(displayID)
                continue
            }
            try? await Task.sleep(for: .milliseconds(800))
            let modeStatus: Int32
            do {
                modeStatus = try await runHelper(.setMode(displayID: displayID, width: targetWidth, height: targetHeight, hiDPI: true))
            } catch {
                _ = await retireDisplay(displayID)
                throw error
            }
            if modeStatus != 0 {
                if let mode = CGDisplayCopyDisplayMode(displayID) {
                    NSLog("openuu: virtual display mode after failure is \(mode.width)x\(mode.height)@\(mode.pixelWidth)x\(mode.pixelHeight); requested \(targetWidth)x\(targetHeight)")
                }
                _ = await retireDisplay(displayID)
                throw VirtualDisplayError.helperFailed(modeStatus)
            }
            return displayID
        }
        throw createdAny ? VirtualDisplayError.neverOnline : VirtualDisplayError.creationFailed
    }

    /// Convert the usable AppKit frame to top-left AX/Quartz coordinates.
    func pairWorkspace(_ displayID: CGDirectDisplayID) throws -> CGRect {
        guard displayID != 0, displays[displayID] != nil, CGDisplayIsActive(displayID) != 0,
              let screen = NSScreen.screens.first(where: {
                  ($0.deviceDescription[NSDeviceDescriptionKey("NSScreenNumber")] as? NSNumber)?.uint32Value == displayID
              }) else { throw WindowPairError.unavailableVirtualDisplay }
        let bounds = CGDisplayBounds(displayID)
        let visible = screen.visibleFrame
        let workspace = CGRect(
            x: bounds.minX + visible.minX - screen.frame.minX,
            y: bounds.minY + screen.frame.maxY - visible.maxY,
            width: visible.width, height: visible.height
        ).intersection(bounds)
        guard !workspace.isEmpty else { throw WindowPairError.unavailableVirtualDisplay }
        return workspace
    }

    public func reshapeDisplay(
        _ displayID: CGDirectDisplayID,
        modesDescending: [DisplayModeSpec],
        targetWidth: Int,
        targetHeight: Int
    ) async -> Bool {
        guard let display = displays[displayID] else { return false }
        let settings = buildSettings(modesDescending: modesDescending)
        let ok = autoreleasepool { display.apply(settings) }
        guard ok else { return false }
        try? await Task.sleep(for: .milliseconds(400))
        return (try? await runHelper(.setMode(displayID: displayID, width: targetWidth, height: targetHeight, hiDPI: true))) == 0
    }

    public func restorePhysicalDisplayMode(_ saved: SavedModePayload) async -> Bool {
        (try? await runHelper(.restoreMode(saved))) == 0
    }

    public func retireDisplay(_ displayID: CGDirectDisplayID) async -> Bool {
        let ownsDisplay = displays[displayID] != nil
        guard ownsDisplay || pendingRetirement.contains(displayID) else {
            return !DisplayModeNative.onlineDisplayIDs().contains(displayID)
        }
        if ownsDisplay, let cursor = CGEvent(source: nil)?.location {
            let goneBounds = CGDisplayBounds(displayID)
            let remaining = DisplayModeNative.onlineDisplayIDs()
                .filter { $0 != displayID }
                .map { CGDisplayBounds($0) }
            let mainID = CGMainDisplayID()
            let mainBounds = mainID == displayID ? .zero : CGDisplayBounds(mainID)
            if let landing = CursorLandingMath.landingPointIfInside(
                cursor: cursor,
                goneBounds: goneBounds,
                remainingBounds: remaining,
                mainBounds: mainBounds
            ) {
                CGWarpMouseCursorPosition(landing)
            }
        }

        if ownsDisplay {
            pendingRetirement.insert(displayID)
            autoreleasepool {
                displays[displayID] = nil
            }
        }
        let retired = await waitOnline(displayID, online: false, timeoutSeconds: 10.0)
        if retired {
            pendingRetirement.remove(displayID)
        }
        return retired
    }

    // Keep the owning reference in `displays` so retirement can release it before waiting.
    private func registerDisplay(
        name: String,
        serial: Swift.UInt32,
        modesDescending: [DisplayModeSpec],
        maxPixelsWide: UInt32,
        maxPixelsHigh: UInt32
    ) -> CGDirectDisplayID? {
        guard let display = makeVirtualDisplay(
            name: name,
            serial: serial,
            modesDescending: modesDescending,
            maxPixelsWide: maxPixelsWide,
            maxPixelsHigh: maxPixelsHigh
        ) else { return nil }
        let displayID = display.displayID
        displays[displayID] = display
        return displayID
    }

    private func makeVirtualDisplay(
        name: String,
        serial: UInt32,
        modesDescending: [DisplayModeSpec],
        maxPixelsWide: UInt32,
        maxPixelsHigh: UInt32
    ) -> CGVirtualDisplay? {
        let descriptor = CGVirtualDisplayDescriptor()
        descriptor.name = name
        descriptor.maxPixelsWide = maxPixelsWide
        descriptor.maxPixelsHigh = maxPixelsHigh
        descriptor.sizeInMillimeters = CGSize(width: 160, height: 280)
        descriptor.vendorID = 0x5253
        descriptor.productID = 0x0001
        descriptor.serialNum = serial
        descriptor.whitePoint = NSPoint(x: 0.3127, y: 0.3290)
        descriptor.redPrimary = NSPoint(x: 0.6400, y: 0.3300)
        descriptor.greenPrimary = NSPoint(x: 0.3000, y: 0.6000)
        descriptor.bluePrimary = NSPoint(x: 0.1500, y: 0.0600)
        descriptor.queue = DispatchQueue.main

        guard let display = autoreleasepool(invoking: { CGVirtualDisplay(descriptor: descriptor) }) else { return nil }
        let settings = buildSettings(modesDescending: modesDescending)
        guard autoreleasepool(invoking: { display.apply(settings) }) else { return nil }
        return display
    }

    private func buildSettings(modesDescending: [DisplayModeSpec]) -> CGVirtualDisplaySettings {
        let settings = CGVirtualDisplaySettings()
        settings.hiDPI = true
        settings.modes = modesDescending.map {
            CGVirtualDisplayMode(width: UInt($0.width), height: UInt($0.height), refreshRate: $0.refreshRate)
        }
        return settings
    }

    private func waitOnline(_ displayID: CGDirectDisplayID, online: Bool, timeoutSeconds: TimeInterval) async -> Bool {
        let deadline = Date().addingTimeInterval(timeoutSeconds)
        while Date() < deadline {
            let isCurrentlyOnline = DisplayModeNative.onlineDisplayIDs().contains(displayID)
            if isCurrentlyOnline == online {
                return true
            }
            try? await Task.sleep(for: .milliseconds(80))
        }
        return DisplayModeNative.onlineDisplayIDs().contains(displayID) == online
    }

    private func runHelper(_ command: HelperCommand) async throws -> Int32 {
        let args = command.toArguments()
        let url = helperURL
        return try await Task.detached(priority: .userInitiated) {
            let proc = Process()
            proc.executableURL = url
            proc.arguments = args
            try proc.run()
            proc.waitUntilExit()
            return proc.terminationStatus
        }.value
    }
}
