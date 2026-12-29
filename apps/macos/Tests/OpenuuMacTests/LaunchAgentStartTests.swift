import Foundation
import Testing
@testable import OpenuuMacKit

/// Stands in for launchctl. A service that someone switched off refuses every start until it is
/// switched on again, as launchd does.
private final class FakeLaunchd: @unchecked Sendable {
    private let lock = NSLock()
    private var off: Bool
    private var refusals: Int
    private let running: Bool
    private let hangs: Bool
    /// Every command takes all the time it is given.
    private let stuck: Bool
    private let bootout: Int32?
    private let print: Int32
    /// What launchctl needs to answer: a command given less is given up.
    private let needs: TimeInterval
    private var calls: [[String]] = []
    private var given: [TimeInterval] = []

    init(switchedOff: Bool = false, running: Bool = false, refusals: Int = 0, hangs: Bool = false,
         stuck: Bool = false, bootout: Int32? = nil, print: Int32 = 113, needs: TimeInterval = 0) {
        off = switchedOff
        self.running = running
        self.refusals = refusals
        self.hangs = hangs
        self.stuck = stuck
        self.bootout = bootout
        self.print = print
        self.needs = needs
    }

    var asked: [[String]] { lock.withLock { calls } }
    var limits: [TimeInterval] { lock.withLock { given } }
    var starts: Int { asked.count { $0.first == "bootstrap" } }

    func run(_ args: [String], _ limit: TimeInterval) -> (status: Int32, stderr: String) {
        lock.withLock {
            calls.append(args)
            given.append(limit)
        }
        if stuck {
            Thread.sleep(forTimeInterval: limit)
            return (-1, "no answer")
        }
        if limit < needs { return (-1, "no answer") }
        return lock.withLock {
            switch args.first {
            case "enable": off = false
            case "bootout": return (bootout ?? (running ? 0 : 3), "")
            case "print": return (print, "")
            case "bootstrap":
                if hangs { return (-1, "no answer") }
                if off || refusals > 0 {
                    refusals -= 1
                    return (5, "Bootstrap failed: 5: Input/output error")
                }
            default: break
            }
            return (0, "")
        }
    }
}

/// An app with a service in it, and folders for its agent and data, away from the real ones.
private struct Install {
    let root: URL
    let bundle: Bundle

    init() throws {
        let files = FileManager.default
        root = files.temporaryDirectory.appendingPathComponent("openuu-start-\(UUID().uuidString)")
        let macOS = root.appendingPathComponent("OpenUU.app/Contents/MacOS")
        try files.createDirectory(at: macOS, withIntermediateDirectories: true)
        try Data().write(to: macOS.appendingPathComponent("openuu-hostd"))
        try files.setAttributes([.posixPermissions: 0o755],
                                ofItemAtPath: macOS.appendingPathComponent("openuu-hostd").path)
        bundle = try #require(Bundle(url: root.appendingPathComponent("OpenUU.app")))
    }

    var agent: URL { root.appendingPathComponent("LaunchAgents/dev.openuu.hostd.plist") }

    func manager(_ launchd: FakeLaunchd, patience: TimeInterval = 40) -> LaunchAgentManager {
        LaunchAgentManager(agents: root.appendingPathComponent("LaunchAgents"),
                           dataDir: root.appendingPathComponent("data"),
                           patience: patience,
                           launchctl: { launchd.run($0, $1) })
    }

    func remove() { try? FileManager.default.removeItem(at: root) }
}

private func failure(_ install: Install, _ launchd: FakeLaunchd, patience: TimeInterval = 40) throws -> String {
    do {
        try install.manager(launchd, patience: patience).installAndStart(bundle: install.bundle)
    } catch {
        return error.localizedDescription
    }
    return ""
}

@Test func aServiceSomeoneSwitchedOffStartsWhenItIsWantedAgain() throws {
    let install = try Install()
    defer { install.remove() }
    let launchd = FakeLaunchd(switchedOff: true)
    #expect(try failure(install, launchd) == "")
    let service = "gui/\(getuid())/dev.openuu.hostd"
    let enabled = launchd.asked.firstIndex(of: ["enable", service])
    let started = launchd.asked.firstIndex { $0.first == "bootstrap" }
    #expect(enabled != nil && started != nil && enabled! < started!)
}

@Test func aServiceThatCannotStartSaysSoAtOnceWhereNoneWasRunning() throws {
    let install = try Install()
    defer { install.remove() }
    let launchd = FakeLaunchd(refusals: .max)
    let began = ContinuousClock.now
    #expect(try failure(install, launchd) == "后台服务没能启动（系统错误 5）。请重启这台 Mac 再试")
    #expect(ContinuousClock.now - began < .seconds(3))
}

@Test func theServiceThatIsStillEndingIsWaitedFor() throws {
    let install = try Install()
    defer { install.remove() }
    let launchd = FakeLaunchd(running: true, refusals: 8)
    #expect(try failure(install, launchd) == "")
    #expect(launchd.starts == 9)
    // Longer than the 20 seconds the agent allows the old one for ending.
    #expect(launchd.limits.allSatisfy { $0 <= 40 } && launchd.limits.first! > 25)
}

@Test func aServiceThatKeepsBeingRefusedIsReportedAsRefused() throws {
    let install = try Install()
    defer { install.remove() }
    let launchd = FakeLaunchd(running: true, refusals: .max, needs: 0.5)
    #expect(try failure(install, launchd, patience: 3) == "后台服务没能启动（系统错误 5）。请重启这台 Mac 再试")
}

