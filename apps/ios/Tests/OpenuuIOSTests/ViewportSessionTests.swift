import CoreGraphics
import CryptoKit
import Foundation
import Testing
import XCTest
@testable import OpenuuIOSCore

@Test func ipadCompositionCommitsOnlyAfterConfirmationAndPreservesBytes() {
    #expect(IOSTextCommitBuilder.chunks("nihao", marked: true).isEmpty)
    #expect(IOSTextCommitBuilder.chunks("", marked: false).isEmpty)
    #expect(IOSTextCommitBuilder.chunks("你好", marked: false) == ["你好"])
    let long = String(repeating: "你好，🌙", count: 80) + "a" + String(repeating: "\u{0301}", count: 300)
    let parts = IOSTextCommitBuilder.chunks(long, marked: false)
    #expect(parts.allSatisfy { !$0.isEmpty && $0.utf8.count <= 512 })
    #expect(Data(parts.joined().utf8) == Data(long.utf8))
}

@Test func scopedKeyboardCannotFollowFocusToADifferentWindow() {
    var pair = PairFocus(requestID: 18, first: 3, second: 6)
    let text = ["type": "text", "text": "你好"]
    #expect(pair.input(for: 3, action: text) == nil)
    pair.focus(3)
    #expect(pair.input(for: 3, action: text)?["window_id"] as? UInt32 == 3)
    pair.focus(6)
    #expect(pair.input(for: 3, action: text) == nil)
    #expect(pair.input(for: 6, action: text)?["request_id"] as? UInt64 == 18)
    pair.focus(nil)
    #expect(pair.input(for: 6, action: text) == nil)
    pair.focus(7)
    #expect(pair.input(for: 7, action: text) == nil)
}

@Test func pairIgnoresLetterboxTaps() {
    let view = CGSize(width: 600, height: 600)
    let video = CGSize(width: 1600, height: 800)
    #expect(PairFocus.normalized(CGPoint(x: 80, y: 140), view: view, video: video) == nil)
    #expect(PairFocus.normalized(CGPoint(x: 300, y: 225), view: view, video: video) == CGPoint(x: 0.5, y: 0.25))
    #expect(PairFocus.normalized(.zero, view: view, video: .zero) == nil)
}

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

final class IOSServiceTests: XCTestCase {
    private let key = String(repeating: "aA0_", count: 6)
    private let publicKey = Curve25519.Signing.PrivateKey().publicKey.rawRepresentation
    private var hostId: String { "mac-" + IOSBase64UrlCodec.encodeNoPad(publicKey) }
    private var presence: [String: String] {
        ["host_id": hostId, "host_name": "Mac", "host_pubkey_b64": publicKey.base64EncodedString()]
    }

    func testServiceOriginAndTLS() throws {
        for address in ["203.0.113.8:9443", "https://203.0.113.8:9443/", "wss://203.0.113.8:9443/ws"] {
            let service = try IOSService(serverUrl: address, serviceKey: key)
            XCTAssertEqual(service.serverURL.absoluteString, "https://203.0.113.8:9443")
            XCTAssertEqual(service.signalURL.absoluteString, "wss://203.0.113.8:9443/ws")
        }
        let canonical = try IOSService(serverUrl: "WSS://SIGNAL.EXAMPLE:443/ws", serviceKey: key)
        XCTAssertEqual(canonical.serverURL.absoluteString, "https://signal.example")
        for invalid in ["", "https://", "ftp://example.org", "http://example.org", "ws://203.0.113.1/ws",
                        "http://localhost.example.org", "https://name@example.org", "https://@example.org",
                        "https://example.org?", "https://example.org/ws#x", "example.org/ws?x=1", "example.org/a/ws",
                        "example.org/%77s", "example.org:0", "example.org:65536", "example.org:", "example.org\\ws",
                        "example .org", "example.org/a/../ws"] {
            XCTAssertThrowsError(try IOSService(serverUrl: invalid, serviceKey: key), invalid)
        }
        #if DEBUG
        let local = try IOSService(serverUrl: "http://127.0.0.1:8080", serviceKey: key)
        XCTAssertEqual(local.signalURL.absoluteString, "ws://127.0.0.1:8080/ws")
        #else
        XCTAssertThrowsError(try IOSService(serverUrl: "http://127.0.0.1:8080", serviceKey: key))
        #endif
    }

    func testKeyAndCodeRequireExactASCIIRanges() {
        XCTAssertTrue(IOSService.isValidKey(key))
        XCTAssertTrue(IOSService.isValidKey(String(repeating: "-", count: 128)))
        for invalid in [String(key.dropLast()), String(repeating: "a", count: 129), key + " ", key + "+", key + "é", key + "\r\n"] {
            XCTAssertFalse(IOSService.isValidKey(invalid))
            XCTAssertThrowsError(try IOSService(serverUrl: "signal.example", serviceKey: invalid))
        }
        XCTAssertTrue(IOSService.isValidCode("00123456"))
        for invalid in ["123456", "1234567", "123456789", "1234567x", " 12345678", "１２３４５６７８", "12345678\n"] {
            XCTAssertFalse(IOSService.isValidCode(invalid))
        }
    }

