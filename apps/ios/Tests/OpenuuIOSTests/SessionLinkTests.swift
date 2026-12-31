import Foundation
import LocalAuthentication
import Testing
@testable import OpenuuIOSCore

@Test func onlyTheNewestPointerMoveWaitsWhileTheChannelIsBehind() {
    var pointer = LatestPointerMove()
    let moves = (0..<5).map { Data([UInt8($0)]) }
    // Nothing queued: every move goes at once.
    #expect(pointer.offer(moves[0], buffered: 0) == moves[0])
    #expect(pointer.take() == nil)
    // Behind: each move replaces the one waiting, and only the last is ever sent, once.
    for move in moves[1...] { #expect(pointer.offer(move, buffered: 53) == nil) }
    #expect(pointer.take() == moves[4])
    #expect(pointer.take() == nil)
    // A newer move that can go at once makes the waiting one obsolete.
    #expect(pointer.offer(moves[1], buffered: 53) == nil)
    #expect(pointer.offer(moves[2], buffered: 0) == moves[2])
    #expect(pointer.take() == nil)
}

@Test func whileTheNetworkIsGoneOnlyReleasesAndRequestsGo() {
    var link = IOSSessionLink()
    func sent(_ type: String, _ action: String? = nil) -> Bool {
        var message = ["type": type]
        message["action"] = action
        return !link.drops(message)
    }
    let blind = [("mouse_move", nil), ("wheel", nil), ("text_commit", nil), ("pair_input", nil),
                 ("mouse_button", "down"), ("key_event", "down")]
    let others = [("mouse_button", "up"), ("key_event", "up"), ("handshake", nil), ("switch_window", nil),
                  ("clipboard_text", nil), ("video_mode", nil), ("close_window_pair", nil),
                  ("privacy_screen", nil)]
    #expect(link.phase == "connected")
    for (type, action) in blind + others { #expect(sent(type, action), "\(type)") }

    let lost = link.changed(lost: true)
    #expect(lost)
    #expect(link.phase == "reconnecting")
    for (type, action) in blind { #expect(!sent(type, action), "\(type)") }
    for (type, action) in others { #expect(sent(type, action), "\(type)") }
    // ICE says the same thing again: nothing new to report.
    let again = link.changed(lost: true)
    #expect(!again)

    let back = link.changed(lost: false)
    #expect(back)
    #expect(link.phase == "connected")
    #expect(sent("mouse_button", "down"))
}

@Test func theReleaseOfAPressThatNeverWentDoesNotGoEither() {
    var link = IOSSessionLink()
    func button(_ name: String, _ action: String) -> Bool {
        !link.drops(["type": "mouse_button", "button": name, "action": action])
    }
    // Held since before the network went: its release has to arrive.
    #expect(button("right", "down"))
    _ = link.changed(lost: true)
    #expect(button("right", "up"))
    // Clicked at a frozen picture: a lone release would move the Mac's pointer, whenever it arrives.
    #expect(!button("left", "down"))
    #expect(!button("left", "up"))
    #expect(!button("left", "down"))
    _ = link.changed(lost: false)
    #expect(!button("left", "up"))
    #expect(button("left", "down"))
    #expect(button("left", "up"))
}

@Test func theReleaseOfAKeyThatNeverWentDoesNotGoEither() {
    var link = IOSSessionLink()
    // The keyboard field's code is a UInt16, the page's arrives as a number.
    func key(_ code: Any, _ action: String) -> Bool {
        !link.drops(["type": "key_event", "key_code": code, "action": action])
    }
    // Held since before the network went: its release has to arrive.
    #expect(key(UInt16(0x7b), "down"))
    _ = link.changed(lost: true)
    #expect(key(UInt16(0x7b), "up"))
    // Typed at a frozen picture: a Return must not arrive as a key-up on its own.
    #expect(!key(UInt16(0x24), "down"))
    #expect(!key(UInt16(0x24), "up"))
    #expect(!key(UInt16(0x33), "down"))
    _ = link.changed(lost: false)
    #expect(!key(NSNumber(value: 0x33), "up"))
    #expect(key(UInt16(0x33), "down"))
    #expect(key(NSNumber(value: 0x33), "up"))
}

@Test func aLockedMacIsStillLockedAfterTheNetworkComesBack() {
    var link = IOSSessionLink()
    link.locked = true
    #expect(link.phase == "locked")
    _ = link.changed(lost: true)
    #expect(link.phase == "reconnecting")
    _ = link.changed(lost: false)
    #expect(link.phase == "locked")
    link.locked = false
    #expect(link.phase == "connected")
}

@Test func aLockScreenThatTakesInputLeavesTheMacUsable() {
    var link = IOSSessionLink()
    let watched = link.applyLock(["type": "session_locked", "locked": true])
    #expect(watched)
    #expect(link.phase == "locked")
    #expect(!link.lockScreen)

    let controllable = link.applyLock(["type": "session_locked", "locked": true, "controllable": true])
    #expect(controllable)
    #expect(link.phase == "connected")
    #expect(link.lockScreen)
    let keyDropped = link.drops(["type": "key_event", "key_code": 0, "action": "down"])
    let buttonDropped = link.drops(["type": "mouse_button", "button": "left", "action": "down"])
    let privacyDropped = link.drops(["type": "privacy_screen", "enabled": true])
    #expect(!keyDropped)
    #expect(!buttonDropped)
    #expect(!privacyDropped)

    // A lost network still says it reconnects, and the lock screen is there again once it is back.
    _ = link.changed(lost: true)
    #expect(link.phase == "reconnecting")
    #expect(link.lockScreen)
    _ = link.changed(lost: false)
    #expect(link.phase == "connected")
    #expect(link.lockScreen)

    let unlocked = link.applyLock(["type": "session_locked", "locked": false])
    #expect(unlocked)
    #expect(link.phase == "connected")
    #expect(!link.lockScreen)
    let other = link.applyLock(["type": "window_list", "windows": []])
    #expect(!other)
}

@Test func onlyAPromptTheSystemTookDownCountsAsInterrupted() {
    #expect(IOSPromptFailure.of(LAError(.systemCancel)) == .interrupted)
    #expect(IOSPromptFailure.of(LAError(.userCancel)) == .canceled)
    #expect(IOSPromptFailure.of(LAError(.appCancel)) == .canceled)
    #expect(IOSPromptFailure.of(LAError(.authenticationFailed)) == .refused)
    #expect(IOSPromptFailure.of(nil) == .refused)
}

@Test func theMacSaysWhyItEndedASession() {
    func reason(_ message: [String: Any]) -> String? { IOSSessionEnd.reason(of: message) }
    #expect(reason(["type": "session_ended", "reason": "taken_over"]) == "另一台已配对设备接管了会话")
    #expect(reason(["type": "session_ended", "reason": "capture_stopped"]) == "对方停止了屏幕共享")
    #expect(reason(["type": "session_ended", "reason": "something_newer"]) == nil)
    #expect(reason(["type": "session_locked", "reason": "taken_over"]) == nil)
}

/// A token or connection nodes kept from before may only have run out. No other refusal is worth a fresh start.
@Test func onlyAnExpiredPassIsWorthAFreshStart() {
    for code in ["unauthorized", "session_expired"] {
        #expect(IOSSignalRefusal.deniesPass(code: code), "\(code)")
    }
    for code in ["device_revoked", "host_offline", "host_locked", "controller_conflict", nil] {
        #expect(!IOSSignalRefusal.deniesPass(code: code), "\(code ?? "none")")
    }
}

@Test func onlyARefusalThatPassesByItselfIsTriedAgainLater() {
    for code in ["host_offline", "host_syncing", "ice_config_failed", "controller_conflict"] {
        #expect(IOSSignalRefusal.passes(code: code), "\(code)")
    }
    for code in ["unauthorized", "host_locked", "device_revoked", "session_taken_over", "sharing_stopped", nil] {
        #expect(!IOSSignalRefusal.passes(code: code), "\(code ?? "none")")
    }
    for service in [true, false] {
        #expect(IOSSignalRefusal.of(code: "ice_config_failed", message: "raw", service: service, retried: 0)
                == .fail("无法获取连接配置，请检查网络和中继服务"))
        #expect(IOSSignalRefusal.of(code: "host_syncing", message: "raw", service: service, retried: 0)
                == .fail("目标电脑正在同步授权，请稍后重试"))
    }
}

@Test func aRefusalSaysWhatIsWrongAndAConflictIsTriedAgain() {
    func refusal(_ code: String?, service: Bool = true, retried: Int = 0) -> IOSSignalRefusal {
        .of(code: code, message: code, service: service, retried: retried)
    }
    for retried in 0..<3 { #expect(refusal("controller_conflict", retried: retried) == .retry) }
    #expect(refusal("controller_conflict", retried: 3) == .fail("这台设备上一次的连接还没结束，请稍后再试"))
    for service in [true, false] {
        #expect(refusal("host_offline", service: service) == .fail("目标 Mac 当前未在线或已关闭共享"))
    }
    // A reconnect of the app's own that is turned down reads as the end it stands for.
    for service in [true, false] {
        #expect(refusal("session_taken_over", service: service) == .fail("另一台已配对设备接管了会话"))
        #expect(refusal("sharing_stopped", service: service) == .fail("对方停止了屏幕共享"))
    }
    #expect(refusal("host_locked") == .fail("请先在远端 Mac 上解锁，再重新连接"))
    #expect(refusal("host_permissions") == .fail("请在远端 Mac 开启屏幕录制和辅助功能"))
    #expect(refusal("unauthorized") == .fail("Mac 拒绝连接，请确认已开启共享并完成配对"))
    // An older server's own words are all there is to go on.
    #expect(refusal("unauthorized", service: false) == .fail("unauthorized"))
    #expect(refusal(nil, service: false) == .fail("连接被拒绝"))
}
