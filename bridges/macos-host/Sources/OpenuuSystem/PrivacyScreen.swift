import AppKit
import CoreGraphics
import Foundation

public enum PrivacyScreenError: Error, Equatable {
    case windowsNotListed([CGWindowID])
    case exclusionUnavailable(String)
}

/// Settings for one black cover over a physical screen. Kept apart from NSWindow so tests can
/// check them without opening a window.
struct PrivacyCoverSpec: Equatable {
    let styleMask: NSWindow.StyleMask
    let level: NSWindow.Level
    let backgroundColor: NSColor
    let isOpaque: Bool
    let hasShadow: Bool
    let ignoresMouseEvents: Bool
    let isReleasedWhenClosed: Bool
    let collectionBehavior: NSWindow.CollectionBehavior

    static let standard = PrivacyCoverSpec(
        styleMask: .borderless,
        level: NSWindow.Level(rawValue: Int(CGShieldingWindowLevel()) + 1),
        backgroundColor: .black,
        isOpaque: true,
        hasShadow: false,
        ignoresMouseEvents: true,
        isReleasedWhenClosed: false,
        collectionBehavior: [.canJoinAllSpaces, .fullScreenAuxiliary, .stationary, .ignoresCycle]
    )

    @MainActor func apply(to window: NSWindow) {
        window.level = level
        window.backgroundColor = backgroundColor
        window.isOpaque = isOpaque
        window.hasShadow = hasShadow
        window.ignoresMouseEvents = ignoresMouseEvents
        window.isReleasedWhenClosed = isReleasedWhenClosed
        window.collectionBehavior = collectionBehavior
    }
}

/// What someone at the Mac reads on a black screen.
enum PrivacyCoverNote {
    static let text = "这台 Mac 正在被远程控制，屏幕已隐藏。\n想看屏幕：按 ⌃⌘Q 锁屏，再在这里解锁。"

    @MainActor static func view(size: CGSize) -> NSView {
        let label = NSTextField(wrappingLabelWithString: text)
        label.isSelectable = false
        label.alignment = .center
        label.font = .systemFont(ofSize: 20)
        label.textColor = NSColor(white: 1, alpha: 0.55)
        label.translatesAutoresizingMaskIntoConstraints = false
        let view = NSView(frame: CGRect(origin: .zero, size: size))
        view.addSubview(label)
        NSLayoutConstraint.activate([
            label.centerXAnchor.constraint(equalTo: view.centerXAnchor),
            label.centerYAnchor.constraint(equalTo: view.centerYAnchor),
        ])
        return view
    }
}

@MainActor
protocol PrivacyCoverWindow: AnyObject {
    var windowID: CGWindowID { get }
    func orderFront()
    func orderOut()
    func close()
}

@MainActor
final class ShieldingWindow: PrivacyCoverWindow {
    let window: NSWindow

    init(frame: CGRect) {
        let spec = PrivacyCoverSpec.standard
        let window = NSWindow(contentRect: frame, styleMask: spec.styleMask, backing: .buffered, defer: false)
        spec.apply(to: window)
        window.contentView = PrivacyCoverNote.view(size: frame.size)
        window.setFrame(frame, display: true)
        self.window = window
    }

    var windowID: CGWindowID { CGWindowID(clamping: window.windowNumber) }

    func orderFront() { window.orderFrontRegardless() }
    func orderOut() { window.orderOut(nil) }
    func close() { window.close() }
}

public struct PrivacyScreenInfo: Equatable, Sendable {
    public let displayID: CGDirectDisplayID
    public let frame: CGRect

    public init(displayID: CGDirectDisplayID, frame: CGRect) {
        self.displayID = displayID
        self.frame = frame
    }
}

/// Black covers over every physical screen, hiding the desktop from people at the Mac while the
/// controller still sees it through ScreenCaptureKit with the covers excluded.
@MainActor
public final class PrivacyScreen {
    nonisolated static let virtualDisplayVendor: UInt32 = 0x5253

    private let listScreens: @MainActor () -> [PrivacyScreenInfo]
    private let makeCover: @MainActor (PrivacyScreenInfo) -> PrivacyCoverWindow
    private var covers: [PrivacyCoverWindow] = []
    private var covered: [PrivacyScreenInfo] = []
    private var observer: AnyObject?
    public private(set) var isEnabled = false
    /// Called after the covers were rebuilt for a new set of screens.
    public var onScreensChanged: (@MainActor () -> Void)?