@Test func aLaunchdThatDoesNotAnswerIsNotAskedAgain() throws {
    let install = try Install()
    defer { install.remove() }
    let launchd = FakeLaunchd(running: true, hangs: true)
    #expect(try failure(install, launchd) == "后台服务没能启动（系统没有响应）。请重启这台 Mac 再试")
    #expect(launchd.starts == 1)
}

@Test func aLaunchdThatIsStuckGetsOneLimitForEverything() throws {
    let install = try Install()
    defer { install.remove() }
    let manager = install.manager(FakeLaunchd(stuck: true), patience: 1)
    let began = ContinuousClock.now
    #expect(throws: (any Error).self) { try manager.installAndStart(bundle: install.bundle) }
    #expect(ContinuousClock.now - began < .seconds(2))
}

@Test func aServiceLaunchdDoesNotConfirmAsStoppedIsNotForgotten() throws {
    let install = try Install()
    defer { install.remove() }
    try install.manager(FakeLaunchd()).installAndStart(bundle: install.bundle)
    for (launchd, message) in [
        (FakeLaunchd(bootout: -1, print: -1), "后台服务没能停下（系统没有响应）。请重启这台 Mac，再打开 OpenUU"),
        (FakeLaunchd(bootout: 5, print: 0), "后台服务没能停下（系统错误 5）。请重启这台 Mac，再打开 OpenUU"),
        // Only "no such job" says that it is gone, not every failure.
        (FakeLaunchd(bootout: 5, print: 1), "后台服务没能停下（系统错误 5）。请重启这台 Mac，再打开 OpenUU"),
    ] {
        let failure = #expect(throws: (any Error).self) { try install.manager(launchd).stopAndUninstall() }
        #expect(failure?.localizedDescription == message)
        #expect(FileManager.default.fileExists(atPath: install.agent.path))
    }
    try install.manager(FakeLaunchd()).stopAndUninstall()
    #expect(!FileManager.default.fileExists(atPath: install.agent.path))
}

@Test func aServiceLaunchdNoLongerHasIsSeenAsStopped() throws {
    let install = try Install()
    defer { install.remove() }
    // 112: there is no such domain, and so no job in it either.
    #expect(install.manager(FakeLaunchd(print: 113)).isStopped)
    #expect(install.manager(FakeLaunchd(print: 112)).isStopped)
    #expect(!install.manager(FakeLaunchd(print: 0)).isStopped)
    #expect(!install.manager(FakeLaunchd(print: 1)).isStopped)
    // A launchd that does not answer says nothing either way.
    #expect(!install.manager(FakeLaunchd(print: -1)).isStopped)
}

@Test func aCommandThatDoesNotReturnIsGivenUp() {
    let began = ContinuousClock.now
    let result = LaunchAgentManager.run(["10"], 0.3, executable: "/bin/sleep")
    #expect(result.status == -1 && result.stderr == "no answer")
    let took = ContinuousClock.now - began
    #expect(took >= .milliseconds(250) && took < .seconds(3))
}

@Test func aCommandThatEndsGivesItsStatusAndItsWords() {
    let result = LaunchAgentManager.run(["-c", "printf words >&2; exit 3"], 5, executable: "/bin/sh")
    #expect(result.status == 3 && result.stderr == "words")
}

@Test func aCommandThatIsKilledHasNoStatus() {
    let result = LaunchAgentManager.run(["-c", "kill -9 $$"], 5, executable: "/bin/sh")
    #expect(result.status == -1)
}

/// Stands in for the system's prompt: it answers once, and dismissing it answers no.
private final class FakePrompt: @unchecked Sendable {
    private let lock = NSLock()
    private var reply: (@Sendable (Bool) -> Void)?
    private var given = false

    var dismissed: Bool { lock.withLock { given } }

    func show(_ reply: @escaping @Sendable (Bool) -> Void) {
        let gone = lock.withLock {
            self.reply = reply
            return given
        }
        if gone { answer(false) }
    }

    func answer(_ approved: Bool) {
        let waiting = lock.withLock {
            defer { reply = nil }
            return reply
        }
        waiting?(approved)
    }

    func dismiss() {
        lock.withLock { given = true }
        answer(false)
    }
}

@Test func anOwnerPromptNobodyAnswersIsGivenUp() async {
    let prompt = FakePrompt()
    let approved = await MacOwnerBiometrics.answer(within: 0.2, giveUp: { prompt.dismiss() }) { reply in
        prompt.show(reply)
        // Somebody comes back long after.
        DispatchQueue.global().asyncAfter(deadline: .now() + 3) { prompt.answer(true) }
    }
    #expect(!approved)
    for _ in 0..<100 where !prompt.dismissed { try? await Task.sleep(for: .milliseconds(20)) }
    #expect(prompt.dismissed)
}

@Test(arguments: [true, false]) func anOwnerPromptOnASystemThatHangsIsGivenUp(whileAsking: Bool) async {
    let prompt = FakePrompt()
    let began = ContinuousClock.now
    // What shows the prompt does not return: from asking for it, or from closing it.
    let approved = await MacOwnerBiometrics.answer(within: 0.2, giveUp: {
        if !whileAsking { Thread.sleep(forTimeInterval: 4) }
        prompt.dismiss()
    }) { reply in
        if whileAsking { Thread.sleep(forTimeInterval: 4) }
        prompt.show(reply)
    }
    #expect(!approved)
    #expect(ContinuousClock.now - began < .seconds(3))
}

@Test func anOwnerPromptAnsweredInTimeIsLeftAlone() async throws {
    let prompt = FakePrompt()
    let approved = await MacOwnerBiometrics.answer(within: 0.2, giveUp: { prompt.dismiss() }) { reply in
        prompt.show(reply)
        prompt.answer(true)
    }
    try await Task.sleep(for: .milliseconds(400))
    #expect(approved)
    #expect(!prompt.dismissed)
}
