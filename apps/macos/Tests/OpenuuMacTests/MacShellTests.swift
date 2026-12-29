import Foundation
import Testing
@testable import OpenuuMacCore
@testable import OpenuuMacKit

@Test func iceConfigurationSeparatesAllFromExplicitRelay() {
    let stun = ["stun:stun.example.com:3478"]
    let turn = ["turns:turn.example.com:5349"]

    let directCfg = WebRtcConfigurationBuilder.build(policy: .all, stunUrls: stun, turnUrls: turn)
    #expect(directCfg.policy == .all)
    #expect(directCfg.iceServers == stun)

    let relayCfg = WebRtcConfigurationBuilder.build(policy: .relay, stunUrls: stun, turnUrls: turn)
    #expect(relayCfg.policy == .relay)
    #expect(relayCfg.iceServers == turn)
}

@Test func launchAgentPlistIncludesHostdLabelAndKeepAlive() {
    let plist = LaunchAgentPlistBuilder.render(
        label: "dev.openuu.hostd",
        hostdExecutablePath: "/Applications/openuu.app/Contents/MacOS/openuu-hostd",
        dataDirPath: "/Users/example/Library/Application Support/openuu",
        installedFile: "42 1700000000"
    )
    #expect((try? PropertyListSerialization.propertyList(from: Data(plist.utf8), format: nil)) is [String: Any])
    #expect(plist.contains("dev.openuu.hostd"))
    #expect(plist.contains("<key>KeepAlive</key><true/>"))
    #expect(plist.contains("openuu-hostd"))
    // Without this macOS throttles the service, and remote input lags on a busy Mac.
    #expect(plist.contains("<key>ProcessType</key><string>Interactive</string>"))
    // Sharing off removes the agent, so nothing would put back the windows a killed service left.
    #expect(plist.contains("<key>ExitTimeOut</key><integer>20</integer>"))
}

@Test func launchAgentBelongsToTheAppSoMacOSNamesOpenUU() throws {
    let plist = LaunchAgentPlistBuilder.render(
        label: "dev.openuu.hostd",
        hostdExecutablePath: "/Applications/openuu.app/Contents/MacOS/openuu-hostd",
        dataDirPath: "/Users/example/Library/Application Support/openuu",
        installedFile: "42 1700000000"
    )
    let agent = try PropertyListSerialization.propertyList(from: Data(plist.utf8), format: nil) as? [String: Any]
    // Without it the local network question names openuu-hostd and shows no reason.
    #expect(agent?["AssociatedBundleIdentifiers"] as? [String] == ["dev.openuu.app"])
}

@Test func annexBNaluParserExtractsSpsPpsAndSliceUnits() {
    // 4-byte start code (SPS 0x67), 3-byte start code (PPS 0x68), 4-byte start code (IDR 0x65)
    let stream = Data([
        0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x1F,
        0x00, 0x00, 0x01, 0x68, 0xEE, 0x3C, 0x80,
        0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84,
    ])
    let nalus = AnnexBNaluParser.splitUnits(stream)
    #expect(nalus.count == 3)
    #expect(nalus[0].first == 0x67)
    #expect(nalus[1].first == 0x68)
    #expect(nalus[2].first == 0x65)
    #expect(AnnexBNaluParser.splitUnits(Data([0x00, 0x01, 0x02])).isEmpty)
}

@Test func launchAgentManagerResolvesStandardUserAgentPlistPath() {
    let home = URL(fileURLWithPath: "/Users/example", isDirectory: true)
    let url = LaunchAgentPathResolver.plistURL(label: "dev.openuu.hostd", homeDirectory: home)
    #expect(url.path == "/Users/example/Library/LaunchAgents/dev.openuu.hostd.plist")
}

