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
@Test func cExportsCreateVideoViewAndFeedAnnexBWithoutCrash() {
    let handle = openuu_mac_video_view_create()
    let nsViewPtr = openuu_mac_video_view_get_nsview(handle)
    #expect(nsViewPtr != nil)
    let sample: [UInt8] = [0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0xE0, 0x1F, 0x00, 0x00, 0x00, 0x01, 0x68, 0xCE, 0x3C, 0x80]
    sample.withUnsafeBufferPointer { buf in
        openuu_mac_video_view_feed_annex_b(handle, buf.baseAddress, buf.count, 1000)
    }
    openuu_mac_video_view_destroy(handle)
}
