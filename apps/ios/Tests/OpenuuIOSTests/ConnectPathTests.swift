import Foundation
import Testing
@testable import OpenuuIOSCore

// Contract C1: the handshake rides in the offer as one session-level attribute, right after the t= line.
@Test func handshakeGoesInTheOfferRightAfterTheTimeLine() throws {
    let sdp = "v=0\r\no=- 1 2 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\nm=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\n"
    let handshake = Data(#"{"type":"handshake","device_id":"dev-1","platform":"ios"}"#.utf8)
    let offer = try #require(IOSOfferHandshake.insert(handshake, into: sdp))
    let lines = offer.components(separatedBy: "\r\n")
    #expect(lines[3] == "t=0 0")
    #expect(lines[4].hasPrefix("a=openuu-handshake:"))
    let encoded = String(lines[4].dropFirst("a=openuu-handshake:".count))
    #expect(Data(base64Encoded: encoded) == handshake)
    #expect(lines[5] == "m=application 9 UDP/DTLS/SCTP webrtc-datachannel")
    #expect(lines.count == sdp.components(separatedBy: "\r\n").count + 1)
    // The SDP that was given is untouched: only the copy that is sent carries the line.
    #expect(!sdp.contains("openuu-handshake"))
}

@Test func handshakeInsertionKeepsLineFeedOnlySdpAndRefusesAnSdpWithoutTimeLine() throws {
    let offer = try #require(IOSOfferHandshake.insert(Data("{}".utf8), into: "v=0\nt=0 0\nm=audio 9\n"))
    #expect(offer == "v=0\nt=0 0\na=openuu-handshake:e30=\nm=audio 9\n")
    #expect(IOSOfferHandshake.insert(Data("{}".utf8), into: "v=0\r\ns=-\r\n") == nil)
}

// The service's TURN username is "<expiry in unix seconds>:<user>". Without a readable expiry, five minutes.
@Test func turnCredentialsLastAsLongAsTheExpiryInTheirUsername() {
    let fetched = Date(timeIntervalSince1970: 1_000)
    #expect(IOSConnectionNodes.validUntil(turnUsernames: ["1700000600:dev-1"], fetchedAt: fetched)
        == Date(timeIntervalSince1970: 1_700_000_600))
    #expect(IOSConnectionNodes.validUntil(turnUsernames: ["dev-1"], fetchedAt: fetched)
        == fetched.addingTimeInterval(300))
    // The first credential to lapse decides, and one without an expiry lasts five minutes.
    #expect(IOSConnectionNodes.validUntil(turnUsernames: ["1700000600:a", "1700000100:b"], fetchedAt: fetched)
        == Date(timeIntervalSince1970: 1_700_000_100))
    #expect(IOSConnectionNodes.validUntil(turnUsernames: ["dev-1", "1700000600:x"], fetchedAt: fetched)
        == fetched.addingTimeInterval(300))
    #expect(IOSConnectionNodes.validUntil(turnUsernames: [], fetchedAt: fetched)
        == fetched.addingTimeInterval(300))
}

@Test func cachedConnectionNodesAreUsedOnlyWhileTheyLastWithAMargin() {
    let until = Date(timeIntervalSince1970: 1_000)
    #expect(IOSConnectionNodes.isUsable(validUntil: until, at: Date(timeIntervalSince1970: 989)))
    #expect(!IOSConnectionNodes.isUsable(validUntil: until, at: Date(timeIntervalSince1970: 990)))
}

@Test func candidatesWaitForTheGateThenKeepTheirOrderAndOpeningTwiceGivesNothing() {
    var gate = IOSCandidateGate<String>()
    #expect(gate.submit("a") == [])
    #expect(gate.submit("b") == [])
    #expect(gate.open() == ["a", "b"])
    #expect(gate.open() == [])
    #expect(gate.submit("c") == ["c"])
}

