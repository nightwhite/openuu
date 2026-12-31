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

    /// A screen's own pixels. The bounds turn with the screen, and of the mode only the pixels to a point are taken.
    public static func pixels(of displayID: CGDirectDisplayID) -> (width: Int, height: Int)? {
        guard let mode = CGDisplayCopyDisplayMode(displayID), mode.width > 0 else { return nil }
        let points = CGDisplayBounds(displayID).size
        let density = Double(mode.pixelWidth) / Double(mode.width)
        return (Int((points.width * density).rounded()), Int((points.height * density).rounded()))
    }

    public static func onlineDisplayIDs() -> [CGDirectDisplayID] {
        var count: UInt32 = 0
        guard CGGetOnlineDisplayList(0, nil, &count) == .success, count > 0 else { return [] }
        var ids = Array<CGDirectDisplayID>(repeating: 0, count: Int(count))
        var actual: UInt32 = 0
        guard CGGetOnlineDisplayList(count, &ids, &actual) == .success else { return [] }
        return Array(ids.prefix(Int(actual)))
    }

    /// The modes CoreGraphics lists for a display, the low-resolution duplicates among them.
    static func listedModes(of displayID: CGDirectDisplayID) -> [CGDisplayMode] {
        let options = [kCGDisplayShowDuplicateLowResolutionModes: true] as CFDictionary
        return (CGDisplayCopyAllDisplayModes(displayID, options) as? [CGDisplayMode]) ?? []
    }

    /// The mode the helper sets at a size. HiDPI takes twice the width in pixels.
    static func isRequestedMode(_ mode: CGDisplayMode, width: Int, height: Int, hiDPI: Bool) -> Bool {
        mode.width == width && mode.height == height && (!hiDPI || mode.pixelWidth == 2 * width)
    }

    /// Whether the helper would find the mode it is asked for now.
    static func listsMode(_ displayID: CGDirectDisplayID, width: Int, height: Int, hiDPI: Bool) -> Bool {
        listedModes(of: displayID).contains { isRequestedMode($0, width: width, height: height, hiDPI: hiDPI) }
    }

    static func isActive(_ displayID: CGDirectDisplayID) -> Bool {
        CGDisplayIsActive(displayID) != 0
    }

    public static func apply(_ command: HelperCommand) -> Int32 {
        switch command {
        case let .setMode(displayID, width, height, hiDPI):
            let modes = listedModes(of: displayID)
            guard let target = modes.first(where: { isRequestedMode($0, width: width, height: height, hiDPI: hiDPI) }) else {
                let sameSize = modes.filter { $0.width == width && $0.height == height }
                    .map { "\($0.width)x\($0.height)@\($0.pixelWidth)x\($0.pixelHeight)" }
                NSLog("openuu-helper: requested \(width)x\(height) HiDPI=\(hiDPI) unavailable; modes=\(modes.count), sameSize=\(sameSize)")
                return -1
            }
            return completeConfiguration(displayID: displayID, mode: target, scope: .forSession)
        case let .restoreMode(saved):
            let modes = listedModes(of: saved.displayID)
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

/// The waits of starting and reshaping a virtual display. Each is given the state it waits for, so that a
/// test drives it with fake states and a fake clock.
@MainActor
enum VirtualDisplayWait {
    nonisolated static let poll: Duration = .milliseconds(10)
    /// The fixed sleep that the mode used to wait after the display came online.
    nonisolated static let settle: Duration = .milliseconds(800)
    /// The fixed sleep that the mode used to wait after a new set of modes.
    nonisolated static let reshape: Duration = .milliseconds(400)

    /// True as soon as `holds` is true; false once `deadline` has passed. `holds` is looked at again at the deadline.
    static func until(
        _ deadline: ContinuousClock.Instant,
        holds: () -> Bool,
        now: () -> ContinuousClock.Instant = { .now },
        pause: (Duration) async throws -> Void = { try await Task.sleep(for: $0) }
    ) async -> Bool {
        while true {
            if holds() { return true }
            let left = now().duration(to: deadline)
            guard left > .zero else { return false }
            do {
                try await pause(min(poll, left))
            } catch {
                return holds()
            }
        }
    }

    static func online(
        _ displayID: CGDirectDisplayID,
        expected: Bool,
        timeout: Duration,
        isOnline: (CGDirectDisplayID) -> Bool = { DisplayModeNative.onlineDisplayIDs().contains($0) },
        now: () -> ContinuousClock.Instant = { .now },
        pause: (Duration) async throws -> Void = { try await Task.sleep(for: $0) }
    ) async -> Bool {
        await until(now() + timeout, holds: { isOnline(displayID) == expected }, now: now, pause: pause)
    }

    /// Waits until the display lists the mode and is active, or until `deadline`, then sets the mode.
    static func setMode(
        _ displayID: CGDirectDisplayID,
        width: Int,
        height: Int,
        until deadline: ContinuousClock.Instant,
        attempt: () async throws -> Int32,
        isActive: (CGDirectDisplayID) -> Bool = DisplayModeNative.isActive,
        listsMode: (CGDirectDisplayID, Int, Int) -> Bool = { DisplayModeNative.listsMode($0, width: $1, height: $2, hiDPI: true) },
        now: () -> ContinuousClock.Instant = { .now },
        pause: (Duration) async throws -> Void = { try await Task.sleep(for: $0) }
    ) async throws -> Int32 {
        _ = await until(deadline, holds: { isActive(displayID) && listsMode(displayID, width, height) },
                        now: now, pause: pause)
        return try await retrySetting(until: deadline, attempt: attempt, now: now, pause: pause)
    }

    /// Tries the setting again every 10 ms while it fails. The last try is at `deadline`.
    static func retrySetting(
        until deadline: ContinuousClock.Instant,
        attempt: () async throws -> Int32,
        now: () -> ContinuousClock.Instant = { .now },
        pause: (Duration) async throws -> Void = { try await Task.sleep(for: $0) }
    ) async throws -> Int32 {
        var status = try await attempt()
        while status != 0 {
            let left = now().duration(to: deadline)
            guard left > .zero else { break }
            do {
                try await pause(min(poll, left))
            } catch {
                break
            }
            status = try await attempt()
        }
        return status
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
            guard await VirtualDisplayWait.online(displayID, expected: true, timeout: .seconds(6)) else {
                _ = await retireDisplay(displayID)
                continue
            }
            let deadline = ContinuousClock.now + VirtualDisplayWait.settle
            let modeStatus: Int32
            do {
                modeStatus = try await setMode(displayID, width: targetWidth, height: targetHeight, until: deadline)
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
        let deadline = ContinuousClock.now + VirtualDisplayWait.reshape
        return (try? await setMode(displayID, width: targetWidth, height: targetHeight, until: deadline)) == 0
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
        let retired = await VirtualDisplayWait.online(displayID, expected: false, timeout: .seconds(10))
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

    private func setMode(_ displayID: CGDirectDisplayID, width: Int, height: Int,
                         until deadline: ContinuousClock.Instant) async throws -> Int32 {
        try await VirtualDisplayWait.setMode(displayID, width: width, height: height, until: deadline) {
            try await runHelper(.setMode(displayID: displayID, width: width, height: height, hiDPI: true))
        }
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
