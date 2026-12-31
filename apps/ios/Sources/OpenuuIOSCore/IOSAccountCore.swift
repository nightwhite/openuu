import CryptoKit
import Foundation

public enum IOSBase64UrlCodec {
    public static func encodeNoPad(_ data: Data) -> String {
        data.base64EncodedString()
            .replacingOccurrences(of: "+", with: "-")
            .replacingOccurrences(of: "/", with: "_")
            .replacingOccurrences(of: "=", with: "")
    }

    public static func decode(_ raw: String) -> Data? {
        var s = raw.trimmingCharacters(in: .whitespacesAndNewlines)
            .replacingOccurrences(of: "-", with: "+")
            .replacingOccurrences(of: "_", with: "/")
        let rem = s.count % 4
        if rem > 0 {
            s += String(repeating: "=", count: 4 - rem)
        }
        return Data(base64Encoded: s)
    }
}

public struct IOSPasskeyRegisterStartChallenge: Equatable, Sendable {
    public let challengeId: String
    public let challenge: Data
    public let userId: Data
}

public struct IOSPasskeyLoginStartChallenge: Equatable, Sendable {
    public let challengeId: String
    public let challenge: Data
}

public enum IOSPasskeyStartChallengeParser {
    public static func parseRegisterStart(_ data: Data) throws -> IOSPasskeyRegisterStartChallenge {
        guard let json = try JSONSerialization.jsonObject(with: data) as? [String: Any],
              let challengeId = json["challenge_id"] as? String, !challengeId.isEmpty,
              let chStr = json["challenge_b64url"] as? String,
              let challenge = IOSBase64UrlCodec.decode(chStr), !challenge.isEmpty else {
            throw IOSMasterVaultCryptoError.invalidInputLength
        }
        let userId: Data
        if let uidStr = json["user_id_b64url"] as? String,
           let decoded = IOSBase64UrlCodec.decode(uidStr), !decoded.isEmpty {
            userId = decoded
        } else {
            userId = Data(UUID().uuidString.utf8)
        }
        return IOSPasskeyRegisterStartChallenge(
            challengeId: challengeId,
            challenge: challenge,
            userId: userId
        )
    }

    public static func parseLoginStart(_ data: Data) throws -> IOSPasskeyLoginStartChallenge {
        guard let json = try JSONSerialization.jsonObject(with: data) as? [String: Any],
              let challengeId = json["challenge_id"] as? String, !challengeId.isEmpty,
              let chStr = json["challenge_b64url"] as? String,
              let challenge = IOSBase64UrlCodec.decode(chStr), !challenge.isEmpty else {
            throw IOSMasterVaultCryptoError.invalidInputLength
        }
        return IOSPasskeyLoginStartChallenge(
            challengeId: challengeId,
            challenge: challenge
        )
    }
}

public enum IOSPasskeyDomainMatcher {
    public static func normalizeDomain(_ raw: String) -> String {
        var value = raw.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        if value.hasPrefix("webcredentials:") {
            value = String(value.dropFirst("webcredentials:".count))
        }
        return value.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    public static func matches(serverRpId: String, compiledDomains: [String]) -> Bool {
        let target = normalizeDomain(serverRpId)
        guard !target.isEmpty else { return false }
        for entry in compiledDomains {
            let normalized = normalizeDomain(entry)
            if !normalized.isEmpty && normalized == target {
                return true
            }
        }
        return false
    }
}

public enum IOSPrfRegistrationOutcome: Equatable, Sendable {
    case wrappedImmediate(prfFirst: Data)
    case needsConfirmationAssertion
    case unsupported

    public static func classify(prfEnabled: Bool?, prfFirst: Data?) -> IOSPrfRegistrationOutcome {
        if let first = prfFirst, first.count == 32 {
            return .wrappedImmediate(prfFirst: first)
        }
        if prfEnabled == true {
            return .needsConfirmationAssertion
        }
        return .unsupported
    }
}

public struct IOSEncryptedMasterVault: Codable, Equatable, Sendable {
    public let version: UInt8
    public let hkdfSaltB64: String
    public let nonceB64: String
    public let ciphertextB64: String

    enum CodingKeys: String, CodingKey {
        case version
        case hkdfSaltB64 = "hkdf_salt_b64"
        case nonceB64 = "nonce_b64"
        case ciphertextB64 = "ciphertext_b64"
    }