// The route is the pair the transport selected. A pair that merely succeeded, such as a relay that lost, is not it.
@Test func thePathIsTheSelectedPairNotAnyPairThatSucceeded() throws {
    let entries = [
        IOSStatEntry(id: "T1", type: "transport", values: ["selectedCandidatePairId": "P-direct"]),
        IOSStatEntry(id: "P-relay", type: "candidate-pair",
                     values: ["state": "succeeded", "localCandidateId": "L-relay", "currentRoundTripTime": 0.2]),
        IOSStatEntry(id: "P-direct", type: "candidate-pair",
                     values: ["state": "succeeded", "nominated": true, "localCandidateId": "L-host",
                              "currentRoundTripTime": 0.029]),
        IOSStatEntry(id: "L-relay", type: "local-candidate", values: ["candidateType": "relay"]),
        IOSStatEntry(id: "L-host", type: "local-candidate", values: ["candidateType": "host"]),
    ]
    #expect(try #require(IOSPathStats.read(entries)) == IOSPathReading(relayed: false, rttMs: 29))
}

@Test func aSelectedRelayIsReportedAsRelayedWithItsRoundTrip() throws {
    let entries = [
        IOSStatEntry(id: "T1", type: "transport", values: ["selectedCandidatePairId": "P-relay"]),
        IOSStatEntry(id: "P-relay", type: "candidate-pair",
                     values: ["state": "succeeded", "localCandidateId": "L-relay", "currentRoundTripTime": 0.0414]),
        IOSStatEntry(id: "L-relay", type: "local-candidate", values: ["candidateType": "relay"]),
    ]
    #expect(try #require(IOSPathStats.read(entries)) == IOSPathReading(relayed: true, rttMs: 41))
}

@Test func withoutATransportTheNominatedPairIsTheRoute() throws {
    let entries = [
        IOSStatEntry(id: "P-a", type: "candidate-pair", values: ["state": "succeeded", "localCandidateId": "L-relay"]),
        IOSStatEntry(id: "P-b", type: "candidate-pair",
                     values: ["state": "succeeded", "nominated": true, "localCandidateId": "L-relay",
                              "currentRoundTripTime": 0.01]),
        IOSStatEntry(id: "L-relay", type: "local-candidate", values: ["candidateType": "relay"]),
    ]
    #expect(try #require(IOSPathStats.read(entries)) == IOSPathReading(relayed: true, rttMs: 10))
    #expect(IOSPathStats.read([entries[0]]) == nil)
}

// The Mac may be the one that sits behind the relay: this device's own address is a direct one then.
@Test func aRelayOnTheMacsSideIsReportedAsRelayed() throws {
    let entries = [
        IOSStatEntry(id: "T1", type: "transport", values: ["selectedCandidatePairId": "P"]),
        IOSStatEntry(id: "P", type: "candidate-pair",
                     values: ["state": "succeeded", "localCandidateId": "L-host", "remoteCandidateId": "R-relay",
                              "currentRoundTripTime": 0.05]),
        IOSStatEntry(id: "L-host", type: "local-candidate", values: ["candidateType": "host"]),
        IOSStatEntry(id: "R-relay", type: "remote-candidate", values: ["candidateType": "relay"]),
    ]
    #expect(try #require(IOSPathStats.read(entries)) == IOSPathReading(relayed: true, rttMs: 50))
}

// The server hands this device every message meant for it, and one about a Mac it has just left may still come.
@Test func aMessageAboutAnotherMacIsNotForTheSession() {
    func ours(_ message: [String: String]) -> Bool {
        IOSSignalAddress.isForSession(message, hostId: "mac-1", deviceId: "dev-1")
    }
    for type in ["connect_challenge", "answer", "ice_candidate"] {
        #expect(ours(["type": type, "host_id": "mac-1", "device_id": "dev-1"]))
        #expect(!ours(["type": type, "host_id": "mac-2", "device_id": "dev-1"]))
        #expect(!ours(["type": type, "host_id": "mac-1", "device_id": "dev-2"]))
        #expect(!ours(["type": type, "host_id": "mac-1"]))
        #expect(!ours(["type": type]))
    }
    for type in ["takeover_notice", "error"] {
        #expect(ours(["type": type, "host_id": "mac-1"]))
        #expect(!ours(["type": type, "host_id": "mac-2"]))
        // The server's own refusals name no Mac.
        #expect(ours(["type": type]))
    }
}
