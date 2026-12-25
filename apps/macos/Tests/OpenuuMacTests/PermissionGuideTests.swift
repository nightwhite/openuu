import AppKit
import Testing
@testable import OpenuuMacKit

@Test func guideUsesSpaceBelowSettingsAcrossDisplays() {
    let rect = PermissionGuidePlacement.appKitFrame(CGRect(x: -1180, y: 100, width: 780, height: 590), primaryTop: 900)
    #expect(rect == CGRect(x: -1180, y: 210, width: 780, height: 590))
    let visible = CGRect(x: -1440, y: 50, width: 1440, height: 820)
    let guide = PermissionGuidePlacement.frame(size: CGSize(width: 388, height: 84), settings: rect, visible: visible)
    #expect(guide.midX == rect.midX)
    #expect(guide.maxY == rect.minY - 8)
    #expect(visible.contains(guide))
}

@Test func guideFallsBackBesideTheWindowOrInsideTheVisibleScreen() {
    let visible = CGRect(x: 0, y: 40, width: 1440, height: 800)
    let size = CGSize(width: 388, height: 84)
    for x in [20, 560] {
        let rect = CGRect(x: x, y: 60, width: 800, height: 750)
        let guide = PermissionGuidePlacement.frame(size: size, settings: rect, visible: visible)
        #expect(visible.contains(guide))
        #expect(!guide.intersects(rect))
    }
    for rect in [visible, nil] {
        let guide = PermissionGuidePlacement.frame(size: size, settings: rect, visible: visible)
        #expect(visible.contains(guide))
        #expect(guide.minY == visible.minY + 8)
    }
}

@Test func guideResumesAfterAnAuthenticationPromptWithoutExtendingItsLifetime() {
    let start = Date(timeIntervalSince1970: 10_000)
    var visibility = PermissionGuideVisibility(now: start)
    #expect(visibility.update(frontmostSettingsPID: nil, now: start) == .hide)
    #expect(visibility.update(frontmostSettingsPID: 9, now: start.addingTimeInterval(2)) == .show)
    #expect(visibility.update(frontmostSettingsPID: nil, now: start.addingTimeInterval(3)) == .hide)
    #expect(visibility.update(frontmostSettingsPID: 9, now: start.addingTimeInterval(60)) == .show)
    var restarted = visibility
    #expect(restarted.update(frontmostSettingsPID: 10, now: start.addingTimeInterval(61)) == .end)
    #expect(visibility.update(frontmostSettingsPID: 9, now: start.addingTimeInterval(182)) == .end)
    var unopened = PermissionGuideVisibility(now: start)
    #expect(unopened.update(frontmostSettingsPID: nil, now: start.addingTimeInterval(45)) == .end)
}

@MainActor
@Test func guideDragsOnlyTheCurrentBundleAndNeverUsesTheGeneralClipboard() throws {
    _ = NSApplication.shared
    let file = URL(fileURLWithPath: "/tmp/test folder/Applications/OpenUU.app", isDirectory: true)
    let guide = PermissionGuide(applicationURL: file)
    defer { guide.dismiss() }
    #expect(guide.panel.styleMask.contains(.nonactivatingPanel))
    #expect(!guide.panel.hidesOnDeactivate)
    #expect(!guide.panel.canBecomeKey)
    #expect(guide.icon.acceptsFirstMouse(for: nil))
    #expect(!guide.icon.mouseDownCanMoveWindow)
    let payload = guide.icon.draggingItem().item
    let board = NSPasteboard.withUniqueName()
    defer { board.releaseGlobally() }
    #expect(board.writeObjects([try #require(payload as? NSPasteboardWriting)]))
    let urls = try #require(board.readObjects(forClasses: [NSURL.self], options: [.urlReadingFileURLsOnly: true]) as? [URL])
    #expect(urls.count == 1)
    #expect(urls.first?.path == file.path)
    for isScreen in [true, false] {
        guide.configure(screenCapture: isScreen)
        let labels = guide.panel.contentView?.subviews.compactMap { ($0 as? NSTextField)?.stringValue } ?? []
        #expect(labels.contains(isScreen ? "允许 OpenUU 录制屏幕" : "允许 OpenUU 使用辅助功能"))
    }
}
