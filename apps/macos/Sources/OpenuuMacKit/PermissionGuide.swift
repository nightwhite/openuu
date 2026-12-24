import AppKit

/// Window metadata uses a top-left origin on the primary display. AppKit uses bottom-left.
enum PermissionGuidePlacement {
    static func appKitFrame(_ bounds: CGRect, primaryTop: CGFloat) -> CGRect {
        CGRect(x: bounds.minX, y: primaryTop - bounds.maxY, width: bounds.width, height: bounds.height)
    }

    static func frame(size: CGSize, settings: CGRect?, visible: CGRect) -> CGRect {
        let area = visible.insetBy(dx: 8, dy: 8)
        let anchor = settings ?? area
        let w = min(size.width, area.width), h = min(size.height, area.height)
        let x = min(max(anchor.midX - w / 2, area.minX), area.maxX - w)
        let below = anchor.minY - h - 8
        if below >= area.minY && below + h <= area.maxY {
            return CGRect(x: x, y: below, width: w, height: h)
        }
        // On a short display, keep the permission list and its add button clear.
        let y = min(max(anchor.midY - h / 2, area.minY), area.maxY - h)
        if anchor.maxX + 8 + w <= area.maxX {
            return CGRect(x: anchor.maxX + 8, y: y, width: w, height: h)
        }
        if anchor.minX - 8 - w >= area.minX {
            return CGRect(x: anchor.minX - 8 - w, y: y, width: w, height: h)
        }
        if anchor.maxY + 8 + h <= area.maxY {
            return CGRect(x: x, y: anchor.maxY + 8, width: w, height: h)
        }
        return CGRect(x: x, y: area.minY, width: w, height: h)
    }
}

/// Drag the installed application itself, just as Finder would. No general pasteboard access.
@MainActor
final class PermissionAppIcon: NSImageView, NSDraggingSource {
    let applicationURL: URL
    private(set) var dragging = false
    private var start: NSPoint?

    init(applicationURL: URL) {
        self.applicationURL = applicationURL
        super.init(frame: NSRect(x: 0, y: 0, width: 58, height: 58))
        image = NSWorkspace.shared.icon(forFile: applicationURL.path)
        imageScaling = .scaleProportionallyUpOrDown
        setAccessibilityLabel("OpenUU 应用图标，拖入系统权限列表")
        toolTip = "将 OpenUU 拖到权限列表"
    }

    required init?(coder: NSCoder) { nil }
    override var mouseDownCanMoveWindow: Bool { false }
    override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }
    override func resetCursorRects() { addCursorRect(bounds, cursor: .openHand) }
    override func mouseDown(with event: NSEvent) { start = event.locationInWindow }
    override func mouseUp(with event: NSEvent) { start = nil }

    func draggingItem() -> NSDraggingItem {
        let item = NSDraggingItem(pasteboardWriter: applicationURL as NSURL)
        item.setDraggingFrame(bounds, contents: image)
        return item
    }

    override func mouseDragged(with event: NSEvent) {
        guard let point = start, !dragging,
              hypot(event.locationInWindow.x - point.x, event.locationInWindow.y - point.y) >= 3 else { return }
        start = nil
        dragging = true
        beginDraggingSession(with: [draggingItem()], event: event, source: self)
    }

    func draggingSession(_ session: NSDraggingSession, sourceOperationMaskFor context: NSDraggingContext) -> NSDragOperation {
        context == .outsideApplication ? .copy : []
    }

    func draggingSession(_ session: NSDraggingSession, endedAt screenPoint: NSPoint, operation: NSDragOperation) {
        // A successful drop is not an authorization. Only the host's next check can confirm it.
        dragging = false
    }
}

// A system authentication dialog can briefly take focus away from Settings.
// Hide the guide while away and resume only for the same Settings process.
struct PermissionGuideVisibility {
    enum Action { case show, hide, end }
    private var deadline: Date
    private var settingsPID: pid_t?

    init(now: Date = Date()) {
        deadline = now.addingTimeInterval(45)
    }

    mutating func update(frontmostSettingsPID pid: pid_t?, now: Date = Date()) -> Action {
        guard now < deadline else { return .end }
        guard let pid else { return .hide }
        if let settingsPID { return settingsPID == pid ? .show : .end }
        settingsPID = pid
        deadline = now.addingTimeInterval(180)
        return .show
    }
}

@MainActor
final class PermissionGuide: NSObject {
    private static let shared = PermissionGuide(applicationURL: Bundle.main.bundleURL)
    private static let panelSize = CGSize(width: 388, height: 84)
    let panel: NSPanel
    let icon: PermissionAppIcon
    private let title = NSTextField(labelWithString: "")
    private let detail = NSTextField(labelWithString: "")
    private var timer: Timer?
    private var visibility = PermissionGuideVisibility()