    public init(version: UInt8, hkdfSaltB64: String, nonceB64: String, ciphertextB64: String) {
        self.version = version
        self.hkdfSaltB64 = hkdfSaltB64
        self.nonceB64 = nonceB64
        self.ciphertextB64 = ciphertextB64
    }
}

public enum IOSMasterVaultCryptoError: Error, Equatable, Sendable {
    case invalidInputLength
    case decryptFailed
}

public enum IOSMasterVaultCrypto {
    // Frozen wire labels: vaults sealed before the rebrand use these.
    public static let prfEvalInputLabel = "rsdesk-v2-webauthn-prf-eval-v1"
    public static let vaultHkdfInfo = Data("rsdesk-v2-vault-wrap".utf8)
    public static let vaultAadPrefix = Data("rsdesk-v2-vault-aad:".utf8)
    // Renamed labels: vaults sealed by a build between the rename and the
    // wire-format freeze use these.
    public static let renamedVaultHkdfInfo = Data("openuu-v2-vault-wrap".utf8)
    public static let renamedVaultAadPrefix = Data("openuu-v2-vault-aad:".utf8)

    public static var webauthnPrfEvalFirst: Data {
        Data(SHA256.hash(data: Data(prfEvalInputLabel.utf8)))
    }

    private static func buildAad(ownerPubkey: Data, credId: Data, prefix: Data = vaultAadPrefix) -> Data {
        var aad = Data()
        aad.reserveCapacity(prefix.count + ownerPubkey.count + credId.count)
        aad.append(prefix)
        aad.append(ownerPubkey)
        aad.append(credId)
        return aad
    }

    private static func deriveKey(
        prfOutputFirst: Data,
        hkdfSalt: Data,
        info: Data = vaultHkdfInfo
    ) -> SymmetricKey {
        HKDF<SHA256>.deriveKey(
            inputKeyMaterial: SymmetricKey(data: prfOutputFirst),
            salt: hkdfSalt,
            info: info,
            outputByteCount: 32
        )
    }

    public static func seal(
        masterSeed: Data,
        ownerPubkey: Data,
        credId: Data,
        prfOutputFirst: Data,
        hkdfSalt: Data? = nil,
        nonce: Data? = nil
    ) throws -> IOSEncryptedMasterVault {
        guard masterSeed.count == 32, ownerPubkey.count == 32, prfOutputFirst.count == 32 else {
            throw IOSMasterVaultCryptoError.invalidInputLength
        }
        let saltBytes: Data
        if let hkdfSalt {
            guard hkdfSalt.count == 32 else { throw IOSMasterVaultCryptoError.invalidInputLength }
            saltBytes = hkdfSalt
        } else {
            var bytes = [UInt8](repeating: 0, count: 32)
            for i in 0..<bytes.count { bytes[i] = UInt8.random(in: 0...255) }
            saltBytes = Data(bytes)
        }
        let nonceBytes: Data
        if let nonce {
            guard nonce.count == 12 else { throw IOSMasterVaultCryptoError.invalidInputLength }
            nonceBytes = nonce
        } else {
            nonceBytes = Data(AES.GCM.Nonce())
        }

        let key = deriveKey(prfOutputFirst: prfOutputFirst, hkdfSalt: saltBytes)
        let aad = buildAad(ownerPubkey: ownerPubkey, credId: credId)
        guard let gcmNonce = try? AES.GCM.Nonce(data: nonceBytes),
              let sealed = try? AES.GCM.seal(masterSeed, using: key, nonce: gcmNonce, authenticating: aad) else {
            throw IOSMasterVaultCryptoError.decryptFailed
        }
        var combinedCiphertext = Data()
        combinedCiphertext.append(sealed.ciphertext)
        combinedCiphertext.append(sealed.tag)
        return IOSEncryptedMasterVault(
            version: 1,
            hkdfSaltB64: saltBytes.base64EncodedString(),
            nonceB64: nonceBytes.base64EncodedString(),
            ciphertextB64: combinedCiphertext.base64EncodedString()
        )
    }