    public convenience init(displays: VirtualDisplayManager? = nil) {
        self.init(
            listScreens: { PrivacyScreen.physicalScreens(ownedBy: displays) },
            makeCover: { ShieldingWindow(frame: $0.frame) },
            observe: PrivacyScreen.observeScreenChanges
        )
    }

    init(
        listScreens: @escaping @MainActor () -> [PrivacyScreenInfo],
        makeCover: @escaping @MainActor (PrivacyScreenInfo) -> PrivacyCoverWindow,
        observe: @escaping @MainActor (@escaping @MainActor @Sendable () -> Void) -> AnyObject?
    ) {
        self.listScreens = listScreens
        self.makeCover = makeCover
        observer = observe { [weak self] in self?.screensChanged() }
    }

    /// Window IDs of the covers now up, one per physical screen.
    public var windowIDs: [CGWindowID] { covers.map(\.windowID) }

    public func enable() {
        guard !isEnabled else { return }
        isEnabled = true
        rebuildCovers(listScreens())
    }

    public func disable() {
        guard isEnabled || !covers.isEmpty else { return }
        isEnabled = false
        removeCovers()
    }

    /// Puts up fresh covers for the screens present now, e.g. after a display was plugged in or out.
    public func screensChanged() {
        guard isEnabled else { return }
        // A virtual display coming or going is a change of screens too, and no reason to touch these.
        let screens = listScreens()
        guard screens != covered else { return }
        rebuildCovers(screens)
        onScreensChanged?()
    }

    private func rebuildCovers(_ screens: [PrivacyScreenInfo]) {
        let old = covers
        covers = screens.map { screen in
            let cover = makeCover(screen)
            cover.orderFront()
            return cover
        }
        covered = screens
        // The new ones are up first: taking the old ones down before would show the desktop between.
        takeDown(old)
    }

    private func removeCovers() {
        takeDown(covers)
        covers = []
        covered = []
    }

    private func takeDown(_ windows: [PrivacyCoverWindow]) {
        for window in windows {
            window.orderOut()
            window.close()
        }
    }

    static func physicalScreens(ownedBy displays: VirtualDisplayManager?) -> [PrivacyScreenInfo] {
        NSScreen.screens.compactMap { screen in
            guard let number = screen.deviceDescription[NSDeviceDescriptionKey("NSScreenNumber")] as? NSNumber else {
                return nil
            }
            let displayID = number.uint32Value
            let owned = displays?.ownsDisplay(displayID) ?? false
            guard isPhysical(vendor: CGDisplayVendorNumber(displayID), ownedByVirtualManager: owned) else {
                return nil
            }
            return PrivacyScreenInfo(displayID: displayID, frame: screen.frame)
        }
    }

    nonisolated static func isPhysical(vendor: UInt32, ownedByVirtualManager: Bool) -> Bool {
        vendor != virtualDisplayVendor && !ownedByVirtualManager
    }

    static func observeScreenChanges(_ handler: @escaping @MainActor @Sendable () -> Void) -> AnyObject? {
        NotificationCenter.default.addObserver(
            forName: NSApplication.didChangeScreenParametersNotification,
            object: nil,
            queue: .main
        ) { _ in
            Task { @MainActor in handler() }
        }
    }
}

/// Picks the ScreenCaptureKit windows whose IDs match the privacy screen covers. ScreenCaptureKit
/// can list a new window a moment after it is ordered on screen, so lookup is retried briefly.
enum PrivacyWindowListing {
    static let listingAttempts = 12
    static let listingPause: Duration = .milliseconds(100)

    enum Outcome<T> {
        case done(T)
        case again(Error)
    }

    static func select<W>(
        _ listed: [W],
        covering ids: [CGWindowID],
        windowID: (W) -> CGWindowID
    ) -> [W]? {
        guard !ids.isEmpty else { return [] }
        let wanted = Set(ids)
        let matching = listed.filter { wanted.contains(windowID($0)) }
        guard Set(matching.map(windowID)) == wanted else { return nil }
        return matching
    }

    static func until<T>(
        attempts: Int,
        pause: () async -> Void,
        find: () async -> Outcome<T>
    ) async -> Outcome<T> {
        var last: Error = PrivacyScreenError.windowsNotListed([])
        let total = max(1, attempts)
        for attempt in 0..<total {
            switch await find() {
            case let .done(value):
                return .done(value)
            case let .again(error):
                last = error
            }
            if attempt + 1 < total { await pause() }
        }
        return .again(last)
    }
}
