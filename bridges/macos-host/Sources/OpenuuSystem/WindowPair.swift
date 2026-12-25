import CoreGraphics
import Foundation
import OpenuuBridgeCore

enum WindowPairError: Error, Equatable {
    case unavailableVirtualDisplay
    case invalidWindowPair
    case windowUnavailable(UInt32)
    case windowOutsideWorkspace(UInt32)
    case invalidCaptureSize
    case inactiveTarget
    case focusMismatch(UInt32)
    case hitMismatch(UInt32)
    case invalidAction
    case eventCreationFailed
    case firstFrameTimeout
}

public struct PairWindowSpec: Decodable, Equatable, Sendable {
    let pid: Int32
    let windowID: UInt32
    let width: Int
    let height: Int

    func matches(pid: Int32?, windowID: UInt32?) -> Bool {
        self.pid == pid && self.windowID == windowID
    }

    func placement(in workspace: CGRect) -> CGRect {
        CGRect(origin: workspace.origin, size: CGSize(
            width: min(CGFloat(width), workspace.width),
            height: min(CGFloat(height), workspace.height)
        ))
    }
}

struct WindowPair: Sendable {
    let displayID: UInt32
    let windows: [PairWindowSpec]

    init(displayID: UInt32?, windows: [PairWindowSpec]?) throws {
        guard let displayID, displayID != 0 else { throw WindowPairError.unavailableVirtualDisplay }
        guard let windows, windows.count == 2, windows[0].windowID != windows[1].windowID,
              windows.allSatisfy({ $0.pid > 0 && $0.windowID > 0 && $0.width > 0 && $0.height > 0 })
        else { throw WindowPairError.invalidWindowPair }
        self.displayID = displayID
        self.windows = windows
    }

    func target(pid: Int32?, windowID: UInt32?) throws -> PairWindowSpec {
        guard let target = windows.first(where: { $0.matches(pid: pid, windowID: windowID) })
        else { throw WindowPairError.inactiveTarget }
        return target
    }

    // Use the accepted window size, including app-imposed minimums. NV12 needs even dimensions.
    static func pixels(for bounds: CGRect, scale: CGFloat) throws -> (width: Int, height: Int) {
        func dimension(_ points: CGFloat) throws -> Int {
            let value = points * scale
            guard value >= 2, value <= CGFloat(Int32.max) else { throw WindowPairError.invalidCaptureSize }
            return Int(value) / 2 * 2
        }
        return try (dimension(bounds.size.width), dimension(bounds.size.height))
    }

    static func point(x: Double, y: Double, in bounds: CGRect) throws -> CGPoint {
        guard (0...1).contains(x), (0...1).contains(y), bounds.width >= 1, bounds.height >= 1
        else { throw WindowPairError.invalidAction }
        // Quartz excludes the far edge. A tap at 1 must still land inside the window.
        return CGPoint(x: min(bounds.minX + x * bounds.width, bounds.maxX - 1),
                       y: min(bounds.minY + y * bounds.height, bounds.maxY - 1))
    }
}

public enum PairAction: Decodable, Equatable, Sendable {
    case tap(x: Double, y: Double, button: BridgeMouseButton)
    case text(String)
    case key(code: UInt16, modifiers: UInt64)
    case scroll(dx: Double, dy: Double)

    private enum Field: String, CodingKey {
        case type, x, y, button, text, keyCode = "key_code", modifiers, dx, dy
    }

    public init(from decoder: Decoder) throws {
        let fields = try decoder.container(keyedBy: Field.self)
        switch try fields.decode(String.self, forKey: .type) {
        case "tap":
            let x = try fields.decode(Double.self, forKey: .x)
            let y = try fields.decode(Double.self, forKey: .y)
            let button = try fields.decode(BridgeMouseButton.self, forKey: .button)
            guard (0...1).contains(x), (0...1).contains(y), button != .middle
            else { throw WindowPairError.invalidAction }
            self = .tap(x: x, y: y, button: button)
        case "text":
            let text = try fields.decode(String.self, forKey: .text)
            guard !text.isEmpty else { throw WindowPairError.invalidAction }
            self = .text(text)
        case "key":
            self = .key(code: try fields.decode(UInt16.self, forKey: .keyCode),
                        modifiers: try fields.decode(UInt64.self, forKey: .modifiers))
        case "scroll":
            self = .scroll(dx: try fields.decode(Double.self, forKey: .dx),
                           dy: try fields.decode(Double.self, forKey: .dy))
        default:
            throw WindowPairError.invalidAction
        }
    }
}
