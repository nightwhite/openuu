import CryptoKit
import Foundation

public enum IOSIcePolicy: String, Equatable, Sendable {
    case all
    case relay
}

public struct IOSIceConfig: Equatable, Sendable {
    public let policy: IOSIcePolicy
    public let urls: [String]
}

public enum IOSIceControllerError: Error, Equatable, Sendable {
    case turnNotConfigured
}

public struct IOSIcePolicyController: Sendable {
    public private(set) var current: IOSIceConfig
    private let stunUrls: [String]
    private let turnUrls: [String]

    public init(stunUrls: [String], turnUrls: [String]) {
        self.stunUrls = stunUrls
        self.turnUrls = turnUrls
        self.current = IOSIceConfig(policy: .all, urls: stunUrls)
    }

    public mutating func escalateToRelayAfterDirectFailure() throws -> IOSIceConfig {
        guard !turnUrls.isEmpty else {
            throw IOSIceControllerError.turnNotConfigured
        }
        let next = IOSIceConfig(policy: .relay, urls: turnUrls)
        current = next
        return next
    }
}

public enum IOSTextCommitError: Error, Equatable, Sendable {
    case empty
    case exceedsMaxUtf8Bytes(Int)
}

public enum IOSTextCommitBuilder {
    public static let maxUtf8Bytes = 512

    public static func buildPayload(text: String) throws -> Data {
        let utf8Count = text.utf8.count
        guard utf8Count > 0 else {
            throw IOSTextCommitError.empty
        }
        guard utf8Count <= maxUtf8Bytes else {
            throw IOSTextCommitError.exceedsMaxUtf8Bytes(utf8Count)
        }
        let obj: [String: Any] = ["type": "text_commit", "text": text]
        return try JSONSerialization.data(withJSONObject: obj, options: [])
    }
}

public enum P256SpkiCodecError: Error, Equatable, Sendable {
    case invalidX963Length(Int)
}

public enum P256SpkiCodec {
    // ASN.1 SubjectPublicKeyInfo header for id-ecPublicKey (1.2.840.10045.2.1) + prime256v1 (1.2.840.10045.3.1.7)
    private static let spkiHeader: [UInt8] = [
        0x30, 0x59, 0x30, 0x13,
        0x06, 0x07, 0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x02, 0x01,
        0x06, 0x08, 0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x03, 0x01, 0x07,
        0x03, 0x42, 0x00,
    ]

    public static func encodeSpkiDer(x963PublicKey: Data) throws -> Data {
        guard x963PublicKey.count == 65, x963PublicKey.first == 0x04 else {
            throw P256SpkiCodecError.invalidX963Length(x963PublicKey.count)
        }
        var der = Data(spkiHeader)
        der.append(x963PublicKey)
        return der
    }
}

public enum OpenuuCryptoTranscript {
    public static func deviceAuthPayload(deviceId: String, nonce: Data) -> Data {
        var buf = Data("rsdesk-v1-device-auth:".utf8)
        buf.append(Data(deviceId.utf8))
        buf.append(nonce)
        return buf
    }

    public static func hostHandshakePayload(nonce: Data, controllerId: String) -> Data {
        var buf = Data("rsdesk-v1-host-handshake:".utf8)
        buf.append(Data(controllerId.utf8))
        buf.append(0x3A)
        buf.append(nonce)
        return buf
    }

    public static func verifyHostHandshake(
        pinnedPubkey: Data,
        presentedPubkey: Data,
        nonce: Data,
        controllerId: String,
        signature: Data
    ) -> Bool {
        guard pinnedPubkey.count == 32, presentedPubkey.count == 32 else { return false }
        var diff: UInt8 = 0
        for (a, b) in zip(pinnedPubkey, presentedPubkey) {
            diff |= (a ^ b)
        }
        guard diff == 0 else { return false }
        guard let key = try? Curve25519.Signing.PublicKey(rawRepresentation: pinnedPubkey) else {
            return false
        }
        let msg = hostHandshakePayload(nonce: nonce, controllerId: controllerId)
        return key.isValidSignature(signature, for: msg)
    }

    public static func fingerprint(forHostPubkey pubkey: Data) -> String {
        let digest = SHA256.hash(data: pubkey)
        return Data(digest.prefix(16)).base64EncodedString()
    }
}

public enum OpenuuWalletError: Error, Equatable, Sendable {
    case invalidSecret
}

public enum OpenuuWalletCodec {
    // The wallet prefix is a frozen wire value: secrets exported before the
    // rebrand carry it, and a recovery key must never be invalidated by a
    // rebrand.
    private static let prefix = "rsdesk-rk1:"
    // The renamed prefix is also accepted, so a secret produced by a build
    // between the rename and the wire-format freeze still imports.
    private static let renamedPrefix = "openuu-rk1:"

    public static func createSecret() -> String {
        let priv = Curve25519.Signing.PrivateKey()
        let raw = priv.rawRepresentation
        let urlSafe = raw.base64EncodedString()
            .replacingOccurrences(of: "+", with: "-")
            .replacingOccurrences(of: "/", with: "_")
            .replacingOccurrences(of: "=", with: "")
        return prefix + urlSafe
    }