    public static func open(
        vault: IOSEncryptedMasterVault,
        ownerPubkey: Data,
        credId: Data,
        prfOutputFirst: Data
    ) throws -> Data {
        guard vault.version == 1,
              ownerPubkey.count == 32,
              prfOutputFirst.count == 32,
              let saltBytes = Data(base64Encoded: vault.hkdfSaltB64),
              saltBytes.count == 32,
              let nonceBytes = Data(base64Encoded: vault.nonceB64),
              nonceBytes.count == 12,
              let combined = Data(base64Encoded: vault.ciphertextB64),
              combined.count > 16 else {
            throw IOSMasterVaultCryptoError.decryptFailed
        }
        let ciphertext = combined.prefix(combined.count - 16)
        let tag = combined.suffix(16)
        // The vault labels are frozen wire values; the renamed variant is
        // also accepted, so a vault written by a build between the rename
        // and the freeze still opens.
        let labelSets: [(info: Data, aadPrefix: Data)] = [
            (vaultHkdfInfo, vaultAadPrefix),
            (renamedVaultHkdfInfo, renamedVaultAadPrefix),
        ]
        guard let gcmNonce = try? AES.GCM.Nonce(data: nonceBytes),
              let box = try? AES.GCM.SealedBox(nonce: gcmNonce, ciphertext: ciphertext, tag: tag) else {
            throw IOSMasterVaultCryptoError.decryptFailed
        }
        for labels in labelSets {
            let key = deriveKey(prfOutputFirst: prfOutputFirst, hkdfSalt: saltBytes, info: labels.info)
            let aad = buildAad(ownerPubkey: ownerPubkey, credId: credId, prefix: labels.aadPrefix)
            if let plaintext = try? AES.GCM.open(box, using: key, authenticating: aad),
               plaintext.count == 32 {
                return plaintext
            }
        }
        throw IOSMasterVaultCryptoError.decryptFailed
    }
}

public struct IOSAccountCachedDevice: Codable, Equatable, Sendable {
    public let deviceId: String
    public let displayName: String
    public let platform: String
    public let canBeControlled: Bool
    public let canControl: Bool
    public let sharingEnabled: Bool
    public let hostPubkeyB64: String?
    public let certVersion: UInt32
    public let deviceCertJson: String
    public let online: Bool
    public let lastSeenAt: Int64
    public let isCurrentDevice: Bool

    public init(
        deviceId: String,
        displayName: String,
        platform: String,
        canBeControlled: Bool,
        canControl: Bool,
        sharingEnabled: Bool,
        hostPubkeyB64: String?,
        certVersion: UInt32,
        deviceCertJson: String,
        online: Bool,
        lastSeenAt: Int64,
        isCurrentDevice: Bool
    ) {
        self.deviceId = deviceId
        self.displayName = displayName
        self.platform = platform
        self.canBeControlled = canBeControlled
        self.canControl = canControl
        self.sharingEnabled = sharingEnabled
        self.hostPubkeyB64 = hostPubkeyB64
        self.certVersion = certVersion
        self.deviceCertJson = deviceCertJson
        self.online = online
        self.lastSeenAt = lastSeenAt
        self.isCurrentDevice = isCurrentDevice
    }
}

public struct IOSAccountOfflineSnapshot: Codable, Equatable, Sendable {
    public let ownerId: String
    public let ownerShortId: String
    public let ownerPubkeyB64: String
    public let deviceId: String
    public let displayName: String
    public let signalUrl: String
    public let certVersion: UInt32
    public let deviceCertJson: String
    public let sessionToken: String
    public let maxRevocationSeq: UInt64
    public let cachedDevices: [IOSAccountCachedDevice]
    public let revokedDeviceIds: [String]

    public init(
        ownerId: String,
        ownerShortId: String,
        ownerPubkeyB64: String,
        deviceId: String,
        displayName: String,
        signalUrl: String,
        certVersion: UInt32,
        deviceCertJson: String,
        sessionToken: String,
        maxRevocationSeq: UInt64,
        cachedDevices: [IOSAccountCachedDevice],
        revokedDeviceIds: [String]
    ) {
        self.ownerId = ownerId
        self.ownerShortId = ownerShortId
        self.ownerPubkeyB64 = ownerPubkeyB64
        self.deviceId = deviceId
        self.displayName = displayName
        self.signalUrl = signalUrl
        self.certVersion = certVersion
        self.deviceCertJson = deviceCertJson
        self.sessionToken = sessionToken
        self.maxRevocationSeq = maxRevocationSeq
        self.cachedDevices = cachedDevices
        self.revokedDeviceIds = revokedDeviceIds
    }
}

public struct IOSAccountOfflineCache: Sendable {
    public let directoryURL: URL

    public init(directoryURL: URL) {
        self.directoryURL = directoryURL
    }

    public var snapshotURL: URL {
        directoryURL.appendingPathComponent("account_snapshot.json")
    }

