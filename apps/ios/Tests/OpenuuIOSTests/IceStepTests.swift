import Testing
@testable import OpenuuIOSCore

// What an ICE state means for the session. Before the session opens, a failed direct attempt gets one relay attempt;
// once it is open, a path that is gone waits, and only a failure of every path ends it.
@Test func aFailureBeforeTheSessionOpensRetriesOverTheRelayOnce() {
    #expect(IOSIceStep.after(.failed, sessionOpen: false, policy: .all) == .retryRelay)
    #expect(IOSIceStep.after(.failed, sessionOpen: false, policy: .relay) == .fail(network: true))
}

@Test func aFailureAfterTheSessionOpensEndsItAsANetworkTrouble() {
    #expect(IOSIceStep.after(.failed, sessionOpen: true, policy: .all) == .fail(network: true))
    #expect(IOSIceStep.after(.failed, sessionOpen: true, policy: .relay) == .fail(network: true))
}

@Test func aLostPathWaitsOnlyForAnOpenSession() {
    #expect(IOSIceStep.after(.disconnected, sessionOpen: true, policy: .all) == .lost)
    #expect(IOSIceStep.after(.disconnected, sessionOpen: false, policy: .all) == .none)
    #expect(IOSIceStep.after(.connected, sessionOpen: true, policy: .all) == .resumed)
    #expect(IOSIceStep.after(.connected, sessionOpen: false, policy: .all) == .none)
    #expect(IOSIceStep.after(.other, sessionOpen: true, policy: .all) == .none)
}

// The wait ends when the session opens, not when ICE connects: a path can carry ICE's small checks and lose the larger
// packets of the handshake after them.
@Test func silenceBeforeTheSessionOpensIsTreatedAsAFailure() {
    #expect(IOSIceStep.unanswered(policy: .all, sessionOpen: false) == .retryRelay)
    #expect(IOSIceStep.unanswered(policy: .relay, sessionOpen: false) == .fail(network: true))
    #expect(IOSIceStep.unanswered(policy: .all, sessionOpen: true) == .none)
}
