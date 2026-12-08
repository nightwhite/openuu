import CoreGraphics
import Testing
@testable import OpenuuBridgeCore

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