    public func save(_ snapshot: IOSAccountOfflineSnapshot) throws {
        try FileManager.default.createDirectory(at: directoryURL, withIntermediateDirectories: true)
        let data = try JSONEncoder().encode(snapshot)
        try data.write(to: snapshotURL, options: [.atomic])
        try? FileManager.default.setAttributes([.posixPermissions: 0o600], ofItemAtPath: snapshotURL.path)
    }

    public func load() -> IOSAccountOfflineSnapshot? {
        guard let data = try? Data(contentsOf: snapshotURL) else { return nil }
        return try? JSONDecoder().decode(IOSAccountOfflineSnapshot.self, from: data)
    }

    public func wipeAll() throws {
        for filename in ["account_snapshot.json", "account_session.token"] {
            let url = directoryURL.appendingPathComponent(filename)
            guard FileManager.default.fileExists(atPath: url.path) else { continue }
            if let size = (try? FileManager.default.attributesOfItem(atPath: url.path)[.size] as? Int), size > 0 {
                let zeros = Data(repeating: 0, count: size)
                try? zeros.write(to: url, options: [])
            }
            try FileManager.default.removeItem(at: url)
        }
    }
}

public enum IOSDeviceCertVerifier {
    fileprivate static func appendLenPrefixed(_ buf: inout Data, _ bytes: Data) {
        var len = UInt32(bytes.count).bigEndian
        buf.append(Data(bytes: &len, count: 4))
        buf.append(bytes)
    }

    public static func verifyAndExtractHostPubkey(
        deviceCertJson: String,
        expectedOwnerPubkeyB64: String,
        expectedDeviceId: String,
        revokedDeviceIds: Set<String> = []
    ) throws -> String {
        guard !expectedDeviceId.isEmpty,
              !revokedDeviceIds.contains(expectedDeviceId) else {
            throw NSError(domain: "openuu", code: 403, userInfo: [NSLocalizedDescriptionKey: "目标电脑已被撤销授权"])
        }
        guard let data = deviceCertJson.data(using: .utf8),
              let json = try JSONSerialization.jsonObject(with: data) as? [String: Any],
              let version = json["version"] as? Int, version == 1,
              let certVersion = json["cert_version"] as? Int, certVersion > 0,
              let ownerPkB64 = json["owner_pubkey_b64"] as? String,
              ownerPkB64 == expectedOwnerPubkeyB64,
              let ownerPkRaw = Data(base64Encoded: ownerPkB64), ownerPkRaw.count == 32,
              let deviceId = json["device_id"] as? String,
              deviceId == expectedDeviceId,
              !revokedDeviceIds.contains(deviceId),
              let hostPkB64 = json["host_pubkey_b64"] as? String,
              let hostPkRaw = Data(base64Encoded: hostPkB64), hostPkRaw.count == 32,
              let platform = json["platform"] as? String,
              let caps = json["capabilities"] as? [String: Any],
              let canBeControlled = caps["can_be_controlled"] as? Bool,
              canBeControlled,
              let canControl = caps["can_control"] as? Bool,
              let issuedAtNum = json["issued_at_unix"] as? NSNumber,
              let sigB64 = json["owner_sig_b64"] as? String,
              let sigRaw = Data(base64Encoded: sigB64),
              let devPub = json["device_pubkey"] as? [String: Any],
              let alg = devPub["alg"] as? String,
              (alg == "ed25519" || alg == "p256_spki_der"),
              let rawArr = devPub["spki_or_raw"] as? [Int],
              !rawArr.isEmpty else {
            throw IOSMasterVaultCryptoError.decryptFailed
        }
        let issuedAt = issuedAtNum.int64Value
        let keyBytes = Data(rawArr.map { UInt8(clamping: $0) })

        func transcript(domain: String) -> Data {
            var transcript = Data(domain.utf8)
            transcript.append(UInt8(version))
            var cvBe = UInt32(certVersion).bigEndian
            transcript.append(Data(bytes: &cvBe, count: 4))
            appendLenPrefixed(&transcript, Data(ownerPkB64.utf8))
            appendLenPrefixed(&transcript, Data(deviceId.utf8))
            appendLenPrefixed(&transcript, Data(alg.utf8))
            appendLenPrefixed(&transcript, keyBytes)
            transcript.append(1)
            appendLenPrefixed(&transcript, Data(hostPkB64.utf8))
            appendLenPrefixed(&transcript, Data(platform.utf8))
            transcript.append(canBeControlled ? 1 : 0)
            transcript.append(canControl ? 1 : 0)
            var issuedBe = issuedAt.bigEndian
            transcript.append(Data(bytes: &issuedBe, count: 8))
            return transcript
        }

        let ownerKey = try Curve25519.Signing.PublicKey(rawRepresentation: ownerPkRaw)
        // The transcript domain is a frozen wire value; the renamed variant
        // is also accepted, so a certificate written by a build between the
        // rename and the freeze still verifies.
        let domains = ["rsdesk-v2-device-cert:", "openuu-v2-device-cert:"]
        guard domains.contains(where: { ownerKey.isValidSignature(sigRaw, for: transcript(domain: $0)) }) else {
            throw IOSMasterVaultCryptoError.decryptFailed
        }
        return hostPkB64
    }
}

public struct IOSVerifiedRevocationEvent: Equatable, Sendable {
    public let seq: UInt64
    public let revokedDeviceId: String
    public let revokedAtUnix: Int64
}

public enum IOSRevocationEventVerifier {
    /// The renamed transcript domain, accepted for events written by a build
    /// between the rename and the wire-format freeze.
    public static let renamedRevocationDomain = "openuu-v2-revoke:"

