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

@Test func buttonPressLedgerReleasesOnlyKnownTouchesAndDrainsOnceOnCancel() {
    var ledger = ButtonPressLedger<Int>()
    let first = ledger.down(1, right: false)
    let second = ledger.down(2, right: true)
    #expect(first)
    #expect(!second)
    #expect(ledger.release(99) == nil)
    #expect(ledger.right(for: 2) == true)
    let leftUp = ledger.release(1)
    #expect(leftUp == false)
    #expect(!ledger.isEmpty)
    #expect(ledger.release(1) == nil)
    #expect(ledger.right(for: 2) == true)
    ledger.down(3, right: false)
    let cancelUps = ledger.drainUps()
    #expect(cancelUps.count == 2)
    #expect(cancelUps.contains(false))
    #expect(cancelUps.contains(true))
    #expect(ledger.isEmpty)
    let resetUps = ledger.drainUps()
    #expect(resetUps.isEmpty)
}

@Test func hardwareRepeatLedgerOnlyEndsRepeatForTheRepeatingHID() {
    #expect(!MacHardwareKeys.shouldRepeat(code: MacHardwareKeys.capsLockCode, modifiers: 0))
    var ledger = HardwareRepeatLedger()
    let noneActive = ledger.ended(hids: [0x39])
    #expect(!noneActive)
    ledger.began(hid: 0x04)
    let otherKeyUp = ledger.ended(hids: [0x39])
    #expect(!otherKeyUp)
    let shiftUp = ledger.ended(hids: [0xE1])
    #expect(!shiftUp)
    #expect(ledger.repeatingHID == 0x04)
    let repeatKeyUp = ledger.ended(hids: [0x39, 0x04])
    #expect(repeatKeyUp)
    #expect(ledger.repeatingHID == nil)
    let duplicateUp = ledger.ended(hids: [0x04])
    #expect(!duplicateUp)
    ledger.began(hid: 0x07)
    let cancelled = ledger.cancelled()
    #expect(cancelled)
    #expect(ledger.repeatingHID == nil)
    let cancelledAgain = ledger.cancelled()
    #expect(!cancelledAgain)
}
