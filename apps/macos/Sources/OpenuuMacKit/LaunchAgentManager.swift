import Foundation
import OpenuuMacCore

public enum LaunchAgentError: Error, LocalizedError {
    case missingHostdExecutable(URL)
    case launchctlFailed(Int32, String)
    case stillRunning(Int32)

    private static func why(_ code: Int32) -> String { code < 0 ? "系统没有响应" : "系统错误 \(code)" }

    public var errorDescription: String? {
        switch self {
        case .missingHostdExecutable(let url):
            return "未找到 openuu-hostd 可执行文件：\(url.path)"
        // These two are shown to the person as they stand.
        case .launchctlFailed(let code, _):
            return "后台服务没能启动（\(Self.why(code))）。请重启这台 Mac 再试"
        case .stillRunning(let code):
            // Opening the app again retires the agent that was left installed.
            return "后台服务没能停下（\(Self.why(code))）。请重启这台 Mac，再打开 OpenUU"
        }
    }
}

public struct LaunchAgentManager: Sendable {
    public let label: String

    /// Label used by pre-rename (rsdesk) installs. Its agent may still be
    /// loaded with KeepAlive, which would run a second hostd that fights the
    /// new one over the same device id — boot it out and drop the plist.
    private static let legacyLabel = "dev.rsdesk.hostd"

    /// Where launchd looks for agents, where the service keeps its files, and how launchd is told.
    private let agents: URL
    private let dataDir: URL
    /// Seconds that installing or stopping may wait for launchd altogether.
    private let patience: TimeInterval
    private let launchctl: @Sendable ([String], TimeInterval) -> (status: Int32, stderr: String)

    public init(label: String = "dev.openuu.hostd") {
        self.init(
            label: label,
            agents: LaunchAgentPathResolver.plistURL().deletingLastPathComponent(),
            dataDir: FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
                .appendingPathComponent("openuu", isDirectory: true),
            launchctl: { LaunchAgentManager.run($0, $1) }
        )
    }

    init(label: String = "dev.openuu.hostd", agents: URL, dataDir: URL, patience: TimeInterval = 40,
         launchctl: @escaping @Sendable ([String], TimeInterval) -> (status: Int32, stderr: String)) {
        self.label = label
        self.agents = agents
        self.dataDir = dataDir
        self.patience = patience
        self.launchctl = launchctl
    }

    private func agentURL(_ label: String) -> URL {
        agents.appendingPathComponent("\(label).plist", isDirectory: false)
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
        FileManager.default.fileExists(atPath: agentURL(label).path)
    }

    /// A replaced app leaves its old service running from files that are gone. macOS cannot tie that
    /// process to this copy, so permissions granted to OpenUU never reach it until it restarts.
    /// While sharing is on there must be an agent. Another open copy of the app can have removed it
    /// at the moment sharing was turned on.
    public func isOutdated(sharing: Bool, bundle: Bundle = .main, plistURL: URL? = nil) -> Bool {
        let plist = plistURL ?? agentURL(label)
        guard let expected = try? render(bundle: bundle) else { return false }
        guard let installed = try? String(contentsOf: plist, encoding: .utf8) else { return sharing }
        return installed != expected
    }

    /// Whether launchd has no such job, because something switched it off or stopped it. A launchd
    /// that does not answer says nothing either way.
    public var isStopped: Bool {
        Self.isGone(ask(["print", "gui/\(getuid())/\(label)"], by: .now + .seconds(5)).status)
    }

    /// What `launchctl print` says of a job (113), or a domain (112), that launchd does not have.
    private static func isGone(_ status: Int32) -> Bool { status == 113 || status == 112 }

    public func installAndStart(bundle: Bundle = .main) throws {
        let plist = try render(bundle: bundle)
        try FileManager.default.createDirectory(at: dataDir, withIntermediateDirectories: true)

        let plistURL = agentURL(label)
        try FileManager.default.createDirectory(at: agents, withIntermediateDirectories: true)

        try plist.write(to: plistURL, atomically: true, encoding: .utf8)

        let end = ContinuousClock.now + .seconds(patience)
        let domain = "gui/\(getuid())", service = "\(domain)/\(label)"
        cleanLegacyAgent(domain: domain, by: end)
        // A tool that removes startup items can leave the service switched off, and launchd then
        // refuses every start of it. Installing means that it is wanted.
        _ = ask(["enable", service], by: end)
        // 3: there was no service to end.
        let ending = ask(["bootout", service], by: end).status != 3
        var res = ask(["bootstrap", domain, plistURL.path], by: end)
        // launchd refuses the new job until the previous one has put windows back and ended, for
        // which the agent allows 20 seconds. With none to end, another try changes little. The last
        // try is left a second to answer.
        let retryUntil = ending ? end - .seconds(1) : min(end, .now + .seconds(1))
        while res.status > 0, .now + .milliseconds(300) < retryUntil {
            Thread.sleep(forTimeInterval: 0.3)
            res = ask(["bootstrap", domain, plistURL.path], by: end)
        }
        if res.status != 0 {
            throw LaunchAgentError.launchctlFailed(res.status, res.stderr)
        }
    }

    public func stopAndUninstall() throws {
        let end = ContinuousClock.now + .seconds(patience)
        let domain = "gui/\(getuid())", service = "\(domain)/\(label)"
        cleanLegacyAgent(domain: domain, by: end)
        let ended = ask(["bootout", service], by: end).status
        // The service may be sharing this Mac: it is not forgotten before launchd says that it is
        // gone. 36: it is being removed.
        if ended != 0, ended != 36, !Self.isGone(ask(["print", service], by: end).status) {
            throw LaunchAgentError.stillRunning(ended)
        }
        let plistURL = agentURL(label)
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
    private func cleanLegacyAgent(domain: String, by end: ContinuousClock.Instant) {
        guard label != Self.legacyLabel else { return }
        _ = ask(["bootout", "\(domain)/\(Self.legacyLabel)"], by: end)
        let legacyPlist = agentURL(Self.legacyLabel)
        if FileManager.default.fileExists(atPath: legacyPlist.path) {
            try? FileManager.default.removeItem(at: legacyPlist)
        }
    }

    /// launchctl with what is left until `end`. The window waits for the whole of an install or a
    /// stop, so one limit is for all its commands together.
    private func ask(_ args: [String], by end: ContinuousClock.Instant) -> (status: Int32, stderr: String) {
        let left = (end - .now) / .seconds(1)
        return left > 0 ? launchctl(args, left) : (-1, "no time left")
    }

    /// Gives up on a command that does not return, after `limit` seconds.
    static func run(_ args: [String], _ limit: TimeInterval,
                    executable: String = "/bin/launchctl") -> (status: Int32, stderr: String) {
        let proc = Process()
        proc.executableURL = URL(fileURLWithPath: executable)
        proc.arguments = args
        let errPipe = Pipe()
        proc.standardError = errPipe
        proc.standardOutput = FileHandle.nullDevice
        let ended = DispatchSemaphore(value: 0)
        proc.terminationHandler = { _ in ended.signal() }
        do {
            try proc.run()
        } catch {
            return (-1, error.localizedDescription)
        }
        guard ended.wait(timeout: .now() + limit) == .success else {
            proc.terminate()
            return (-1, "no answer")
        }
        // A signal's number is not an exit status.
        guard proc.terminationReason == .exit else { return (-1, "killed") }
        let errData = errPipe.fileHandleForReading.readDataToEndOfFile()
        return (proc.terminationStatus, String(data: errData, encoding: .utf8) ?? "")
    }
}