    init(applicationURL: URL) {
        icon = PermissionAppIcon(applicationURL: applicationURL)
        panel = NSPanel(contentRect: NSRect(origin: .zero, size: Self.panelSize),
                        styleMask: [.nonactivatingPanel, .borderless], backing: .buffered, defer: false)
        super.init()
        panel.isReleasedWhenClosed = false
        panel.hidesOnDeactivate = false
        panel.becomesKeyOnlyIfNeeded = true
        panel.isFloatingPanel = true
        panel.level = .floating
        panel.collectionBehavior = [.moveToActiveSpace, .fullScreenAuxiliary, .transient, .ignoresCycle]
        panel.isExcludedFromWindowsMenu = true
        panel.backgroundColor = .clear
        panel.isOpaque = false
        panel.hasShadow = true
        panel.title = "OpenUU 权限设置"
        let content = NSVisualEffectView(frame: NSRect(origin: .zero, size: Self.panelSize))
        content.material = .popover
        content.state = .active
        content.wantsLayer = true
        content.layer?.cornerRadius = 17
        content.layer?.masksToBounds = true
        panel.contentView = content
        icon.setFrameOrigin(NSPoint(x: 12, y: 13))
        content.addSubview(icon)
        title.font = .systemFont(ofSize: 14, weight: .semibold)
        title.frame = NSRect(x: 81, y: 44, width: 268, height: 20)
        detail.font = .systemFont(ofSize: 12.5)
        detail.textColor = .secondaryLabelColor
        detail.frame = NSRect(x: 81, y: 20, width: 280, height: 19)
        content.addSubview(title)
        content.addSubview(detail)
        let close = NSButton(image: NSImage(systemSymbolName: "xmark.circle.fill", accessibilityDescription: "关闭引导")!,
                             target: self, action: #selector(dismiss))
        close.isBordered = false
        close.contentTintColor = .secondaryLabelColor
        close.frame = NSRect(x: 353, y: 49, width: 26, height: 26)
        content.addSubview(close)
    }

    func configure(screenCapture: Bool) {
        title.stringValue = screenCapture ? "允许 OpenUU 录制屏幕" : "允许 OpenUU 使用辅助功能"
        // The request already lists OpenUU, so dragging is the fallback.
        // The screen recording pane has a second, lower list that only grants system audio.
        detail.stringValue = "打开\(screenCapture ? "上方" : "列表里") OpenUU 的开关，没有就拖入图标。"
    }

    static func present(screenCapture: Bool) {
        let app = Bundle.main
        guard app.bundleIdentifier == "dev.openuu.app", app.bundleURL.pathExtension == "app",
              app.url(forAuxiliaryExecutable: "openuu-hostd") != nil else { return }
        shared.show(screenCapture: screenCapture)
    }

    private func show(screenCapture: Bool) {
        dismiss()
        configure(screenCapture: screenCapture)
        visibility = PermissionGuideVisibility()
        let timer = Timer(timeInterval: 0.45, target: self, selector: #selector(followSettings), userInfo: nil, repeats: true)
        self.timer = timer
        RunLoop.main.add(timer, forMode: .common)
        followSettings()
    }

    @objc func dismiss() {
        timer?.invalidate()
        timer = nil
        panel.orderOut(nil)
    }

    @objc private func followSettings() {
        guard !icon.dragging else { return }
        let front = NSWorkspace.shared.frontmostApplication
        let pid = front?.bundleIdentifier == "com.apple.systempreferences" ? front?.processIdentifier : nil
        switch visibility.update(frontmostSettingsPID: pid) {
        case .end: dismiss(); return
        case .hide:
            if panel.isVisible { panel.orderOut(nil) }
            return
        case .show: break
        }
        guard let pid else { return }
        // Only use the settings process's layer-zero geometry. Do not capture pixels,
        // inspect other apps' controls or require Accessibility to guide the first grant.
        let screens = NSScreen.screens
        guard let primary = screens.first else { return }
        let records = CGWindowListCopyWindowInfo([.optionOnScreenOnly, .excludeDesktopElements], kCGNullWindowID) as? [[String: Any]]
        let bounds = records?.compactMap { row -> CGRect? in
            guard row[kCGWindowOwnerPID as String] as? Int32 == pid,
                  row[kCGWindowLayer as String] as? Int == 0,
                  let dictionary = row[kCGWindowBounds as String] as? NSDictionary,
                  let rect = CGRect(dictionaryRepresentation: dictionary as CFDictionary),
                  rect.width >= 400, rect.height >= 320 else { return nil }
            return PermissionGuidePlacement.appKitFrame(rect, primaryTop: primary.frame.maxY)
        }.first
        let center = bounds.map { NSPoint(x: $0.midX, y: $0.midY) } ?? NSEvent.mouseLocation
        let screen = screens.first { $0.frame.contains(center) } ?? primary
        let target = PermissionGuidePlacement.frame(size: Self.panelSize, settings: bounds, visible: screen.visibleFrame)
        if panel.frame != target { panel.setFrame(target, display: true) }
        if !panel.isVisible { panel.orderFrontRegardless() }
    }
}
