import Foundation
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

@Test func aRefusalSaysWhatIsWrongAndAConflictIsTriedAgain() {
    func refusal(_ code: String?, service: Bool = true, retried: Int = 0) -> IOSSignalRefusal {
        .of(code: code, message: code, service: service, retried: retried)
    }
    for retried in 0..<3 { #expect(refusal("controller_conflict", retried: retried) == .retry) }
    #expect(refusal("controller_conflict", retried: 3) == .fail("这台设备上一次的连接还没结束，请稍后再试"))
    for service in [true, false] {
        #expect(refusal("host_offline", service: service) == .fail("目标 Mac 当前未在线或已关闭共享"))
    }
    #expect(refusal("host_locked") == .fail("请先在远端 Mac 上解锁，再重新连接"))
    #expect(refusal("host_permissions") == .fail("请在远端 Mac 开启屏幕录制和辅助功能"))
    #expect(refusal("unauthorized") == .fail("Mac 拒绝连接，请确认已开启共享并完成配对"))
    // An older server's own words are all there is to go on.
    #expect(refusal("unauthorized", service: false) == .fail("unauthorized"))
    #expect(refusal(nil, service: false) == .fail("连接被拒绝"))
}
