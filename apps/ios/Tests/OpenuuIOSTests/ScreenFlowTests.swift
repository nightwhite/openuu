import Foundation
import Testing
@testable import OpenuuIOSCore

// Only the newest picture waits for the main thread: a hand-off that is still due takes the newest, once.
@Test func aNewerPictureReplacesTheWaitingOneAndOneHandOffTakesIt() {
    let slot = IOSNewestSlot<String>()
    #expect(slot.leave("first") == true)
    #expect(slot.leave("second") == false)
    #expect(slot.leave("third") == false)
    #expect(slot.take() == "third")
    #expect(slot.take() == nil)
}

@Test func aPictureLeftAfterATakeStartsANewHandOff() {
    let slot = IOSNewestSlot<Int>()
    #expect(slot.leave(1) == true)
    #expect(slot.take() == 1)
    #expect(slot.leave(2) == true)
    #expect(slot.take() == 2)
}

// The Mac says which way it sends the picture. Only the channel is read by this app; a version that
// names the video track is answered by turning the stream off, and one that names neither is video only.
@Test func theAnswerDecidesTheWayTheFramesCome() {
    #expect(IOSScreenWay.answered(3, channel: 3, exchange: 2) == .channel)
    #expect(IOSScreenWay.answered(5, channel: 5, exchange: 4) == .channel)
    #expect(IOSScreenWay.answered(4, channel: 5, exchange: 4) == .videoTrack)
    #expect(IOSScreenWay.answered(2, channel: 3, exchange: 2) == .videoTrack)
    #expect(IOSScreenWay.answered(1, channel: 3, exchange: 2) == .none)
    #expect(IOSScreenWay.answered(0, channel: 3, exchange: 2) == .none)
}
