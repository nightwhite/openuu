import CryptoKit
import Foundation
import Testing
@testable import OpenuuIOSCore

@Test func iceControllerRequiresDirectFailureAndExplicitTurnConfig() throws {
    var controller = IOSIcePolicyController(
        stunUrls: ["stun:stun.example.com:3478"],
        turnUrls: ["turns:turn.example.com:5349"]
    )
    #expect(controller.current.policy == .all)
    #expect(controller.current.urls == ["stun:stun.example.com:3478"])

    let relay = try controller.escalateToRelayAfterDirectFailure()
    #expect(relay.policy == .relay)
    #expect(relay.urls == ["turns:turn.example.com:5349"])

    var noTurn = IOSIcePolicyController(stunUrls: ["stun:stun.example.com:3478"], turnUrls: [])
    #expect(throws: IOSIceControllerError.turnNotConfigured) {
        _ = try noTurn.escalateToRelayAfterDirectFailure()
    }
}

@Test func textCommitRejectsOver512Utf8BytesAndBuildsValidJson() throws {
    let ok = try IOSTextCommitBuilder.buildPayload(text: "你好 openuu")
    let json = try JSONSerialization.jsonObject(with: ok) as? [String: Any]
    #expect(json?["type"] as? String == "text_commit")
    #expect(json?["text"] as? String == "你好 openuu")

    // 171 * 3 = 513 UTF-8 bytes
    let tooLong = String(repeating: "你", count: 171)
    #expect(throws: IOSTextCommitError.exceedsMaxUtf8Bytes(513)) {
        _ = try IOSTextCommitBuilder.buildPayload(text: tooLong)
    }
}

@Test func p256SpkiDerMatchesRustCoreDecoderExpectation() throws {
    let key = P256.Signing.PrivateKey()
    let spki = try P256SpkiCodec.encodeSpkiDer(x963PublicKey: key.publicKey.x963Representation)
    // ASN.1 SPKI for P-256 is 26-byte header + 65-byte uncompressed point = 91 bytes
    #expect(spki.count == 91)
    #expect(Array(spki.prefix(4)) == [0x30, 0x59, 0x30, 0x13])
    #expect(spki.suffix(65) == key.publicKey.x963Representation)
}

@Test func deviceAuthTranscriptAndHostHandshakeVerificationMatchRustCore() throws {
    let nonce = Data(repeating: 0x42, count: 32)
    let payload = OpenuuCryptoTranscript.deviceAuthPayload(deviceId: "iphone-1", nonce: nonce)
    #expect(payload.starts(with: Data("rsdesk-v1-device-auth:iphone-1".utf8)))
    #expect(payload.count == "rsdesk-v1-device-auth:iphone-1".utf8.count + 32)

    let hostKey = Curve25519.Signing.PrivateKey()
    let hsTranscript = OpenuuCryptoTranscript.hostHandshakePayload(nonce: nonce, controllerId: "iphone-1")
    let sig = try hostKey.signature(for: hsTranscript)
    #expect(
        OpenuuCryptoTranscript.verifyHostHandshake(
            pinnedPubkey: hostKey.publicKey.rawRepresentation,
            presentedPubkey: hostKey.publicKey.rawRepresentation,
            nonce: nonce,
            controllerId: "iphone-1",
            signature: sig
        ) == true
    )

    let evilKey = Curve25519.Signing.PrivateKey()
    #expect(
        OpenuuCryptoTranscript.verifyHostHandshake(
            pinnedPubkey: hostKey.publicKey.rawRepresentation,
            presentedPubkey: evilKey.publicKey.rawRepresentation,
            nonce: nonce,
            controllerId: "iphone-1",
            signature: sig
        ) == false
    )
}

@Test func pairingUriAndWalletSecretRoundtrip() throws {
    let secret = OpenuuWalletCodec.createSecret()
    #expect(secret.hasPrefix("rsdesk-rk1:"))
    let pubB64 = try OpenuuWalletCodec.importSecret(secret)
    #expect(Data(base64Encoded: pubB64)?.count == 32)

    let pk = Data(repeating: 0x11, count: 32)
    let pkUrl = pk.base64EncodedString()
        .replacingOccurrences(of: "+", with: "-")
        .replacingOccurrences(of: "/", with: "_")
        .replacingOccurrences(of: "=", with: "")
    let uri = "openuu://pair?hid=mac-studio&name=Mac%20Studio&sig=wss%3A%2F%2Fs.example.com%2Fws&code=123456&pk=\(pkUrl)&exp=1999999999"
    let parsed = try OpenuuPairingUriParser.parse(uri)
    #expect(parsed.hostId == "mac-studio")
    #expect(parsed.hostName == "Mac Studio")
    #expect(parsed.signalUrl == "wss://s.example.com/ws")
    #expect(parsed.code6Digit == "123456")

    // The pre-rename spelling parses the same way.
    let frozenParsed = try OpenuuPairingUriParser.parse(
        uri.replacingOccurrences(of: "openuu://", with: "rsdesk://")
    )
    #expect(frozenParsed.hostId == "mac-studio")
    #expect(frozenParsed.code6Digit == "123456")
}