@Test func serviceIsOutdatedOnceTheAppFilesAreReplacedOrMoved() throws {
    let files = FileManager.default
    let root = files.temporaryDirectory.appendingPathComponent("openuu-agent-\(UUID().uuidString)")
    defer { try? files.removeItem(at: root) }
    func app(_ folder: String, _ content: String) throws -> Bundle {
        let macOS = root.appendingPathComponent("\(folder)/OpenUU.app/Contents/MacOS")
        try files.createDirectory(at: macOS, withIntermediateDirectories: true)
        let hostd = macOS.appendingPathComponent("openuu-hostd")
        try Data(content.utf8).write(to: hostd)
        try files.setAttributes([.posixPermissions: 0o755, .modificationDate: Date(timeIntervalSince1970: 1)], ofItemAtPath: hostd.path)
        return try #require(Bundle(url: root.appendingPathComponent("\(folder)/OpenUU.app")))
    }
    let manager = LaunchAgentManager(), agent = root.appendingPathComponent("agent.plist")
    let first = try app("Applications", "old")
    // Without a service there is nothing to replace, unless sharing is on and needs one.
    #expect(!manager.isOutdated(sharing: false, bundle: first, plistURL: agent))
    #expect(manager.isOutdated(sharing: true, bundle: first, plistURL: agent))
    try manager.render(bundle: first).write(to: agent, atomically: true, encoding: .utf8)
    #expect(!manager.isOutdated(sharing: true, bundle: first, plistURL: agent))
    // Same path, same version and same date, but the service still runs from the removed file.
    try files.removeItem(at: first.bundleURL)
    #expect(manager.isOutdated(sharing: true, bundle: try app("Applications", "old"), plistURL: agent))
    #expect(manager.isOutdated(sharing: true, bundle: try app("Elsewhere", "old"), plistURL: agent))
}

