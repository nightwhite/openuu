import AppKit
@preconcurrency import ApplicationServices

/// Lists OpenUU in System Settings with an entry that matches this build, ready to be switched on.
///
/// Each request needs a new process: `CGRequestScreenCaptureAccess` asks only once per process, and the
/// system's warning helper adds an app to the list only the first time that helper warns about it.
@MainActor
public enum PermissionRequest {
    public static func run(screenCapture: Bool, bundleID: String, bridge: URL) {
        list(
            quitHelper: {
                let running = helpers()
                running.forEach { $0.terminate() }
                wait(seconds: 2) { running.allSatisfy(\.isTerminated) }
            },
            granted: {
                // macOS ignores a screen recording request from a process that has already read a refusal.
                guard let reply = output(of: bridge, ["--check-permissions"]),
                      let status = try? JSONDecoder().decode(PermissionStatus.self, from: reply) else { return nil }
                return screenCapture ? status.screenRecording : status.accessibility
            },
            forgetEntry: {
                let service = screenCapture ? "ScreenCapture" : "Accessibility"
                _ = output(of: URL(fileURLWithPath: "/usr/bin/tccutil"), ["reset", service, bundleID])
            },
            ask: {
                if screenCapture {
                    _ = CGRequestScreenCaptureAccess()
                } else {
                    let prompt = kAXTrustedCheckOptionPrompt.takeUnretainedValue() as String
                    _ = AXIsProcessTrustedWithOptions([prompt: true] as CFDictionary)
                }
            },
            waitForEntry: {
                // The helper adds the entry just before it shows its dialog. It can take five seconds to
                // start if the previous one was quit moments ago.
                wait(seconds: 10) {
                    let owners = Set(helpers().map(\.processIdentifier))
                    let windows = CGWindowListCopyWindowInfo([.optionOnScreenOnly], kCGNullWindowID) as? [[String: Any]]
                    return windows?.contains { ($0[kCGWindowOwnerPID as String] as? Int32).map(owners.contains) == true } == true
                }
            }
        )
    }

    static func list(
        quitHelper: () -> Void,
        granted: () -> Bool?,
        forgetEntry: () -> Void,
        ask: () -> Void,
        waitForEntry: () -> Void
    ) {
        // Reading the accessibility status already starts the helper, so quit an old one before that.
        quitHelper()
        // Leave the entry alone unless access is certainly missing.
        guard granted() == false else { return }
        // An entry made for an earlier signature still looks enabled but does not cover this build,
        // and its switch never updates it.
        forgetEntry()
        ask()
        waitForEntry()
        // System Settings opens next, so its dialog has nothing left to say.
        quitHelper()
    }

    private static func output(of tool: URL, _ arguments: [String]) -> Data? {
        let process = Process(), pipe = Pipe()
        process.executableURL = tool
        process.arguments = arguments
        process.standardOutput = pipe
        guard (try? process.run()) != nil else { return nil }
        return try? pipe.fileHandleForReading.readToEnd()
    }

    private static func helpers() -> [NSRunningApplication] {
        NSRunningApplication.runningApplications(withBundleIdentifier: "com.apple.accessibility.universalAccessAuthWarn")
    }

    private static func wait(seconds: Double, until done: () -> Bool) {
        let deadline = Date(timeIntervalSinceNow: seconds)
        while !done(), Date() < deadline {
            // Running applications are only updated while the main run loop runs.
            RunLoop.main.run(until: Date())
            Thread.sleep(forTimeInterval: 0.05)
        }
    }
}
