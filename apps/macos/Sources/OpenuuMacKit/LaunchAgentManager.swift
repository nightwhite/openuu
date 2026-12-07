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

    public func installAndStart(bundle: Bundle = .main) throws {
        guard let hostdURL = bundle.url(forAuxiliaryExecutable: "openuu-hostd") else {
            throw LaunchAgentError.missingHostdExecutable(bundle.bundleURL)
        }
        let appSupport = FileManager.default
            .urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
            .appendingPathComponent("openuu", isDirectory: true)
        try FileManager.default.createDirectory(at: appSupport, withIntermediateDirectories: true)

        let plistURL = LaunchAgentPathResolver.plistURL(label: label)
        try FileManager.default.createDirectory(
            at: plistURL.deletingLastPathComponent(),
            withIntermediateDirectories: true
        )

        let plist = LaunchAgentPlistBuilder.render(
            label: label,
            hostdExecutablePath: hostdURL.path,
            dataDirPath: appSupport.path
        )
        try plist.write(to: plistURL, atomically: true, encoding: .utf8)

        let domain = "gui/\(getuid())"
        cleanLegacyAgent(domain: domain)
        _ = runLaunchctl(["bootout", "\(domain)/\(label)"])
        let res = runLaunchctl(["bootstrap", domain, plistURL.path])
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
        let appSupport = FileManager.default
            .urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
            .appendingPathComponent("openuu", isDirectory: true)
        let sockURL = appSupport.appendingPathComponent("hostd.sock")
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
