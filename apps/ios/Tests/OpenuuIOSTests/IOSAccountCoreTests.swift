import CryptoKit
import Foundation
import Testing
@testable import OpenuuIOSCore

@Test func iosPasskeyDomainMatcherRejectsMismatchAndEmptyCompiledDomains() {
    #expect(IOSPasskeyDomainMatcher.matches(serverRpId: "openuu.example.com", compiledDomains: []) == false)
    #expect(IOSPasskeyDomainMatcher.matches(serverRpId: "", compiledDomains: ["openuu.example.com"]) == false)
    #expect(
        IOSPasskeyDomainMatcher.matches(
            serverRpId: "other.example.com",
            compiledDomains: ["webcredentials:openuu.example.com"]
        ) == false
    )
    #expect(
        IOSPasskeyDomainMatcher.matches(
            serverRpId: "openuu.example.com",
            compiledDomains: ["webcredentials:openuu.example.com"]
        ) == true
    )
}

@Test func iosMasterVaultCryptoDecryptsRustCoreGoldenVectorAndRejectsWrongCredId() throws {
    let expectedEvalB64 = "Jzvty2FeNjyXR0wzI2GTgvVg9oUds++snebcg+DBIck="
    #expect(IOSMasterVaultCrypto.webauthnPrfEvalFirst.base64EncodedString() == expectedEvalB64)

    let ownerPubkey = try #require(Data(base64Encoded: "iojj3XQJ8ZX9UtstPLpdcspnCb8dlBIb83SIAbQPb1w="))
    let credId = Data("golden-cred-1".utf8)
    let prfOut = Data(repeating: 0xAA, count: 32)
    let expectedSeed = Data(repeating: 0x01, count: 32)

    let goldenVault = IOSEncryptedMasterVault(
        version: 1,
        hkdfSaltB64: "ERERERERERERERERERERERERERERERERERERERERERE=",
        nonceB64: "IiIiIiIiIiIiIiIi",
        ciphertextB64: "kc6rvP1yJ3JLd5yFpI8Iz2p6FjeCXvheIMYNbbxpLgqH+uPT3bKSlw1joStBJHcP"
    )

    let opened = try IOSMasterVaultCrypto.open(
        vault: goldenVault,
        ownerPubkey: ownerPubkey,
        credId: credId,
        prfOutputFirst: prfOut
    )
    #expect(opened == expectedSeed)

    #expect(throws: IOSMasterVaultCryptoError.decryptFailed) {
        _ = try IOSMasterVaultCrypto.open(
            vault: goldenVault,
            ownerPubkey: ownerPubkey,
            credId: Data("wrong-cred-id".utf8),
            prfOutputFirst: prfOut
        )
    }

    let resealed = try IOSMasterVaultCrypto.seal(
        masterSeed: expectedSeed,
        ownerPubkey: ownerPubkey,
        credId: credId,
        prfOutputFirst: prfOut,
        hkdfSalt: Data(repeating: 0x11, count: 32),
        nonce: Data(repeating: 0x22, count: 12)
    )
    #expect(resealed == goldenVault)
}

@Test func iosPrfRegistrationOutcomeMapsAllThreeStatesAccurately() {
    let validOutput = Data(repeating: 0x7C, count: 32)
    #expect(
        IOSPrfRegistrationOutcome.classify(prfEnabled: true, prfFirst: validOutput)
            == .wrappedImmediate(prfFirst: validOutput)
    )
    #expect(
        IOSPrfRegistrationOutcome.classify(prfEnabled: true, prfFirst: nil)
            == .needsConfirmationAssertion
    )
    #expect(
        IOSPrfRegistrationOutcome.classify(prfEnabled: false, prfFirst: nil)
            == .unsupported
    )
}

