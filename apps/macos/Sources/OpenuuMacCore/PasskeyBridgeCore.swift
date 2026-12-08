import CryptoKit
import Foundation

public enum Base64UrlCodec {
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

public struct PasskeyRegisterStartChallenge: Equatable, Sendable {
    public let challengeId: String
    public let challenge: Data
    public let userId: Data
}

public struct PasskeyLoginStartChallenge: Equatable, Sendable {
    public let challengeId: String
    public let challenge: Data
}

public enum PasskeyStartChallengeParser {
    public static func parseRegisterStart(_ data: Data) throws -> PasskeyRegisterStartChallenge {
        guard let json = try JSONSerialization.jsonObject(with: data) as? [String: Any],
              let challengeId = json["challenge_id"] as? String, !challengeId.isEmpty,
              let chStr = json["challenge_b64url"] as? String,
              let challenge = Base64UrlCodec.decode(chStr), !challenge.isEmpty else {
            throw MasterVaultCryptoError.invalidInputLength
        }
        let userId: Data
        if let uidStr = json["user_id_b64url"] as? String,
           let decoded = Base64UrlCodec.decode(uidStr), !decoded.isEmpty {
            userId = decoded
        } else {
            userId = Data(UUID().uuidString.utf8)
        }
        return PasskeyRegisterStartChallenge(
            challengeId: challengeId,
            challenge: challenge,
            userId: userId
        )
    }

    public static func parseLoginStart(_ data: Data) throws -> PasskeyLoginStartChallenge {
        guard let json = try JSONSerialization.jsonObject(with: data) as? [String: Any],
              let challengeId = json["challenge_id"] as? String, !challengeId.isEmpty,
              let chStr = json["challenge_b64url"] as? String,
              let challenge = Base64UrlCodec.decode(chStr), !challenge.isEmpty else {
            throw MasterVaultCryptoError.invalidInputLength
        }
        return PasskeyLoginStartChallenge(
            challengeId: challengeId,
            challenge: challenge
        )
    }
}

public enum PasskeyDomainMatcher {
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

public enum PrfRegistrationOutcome: Equatable, Sendable {
    case wrappedImmediate(prfFirst: Data)
    case needsConfirmationAssertion
    case unsupported

    public static func classify(prfEnabled: Bool?, prfFirst: Data?) -> PrfRegistrationOutcome {
        if let first = prfFirst, first.count == 32 {
            return .wrappedImmediate(prfFirst: first)
        }
        if prfEnabled == true {
            return .needsConfirmationAssertion
        }
        return .unsupported
    }
}

public struct OpenuuEncryptedMasterVault: Codable, Equatable, Sendable {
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

public enum MasterVaultCryptoError: Error, Equatable, Sendable {
    case invalidInputLength
    case decryptFailed
}

public enum MasterVaultCrypto {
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
    ) throws -> OpenuuEncryptedMasterVault {
        guard masterSeed.count == 32, ownerPubkey.count == 32, prfOutputFirst.count == 32 else {
            throw MasterVaultCryptoError.invalidInputLength
        }
        let saltBytes: Data
        if let hkdfSalt {
            guard hkdfSalt.count == 32 else { throw MasterVaultCryptoError.invalidInputLength }
            saltBytes = hkdfSalt
        } else {
            var bytes = [UInt8](repeating: 0, count: 32)
            for i in 0..<bytes.count { bytes[i] = UInt8.random(in: 0...255) }
            saltBytes = Data(bytes)
        }
        let nonceBytes: Data
        if let nonce {
            guard nonce.count == 12 else { throw MasterVaultCryptoError.invalidInputLength }
            nonceBytes = nonce
        } else {
            nonceBytes = Data(AES.GCM.Nonce())
        }

        let key = deriveKey(prfOutputFirst: prfOutputFirst, hkdfSalt: saltBytes)
        let aad = buildAad(ownerPubkey: ownerPubkey, credId: credId)
        guard let gcmNonce = try? AES.GCM.Nonce(data: nonceBytes),
              let sealed = try? AES.GCM.seal(masterSeed, using: key, nonce: gcmNonce, authenticating: aad) else {
            throw MasterVaultCryptoError.decryptFailed
        }
        var combinedCiphertext = Data()
        combinedCiphertext.append(sealed.ciphertext)
        combinedCiphertext.append(sealed.tag)
        return OpenuuEncryptedMasterVault(
            version: 1,
            hkdfSaltB64: saltBytes.base64EncodedString(),
            nonceB64: nonceBytes.base64EncodedString(),
            ciphertextB64: combinedCiphertext.base64EncodedString()
        )
    }

    public static func open(
        vault: OpenuuEncryptedMasterVault,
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
            throw MasterVaultCryptoError.decryptFailed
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
            throw MasterVaultCryptoError.decryptFailed
        }
        for labels in labelSets {
            let key = deriveKey(prfOutputFirst: prfOutputFirst, hkdfSalt: saltBytes, info: labels.info)
            let aad = buildAad(ownerPubkey: ownerPubkey, credId: credId, prefix: labels.aadPrefix)
            if let plaintext = try? AES.GCM.open(box, using: key, authenticating: aad),
               plaintext.count == 32 {
                return plaintext
            }
        }
        throw MasterVaultCryptoError.decryptFailed
    }
}

public struct AccountCachedDevice: Codable, Equatable, Sendable {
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

public struct AccountOfflineSnapshot: Codable, Equatable, Sendable {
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
    public let cachedDevices: [AccountCachedDevice]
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
        cachedDevices: [AccountCachedDevice],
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

public struct AccountOfflineCache: Sendable {
    public let directoryURL: URL

    public init(directoryURL: URL) {
        self.directoryURL = directoryURL
    }

    public var snapshotURL: URL {
        directoryURL.appendingPathComponent("account_snapshot.json")
    }

    public func save(_ snapshot: AccountOfflineSnapshot) throws {
        try FileManager.default.createDirectory(at: directoryURL, withIntermediateDirectories: true)
        let data = try JSONEncoder().encode(snapshot)
        try data.write(to: snapshotURL, options: [.atomic])
        try? FileManager.default.setAttributes([.posixPermissions: 0o600], ofItemAtPath: snapshotURL.path)
    }

    public func load() -> AccountOfflineSnapshot? {
        guard let data = try? Data(contentsOf: snapshotURL) else { return nil }
        return try? JSONDecoder().decode(AccountOfflineSnapshot.self, from: data)
    }

    public func wipeAll() throws {
        for filename in ["account_snapshot.json", "account_session.token", "master_identity.seed"] {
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

public struct PasskeyCapabilitySnapshot: Codable, Equatable, Sendable {
    public let supported: Bool
    public let prfSupported: Bool
    public let domainMatched: Bool
    public let reason: String?

    public init(supported: Bool, prfSupported: Bool, domainMatched: Bool, reason: String?) {
        self.supported = supported
        self.prfSupported = prfSupported
        self.domainMatched = domainMatched
        self.reason = reason
    }
}