    public static func canonicalTranscript(
        version: UInt8,
        seq: UInt64,
        ownerPubkeyB64: String,
        revokedDeviceId: String,
        revokedAtUnix: Int64,
        domain: String = "rsdesk-v2-revoke:"
    ) -> Data {
        var transcript = Data(domain.utf8)
        transcript.append(version)
        IOSDeviceCertVerifier.appendLenPrefixed(&transcript, Data(ownerPubkeyB64.utf8))
        var seqBe = seq.bigEndian
        transcript.append(Data(bytes: &seqBe, count: 8))
        IOSDeviceCertVerifier.appendLenPrefixed(&transcript, Data(revokedDeviceId.utf8))
        var tsBe = revokedAtUnix.bigEndian
        transcript.append(Data(bytes: &tsBe, count: 8))
        return transcript
    }

    public static func verify(
        eventDict: [String: Any],
        expectedOwnerPubkeyB64: String
    ) throws -> IOSVerifiedRevocationEvent {
        guard let versionNum = eventDict["version"] as? NSNumber,
              versionNum.intValue == 1,
              let seqNum = eventDict["seq"] as? NSNumber,
              seqNum.uint64Value > 0,
              let ownerPkB64 = eventDict["owner_pubkey_b64"] as? String,
              ownerPkB64 == expectedOwnerPubkeyB64,
              let ownerPkRaw = Data(base64Encoded: ownerPkB64), ownerPkRaw.count == 32,
              let revokedDeviceId = eventDict["revoked_device_id"] as? String,
              !revokedDeviceId.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
              let revokedAtNum = eventDict["revoked_at_unix"] as? NSNumber,
              let sigB64 = eventDict["owner_sig_b64"] as? String,
              let sigRaw = Data(base64Encoded: sigB64), sigRaw.count == 64 else {
            throw IOSMasterVaultCryptoError.decryptFailed
        }
        let seq = seqNum.uint64Value
        let revokedAt = revokedAtNum.int64Value
        let transcript = canonicalTranscript(
            version: 1,
            seq: seq,
            ownerPubkeyB64: ownerPkB64,
            revokedDeviceId: revokedDeviceId,
            revokedAtUnix: revokedAt
        )
        let ownerKey = try Curve25519.Signing.PublicKey(rawRepresentation: ownerPkRaw)
        // The transcript domain is a frozen wire value; the renamed variant
        // is also accepted, so a revocation event written by a build between
        // the rename and the freeze still verifies. The fallback transcript
        // is only built when the frozen one fails.
        if !ownerKey.isValidSignature(sigRaw, for: transcript) {
            let renamedTranscript = IOSRevocationEventVerifier.canonicalTranscript(
                version: 1,
                seq: seq,
                ownerPubkeyB64: ownerPkB64,
                revokedDeviceId: revokedDeviceId,
                revokedAtUnix: revokedAt,
                domain: IOSRevocationEventVerifier.renamedRevocationDomain
            )
            guard ownerKey.isValidSignature(sigRaw, for: renamedTranscript) else {
                throw IOSMasterVaultCryptoError.decryptFailed
            }
        }
        return IOSVerifiedRevocationEvent(
            seq: seq,
            revokedDeviceId: revokedDeviceId,
            revokedAtUnix: revokedAt
        )
    }
}

public struct IOSMasterIdentity: Sendable {
    /// The wallet prefix is a frozen wire value: secrets exported before the
    /// rebrand carry it, and a recovery key must never be invalidated by a
    /// rebrand.
    public static let walletSecretPrefix = "rsdesk-rk1:"
    /// The renamed prefix is also accepted, so a secret produced by a build
    /// between the rename and the wire-format freeze still imports.
    public static let renamedWalletSecretPrefix = "openuu-rk1:"
    public let seed: Data
    private let signingKey: Curve25519.Signing.PrivateKey

