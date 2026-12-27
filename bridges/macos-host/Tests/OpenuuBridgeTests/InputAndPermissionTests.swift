import CoreGraphics
import Testing
@testable import OpenuuBridgeCore
@testable import OpenuuSystem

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
