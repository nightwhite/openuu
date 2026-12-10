import Testing
@testable import OpenuuIOSCore

@Test func viewportUpdatesStayBoundToTheirSession() {
    var target = IOSSessionTarget(hostId: "mac-a", streamId: "stream-a", viewportJson: "portrait")

    // A rotation can arrive before the control channel opens; its value must
    // be retained for the first handshake.
    let accepted = target.updateViewport(hostId: "mac-a", streamId: "stream-a", viewportJson: "landscape")
    #expect(accepted)
    #expect(target.viewportJson == "landscape")

    // Updates addressed to a different host or stream must not resize this session.
    let wrongHost = target.updateViewport(hostId: "mac-b", streamId: "stream-a", viewportJson: "stale-host")
    let wrongStream = target.updateViewport(hostId: "mac-a", streamId: "stream-b", viewportJson: "stale-stream")
    #expect(!wrongHost)
    #expect(!wrongStream)
    #expect(target.viewportJson == "landscape")
}