    func testServiceRequestsKeepSecretsOutOfURLsAndBodies() throws {
        let service = try IOSService(serverUrl: "signal.example:9443", serviceKey: key)
        let check = try service.request(.check)
        let resolve = try service.request(.resolve(code: "00123456"))
        let socket = try service.request(.socket)
        let ice = try service.request(.ice(hostId: hostId, deviceId: "ios-1"))
        for request in [check, resolve, socket, ice] {
            XCTAssertTrue(request.value(forHTTPHeaderField: "X-OpenUU-Service-Key") == key)
            XCTAssertNil(request.value(forHTTPHeaderField: "Authorization"))
            let url = try XCTUnwrap(request.url)
            XCTAssertEqual(url.host, "signal.example")
            XCTAssertEqual(url.port, 9443)
            XCTAssertFalse(url.absoluteString.contains(key))
            XCTAssertFalse(url.absoluteString.contains("00123456"))
        }
        XCTAssertEqual(check.httpMethod, "GET")
        XCTAssertEqual(check.url?.absoluteString, "https://signal.example:9443/v1/service")
        XCTAssertEqual(socket.url?.absoluteString, "wss://signal.example:9443/ws")
        XCTAssertEqual(ice.url?.absoluteString, "https://signal.example:9443/v1/ice-config?user=ios-1&host_id=\(hostId)")
        XCTAssertEqual(resolve.url?.absoluteString, "https://signal.example:9443/v1/pair/resolve")
        XCTAssertEqual(resolve.httpMethod, "POST")
        XCTAssertEqual(resolve.value(forHTTPHeaderField: "Content-Type"), "application/json")
        let body = try JSONDecoder().decode([String: String].self, from: XCTUnwrap(resolve.httpBody))
        XCTAssertEqual(body, ["code": "00123456"])
        XCTAssertThrowsError(try service.request(.resolve(code: "123456")))
    }

    func testResolvedMacAndApprovalMustMatch() throws {
        let service = try IOSService(serverUrl: "signal.example", serviceKey: key)
        let target = try service.resolvedTarget(from: JSONEncoder().encode(presence))
        for (field, value) in [("host_id", "other"), ("host_pubkey_b64", "AA=="), ("host_name", key)] {
            var invalid = presence
            invalid[field] = value
            XCTAssertThrowsError(try service.resolvedTarget(from: JSONEncoder().encode(invalid)))
        }
        let reply: [String: Any] = ["type": "pair_approve", "approved": true, "device_id": "ios-1",
                                    "host_id": hostId, "host_pubkey_b64": target.hostPubkeyB64]
        try target.validateApproval(JSONSerialization.data(withJSONObject: reply), deviceId: "ios-1")
        for field in reply.keys {
            var invalid = reply
            invalid[field] = nil
            XCTAssertThrowsError(try target.validateApproval(JSONSerialization.data(withJSONObject: invalid), deviceId: "ios-1"))
            invalid[field] = field == "approved" ? (false as Any) : ("other" as Any)
            XCTAssertThrowsError(try target.validateApproval(JSONSerialization.data(withJSONObject: invalid), deviceId: "ios-1"))
        }
    }

    func testRestoredProfileRequiresTheSameServiceDeviceAndPin() throws {
        let service = try IOSService(serverUrl: "signal.example", serviceKey: key)
        var saved = IOSServiceProfile(service: service, deviceId: "ios-1")
        let target = try service.resolvedTarget(from: JSONEncoder().encode(presence))
        try saved.pin(target)
        try saved.pin(target)
        let data = try PropertyListEncoder().encode(saved)
        let profile = try PropertyListDecoder().decode(IOSServiceProfile.self, from: data)
        let reply = IOSServiceProfile.settings(profile)
        XCTAssertEqual(reply["configured"] as? Bool, true)
        XCTAssertEqual(reply["sharing"] as? Bool, false)
        XCTAssertEqual(reply["online"] as? Bool, false)
        XCTAssertEqual(IOSServiceProfile.settings(nil)["serverUrl"] as? String, "")
        XCTAssertNil(try JSONSerialization.data(withJSONObject: reply).range(of: Data(key.utf8)))
        XCTAssertEqual(reply["hosts"] as? [[String: String]], [target.pairedHost(signalURL: service.signalURL, deviceId: "ios-1")])
        let signal = service.signalURL.absoluteString
        let pin = target.hostPubkeyB64
        XCTAssertEqual(try profile.trustedHost(signalUrl: signal, hostId: hostId, hostPubkeyB64: pin, deviceId: "ios-1"), target)
        for (url, host, pk, id) in [(signal + "?x=1", hostId, pin, "ios-1"), ("wss://other.example/ws", hostId, pin, "ios-1"),
                                    (signal, "other", pin, "ios-1"), (signal, hostId, "", "ios-1"), (signal, hostId, pin, "ios-2")] {
            XCTAssertThrowsError(try profile.trustedHost(signalUrl: url, hostId: host, hostPubkeyB64: pk, deviceId: id))
        }
        XCTAssertEqual(IOSServiceProfile(service: service, deviceId: "ios-1", previous: profile).hosts, [target])
        let rotated = try IOSService(serverUrl: "signal.example", serviceKey: key + "-")
        let moved = try IOSService(serverUrl: "other.example", serviceKey: key)
        for changed in [moved, rotated] {
            XCTAssertTrue(IOSServiceProfile(service: changed, deviceId: "ios-1", previous: profile).hosts.isEmpty)
        }
    }

