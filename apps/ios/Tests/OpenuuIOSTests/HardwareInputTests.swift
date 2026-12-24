import Testing
@testable import OpenuuIOSCore

@Test func macHardwareKeysForwardsCapsLockWithoutRepeatingIt() {
    #expect(MacHardwareKeys.code(forUsage: 0x39, modifiers: 0) == MacHardwareKeys.capsLockCode)
    #expect(MacHardwareKeys.code(forUsage: 0x39, modifiers: MacHardwareKeys.command) == MacHardwareKeys.capsLockCode)
    #expect(!MacHardwareKeys.shouldRepeat(code: MacHardwareKeys.capsLockCode, modifiers: 0))
    #expect(MacHardwareKeys.shouldRepeat(code: 0x7d, modifiers: 0))
    #expect(!MacHardwareKeys.shouldRepeat(code: 0x08, modifiers: MacHardwareKeys.command))
}

@Test func macHardwareKeysTableLinesUpWithUsbHidUsages() {
    #expect(MacHardwareKeys.codes.count == 79)
    #expect(MacHardwareKeys.code(forUsage: 4, modifiers: 0) == nil)
    #expect(MacHardwareKeys.code(forUsage: 4, modifiers: MacHardwareKeys.command) == 0x00)
    #expect(MacHardwareKeys.code(forUsage: 0x28, modifiers: 0) == nil)
    #expect(MacHardwareKeys.code(forUsage: 0x28, modifiers: MacHardwareKeys.shift) == 0x24)
    #expect(MacHardwareKeys.code(forUsage: 0x29, modifiers: 0) == 0x35)
    #expect(MacHardwareKeys.code(forUsage: 0x2b, modifiers: 0) == 0x30)
    #expect(MacHardwareKeys.code(forUsage: 79, modifiers: 0) == 0x7c)
    #expect(MacHardwareKeys.code(forUsage: 80, modifiers: 0) == 0x7b)
    #expect(MacHardwareKeys.code(forUsage: 81, modifiers: 0) == 0x7d)
    #expect(MacHardwareKeys.code(forUsage: 82, modifiers: 0) == 0x7e)
    #expect(MacHardwareKeys.code(forUsage: 0xE1, modifiers: MacHardwareKeys.shift) == nil)
}

@Test func buttonPressLedgerKeepsEachButtonUntilItsOwnTouchEnds() {
    var ledger = ButtonPressLedger<Int>()
    let first = ledger.down(1, right: false)
    let second = ledger.down(2, right: true)
    #expect(first)
    #expect(!second)
    #expect(ledger.right(for: 1) == false)
    #expect(ledger.right(for: 2) == true)
    let endedFirst = ledger.up(1)
    #expect(!endedFirst)
    #expect(ledger.right(for: 2) == true)
    let endedSecond = ledger.up(2)
    #expect(endedSecond)
    #expect(ledger.isEmpty)
    ledger.down(3, right: true)
    #expect(ledger.right(for: 3) == true)
    #expect(ledger.activeRights == [true])
    ledger.removeAll()
    #expect(ledger.isEmpty)
}
