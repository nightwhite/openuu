import CoreGraphics
import Testing
@testable import OpenuuBridgeCore
@testable import OpenuuSystem

@Test func cursorLeavesVirtualDisplayBeforeRetirement() {
    let gone = CGRect(x: 2560, y: 0, width: 540, height: 950)
    let main = CGRect(x: 0, y: 0, width: 2560, height: 1440)

    let inside = CGPoint(x: 2700, y: 400)
    let landing = CursorLandingMath.landingPointIfInside(
        cursor: inside,
        goneBounds: gone,
        remainingBounds: [main],
        mainBounds: main
    )
    #expect(landing == CGPoint(x: 1280, y: 720))

    let alreadyOutside = CGPoint(x: 400, y: 400)
    #expect(
        CursorLandingMath.landingPointIfInside(
            cursor: alreadyOutside,
            goneBounds: gone,
            remainingBounds: [main],
            mainBounds: main
        ) == nil
    )
}

@Test func fontAdjustmentUsesPlusMinusNeverZero() {
    #expect(FontShortcutPlanner.keyCodes(forDelta: 2) == [
        FontShortcutPlanner.kVKAnsiEqual,
        FontShortcutPlanner.kVKAnsiEqual,
    ])
    #expect(FontShortcutPlanner.keyCodes(forDelta: -2) == [
        FontShortcutPlanner.kVKAnsiMinus,
        FontShortcutPlanner.kVKAnsiMinus,
    ])
    #expect(!FontShortcutPlanner.keyCodes(forDelta: 0).contains(FontShortcutPlanner.kVKAnsi0))
}

@Test @MainActor func fontAdjustmentRejectsAnUnavailableWindow() {
    let manager = AXWindowManager()
    #expect(!manager.sendFontDelta(pid: -1, windowID: 101, steps: 1))
    #expect(manager.sendFontDelta(pid: -1, windowID: 101, steps: 0))
}

@Test func helperCommandArgsSerializeExactMode() {
    let cmd = HelperCommand.setMode(displayID: 42, width: 540, height: 950, hiDPI: true)
    let args = cmd.toArguments()
    #expect(args == ["--set-mode", "42", "540", "950", "1"])
    #expect(HelperCommand.parse(arguments: args) == cmd)

    let saved = SavedModePayload(
        displayID: 1,
        width: 2560,
        height: 1440,
        pixelWidth: 5120,
        pixelHeight: 2880,
        refreshRate: 60.0,
        ioModeID: 19,
        permanently: false
    )
    let restore = HelperCommand.restoreMode(saved)
    let restoreArgs = restore.toArguments()
    #expect(HelperCommand.parse(arguments: restoreArgs) == restore)
}

@Test func displayIdResolverMapsZeroAndNilToMainDisplay() {
    #expect(DisplayIDResolver.resolve(nil, mainDisplayID: 1) == 1)
    #expect(DisplayIDResolver.resolve(0, mainDisplayID: 1) == 1)
    #expect(DisplayIDResolver.resolve(7, mainDisplayID: 1) == 7)
}

@Test func onVirtualDisplayFollowsTheWindowCentre() {
    let virtualBounds = CGRect(x: 2560, y: 0, width: 1920, height: 1080)

    // A window that fits entirely on the virtual display.
    let inside = CGRect(x: 2600, y: 100, width: 800, height: 600)
    #expect(AXWindowManager.isOnVirtualDisplay(windowBounds: inside, virtualBounds: virtualBounds))

    // A window too large for the display overhangs its edges, but its centre
    // is still on the virtual display: it counts as being on it.
    let overhanging = CGRect(x: 2500, y: 0, width: 2000, height: 1080)
    #expect(
        AXWindowManager.isOnVirtualDisplay(windowBounds: overhanging, virtualBounds: virtualBounds)
    )

    // A window whose centre is elsewhere is not on the virtual display.
    let elsewhere = CGRect(x: 0, y: 0, width: 800, height: 600)
    #expect(
        !AXWindowManager.isOnVirtualDisplay(windowBounds: elsewhere, virtualBounds: virtualBounds)
    )

    // A couple of points of slack at the edges absorb rounding.
    let edge = CGRect(x: 2159, y: 240, width: 800, height: 600)
    #expect(AXWindowManager.isOnVirtualDisplay(windowBounds: edge, virtualBounds: virtualBounds))

    let pastEdge = CGRect(x: 2156, y: 240, width: 800, height: 600)
    #expect(
        !AXWindowManager.isOnVirtualDisplay(windowBounds: pastEdge, virtualBounds: virtualBounds)
    )

    // Without a virtual display no window is on one.
    #expect(!AXWindowManager.isOnVirtualDisplay(windowBounds: inside, virtualBounds: nil))
}