    public init(seed: Data) throws {
        guard seed.count == 32 else { throw IOSMasterVaultCryptoError.invalidInputLength }
        self.seed = seed
        self.signingKey = try Curve25519.Signing.PrivateKey(rawRepresentation: seed)
    }

    public static func generate() throws -> IOSMasterIdentity {
        let key = Curve25519.Signing.PrivateKey()
        return try IOSMasterIdentity(seed: key.rawRepresentation)
    }

    public init(walletSecret: String) throws {
        let trimmed = walletSecret.trimmingCharacters(in: .whitespacesAndNewlines)
        let matched = trimmed.hasPrefix(Self.walletSecretPrefix) ? Self.walletSecretPrefix
            : (trimmed.hasPrefix(Self.renamedWalletSecretPrefix) ? Self.renamedWalletSecretPrefix : nil)
        guard let matched else {
            throw IOSMasterVaultCryptoError.invalidInputLength
        }
        let body = String(trimmed.dropFirst(matched.count))
        guard let decoded = IOSBase64UrlCodec.decode(body), decoded.count == 32 else {
            throw IOSMasterVaultCryptoError.invalidInputLength
        }
        try self.init(seed: decoded)
    }

    public var publicKeyRaw: Data { signingKey.publicKey.rawRepresentation }
    public var ownerPubkeyB64: String { publicKeyRaw.base64EncodedString() }
    public var walletSecret: String { Self.walletSecretPrefix + IOSBase64UrlCodec.encodeNoPad(seed) }

    public var ownerId: String {
        var msg = Data("rsdesk-owner-v1:".utf8)
        msg.append(publicKeyRaw)
        let digest = Data(SHA256.hash(data: msg))
        return digest.prefix(16).map { String(format: "%02x", $0) }.joined()
    }

    public var ownerShortId: String {
        let upper = ownerId.uppercased()
        guard upper.count >= 8 else { return upper }
        let idx4 = upper.index(upper.startIndex, offsetBy: 4)
        let idx8 = upper.index(upper.startIndex, offsetBy: 8)
        return "\(upper[..<idx4])·\(upper[idx4..<idx8])"
    }

    private func sign(_ data: Data) throws -> Data {
        try signingKey.signature(for: data)
    }

    /// Signs the nonce that a service gives at sign-in. It is signed as it comes, by the key that device
    /// certificates are signed with, so anything that has not the length of a nonce is refused.
    public func signSignInNonce(_ nonceB64: String) throws -> String {
        guard let nonce = Data(base64Encoded: nonceB64), nonce.count == 32 else {
            throw IOSMasterVaultCryptoError.invalidInputLength
        }
        return try sign(nonce).base64EncodedString()
    }

    public func signPasskeyBind(challengeId: String, credIdB64Url: String) throws -> String {
        let msg = Data("rsdesk-v2-passkey-bind:\(challengeId):\(credIdB64Url)".utf8)
        return try sign(msg).base64EncodedString()
    }

    public func signPasskeyAdmin(action: String, target: String, timestampUnix: Int64) throws -> String {
        let msg = Data("rsdesk-v2-passkey-admin:\(action):\(target):\(timestampUnix)".utf8)
        return try sign(msg).base64EncodedString()
    }