@Test func iosAccountOfflineCacheWipeAllRemovesSnapshotAndTokensCompletely() throws {
    let dir = FileManager.default.temporaryDirectory
        .appendingPathComponent("openuu-ios-cache-\(UUID().uuidString)", isDirectory: true)
    defer { try? FileManager.default.removeItem(at: dir) }

    let cache = IOSAccountOfflineCache(directoryURL: dir)
    let snap = IOSAccountOfflineSnapshot(
        ownerId: "a1b2c3d4e5f60718a1b2c3d4e5f60718",
        ownerShortId: "A1B2·C3D4",
        ownerPubkeyB64: "iojj3XQJ8ZX9UtstPLpdcspnCb8dlBIb83SIAbQPb1w=",
        deviceId: "dev_ios_1",
        displayName: "我的 iPhone",
        signalUrl: "wss://openuu.example.com/ws",
        certVersion: 1,
        deviceCertJson: "{}",
        sessionToken: "ios-secret-token",
        maxRevocationSeq: 2,
        cachedDevices: [],
        revokedDeviceIds: []
    )
    try cache.save(snap)
    #expect(cache.load() == snap)

    try cache.wipeAll()
    #expect(cache.load() == nil)
    #expect(FileManager.default.fileExists(atPath: cache.snapshotURL.path) == false)
}

@Test func iosPasskeyStartParserDecodesRecordedServerBase64UrlPayloads() throws {
    let regJson = """
    {
      "challenge_id": "ch-ios-reg-1",
      "challenge_b64url": "-_8AAQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0",
      "user_id_b64url": "aW9zLXVzZXItMQ",
      "rp_id": "openuu.example.com"
    }
    """
    let reg = try IOSPasskeyStartChallengeParser.parseRegisterStart(Data(regJson.utf8))
    #expect(reg.challengeId == "ch-ios-reg-1")
    #expect(reg.challenge.count == 32)
    #expect(reg.challenge[0] == 0xFB)
    #expect(String(data: reg.userId, encoding: .utf8) == "ios-user-1")

    let loginJson = """
    {
      "challenge_id": "ch-ios-login-2",
      "challenge_b64url": "AQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyA",
      "rp_id": "openuu.example.com"
    }
    """
    let login = try IOSPasskeyStartChallengeParser.parseLoginStart(Data(loginJson.utf8))
    #expect(login.challengeId == "ch-ios-login-2")
    #expect(login.challenge.count == 32)
}

@Test func iosDeviceCertVerifierParsesRustSerdeShapeAndBindsExpectedDeviceId() throws {
    // Exact Rust serde_json::to_string(&DeviceCertificate) shape: {"alg":"ed25519","spki_or_raw":[...]}
    let ownerPkB64 = "iojj3XQJ8ZX9UtstPLpdcspnCb8dlBIb83SIAbQPb1w="
    let hostPkB64 = "BAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQ="
    let rustCertJson = """
    {"version":1,"cert_version":2,"owner_pubkey_b64":"\(ownerPkB64)","device_id":"dev_mac_golden","device_pubkey":{"alg":"ed25519","spki_or_raw":[3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3]},"host_pubkey_b64":"\(hostPkB64)","platform":"mac_os","capabilities":{"can_be_controlled":true,"can_control":true},"issued_at_unix":1733280000,"owner_sig_b64":"X6gEhvw++z9H01Fl2jNsfzvZZn1//SAr+a0B2ND/C3ghjJ/+tNBNMKII0j+zh/nzcw3DWFCfWR98QA6ygVSWBw=="}
    """

    let extracted = try IOSDeviceCertVerifier.verifyAndExtractHostPubkey(
        deviceCertJson: rustCertJson,
        expectedOwnerPubkeyB64: ownerPkB64,
        expectedDeviceId: "dev_mac_golden"
    )
    #expect(extracted == hostPkB64)

    // M7: valid cert for dev_mac_golden MUST fail when connecting to another host_id
    #expect(throws: Error.self) {
        _ = try IOSDeviceCertVerifier.verifyAndExtractHostPubkey(
            deviceCertJson: rustCertJson,
            expectedOwnerPubkeyB64: ownerPkB64,
            expectedDeviceId: "dev_other_mac"
        )
    }
}

