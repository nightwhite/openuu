import Foundation
import RSDeskMacCore

public enum LaunchAgentError: Error, LocalizedError {
    case missingHostdExecutable(URL)
    case launchctlFailed(Int32, String)

    public var errorDescription: String? {
        switch self {
        case .missingHostdExecutable(let url):
            return "未找到 rsdesk-hostd 可执行文件：\(url.path)"
        case .launchctlFailed(let code, let detail):
            return "launchctl 执行失败（\(code)）：\(detail)"
        }
    }
}

public struct LaunchAgentManager: Sendable {
    public let label: String

    public init(label: String = "dev.rsdesk.hostd") {
        self.label = label
    }

    public func installAndStart(bundle: Bundle = .main) throws {
        guard let hostdURL = bundle.url(forAuxiliaryExecutable: "rsdesk-hostd") else {
            throw LaunchAgentError.missingHostdExecutable(bundle.bundleURL)
        }
        let appSupport = FileManager.default
            .urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
            .appendingPathComponent("RSDesk", isDirectory: true)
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
        _ = runLaunchctl(["bootout", "\(domain)/\(label)"])
        let res = runLaunchctl(["bootstrap", domain, plistURL.path])
        if res.status != 0 {
            throw LaunchAgentError.launchctlFailed(res.status, res.stderr)
        }
    }

    public func stopAndUninstall() throws {
        let domain = "gui/\(getuid())"
        _ = runLaunchctl(["bootout", "\(domain)/\(label)"])
        let plistURL = LaunchAgentPathResolver.plistURL(label: label)
        if FileManager.default.fileExists(atPath: plistURL.path) {
            try FileManager.default.removeItem(at: plistURL)
        }
        let appSupport = FileManager.default
            .urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
            .appendingPathComponent("RSDesk", isDirectory: true)
        let sockURL = appSupport.appendingPathComponent("hostd.sock")
        if FileManager.default.fileExists(atPath: sockURL.path) {
            try? FileManager.default.removeItem(at: sockURL)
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