    public func signDeviceCertificateDict(
        certVersion: UInt32,
        deviceId: String,
        devicePubkeySpkiDer: Data,
        platform: String,
        issuedAtUnix: Int64
    ) throws -> [String: Any] {
        var transcript = Data("rsdesk-v2-device-cert:".utf8)
        transcript.append(1)
        var cvBe = certVersion.bigEndian
        transcript.append(Data(bytes: &cvBe, count: 4))
        IOSDeviceCertVerifier.appendLenPrefixed(&transcript, Data(ownerPubkeyB64.utf8))
        IOSDeviceCertVerifier.appendLenPrefixed(&transcript, Data(deviceId.utf8))
        IOSDeviceCertVerifier.appendLenPrefixed(&transcript, Data("p256_spki_der".utf8))
        IOSDeviceCertVerifier.appendLenPrefixed(&transcript, devicePubkeySpkiDer)
        transcript.append(0) // host_pubkey_b64 = None
        IOSDeviceCertVerifier.appendLenPrefixed(&transcript, Data(platform.utf8))
        transcript.append(0) // can_be_controlled = false
        transcript.append(1) // can_control = true
        var issuedBe = issuedAtUnix.bigEndian
        transcript.append(Data(bytes: &issuedBe, count: 8))

        let sigB64 = try sign(transcript).base64EncodedString()
        return [
            "version": 1,
            "cert_version": Int(certVersion),
            "owner_pubkey_b64": ownerPubkeyB64,
            "device_id": deviceId,
            "device_pubkey": [
                "alg": "p256_spki_der",
                "spki_or_raw": devicePubkeySpkiDer.map { Int($0) },
            ],
            "host_pubkey_b64": NSNull(),
            "platform": platform,
            "capabilities": [
                "can_be_controlled": false,
                "can_control": true,
            ],
            "issued_at_unix": issuedAtUnix,
            "owner_sig_b64": sigB64,
        ]
    }

    public func signDeviceCertificateJson(
        certVersion: UInt32,
        deviceId: String,
        devicePubkeySpkiDer: Data,
        platform: String,
        issuedAtUnix: Int64
    ) throws -> String {
        let dict = try signDeviceCertificateDict(
            certVersion: certVersion,
            deviceId: deviceId,
            devicePubkeySpkiDer: devicePubkeySpkiDer,
            platform: platform,
            issuedAtUnix: issuedAtUnix
        )
        let data = try JSONSerialization.data(withJSONObject: dict, options: [])
        guard let str = String(data: data, encoding: .utf8) else {
            throw IOSMasterVaultCryptoError.decryptFailed
        }
        return str
    }

    public func signRevocationEventDict(
        seq: UInt64,
        revokedDeviceId: String,
        revokedAtUnix: Int64
    ) throws -> [String: Any] {
        let transcript = IOSRevocationEventVerifier.canonicalTranscript(
            version: 1,
            seq: seq,
            ownerPubkeyB64: ownerPubkeyB64,
            revokedDeviceId: revokedDeviceId,
            revokedAtUnix: revokedAtUnix
        )
        let sigB64 = try sign(transcript).base64EncodedString()
        return [
            "version": 1,
            "owner_pubkey_b64": ownerPubkeyB64,
            "seq": seq,
            "revoked_device_id": revokedDeviceId,
            "revoked_at_unix": revokedAtUnix,
            "owner_sig_b64": sigB64,
        ]
    }
}

public enum IOSQrEnrollmentCrypto {
    private static let hkdfInfo = Data("rsdesk-v2-qr-enroll-v1".utf8)
    // Envelopes sealed by a build between the rename and the freeze used the
    // renamed HKDF info; it is accepted on open only.
    private static let renamedHkdfInfo = Data("openuu-v2-qr-enroll-v1".utf8)

    public static func seal(
        masterSeed: Data,
        receiverX25519PublicKey: Data
    ) throws -> [String: Any] {
        guard masterSeed.count == 32, receiverX25519PublicKey.count == 32 else {
            throw IOSMasterVaultCryptoError.invalidInputLength
        }
        let senderPriv = Curve25519.KeyAgreement.PrivateKey()
        let senderPubRaw = senderPriv.publicKey.rawRepresentation
        let peerPub = try Curve25519.KeyAgreement.PublicKey(rawRepresentation: receiverX25519PublicKey)
        let shared = try senderPriv.sharedSecretFromKeyAgreement(with: peerPub)
        let key = shared.hkdfDerivedSymmetricKey(
            using: SHA256.self,
            salt: senderPubRaw,
            sharedInfo: hkdfInfo,
            outputByteCount: 32
        )
        let nonce = AES.GCM.Nonce()
        let sealed = try AES.GCM.seal(masterSeed, using: key, nonce: nonce, authenticating: receiverX25519PublicKey)
        var combined = Data()
        combined.append(sealed.ciphertext)
        combined.append(sealed.tag)
        return [
            "version": 1,
            "sender_x25519_pub_b64": senderPubRaw.base64EncodedString(),
            "nonce_b64": Data(nonce).base64EncodedString(),
            "ciphertext_b64": combined.base64EncodedString(),
        ]
    }