@Test func iosRevocationVerifierVerifiesRustGoldenEventAndRejectsForgedEvents() throws {
    let ownerPkB64 = "iojj3XQJ8ZX9UtstPLpdcspnCb8dlBIb83SIAbQPb1w="
    let validEvent: [String: Any] = [
        "version": 1,
        "owner_pubkey_b64": ownerPkB64,
        "seq": 4,
        "revoked_device_id": "dev_revoked_golden",
        "revoked_at_unix": 1_733_280_500,
        "owner_sig_b64": "9s/AM/BQFs/N3asYlfNO/bzBApSu/eifF+Bk0yJycnude/7qaf9zAHtJyVqpKVlcaN7PxNT/x6T+gAEn4lIMBQ==",
    ]
    let verified = try IOSRevocationEventVerifier.verify(
        eventDict: validEvent,
        expectedOwnerPubkeyB64: ownerPkB64
    )
    #expect(verified.seq == 4)
    #expect(verified.revokedDeviceId == "dev_revoked_golden")

    // Tampered target device_id MUST be rejected (prevents compromised server from triggering wipe)
    var forged = validEvent
    forged["revoked_device_id"] = "dev_victim_iphone"
    #expect(throws: Error.self) {
        _ = try IOSRevocationEventVerifier.verify(
            eventDict: forged,
            expectedOwnerPubkeyB64: ownerPkB64
        )
    }
}

@Test func theAccountKeySignsNothingForAServiceButANonce() throws {
    let master = try IOSMasterIdentity.generate()
    let nonce = Data(repeating: 9, count: 32)
    let signature = try #require(Data(base64Encoded: master.signSignInNonce(nonce.base64EncodedString())))
    let ownerKey = try Curve25519.Signing.PublicKey(rawRepresentation: master.publicKeyRaw)
    #expect(ownerKey.isValidSignature(signature, for: nonce))
    // A longer text could be a device certificate that the service made up.
    for refused in [Data(), Data(repeating: 9, count: 31), Data("rsdesk-v2-device-cert: of the service".utf8)] {
        #expect(throws: IOSMasterVaultCryptoError.invalidInputLength) {
            try master.signSignInNonce(refused.base64EncodedString())
        }
    }
}

@Test func iosMasterIdentitySignsCertRevocationAndRoundtripsQrEnrollmentEnvelope() throws {
    let seed = Data(repeating: 0x01, count: 32)
    let master = try IOSMasterIdentity(seed: seed)
    #expect(master.ownerPubkeyB64 == "iojj3XQJ8ZX9UtstPLpdcspnCb8dlBIb83SIAbQPb1w=")
    #expect(master.walletSecret.hasPrefix("rsdesk-rk1:"))
    let reparsed = try IOSMasterIdentity(walletSecret: master.walletSecret)
    #expect(reparsed.seed == seed)

    // Sign a mobile P-256 DeviceCertificate and verify its JSON uses {"alg":"p256_spki_der","spki_or_raw":[...]}
    let fakeSpki = Data(repeating: 0x30, count: 91)
    let certJson = try master.signDeviceCertificateJson(
        certVersion: 1,
        deviceId: "ios-unit-1",
        devicePubkeySpkiDer: fakeSpki,
        platform: "ios",
        issuedAtUnix: 1_733_280_000
    )
    #expect(certJson.contains("\"alg\":\"p256_spki_der\""))
    #expect(certJson.contains("\"spki_or_raw\""))

    // Sign a RevocationEvent and verify with IOSRevocationEventVerifier
    let revDict = try master.signRevocationEventDict(
        seq: 1,
        revokedDeviceId: "dev_old_phone",
        revokedAtUnix: 1_733_280_999
    )
    let checked = try IOSRevocationEventVerifier.verify(
        eventDict: revDict,
        expectedOwnerPubkeyB64: master.ownerPubkeyB64
    )
    #expect(checked.seq == 1)
    #expect(checked.revokedDeviceId == "dev_old_phone")

    // QR Enrollment X25519 envelope seal + open roundtrip
    let ephemSecret = Curve25519.KeyAgreement.PrivateKey()
    let env = try IOSQrEnrollmentCrypto.seal(
        masterSeed: seed,
        receiverX25519PublicKey: ephemSecret.publicKey.rawRepresentation
    )
    let openedSeed = try IOSQrEnrollmentCrypto.open(
        envelopeDict: env,
        receiverX25519SecretKey: ephemSecret.rawRepresentation
    )
    #expect(openedSeed == seed)
}

