import CryptoKit
import Foundation
import Testing
@testable import OpenuuMacCore

@Test func passkeyDomainMatcherRejectsMismatchAndEmptyCompiledDomains() {
    #expect(PasskeyDomainMatcher.matches(serverRpId: "openuu.example.com", compiledDomains: []) == false)
    #expect(PasskeyDomainMatcher.matches(serverRpId: "", compiledDomains: ["openuu.example.com"]) == false)
    #expect(
        PasskeyDomainMatcher.matches(
            serverRpId: "other.example.com",
            compiledDomains: ["webcredentials:openuu.example.com"]
        ) == false
    )
    #expect(
        PasskeyDomainMatcher.matches(
            serverRpId: "OPENUU.EXAMPLE.COM",
            compiledDomains: ["webcredentials:openuu.example.com"]
        ) == true
    )
    #expect(
        PasskeyDomainMatcher.matches(
            serverRpId: "openuu.example.com",
            compiledDomains: ["openuu.example.com"]
        ) == true
    )
}

@Test func masterVaultCryptoDecryptsRustCoreGoldenVectorAndRejectsWrongCredId() throws {
    let expectedEvalB64 = "rcMeHO8lBgMurVejpaFrjhE+gQW3Y8qFr3eP5a9MMvg="
    #expect(MasterVaultCrypto.webauthnPrfEvalFirst.base64EncodedString() == expectedEvalB64)

    let ownerPubkey = try #require(Data(base64Encoded: "iojj3XQJ8ZX9UtstPLpdcspnCb8dlBIb83SIAbQPb1w="))
    let credId = Data("golden-cred-1".utf8)
    let prfOut = Data(repeating: 0xAA, count: 32)
    let expectedSeed = Data(repeating: 0x01, count: 32)

    let goldenVault = OpenuuEncryptedMasterVault(
        version: 1,
        hkdfSaltB64: "ERERERERERERERERERERERERERERERERERERERERERE=",
        nonceB64: "IiIiIiIiIiIiIiIi",
        ciphertextB64: "j96T309KDh9ksTCLBK3S6zBWwDb9aoJH5EU1zybuPPJhgyGzbOanyc+Lsgm307a7"
    )

    let opened = try MasterVaultCrypto.open(
        vault: goldenVault,
        ownerPubkey: ownerPubkey,
        credId: credId,
        prfOutputFirst: prfOut
    )
    #expect(opened == expectedSeed)

    #expect(throws: MasterVaultCryptoError.decryptFailed) {
        _ = try MasterVaultCrypto.open(
            vault: goldenVault,
            ownerPubkey: ownerPubkey,
            credId: Data("wrong-cred-id".utf8),
            prfOutputFirst: prfOut
        )
    }

    let resealed = try MasterVaultCrypto.seal(
        masterSeed: expectedSeed,
        ownerPubkey: ownerPubkey,
        credId: credId,
        prfOutputFirst: prfOut,
        hkdfSalt: Data(repeating: 0x11, count: 32),
        nonce: Data(repeating: 0x22, count: 12)
    )
    #expect(resealed == goldenVault)
}

@Test func prfRegistrationOutcomeMapsAllThreeStatesAccurately() {
    let validOutput = Data(repeating: 0x5A, count: 32)
    #expect(
        PrfRegistrationOutcome.classify(prfEnabled: true, prfFirst: validOutput)
            == .wrappedImmediate(prfFirst: validOutput)
    )
    #expect(
        PrfRegistrationOutcome.classify(prfEnabled: true, prfFirst: nil)
            == .needsConfirmationAssertion
    )
    #expect(
        PrfRegistrationOutcome.classify(prfEnabled: false, prfFirst: nil)
            == .unsupported
    )
    #expect(
        PrfRegistrationOutcome.classify(prfEnabled: nil, prfFirst: Data(repeating: 0x01, count: 16))
            == .unsupported
    )
}

@Test func accountOfflineCacheWipeAllRemovesSnapshotAndTokensCompletely() throws {
    let dir = FileManager.default.temporaryDirectory
        .appendingPathComponent("openuu-mac-cache-\(UUID().uuidString)", isDirectory: true)
    defer { try? FileManager.default.removeItem(at: dir) }

    let cache = AccountOfflineCache(directoryURL: dir)
    let snap = AccountOfflineSnapshot(
        ownerId: "a1b2c3d4e5f60718a1b2c3d4e5f60718",
        ownerShortId: "A1B2·C3D4",
        ownerPubkeyB64: "iojj3XQJ8ZX9UtstPLpdcspnCb8dlBIb83SIAbQPb1w=",
        deviceId: "dev_mac_1",
        displayName: "办公室 Mac",
        signalUrl: "wss://openuu.example.com/ws",
        certVersion: 1,
        deviceCertJson: "{}",
        sessionToken: "secret-session-token",
        maxRevocationSeq: 3,
        cachedDevices: [],
        revokedDeviceIds: ["dev_lost"]
    )
    try cache.save(snap)
    #expect(cache.load() == snap)

    try cache.wipeAll()
    #expect(cache.load() == nil)
    #expect(FileManager.default.fileExists(atPath: cache.snapshotURL.path) == false)
}

@Test func passkeyStartChallengeParserDecodesRealServerBase64UrlRegisterAndLoginPayloads() throws {
    // Recorded wire payloads matching crates/openuu-server/src/account_api.rs
    let registerJson = """
    {
      "challenge_id": "ch-reg-999",
      "challenge_b64url": "AQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyA",
      "rp_id": "openuu.example.com",
      "rp_name": "openuu",
      "user_id_b64url": "dXNlci1oYW5kbGUtLTE",
      "user_name": "openuu 账户",
      "prf_eval_first_b64": "rcMeHO8lBgMurVejpaFrjhE+gQW3Y8qFr3eP5a9MMvg=",
      "expires_at": 1733280120
    }
    """
    let reg = try PasskeyStartChallengeParser.parseRegisterStart(Data(registerJson.utf8))
    #expect(reg.challengeId == "ch-reg-999")
    #expect(reg.challenge.count == 32)
    #expect(reg.challenge.first == 1)
    #expect(reg.challenge.last == 32)
    #expect(String(data: reg.userId, encoding: .utf8) == "user-handle--1")

    // URL-safe base64 with '-' and '_' and no '=' padding MUST decode cleanly
    let loginJson = """
    {
      "challenge_id": "ch-login-777",
      "challenge_b64url": "-_8AAQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0",
      "rp_id": "openuu.example.com",
      "prf_eval_first_b64": "rcMeHO8lBgMurVejpaFrjhE+gQW3Y8qFr3eP5a9MMvg=",
      "expires_at": 1733280120
    }
    """
    let login = try PasskeyStartChallengeParser.parseLoginStart(Data(loginJson.utf8))
    #expect(login.challengeId == "ch-login-777")
    #expect(login.challenge.count == 32)
    #expect(login.challenge[0] == 0xFB)
    #expect(login.challenge[1] == 0xFF)

    // Missing challenge_id or challenge_b64url must fail closed
    let badJson = """
    {"challenge_b64":"AAAA"}
    """
    #expect(throws: Error.self) {
        _ = try PasskeyStartChallengeParser.parseLoginStart(Data(badJson.utf8))
    }
}