    public static func open(
        envelopeDict: [String: Any],
        receiverX25519SecretKey: Data
    ) throws -> Data {
        guard let versionNum = envelopeDict["version"] as? NSNumber,
              versionNum.intValue == 1,
              let senderPubB64 = envelopeDict["sender_x25519_pub_b64"] as? String,
              let senderPubRaw = Data(base64Encoded: senderPubB64), senderPubRaw.count == 32,
              let nonceB64 = envelopeDict["nonce_b64"] as? String,
              let nonceRaw = Data(base64Encoded: nonceB64), nonceRaw.count == 12,
              let ctB64 = envelopeDict["ciphertext_b64"] as? String,
              let combined = Data(base64Encoded: ctB64), combined.count > 16,
              receiverX25519SecretKey.count == 32 else {
            throw IOSMasterVaultCryptoError.decryptFailed
        }
        let localPriv = try Curve25519.KeyAgreement.PrivateKey(rawRepresentation: receiverX25519SecretKey)
        let localPubRaw = localPriv.publicKey.rawRepresentation
        let senderPub = try Curve25519.KeyAgreement.PublicKey(rawRepresentation: senderPubRaw)
        let shared = try localPriv.sharedSecretFromKeyAgreement(with: senderPub)
        let gcmNonce = try AES.GCM.Nonce(data: nonceRaw)
        let box = try AES.GCM.SealedBox(
            nonce: gcmNonce,
            ciphertext: combined.prefix(combined.count - 16),
            tag: combined.suffix(16)
        )
        // Envelopes sealed by a build between the rename and the freeze used
        // the renamed HKDF info; try the frozen one first.
        var plain: Data?
        for info in [hkdfInfo, renamedHkdfInfo] {
            let key = shared.hkdfDerivedSymmetricKey(
                using: SHA256.self,
                salt: senderPubRaw,
                sharedInfo: info,
                outputByteCount: 32
            )
            if let opened = try? AES.GCM.open(box, using: key, authenticating: localPubRaw) {
                plain = opened
                break
            }
        }
        guard let plain, plain.count == 32 else { throw IOSMasterVaultCryptoError.decryptFailed }
        return plain
    }

    public static func buildUri(signalUrl: String, slotId: String, ephemeralSecret: Data) -> String {
        var allowed = CharacterSet.alphanumerics
        allowed.insert(charactersIn: "-_.~")
        let sigEnc = signalUrl.addingPercentEncoding(withAllowedCharacters: allowed) ?? signalUrl
        let slotEnc = slotId.addingPercentEncoding(withAllowedCharacters: allowed) ?? slotId
        return "rsdesk://enroll?sig=\(sigEnc)&slot=\(slotEnc)&k=\(IOSBase64UrlCodec.encodeNoPad(ephemeralSecret))"
    }

    public static func parseUri(_ uri: String) throws -> (signalUrl: String, slotId: String, ephemeralSecret: Data) {
        let trimmed = uri.trimmingCharacters(in: .whitespacesAndNewlines)
        // The URI scheme is an interchange format: it keeps the pre-rename
        // spelling so a pre-rename peer can scan it, and both spellings parse.
        let scheme = trimmed.hasPrefix("openuu://enroll?") ? "openuu://enroll?"
            : (trimmed.hasPrefix("rsdesk://enroll?") ? "rsdesk://enroll?" : nil)
        guard let scheme else {
            throw IOSMasterVaultCryptoError.invalidInputLength
        }
        let query = String(trimmed.dropFirst(scheme.count))
        var params: [String: String] = [:]
        for pair in query.split(separator: "&") {
            let parts = pair.split(separator: "=", maxSplits: 1)
            guard parts.count == 2 else { continue }
            let k = String(parts[0])
            let v = String(parts[1]).removingPercentEncoding ?? String(parts[1])
            params[k] = v
        }
        guard let sig = params["sig"], !sig.isEmpty,
              let slot = params["slot"], !slot.isEmpty,
              let kStr = params["k"],
              let secret = IOSBase64UrlCodec.decode(kStr), secret.count == 32 else {
            throw IOSMasterVaultCryptoError.invalidInputLength
        }
        return (sig, slot, secret)
    }
}