@Test func iosSignalUrlMapperNormalizesHttpAndHttpsToWsWithDefaultPath() throws {
    #expect(OpenuuSignalURLMapper.wsURL(from: "https://signal.example.com")?.absoluteString == "wss://signal.example.com/ws")
    #expect(OpenuuSignalURLMapper.wsURL(from: "https://signal.example.com/")?.absoluteString == "wss://signal.example.com/ws")
    #expect(OpenuuSignalURLMapper.wsURL(from: "http://127.0.0.1:8080")?.absoluteString == "ws://127.0.0.1:8080/ws")
    #expect(OpenuuSignalURLMapper.wsURL(from: "wss://signal.example.com/ws")?.absoluteString == "wss://signal.example.com/ws")
    #expect(OpenuuSignalURLMapper.wsURL(from: "wss://signal.example.com/custom/ws?a=1")?.absoluteString == "wss://signal.example.com/custom/ws")
    #expect(OpenuuSignalURLMapper.wsURL(from: "signal.example.com")?.absoluteString == "wss://signal.example.com/ws")
    #expect(OpenuuSignalURLMapper.wsURL(from: "ftp://bad.example.com") == nil)
    #expect(OpenuuSignalURLMapper.wsURL(from: "   ") == nil)
    #expect(
        OpenuuSignalURLMapper.httpURL(from: "https://signal.example.com", path: "/v2/server-info")?.absoluteString
            == "https://signal.example.com/v2/server-info"
    )
    #expect(
        OpenuuSignalURLMapper.httpURL(from: "signal.example.com", path: "/v2/server-info")?.absoluteString
            == "https://signal.example.com/v2/server-info"
    )
}

@Test func iosDeviceCertVerifierRejectsRevokedDeviceIds() throws {
    let seed = Data(repeating: 0x22, count: 32)
    let master = try IOSMasterIdentity(seed: seed)
    let hostPub = Data(repeating: 0x33, count: 32).base64EncodedString()
    let devPubBytes = [UInt8](repeating: 0x44, count: 32)
    let certVersion: UInt32 = 1
    let deviceId = "mac-revoked-1"
    let issuedAt: Int64 = 1_733_280_000

    func lenPrefixed(_ d: Data) -> Data {
        var out = Data()
        var len = UInt32(d.count).bigEndian
        out.append(Data(bytes: &len, count: 4))
        out.append(d)
        return out
    }
    var transcript = Data("rsdesk-v2-device-cert:".utf8)
    transcript.append(1)
    var cvBe = certVersion.bigEndian
    transcript.append(Data(bytes: &cvBe, count: 4))
    transcript.append(lenPrefixed(Data(master.ownerPubkeyB64.utf8)))
    transcript.append(lenPrefixed(Data(deviceId.utf8)))
    transcript.append(lenPrefixed(Data("ed25519".utf8)))
    transcript.append(lenPrefixed(Data(devPubBytes)))
    transcript.append(1)
    transcript.append(lenPrefixed(Data(hostPub.utf8)))
    transcript.append(lenPrefixed(Data("mac_os".utf8)))
    transcript.append(1)
    transcript.append(1)
    var tsBe = issuedAt.bigEndian
    transcript.append(Data(bytes: &tsBe, count: 8))
    let sig = try Curve25519.Signing.PrivateKey(rawRepresentation: seed).signature(for: transcript)

    let certObj: [String: Any] = [
        "version": 1,
        "cert_version": Int(certVersion),
        "owner_pubkey_b64": master.ownerPubkeyB64,
        "device_id": deviceId,
        "device_pubkey": [
            "alg": "ed25519",
            "spki_or_raw": devPubBytes.map { Int($0) },
        ],
        "host_pubkey_b64": hostPub,
        "platform": "mac_os",
        "capabilities": [
            "can_be_controlled": true,
            "can_control": true,
        ],
        "issued_at_unix": issuedAt,
        "owner_sig_b64": sig.base64EncodedString(),
    ]
    let certData = try JSONSerialization.data(withJSONObject: certObj)
    let certJson = String(data: certData, encoding: .utf8)!

    let extracted = try IOSDeviceCertVerifier.verifyAndExtractHostPubkey(
        deviceCertJson: certJson,
        expectedOwnerPubkeyB64: master.ownerPubkeyB64,
        expectedDeviceId: deviceId,
        revokedDeviceIds: []
    )
    #expect(extracted == hostPub)

    #expect(throws: Error.self) {
        _ = try IOSDeviceCertVerifier.verifyAndExtractHostPubkey(
            deviceCertJson: certJson,
            expectedOwnerPubkeyB64: master.ownerPubkeyB64,
            expectedDeviceId: deviceId,
            revokedDeviceIds: [deviceId]
        )
    }
}
