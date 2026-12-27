import CoreGraphics
import Foundation

public struct DisplayModeSpec: Codable, Equatable, Sendable {
    public let width: Int
    public let height: Int
    public let refreshRate: Double

    public init(width: Int, height: Int, refreshRate: Double = 60.0) {
        self.width = width
        self.height = height
        self.refreshRate = refreshRate
    }
}

public struct SavedModePayload: Codable, Equatable, Sendable {
    public let displayID: UInt32
    public let width: Int
    public let height: Int
    public let pixelWidth: Int
    public let pixelHeight: Int
    public let refreshRate: Double
    public let ioModeID: Int32
    public let permanently: Bool

    public init(
        displayID: UInt32,
        width: Int,
        height: Int,
        pixelWidth: Int,
        pixelHeight: Int,
        refreshRate: Double,
        ioModeID: Int32,
        permanently: Bool = false
    ) {
        self.displayID = displayID
        self.width = width
        self.height = height
        self.pixelWidth = pixelWidth
        self.pixelHeight = pixelHeight
        self.refreshRate = refreshRate
        self.ioModeID = ioModeID
        self.permanently = permanently
    }
}

public enum HelperCommand: Equatable, Sendable {
    case setMode(displayID: UInt32, width: Int, height: Int, hiDPI: Bool)
    case restoreMode(SavedModePayload)

    public static func parse(arguments: [String]) -> HelperCommand? {
        guard let first = arguments.first else { return nil }
        switch first {
        case "--set-mode":
            guard arguments.count == 5,
                  let displayID = UInt32(arguments[1]),
                  let width = Int(arguments[2]),
                  let height = Int(arguments[3])
            else { return nil }
            let hiDPI = arguments[4] == "1" || arguments[4].lowercased() == "true"
            return .setMode(displayID: displayID, width: width, height: height, hiDPI: hiDPI)
        case "--restore-mode":
            guard arguments.count == 2,
                  let data = arguments[1].data(using: .utf8),
                  let payload = try? JSONDecoder().decode(SavedModePayload.self, from: data)
            else { return nil }
            return .restoreMode(payload)
        default:
            return nil
        }
    }

    public func toArguments() -> [String] {
        switch self {
        case let .setMode(displayID, width, height, hiDPI):
            return ["--set-mode", String(displayID), String(width), String(height), hiDPI ? "1" : "0"]
        case let .restoreMode(payload):
            let json = (try? JSONEncoder().encode(payload)).flatMap { String(data: $0, encoding: .utf8) } ?? "{}"
            return ["--restore-mode", json]
        }
    }
}

public enum CursorLandingMath {
    public static func landingPointIfInside(
        cursor: CGPoint,
        goneBounds: CGRect,
        remainingBounds: [CGRect],
        mainBounds: CGRect
    ) -> CGPoint? {
        guard !goneBounds.isEmpty, goneBounds.contains(cursor) else { return nil }
        if !mainBounds.isEmpty {
            return CGPoint(x: mainBounds.midX, y: mainBounds.midY)
        }
        if let first = remainingBounds.first(where: { !$0.isEmpty }) {
            return CGPoint(x: first.midX, y: first.midY)
        }
        return nil
    }
}

public enum FontKeyAction: Equatable, Sendable {
    case zoomIn
    case zoomOut
}

public enum FontShortcutPlanner {
    public static let kVKAnsiEqual: UInt16 = 0x18
    public static let kVKAnsiMinus: UInt16 = 0x1B
    public static let kVKAnsi0: UInt16 = 0x1D

    public static func keyCodes(forDelta steps: Int) -> [UInt16] {
        guard steps != 0 else { return [] }
        let code = steps > 0 ? kVKAnsiEqual : kVKAnsiMinus
        return Array(repeating: code, count: abs(steps))
    }
}

public enum BridgeMouseButton: String, Codable, Sendable {
    case left
    case right
    case middle
}

public enum PointerMath {
    public static func eventTypeForMove(activeButton: BridgeMouseButton?) -> CGEventType {
        switch activeButton {
        case .left: return .leftMouseDragged
        case .right: return .rightMouseDragged
        case .middle: return .otherMouseDragged
        case nil: return .mouseMoved
        }
    }

    public static func nextClickState(
        previousCount: Int64,
        previousLocation: CGPoint?,
        previousTime: TimeInterval?,
        currentLocation: CGPoint,
        currentTime: TimeInterval,
        doubleClickInterval: TimeInterval
    ) -> Int64 {
        guard let prevLoc = previousLocation,
              let prevTime = previousTime,
              (currentTime - prevTime) <= doubleClickInterval
        else {
            return 1
        }
        let dist = hypot(currentLocation.x - prevLoc.x, currentLocation.y - prevLoc.y)
        return dist <= 8.0 ? (previousCount + 1) : 1
    }

    /// A mouse reports a slow wheel notch as a tenth of a line. It still has to scroll one.
    public static func wheelLines(_ value: Double) -> Int32 {
        value != 0 && abs(value) < 1 ? (value < 0 ? -1 : 1) : clampedWheelDelta(value)
    }

    public static func clampedWheelDelta(_ value: Double) -> Int32 {
        guard value.isFinite else { return 0 }
        let clamped = min(10_000.0, max(-10_000.0, value))
        return Int32(clamped.rounded())
    }

    public static func utf16Chunks(from text: String, maxUnitsPerChunk: Int = 20) -> [[UniChar]] {
        let limit = max(2, maxUnitsPerChunk)
        let units = Array(text.utf16)
        var chunks: [[UniChar]] = []
        var idx = 0
        while idx < units.count {
            var end = min(units.count, idx + limit)
            if end < units.count {
                let last = units[end - 1]
                // Avoid splitting a UTF-16 surrogate pair across two CGEvent calls.
                if (0xD800...0xDBFF).contains(last) && end - idx > 1 {
                    end -= 1
                }
            }
            chunks.append(Array(units[idx..<end]))
            idx = end
        }
        return chunks
    }
}

public enum DisplayIDResolver {
    public static func resolve(_ requested: UInt32?, mainDisplayID: CGDirectDisplayID) -> CGDirectDisplayID {
        guard let requested, requested != 0 else {
            return mainDisplayID
        }
        return requested
    }
}