@MainActor
@Test func installingReplacesAnEarlierCopyButNotAnotherApp() throws {
    let files = FileManager.default
    let base = files.temporaryDirectory.appendingPathComponent("openuu-install-\(UUID().uuidString)")
    defer { try? files.removeItem(at: base) }
    func app(_ folder: String, id: String, version: String, build: String = "1", cpu: Int? = nil) throws -> URL {
        let app = base.appendingPathComponent("\(folder)/OpenUU.app"), contents = app.appendingPathComponent("Contents")
        try files.createDirectory(at: contents.appendingPathComponent("MacOS"), withIntermediateDirectories: true)
        if let cpu {
            let header = [UInt32(0xfeed_facf), UInt32(cpu)].withUnsafeBytes { Data($0) }
            try (header + Data(count: 4096)).write(to: contents.appendingPathComponent("MacOS/OpenUU"))
        }
        try (["CFBundleIdentifier": id, "CFBundleVersion": build] as NSDictionary).write(to: contents.appendingPathComponent("Info.plist"))
        try version.write(to: contents.appendingPathComponent("version"), atomically: true, encoding: .utf8)
        return app
    }
    func version(_ app: URL) throws -> String { try String(contentsOf: app.appendingPathComponent("Contents/version"), encoding: .utf8) }
    func isMarkedAsDownload(_ url: URL) -> Bool { getxattr(url.path, "com.apple.quarantine", nil, 0, 0, 0) >= 0 }

    let download = try app("Downloads", id: "dev.openuu.app", version: "new"), mark = Array("00c3;0;Safari;".utf8)
    // An earlier copy that was dragged into Applications carries the mark as well.
    let dragged = try app("Dragged", id: "dev.openuu.app", version: "old")
    for item in [download, dragged].flatMap({ [$0, $0.appendingPathComponent("Contents/version")] }) {
        #expect(setxattr(item.path, "com.apple.quarantine", mark, mark.count, 0, 0) == 0)
    }
    let first = base.appendingPathComponent("Empty/OpenUU.app")
    try files.createDirectory(at: first.deletingLastPathComponent(), withIntermediateDirectories: true)
    for target in [first, try app("Applications", id: "dev.openuu.app", version: "old"), dragged] {
        try AppInstaller.install(download, to: target)
        #expect(try version(target) == "new")
        #expect(!isMarkedAsDownload(target) && !isMarkedAsDownload(target.appendingPathComponent("Contents/version")))
        #expect(try files.contentsOfDirectory(atPath: target.deletingLastPathComponent().path) == ["OpenUU.app"])
    }
    let other = try app("Other", id: "com.example.openuu", version: "other")
    #expect(throws: AppInstallerError.otherApp) { try AppInstaller.install(download, to: other) }
    #expect(try version(other) == "other")

    // Builds are numbered by date and time. Earlier ones were all numbered 1.
    let builds = try ["1", "20261224.0915", "20261224.1130", "20261225.0005"].map { try app("Build \($0)", id: "dev.openuu.app", version: $0, build: $0) }
    for (i, a) in builds.enumerated() {
        for (j, b) in builds.enumerated() { #expect(AppInstaller.isInstalled(a, sameOrNewerThan: b) == (i >= j)) }
    }
    #expect(!AppInstaller.isInstalled(try app("Other", id: "com.example.openuu", version: "other", build: "20270101.0000"), sameOrNewerThan: download))
    #expect(!AppInstaller.isInstalled(base.appendingPathComponent("Missing/OpenUU.app"), sameOrNewerThan: download))
    // The packages for both kinds of Mac share one identifier. The one made for this Mac wins, whatever the builds.
    let arm = NSBundleExecutableArchitectureARM64, intel = NSBundleExecutableArchitectureX86_64
    for (first, second) in [("1", "2"), ("2", "1")] {
        let forArm = try app("Arm \(first)", id: "dev.openuu.app", version: "arm", build: first, cpu: arm)
        let forIntel = try app("Intel \(second)", id: "dev.openuu.app", version: "intel", build: second, cpu: intel)
        for (cpu, native, foreign) in [(arm, forArm, forIntel), (intel, forIntel, forArm)] {
            #expect(AppInstaller.isForeign(foreign, on: cpu) && !AppInstaller.isForeign(native, on: cpu))
            #expect(!AppInstaller.isInstalled(foreign, sameOrNewerThan: native, on: cpu))
            #expect(AppInstaller.isInstalled(native, sameOrNewerThan: foreign, on: cpu))
        }
    }
    #expect(!AppInstaller.isForeign(download))
    // An older copy next to the installed one, or one downloaded again, leads to the installed one.
    for (i, a) in builds.enumerated() { #expect(AppInstaller.installedInstead(of: a, shared: builds[2]) == (i < 2 ? builds[2] : nil)) }
    // Unpacked right in Applications: the same build has to be installed over itself, once.
    let unpacked = builds[2]
    #expect(setxattr(unpacked.path, "com.apple.quarantine", mark, mark.count, 0, 0) == 0)
    #expect(!AppInstaller.isInstalled(unpacked, sameOrNewerThan: unpacked))
    #expect(AppInstaller.isInstalled(unpacked, sameOrNewerThan: builds[1]))
    try AppInstaller.install(unpacked, to: unpacked)
    #expect(try version(unpacked) == "20261224.1130" && AppInstaller.isInstalled(unpacked, sameOrNewerThan: unpacked))

    #expect(AppInstaller.isInstalled(URL(fileURLWithPath: "/Applications/OpenUU.app")))
    #expect(AppInstaller.isInstalled(files.homeDirectoryForCurrentUser.appendingPathComponent("Applications/OpenUU.app")))
    #expect(!AppInstaller.isInstalled(download))
}

@MainActor
@Test func privacyButtonsOpenSettingsAfterTheBridgeListedTheApp() async throws {
    @MainActor final class Opened { var urls: [String] = [] }
    let folder = FileManager.default.temporaryDirectory.appendingPathComponent("openuu-privacy-\(UUID().uuidString)")
    try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
    defer { try? FileManager.default.removeItem(at: folder) }
    let bridge = folder.appendingPathComponent("bridge"), calls = folder.appendingPathComponent("calls")
    try "#!/bin/sh\necho \"$@\" >> '\(calls.path)'\nsleep 0.4\n".write(to: bridge, atomically: true, encoding: .utf8)
    try FileManager.default.setAttributes([.posixPermissions: 0o700], ofItemAtPath: bridge.path)
    for (screen, pane) in [(true, "Privacy_ScreenCapture"), (false, "Privacy_Accessibility")] {
        let opened = Opened()
        // A second press while the first is still under way must not start another request.
        for _ in 0..<2 { #expect(HostPrivacy.open(screenCapture: screen, bridge: bridge) { opened.urls.append($0.absoluteString) }) }
        #expect(opened.urls.isEmpty)
        for _ in 0..<200 where opened.urls.isEmpty { try await Task.sleep(for: .milliseconds(50)) }
        #expect(opened.urls == ["x-apple.systempreferences:com.apple.preference.security?\(pane)"])
    }
    #expect(try String(contentsOf: calls, encoding: .utf8) == "--request-permission screen\n--request-permission accessibility\n")
    // Pressing the other button meanwhile lists both permissions and opens the pane pressed last.
    let opened = Opened()
    for screen in [true, false] { #expect(HostPrivacy.open(screenCapture: screen, bridge: bridge) { opened.urls.append($0.absoluteString) }) }
    for _ in 0..<200 where opened.urls.isEmpty { try await Task.sleep(for: .milliseconds(50)) }
    #expect(opened.urls == ["x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"])
    #expect(try String(contentsOf: calls, encoding: .utf8).split(separator: "\n").suffix(2) == ["--request-permission screen", "--request-permission accessibility"])
    #expect(!HostPrivacy.open(screenCapture: true, bridge: folder.appendingPathComponent("missing")) { _ in })
    // The second request cannot start any more, but its press was accepted, so its pane still opens.
    let late = Opened()
    for (screen, program) in [(true, bridge), (false, folder.appendingPathComponent("missing"))] {
        #expect(HostPrivacy.open(screenCapture: screen, bridge: program) { late.urls.append($0.absoluteString) })
    }
    for _ in 0..<60 where late.urls.isEmpty { try await Task.sleep(for: .milliseconds(50)) }
    #expect(late.urls == ["x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"])
}

@MainActor
@Test func coldVideoViewRejectsSlicesWithoutParametersAndResetsQueuedFrames() async throws {
    let handle = try #require(openuu_mac_video_view_create())
    defer { openuu_mac_video_view_destroy(handle) }
    let address = try #require(openuu_mac_video_view_get_nsview(handle))
    let view = Unmanaged<NativeH264DisplayView>.fromOpaque(address).takeUnretainedValue()
    let firstLayer = view.displayLayer
    // One synthetic 16×16 blue H.264 picture. Keep the exact same slice
    // before and after switching streams to detect stale parameter reuse.
    let parameters: [UInt8] = [
        0, 0, 0, 1, 0x67, 0x42, 0xc0, 10, 0xd9, 0x1e, 0xc0, 0x44, 0, 0, 3, 0, 4,
        0, 0, 3, 0, 10, 0x3c, 0x48, 0x99, 0x20, 0, 0, 0, 1, 0x68, 0xcb, 0x83, 0xcb, 0x20,
    ]
    let slice: [UInt8] = [
        0, 0, 0, 1, 0x65, 0x88, 0x84, 4, 0xbc, 0x46, 0x28, 0, 12, 0xc4, 0xc7, 0, 1,
        0x7d, 0x68, 0xe0, 0, 0x22, 0x43, 0x80,
    ]
    func feed(_ bytes: [UInt8], at pts: Int64) {
        bytes.withUnsafeBufferPointer { buf in
            openuu_mac_video_view_feed_annex_b(handle, buf.baseAddress, buf.count, pts)
        }
    }
    feed(slice, at: 0)
    await withCheckedContinuation { continuation in DispatchQueue.main.async { continuation.resume() } }
    #expect(openuu_mac_video_view_state(handle) == 0)
    feed(parameters + slice, at: 1000)
    await withCheckedContinuation { continuation in DispatchQueue.main.async { continuation.resume() } }
    // Submitted but not displayed because the view has no window yet.
    #expect(openuu_mac_video_view_state(handle) == 1)
    feed(parameters + slice, at: 2000)
    openuu_mac_video_view_reset(handle)
    feed(slice, at: 0)
    await withCheckedContinuation { continuation in DispatchQueue.main.async { continuation.resume() } }
    #expect(openuu_mac_video_view_state(handle) == 0)
    #expect(view.displayLayer !== firstLayer)
    #expect(firstLayer.superlayer == nil)
}