    func testPairedHostStatusRequiresAVerifiedPinInTheOldProfile() throws {
        // Freeze the pre-status Keychain layout independently of the current Codable types.
        struct SavedProfile: Encodable {
            struct Service: Encodable {
                let serverURL: URL
                let serviceKey: String
            }
            struct Host: Encodable {
                let hostId, hostName: String
                let publicKey: Data
            }
            let service: Service
            let deviceId: String
            let hosts: [Host]
        }
        let url = try XCTUnwrap(URL(string: "https://signal.example:9443"))
        func restore(_ id: String) throws -> IOSServiceProfile {
            let saved = SavedProfile(service: .init(serverURL: url, serviceKey: key), deviceId: "ios-1",
                                     hosts: [.init(hostId: id, hostName: "Mac", publicKey: publicKey)])
            return try PropertyListDecoder().decode(IOSServiceProfile.self, from: PropertyListEncoder().encode(saved))
        }

        let profile = try restore(hostId)
        let other = "mac-" + IOSBase64UrlCodec.encodeNoPad(Data(repeating: 7, count: 32))
        XCTAssertNil(profile.pairedHostStatusRequest(hostId: other))
        XCTAssertNil(profile.pairedHostStatusRequest(hostId: ""))
        XCTAssertNil(try restore(other).pairedHostStatusRequest(hostId: other))
        let request = try XCTUnwrap(profile.pairedHostStatusRequest(hostId: hostId))
        XCTAssertEqual(request.url?.absoluteString, "https://signal.example:9443/v1/ice-config?host_id=\(hostId)")
        XCTAssertEqual(request.timeoutInterval, 5)
        XCTAssertEqual(request.httpMethod, "GET")
        XCTAssertNil(request.httpBody)
        XCTAssertNil(request.value(forHTTPHeaderField: "Authorization"))
        XCTAssertTrue(request.value(forHTTPHeaderField: "X-OpenUU-Service-Key") == key)
    }

    func testPairedHostStatusOnlyAcceptsValidIceOrExplicitOffline() {
        func status(_ code: Int, _ body: String) -> String {
            IOSPairedHostStatus.parse(statusCode: code, data: Data(body.utf8)).rawValue
        }
        let empty = #"{"stun":[],"turn":[]}"#
        let valid = #"{"stun":["stun:example.org"],"turn":[{"urls":["turn:example.org"],"username":"u","credential":"c","ttl_secs":60}]}"#
        XCTAssertEqual(status(200, empty), "online")
        XCTAssertEqual(status(200, valid), "online")
        XCTAssertEqual(status(403, ""), "offline")
        for code in [204, 302, 401, 404, 429, 500] {
            XCTAssertEqual(status(code, valid), "unknown")
        }
        for body in ["not JSON", "{}", #"{"stun":[]}"#, #"{"turn":[]}"#, #"{"stun":["ok",1],"turn":[]}"#,
                     #"{"stun":[],"turn":{}}"#, #"{"stun":[],"turn":[{}]}"#] {
            XCTAssertEqual(status(200, body), "unknown")
        }
    }

    func testLegacyManualPairingRequiresOneTarget() throws {
        var other = presence
        other["host_id"] = "other"
        XCTAssertThrowsError(try IOSPairTarget.legacyTarget(in: [], hostId: ""))
        XCTAssertThrowsError(try IOSPairTarget.legacyTarget(in: [other, presence], hostId: ""))
        XCTAssertEqual(try IOSPairTarget.legacyTarget(in: [other, presence], hostId: hostId).hostId, hostId)
        XCTAssertEqual(try IOSPairTarget.legacyTarget(in: [presence], hostId: "").hostId, hostId)
    }
}

@Test func aPictureScaledForASlowLinkKeepsTheShapeOfItsScreen() {
    let screen = CGSize(width: 3024, height: 1964)
    #expect(sameShape(CGSize(width: 2268, height: 1472), screen))
    #expect(!sameShape(CGSize(width: 1964, height: 3024), screen))
    #expect(!sameShape(CGSize(width: 2560, height: 1440), CGSize(width: 2560, height: 1600)))
    // Before any picture.
    #expect(!sameShape(.zero, screen))
}