    public static func importSecret(_ secret: String) throws -> String {
        let trimmed = secret.trimmingCharacters(in: .whitespacesAndNewlines)
        let matched = trimmed.hasPrefix(prefix) ? prefix
            : (trimmed.hasPrefix(renamedPrefix) ? renamedPrefix : nil)
        guard let matched else { throw OpenuuWalletError.invalidSecret }
        var b64 = String(trimmed.dropFirst(matched.count))
            .replacingOccurrences(of: "-", with: "+")
            .replacingOccurrences(of: "_", with: "/")
        while b64.count % 4 != 0 { b64.append("=") }
        guard let seed = Data(base64Encoded: b64), seed.count == 32 else {
            throw OpenuuWalletError.invalidSecret
        }
        let priv = try Curve25519.Signing.PrivateKey(rawRepresentation: seed)
        return priv.publicKey.rawRepresentation.base64EncodedString()
    }
}

public struct OpenuuParsedPairing: Equatable, Sendable {
    public let hostId: String
    public let hostName: String
    public let signalUrl: String
    public let code6Digit: String
    public let hostPubkeyB64: String
    public let fingerprint: String
    public let expiresAtUnix: Int64
}

public enum OpenuuPairingUriError: Error, Equatable, Sendable {
    case invalidUri
}

public enum OpenuuPairingUriParser {
    public static func parse(_ uri: String) throws -> OpenuuParsedPairing {
        let trimmed = uri.trimmingCharacters(in: .whitespacesAndNewlines)
        // The URI scheme is an interchange format: both the pre-rename and
        // the current spelling are accepted.
        guard trimmed.hasPrefix("openuu://pair?") || trimmed.hasPrefix("rsdesk://pair?"),
              let comps = URLComponents(string: trimmed),
              let items = comps.queryItems else {
            throw OpenuuPairingUriError.invalidUri
        }
        var dict: [String: String] = [:]
        for item in items {
            if let v = item.value { dict[item.name] = v }
        }
        guard let hostId = dict["hid"], !hostId.isEmpty,
              let hostName = dict["name"], !hostName.isEmpty,
              let signalUrl = dict["sig"], !signalUrl.isEmpty,
              let code = dict["code"], code.count == 6, code.allSatisfy(\.isNumber),
              let pkRawUrl = dict["pk"],
              let expStr = dict["exp"], let exp = Int64(expStr) else {
            throw OpenuuPairingUriError.invalidUri
        }
        var pkB64 = pkRawUrl
            .replacingOccurrences(of: "-", with: "+")
            .replacingOccurrences(of: "_", with: "/")
        while pkB64.count % 4 != 0 { pkB64.append("=") }
        guard let pkData = Data(base64Encoded: pkDataNormalized(pkB64)), pkData.count == 32 else {
            throw OpenuuPairingUriError.invalidUri
        }
        return OpenuuParsedPairing(
            hostId: hostId,
            hostName: hostName,
            signalUrl: signalUrl,
            code6Digit: code,
            hostPubkeyB64: pkData.base64EncodedString(),
            fingerprint: OpenuuCryptoTranscript.fingerprint(forHostPubkey: pkData),
            expiresAtUnix: exp
        )
    }

    private static func pkDataNormalized(_ s: String) -> String { s }
}

public enum OpenuuSignalURLMapper {
    public static func wsURL(from raw: String) -> URL? {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return nil }
        let withScheme = trimmed.contains("://") ? trimmed : "wss://\(trimmed)"
        guard var comps = URLComponents(string: withScheme),
              let scheme = comps.scheme?.lowercased(),
              let host = comps.host, !host.isEmpty else {
            return nil
        }
        switch scheme {
        case "ws", "http": comps.scheme = "ws"
        case "wss", "https": comps.scheme = "wss"
        default: return nil
        }
        if comps.path.isEmpty || comps.path == "/" {
            comps.path = "/ws"
        }
        comps.query = nil
        comps.fragment = nil
        return comps.url
    }

    public static func wsURL(from signalURL: URL) -> URL? {
        wsURL(from: signalURL.absoluteString)
    }

    public static func httpURL(from raw: String, path: String, queryItems: [URLQueryItem] = []) -> URL? {
        guard let ws = wsURL(from: raw) else { return nil }
        return httpURL(from: ws, path: path, queryItems: queryItems)
    }

    public static func httpURL(from signalURL: URL, path: String, queryItems: [URLQueryItem] = []) -> URL? {
        guard var comps = URLComponents(url: signalURL, resolvingAgainstBaseURL: false),
              let host = comps.host, !host.isEmpty else {
            return nil
        }
        switch comps.scheme?.lowercased() {
        case "ws": comps.scheme = "http"
        case "wss": comps.scheme = "https"
        case "http", "https": break
        default: return nil
        }
        comps.path = path
        comps.queryItems = queryItems.isEmpty ? nil : queryItems
        comps.fragment = nil
        return comps.url
    }
}
