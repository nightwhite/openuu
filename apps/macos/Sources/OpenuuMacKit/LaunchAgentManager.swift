import Foundation
import OpenuuMacCore

public enum LaunchAgentError: Error, LocalizedError {
    case missingHostdExecutable(URL)
    case launchctlFailed(Int32, String)

    public var errorDescription: String? {
        switch self {
        case .missingHostdExecutable(let url):
            return "未找到 openuu-hostd 可执行文件：\(url.path)"
        case .launchctlFailed(let code, let detail):
            return "launchctl 执行失败（\(code)）：\(detail)"
        }
    }
}

public struct LaunchAgentManager: Sendable {
    public let label: String

    /// Label used by pre-rename (rsdesk) installs. Its agent may still be
    /// loaded with KeepAlive, which would run a second hostd that fights the
    /// new one over the same device id — boot it out and drop the plist.
    private static let legacyLabel = "dev.rsdesk.hostd"

    public init(label: String = "dev.openuu.hostd") {
        self.label = label
    }

    private var dataDir: URL {
        FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
            .appendingPathComponent("openuu", isDirectory: true)
    }

    /// The agent this copy of the app would install. It names the exact file, so it differs once the app is replaced.
    func render(bundle: Bundle) throws -> String {
        guard let hostdURL = bundle.url(forAuxiliaryExecutable: "openuu-hostd") else {
            throw LaunchAgentError.missingHostdExecutable(bundle.bundleURL)
        }
        let file = try FileManager.default.attributesOfItem(atPath: hostdURL.path)
        let modified = (file[.modificationDate] as? Date)?.timeIntervalSince1970 ?? 0
        return LaunchAgentPlistBuilder.render(
            label: label,
            hostdExecutablePath: hostdURL.path,
            dataDirPath: dataDir.path,
            installedFile: "\(file[.systemFileNumber] ?? 0) \(Int(modified))"
        )
    }

    public var isInstalled: Bool {
        FileManager.default.fileExists(atPath: LaunchAgentPathResolver.plistURL(label: label).path)
    }

    /// A replaced app leaves its old service running from files that are gone. macOS cannot tie that
    /// process to this copy, so permissions granted to OpenUU never reach it until it restarts.
    /// While sharing is on there must be an agent. Another open copy of the app can have removed it
    /// at the moment sharing was turned on.
    public func isOutdated(sharing: Bool, bundle: Bundle = .main, plistURL: URL? = nil) -> Bool {
        let plist = plistURL ?? LaunchAgentPathResolver.plistURL(label: label)
        guard let expected = try? render(bundle: bundle) else { return false }
        guard let installed = try? String(contentsOf: plist, encoding: .utf8) else { return sharing }
        return installed != expected
    }

    public func installAndStart(bundle: Bundle = .main) throws {
        let plist = try render(bundle: bundle)
        try FileManager.default.createDirectory(at: dataDir, withIntermediateDirectories: true)

        let plistURL = LaunchAgentPathResolver.plistURL(label: label)
        try FileManager.default.createDirectory(
            at: plistURL.deletingLastPathComponent(),
            withIntermediateDirectories: true
        )

        try plist.write(to: plistURL, atomically: true, encoding: .utf8)

        let domain = "gui/\(getuid())"
        cleanLegacyAgent(domain: domain)
        _ = runLaunchctl(["bootout", "\(domain)/\(label)"])
        var res = runLaunchctl(["bootstrap", domain, plistURL.path])
        // launchd refuses the new job until the previous one has put windows back and ended, for
        // which the agent allows 20 seconds.
        for _ in 0..<70 where res.status != 0 {
            Thread.sleep(forTimeInterval: 0.3)
            res = runLaunchctl(["bootstrap", domain, plistURL.path])
        }
        if res.status != 0 {
            throw LaunchAgentError.launchctlFailed(res.status, res.stderr)
        }
    }

    public func stopAndUninstall() throws {
        let domain = "gui/\(getuid())"
        cleanLegacyAgent(domain: domain)
        _ = runLaunchctl(["bootout", "\(domain)/\(label)"])
        let plistURL = LaunchAgentPathResolver.plistURL(label: label)
        if FileManager.default.fileExists(atPath: plistURL.path) {
            try FileManager.default.removeItem(at: plistURL)
        }
        let sockURL = dataDir.appendingPathComponent("hostd.sock")
        if FileManager.default.fileExists(atPath: sockURL.path) {
            try? FileManager.default.removeItem(at: sockURL)
        }
    }

    /// Best-effort removal of the rsdesk-era agent. Never throws: a leftover
    /// legacy plist must not block install/stop of the current agent.
    private func cleanLegacyAgent(domain: String) {
        guard label != Self.legacyLabel else { return }
        _ = runLaunchctl(["bootout", "\(domain)/\(Self.legacyLabel)"])
        let legacyPlist = LaunchAgentPathResolver.plistURL(label: Self.legacyLabel)
        if FileManager.default.fileExists(atPath: legacyPlist.path) {
            try? FileManager.default.removeItem(at: legacyPlist)
        }
    }

    private func runLaunchctl(_ args: [String]) -> (status: Int32, stderr: String) {
        let proc = Process()
        proc.executableURL = URL(fileURLWithPath: "/bin/launchctl")
        proc.arguments = args
        let errPipe = Pipe()
        proc.standardError = errPipe
        proc.standardOutput = Pipe()
        do {
            try proc.run()
            proc.waitUntilExit()
            let errData = errPipe.fileHandleForReading.readDataToEndOfFile()
            return (proc.terminationStatus, String(data: errData, encoding: .utf8) ?? "")
        } catch {
            return (-1, error.localizedDescription)
        }
    }
}
