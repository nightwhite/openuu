import AppKit

enum AppInstallerError: LocalizedError {
    case notInstalled, otherApp, remoteApp, intelApp

    var errorDescription: String? {
        switch self {
        case .notInstalled: "OpenUU 需要安装到「应用程序」才能共享这台 Mac"
        case .otherApp: "「应用程序」里有另一款同名的 OpenUU，请先给它改名"
        case .remoteApp: "请打开 OpenUU 来共享这台 Mac"
        case .intelApp: "这是 Intel 版 OpenUU，这台 Mac 请用苹果芯片版"
        }
    }
}

/// Sharing runs a background service from inside the app, so the app needs a place where it stays.
/// Finder refuses to replace a copy whose service is running, so a newer copy installs itself.
@MainActor
enum AppInstaller {
    /// Whether this copy may run the service. If not, offers to install it. The installed copy then
    /// opens and this one quits. Opening the same or an older download again leads to the installed copy.
    static func ready() -> Bool {
        let app = Bundle.main.bundleURL, instead = installedInstead(of: app)
        if instead == nil, isInstalled(app), !isForeign(app) { return true }
        do {
            // An Intel copy on Apple silicon only leads to the right copy. It neither installs nor shares.
            if isForeign(app), instead.map({ isForeign($0) }) ?? true { throw AppInstallerError.intelApp }
            let target = try instead ?? folder().appendingPathComponent("OpenUU.app")
            let done = isInstalled(target, sameOrNewerThan: app)
            let question = NSAlert()
            question.messageText = done ? "请打开「应用程序」里的 OpenUU" : "把 OpenUU 安装到「应用程序」？"
            question.informativeText = done
                ? "那里已经装好\(isForeign(app) ? "苹果芯片版" : "同样或更新的版本")。请用它共享这台 Mac，配对和设置保持不变。"
                : "共享这台 Mac 时，OpenUU 需要放在固定位置。安装会替换那里已有的 OpenUU 并重新打开，配对和设置保持不变。"
            question.addButton(withTitle: done ? "打开" : "安装并重新打开")
            question.addButton(withTitle: done ? "取消" : "暂不安装")
            NSApp.activate()
            guard question.runModal() == .alertFirstButtonReturn else { return false }
            if !done { try install(app, to: target) }
            open(target, replaced: !done)
        } catch {
            let failure = NSAlert()
            failure.messageText = "没能安装 OpenUU"
            failure.informativeText = error.localizedDescription
            failure.runModal()
        }
        return false
    }

    static func isInstalled(_ app: URL) -> Bool {
        FileManager.default.urls(for: .applicationDirectory, in: [.localDomainMask, .userDomainMask])
            .contains { app.path.hasPrefix($0.path + "/") }
    }

    /// The shared installed copy, if `app` is another copy that is no newer. That one must neither
    /// take over the service nor be installed for this account only.
    static func installedInstead(of app: URL, shared: URL = URL(fileURLWithPath: "/Applications/OpenUU.app")) -> URL? {
        let isShared = app.path.caseInsensitiveCompare(shared.path) == .orderedSame
        return !isShared && isInstalled(shared, sameOrNewerThan: app) ? shared : nil
    }

    /// The kind of Mac this is, even while an Intel copy runs translated on Apple silicon.
    static let native: Int = {
        var arm: Int32 = 0, size = MemoryLayout<Int32>.size
        sysctlbyname("hw.optional.arm64", &arm, &size, nil, 0)
        return arm == 1 ? NSBundleExecutableArchitectureARM64 : NSBundleExecutableArchitectureX86_64
    }()

    /// Whether `app` is made only for the other kind of Mac. Both packages share one identifier.
    static func isForeign(_ app: URL, on cpu: Int = native) -> Bool {
        let cpus = CFBundleCopyExecutableArchitecturesForURL(app as CFURL) as? [Int] ?? []
        return !cpus.isEmpty && !cpus.contains(cpu)
    }

    /// Whether `target` holds the same app as `app`, packaged no earlier and ready to be used there.
    static func isInstalled(_ target: URL, sameOrNewerThan app: URL, on cpu: Int = native) -> Bool {
        let fits = !isForeign(target, on: cpu), foreign = isForeign(app, on: cpu)
        let installed = info(target), app = info(app)
        guard installed.id == app.id, let build = installed.build, let other = app.build else { return false }
        // The copy made for this Mac wins, whatever the builds. An Intel Mac cannot even open the other.
        if fits == foreign { return fits }
        switch build.compare(other, options: .numeric) {
        case .orderedAscending: return false
        case .orderedDescending: return true
        // A download unpacked right there is still marked as one, so macOS runs it from a temporary
        // place and it never finds itself installed. Installing it over itself removes the mark.
        case .orderedSame: return getxattr(target.path, "com.apple.quarantine", nil, 0, 0, 0) < 0
        }
    }

    /// Read from the file, because `Bundle` keeps what it saw before a copy was replaced.
    private static func info(_ app: URL) -> (id: String?, build: String?) {
        let info = NSDictionary(contentsOf: app.appendingPathComponent("Contents/Info.plist"))
        return (info?["CFBundleIdentifier"] as? String, info?["CFBundleVersion"] as? String)
    }

    static func install(_ app: URL, to target: URL) throws {
        let files = FileManager.default
        let exists = files.fileExists(atPath: target.path)
        if exists, info(target).id != info(app).id { throw AppInstallerError.otherApp }
        let copy = target.deletingLastPathComponent().appendingPathComponent(".OpenUU-\(UUID().uuidString).app")
        defer { try? files.removeItem(at: copy) }
        try files.copyItem(at: app, to: copy)
        // The person has already allowed this download to run. While it is still marked as one,
        // macOS would run the installed copy from a temporary place again.
        for path in [""] + (try files.subpathsOfDirectory(atPath: copy.path)) {
            removexattr(copy.appendingPathComponent(path).path, "com.apple.quarantine", XATTR_NOFOLLOW)
        }
        if exists { _ = try files.replaceItemAt(target, withItemAt: copy) } else { try files.moveItem(at: copy, to: target) }
    }

    /// The shared folder needs an administrator, so other accounts use their own.
    private static func folder() throws -> URL {
        let files = FileManager.default
        let shared = URL(fileURLWithPath: "/Applications")
        if files.isWritableFile(atPath: shared.path) { return shared }
        return try files.url(for: .applicationDirectory, in: .userDomainMask, appropriateFor: nil, create: true)
    }

    /// Opens the installed copy and quits this one.
    private static func open(_ app: URL, replaced: Bool) {
        let configuration = NSWorkspace.OpenConfiguration()
        // Both copies share one identifier. macOS could pick this running one, which then quits.
        configuration.allowsRunningApplicationSubstitution = false
        if replaced {
            for window in NSRunningApplication.runningApplications(withBundleIdentifier: "dev.openuu.app")
            where window != .current && window.executableURL?.lastPathComponent == "openuu" {
                window.terminate()
            }
            // The earlier service counts as a running OpenUU, which would only be brought forward.
            configuration.createsNewApplicationInstance = true
        }
        NSWorkspace.shared.openApplication(at: app, configuration: configuration) { opened, _ in
            let started = opened != nil
            Task { @MainActor in
                if started { NSApp.terminate(nil) } else { NSWorkspace.shared.activateFileViewerSelecting([app]) }
            }
        }
    }
}
