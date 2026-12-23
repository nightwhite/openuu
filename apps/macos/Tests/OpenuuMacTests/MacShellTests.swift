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

@Test func shortcutInterceptorForwardsMacSystemKeysOnlyWhenArmed() {
    // kVK_Tab=0x30, kVK_ANSI_W=0x0D, kVK_ANSI_Q=0x0C, kVK_Space=0x31
    #expect(
        ShortcutPassthroughFilter.shouldForwardSystemShortcut(
            keyCode: 0x30,
            commandHeld: true,
            viewerIsKeyWindow: true,
            passthroughEnabled: true
        ) == true
    )
    #expect(
        ShortcutPassthroughFilter.shouldForwardSystemShortcut(
            keyCode: 0x0D,
            commandHeld: true,
            viewerIsKeyWindow: true,
            passthroughEnabled: false
        ) == false
    )
    #expect(
        ShortcutPassthroughFilter.shouldForwardSystemShortcut(
            keyCode: 0x0C,
            commandHeld: true,
            viewerIsKeyWindow: false,
            passthroughEnabled: true
        ) == false
    )
}

@Test func launchAgentPlistIncludesHostdLabelAndKeepAlive() {
    let plist = LaunchAgentPlistBuilder.render(
        label: "dev.openuu.hostd",
        hostdExecutablePath: "/Applications/openuu.app/Contents/MacOS/openuu-hostd",
        dataDirPath: "/Users/test/Library/Application Support/openuu"
    )
    #expect(plist.contains("dev.openuu.hostd"))
    #expect(plist.contains("<key>KeepAlive</key><true/>"))
    #expect(plist.contains("openuu-hostd"))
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

@MainActor
@Test func privacyButtonsReplaceOnlyAnEntryThatDoesNotCoverThisBuild() {
    for screen in [true, false] {
        for opened in [true, false] {
            for granted in [true, false, nil] as [Bool?] {
                var actions: [String] = []
                let result = HostPrivacy.open(
                    screenCapture: screen,
                    granted: granted,
                    forgetEntry: { actions.append("forget") },
                    requestScreen: { actions.append("screen") },
                    requestAccessibility: { actions.append("accessibility") },
                    openSettings: { actions.append($0.absoluteString); return opened }
                )
                let pane = screen ? "Privacy_ScreenCapture" : "Privacy_Accessibility"
                let request = [screen ? "screen" : "accessibility", "x-apple.systempreferences:com.apple.preference.security?\(pane)"]
                #expect(actions == (granted == false ? ["forget"] : []) + request)
                #expect(result == opened)
            }
        }
    }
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
