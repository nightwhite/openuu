import CoreMedia
import CryptoKit
import Foundation
import LocalAuthentication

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

public struct IOSSessionTarget: Sendable {
    public let hostId: String
    public let streamId: String
    public private(set) var viewportJson: String

    public init(hostId: String, streamId: String, viewportJson: String) {
        self.hostId = hostId
        self.streamId = streamId
        self.viewportJson = viewportJson
    }

    @discardableResult
    public mutating func updateViewport(hostId: String, streamId: String, viewportJson: String) -> Bool {
        guard self.hostId == hostId, self.streamId == streamId else { return false }
        self.viewportJson = viewportJson
        return true
    }
}

/// While the pointer channel still holds unsent bytes only the newest move waits: an older one would only arrive late.
public struct LatestPointerMove: Sendable {
    private var waiting: Data?
    public init() {}

    /// The move to send now, or nil when it has to wait.
    public mutating func offer(_ move: Data, buffered: UInt64) -> Data? {
        waiting = buffered > 0 ? move : nil
        return buffered > 0 ? nil : move
    }

    /// The waiting move: for when the channel has drained, and ahead of a click or a scroll.
    public mutating func take() -> Data? {
        defer { waiting = nil }
        return waiting
    }
}

/// What an error from the signaling server means for a session being opened.
public enum IOSSignalRefusal: Equatable, Sendable {
    /// The server still holds this device's earlier connection, which it usually drops within moments.
    case retry
    case fail(String)

    /// Trouble which may be over by the next try: nothing was decided against this device.
    public static func passes(code: String?) -> Bool {
        ["host_offline", "host_syncing", "ice_config_failed", "controller_conflict"].contains(code ?? "")
    }

    /// The service no longer takes this device's session token, which may only have run out.
    public static func deniesPass(code: String?) -> Bool {
        ["unauthorized", "session_expired"].contains(code ?? "")
    }

    public static func of(code: String?, message: String?, service: Bool, retried: Int) -> IOSSignalRefusal {
        switch code {
        case "controller_conflict": return retried < 3 ? .retry : .fail("这台设备上一次的连接还没结束，请稍后再试")
        // A reconnect the app made by itself, turned down because the session was ended on purpose.
        case "session_taken_over": return .fail(IOSSessionEnd.takenOver)
        case "sharing_stopped": return .fail(IOSSessionEnd.captureStopped)
        case "host_offline": return .fail(IOSServiceError.offline.rawValue)
        case "host_syncing": return .fail("目标电脑正在同步授权，请稍后重试")
        case "ice_config_failed": return .fail("无法获取连接配置，请检查网络和中继服务")
        case "host_locked" where service: return .fail("请先在远端 Mac 上解锁，再重新连接")
        case "host_permissions" where service: return .fail("请在远端 Mac 开启屏幕录制和辅助功能")
        default: return .fail(service ? "Mac 拒绝连接，请确认已开启共享并完成配对" : message ?? "连接被拒绝")
        }
    }
}

/// What `session_locked` from the Mac says about using it. A Mac from before only locks: its lock screen takes no input.
public struct IOSSessionLock: Equatable, Sendable {
    /// The lock screen takes no input: only watch.
    public let viewOnly: Bool
    /// The lock screen is in the picture and takes input, so the session stays usable.
    public let lockScreen: Bool

    /// How the Mac's `session_locked` message reads; nil for another message.
    public static func of(_ message: [String: Any]) -> IOSSessionLock? {
        guard message["type"] as? String == "session_locked" else { return nil }
        let locked = message["locked"] as? Bool ?? true
        let controllable = message["controllable"] as? Bool == true
        return IOSSessionLock(viewOnly: locked && !controllable, lockScreen: locked && controllable)
    }
}

/// An open session's way to its Mac: what the status says, and what may still be sent.
public struct IOSSessionLink: Sendable {
    /// The network is gone for now; the session waits for it.
    public private(set) var lost = false
    public var locked = false
    /// The Mac's lock screen is in the picture and takes input, so the session is still usable.
    public var lockScreen = false
    /// Buttons and keys whose press was dropped. A lone release would still act on the Mac, so theirs is dropped too.
    private var unsent: Set<String> = []

    public init() {}

    public var phase: String { lost ? "reconnecting" : locked ? "locked" : "connected" }

    /// Takes what `session_locked` says; false when the message says something else.
    @discardableResult
    public mutating func applyLock(_ message: [String: Any]) -> Bool {
        guard let state = IOSSessionLock.of(message) else { return false }
        locked = state.viewOnly
        lockScreen = state.lockScreen
        return true
    }

    /// False when nothing changed.
    public mutating func changed(lost: Bool) -> Bool {
        guard self.lost != lost else { return false }
        self.lost = lost
        return true
    }

    /// Whether `message` is not to be sent. Input made blind is dropped, not replayed once the network is back.
    /// Releases still go, so that nothing stays held, as do requests and settings.
    public mutating func drops(_ message: [String: Any]) -> Bool {
        let down = message["action"] as? String == "down"
        switch message["type"] as? String {
        case "mouse_button": return drops(press: message["button"] as? String, down: down)
        case "key_event": return drops(press: (message["key_code"] as? NSNumber)?.stringValue, down: down)
        case "mouse_move", "wheel", "text_commit", "pair_input": return lost
        default: return false
        }
    }

    /// `press` names a button or numbers a key.
    private mutating func drops(press: String?, down: Bool) -> Bool {
        guard let press else { return lost && down }
        if !down { return unsent.remove(press) != nil }
        if lost { unsent.insert(press) } else { unsent.remove(press) }
        return lost
    }
}

/// The controlled Mac says why before it ends a session on purpose. Such a session is not tried again by itself.
public enum IOSSessionEnd {
    public static let takenOver = "另一台已配对设备接管了会话"
    public static let captureStopped = "对方停止了屏幕共享"

    public static func reason(of message: [String: Any]) -> String? {
        guard message["type"] as? String == "session_ended" else { return nil }
        switch message["reason"] as? String {
        case "taken_over": return takenOver
        case "capture_stopped": return captureStopped
        default: return nil
        }
    }
}

/// Why a Face ID, Touch ID or passcode prompt did not succeed.
public enum IOSPromptFailure: Equatable, Sendable {
    /// The system took the prompt down, as when the screen locks: nobody said no.
    case interrupted
    case canceled
    case refused

    public static func of(_ error: Error?) -> IOSPromptFailure {
        switch (error as? LAError)?.code {
        case .systemCancel: .interrupted
        case .userCancel, .appCancel: .canceled
        default: .refused
        }
    }
}

/// Input is valid only after a tap on the current pair. Never retarget an IME callback.
public struct PairFocus {
    public let requestID: UInt64
    private let targets: Set<UInt32>
    public private(set) var focused: UInt32?

    public init(requestID: UInt64, first: UInt32, second: UInt32) {
        self.requestID = requestID
        targets = [first, second]
    }

    public mutating func focus(_ window: UInt32?) {
        focused = window.flatMap { targets.contains($0) ? $0 : nil }
    }

    public func input(for window: UInt32, action: [String: Any]) -> [String: Any]? {
        guard focused == window else { return nil }
        return ["type": "pair_input", "request_id": requestID, "window_id": window, "action": action]
    }

    public static func normalized(_ point: CGPoint, view: CGSize, video: CGSize) -> CGPoint? {
        guard view.width > 0, view.height > 0, video.width > 0, video.height > 0 else { return nil }
        let scale = min(view.width / video.width, view.height / video.height)
        let x = (point.x - view.width / 2) / (video.width * scale) + 0.5
        let y = (point.y - view.height / 2) / (video.height * scale) + 0.5
        guard (0...1).contains(x), (0...1).contains(y) else { return nil }
        return CGPoint(x: x, y: y)
    }
}

public enum IOSTextCommitError: Error, Equatable, Sendable {
    case empty
    case exceedsMaxUtf8Bytes(Int)
}

public enum IOSTextCommitBuilder {
    public static let maxUtf8Bytes = 512

    /// The keyboard owns marked text. A single extended grapheme can itself exceed 512 bytes.
    public static func chunks(_ text: String, marked: Bool) -> [String] {
        guard !marked, !text.isEmpty else { return [] }
        var result: [String] = []
        var part = ""
        for scalar in text.unicodeScalars {
            if part.utf8.count + scalar.utf8.count > maxUtf8Bytes {
                result.append(part)
                part = ""
            }
            part.unicodeScalars.append(scalar)
        }
        result.append(part)
        return result
    }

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
        hostHandshakePayload(nonce: nonce, controllerId: controllerId, domain: "rsdesk-v1-host-handshake:")
    }

    static func hostHandshakePayload(nonce: Data, controllerId: String, domain: String) -> Data {
        var buf = Data(domain.utf8)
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
        // The transcript domain is a frozen wire value; hosts running a build
        // between the rename and the freeze sign over the renamed variant,
        // which is accepted on verification only.
        for domain in ["rsdesk-v1-host-handshake:", "openuu-v1-host-handshake:"] {
            let msg = hostHandshakePayload(nonce: nonce, controllerId: controllerId, domain: domain)
            if key.isValidSignature(signature, for: msg) {
                return true
            }
        }
        return false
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
    // The wallet-secret format — both the frozen prefix and the renamed
    // fallback — is owned by IOSMasterIdentity so the two cannot drift apart.
    public static func createSecret() -> String {
        // Key generation is infallible here; only the seed-length invariant
        // inside the initializer can throw, and a fresh key always satisfies it.
        // swiftlint:disable:next force_try
        try! IOSMasterIdentity.generate().walletSecret
    }

    public static func importSecret(_ secret: String) throws -> String {
        guard let identity = try? IOSMasterIdentity(walletSecret: secret) else {
            throw OpenuuWalletError.invalidSecret
        }
        return identity.ownerPubkeyB64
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
              let code = dict["code"], IOSService.isValidCode(code, digits: 6),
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

public enum IOSServiceError: String, LocalizedError, Sendable {
    case invalidAddress = "请输入 HTTPS 服务地址或 WSS 信令地址"
    case invalidKey = "服务密钥须为 24 至 128 位英文字母、数字、下划线或短横线"
    case unconfigured = "请先配置服务地址和密钥"
    case busy = "正在配置服务或配对，请稍后再试"
    case unauthorized = "服务密钥无效，请重新配置"
    case unavailable = "无法连接服务，请检查地址、证书和网络"
    case offline = "目标 Mac 当前未在线或已关闭共享"
    case incompatible = "服务未启用授权码配对或版本不兼容"
    case invalidCode = "请输入 8 位数字授权码"
    case expired = "授权码无效或已过期，请在 Mac 上重新生成"
    case rateLimited = "尝试次数过多，请稍后再试"
    case rejected = "配对失败，请确认 Mac 在线且授权码有效"
    case multipleHosts = "有多台 Mac 在线，请指定主机 ID 或扫描目标 Mac 的二维码"
    case mismatch = "服务、设备或 Mac 身份与配对记录不符，已停止连接"

    public var errorDescription: String? { rawValue }
}

/// Only these four destinations can receive a service credential. The bridge never supplies a request URL.
public struct IOSService: Codable, Equatable, Sendable {
    public let serverURL: URL
    public let signalURL: URL
    private let serviceKey: String

    public init(serverUrl: String, serviceKey: String) throws {
        guard Self.isValidKey(serviceKey) else { throw IOSServiceError.invalidKey }
        let raw = serverUrl.trimmingCharacters(in: .whitespacesAndNewlines)
        let input = raw.contains("://") ? raw : "https://\(raw)"
        guard !input.contains(where: \.isWhitespace), !input.contains("%"), !input.contains("\\"),
              !input.lowercased().contains(serviceKey.lowercased()),
              let parts = URLComponents(string: input), let scheme = parts.scheme?.lowercased(),
              let host = parts.host?.lowercased(), !host.isEmpty,
              parts.user == nil, parts.percentEncodedPassword == nil, parts.query == nil, parts.fragment == nil,
              ["", "/", "/ws"].contains(parts.percentEncodedPath),
              (1...65535).contains(parts.port ?? 443) else { throw IOSServiceError.invalidAddress }
        let literal = host.contains(":") && !host.hasPrefix("[") ? "[\(host)]" : host
        let authority = literal + (parts.port.map { ":\($0)" } ?? "")
        guard input.lowercased() == "\(scheme)://\(authority)\(parts.percentEncodedPath)" else {
            throw IOSServiceError.invalidAddress
        }
        let secure = scheme == "https" || scheme == "wss"
        if !secure {
            #if DEBUG
            guard (scheme == "http" || scheme == "ws"), OpenuuSignalURLMapper.isLoopback(host) else {
                throw IOSServiceError.invalidAddress
            }
            #else
            throw IOSServiceError.invalidAddress
            #endif
        }
        let origin = parts.port == (secure ? 443 : 80) ? literal : authority
        guard let base = URL(string: (secure ? "https://" : "http://") + origin),
              let socket = URL(string: (secure ? "wss://" : "ws://") + origin + "/ws") else {
            throw IOSServiceError.invalidAddress
        }
        self.serverURL = base
        self.signalURL = socket
        self.serviceKey = serviceKey
    }

    private enum CodingKeys: String, CodingKey { case serverURL, serviceKey }

    public init(from decoder: Decoder) throws {
        let values = try decoder.container(keyedBy: CodingKeys.self)
        try self.init(serverUrl: values.decode(URL.self, forKey: .serverURL).absoluteString,
                      serviceKey: values.decode(String.self, forKey: .serviceKey))
    }

    public static func isValidKey(_ value: String) -> Bool {
        (24...128).contains(value.utf8.count) && value.utf8.allSatisfy {
            (65...90).contains($0) || (97...122).contains($0) || (48...57).contains($0) || $0 == 45 || $0 == 95
        }
    }

    public static func isValidCode(_ value: String, digits: Int = 8) -> Bool {
        value.utf8.count == digits && value.utf8.allSatisfy { (48...57).contains($0) }
    }

    public func resolvedTarget(from data: Data) throws -> IOSPairTarget {
        guard let presence = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any] else {
            throw IOSServiceError.mismatch
        }
        let target = try IOSPairTarget(presence: presence)
        guard target.hasServiceIdentity, !target.hostId.contains(serviceKey), !target.hostName.contains(serviceKey),
              !target.hostPubkeyB64.contains(serviceKey) else { throw IOSServiceError.mismatch }
        return target
    }

    public enum Endpoint {
        case check, resolve(code: String), socket, ice(hostId: String, deviceId: String?)
    }

    public func request(_ endpoint: Endpoint) throws -> URLRequest {
        var request: URLRequest
        switch endpoint {
        case .check:
            request = URLRequest(url: serverURL.appendingPathComponent("v1/service"))
        case .resolve(let code):
            guard Self.isValidCode(code) else { throw IOSServiceError.invalidCode }
            request = URLRequest(url: serverURL.appendingPathComponent("v1/pair/resolve"))
            request.httpMethod = "POST"
            request.setValue("application/json", forHTTPHeaderField: "Content-Type")
            request.httpBody = try JSONEncoder().encode(["code": code])
        case .socket:
            request = URLRequest(url: signalURL)
        case .ice(let hostId, let deviceId):
            guard let url = OpenuuSignalURLMapper.iceURL(from: signalURL, hostId: hostId, deviceId: deviceId) else {
                throw IOSServiceError.invalidAddress
            }
            request = URLRequest(url: url)
        }
        request.setValue(serviceKey, forHTTPHeaderField: "X-OpenUU-Service-Key")
        return request
    }
}

public struct IOSPairTarget: Codable, Equatable, Sendable {
    public let hostId: String
    public let hostName: String
    private let publicKey: Data
    public var hostPubkeyB64: String { publicKey.base64EncodedString() }
    fileprivate var hasServiceIdentity: Bool {
        publicKey.count == 32 && hostId == "mac-" + IOSBase64UrlCodec.encodeNoPad(publicKey)
    }

    public init(presence: [String: Any]) throws {
        guard let id = presence["host_id"] as? String, !id.isEmpty,
              id == id.trimmingCharacters(in: .whitespacesAndNewlines),
              let name = presence["host_name"] as? String,
              let encoded = presence["host_pubkey_b64"] as? String,
              let key = Data(base64Encoded: encoded), key.count == 32, key.base64EncodedString() == encoded else {
            throw IOSServiceError.mismatch
        }
        hostId = id
        hostName = name.isEmpty ? id : name
        publicKey = key
    }

    public static func legacyTarget(in hosts: [[String: Any]], hostId: String) throws -> IOSPairTarget {
        let matches = hostId.isEmpty ? hosts : hosts.filter { $0["host_id"] as? String == hostId }
        guard !matches.isEmpty else { throw IOSServiceError.rejected }
        guard matches.count == 1 else { throw IOSServiceError.multipleHosts }
        return try IOSPairTarget(presence: matches[0])
    }

    public func validateApproval(_ data: Data, deviceId: String) throws {
        struct Approval: Decodable {
            let type, host_id, device_id, host_pubkey_b64: String
            let approved: Bool
        }
        guard let reply = try? JSONDecoder().decode(Approval.self, from: data),
              reply.type == "pair_approve", reply.approved else { throw IOSServiceError.rejected }
        guard reply.host_id == hostId, !deviceId.isEmpty, reply.device_id == deviceId,
              reply.host_pubkey_b64 == hostPubkeyB64 else { throw IOSServiceError.mismatch }
    }

    public func pairedHost(signalURL: URL, deviceId: String) -> [String: String] {
        ["hostId": hostId, "hostName": hostName, "hostPubkeyB64": hostPubkeyB64,
         "fingerprint": OpenuuCryptoTranscript.fingerprint(forHostPubkey: publicKey),
         "signalUrl": signalURL.absoluteString, "deviceId": deviceId]
    }
}

public enum IOSPairedHostStatus: String, Sendable {
    case online, offline, unknown

    public static func parse(statusCode: Int, data: Data) -> Self {
        struct Ice: Decodable {
            struct Turn: Decodable {
                let urls: [String]
                let username, credential: String
            }
            let stun: [String]
            let turn: [Turn]
        }
        if statusCode == 403 { return .offline }
        guard statusCode == 200, (try? JSONDecoder().decode(Ice.self, from: data)) != nil else { return .unknown }
        return .online
    }
}

public struct IOSServiceProfile: Codable, Sendable {
    public let service: IOSService
    public let deviceId: String
    public private(set) var hosts: [IOSPairTarget]

    public init(service: IOSService, deviceId: String, previous: IOSServiceProfile? = nil) {
        self.service = service
        self.deviceId = deviceId
        if let previous, previous.service == service, previous.deviceId == deviceId {
            hosts = previous.hosts
        } else {
            hosts = []
        }
    }

    public mutating func pin(_ target: IOSPairTarget) throws {
        guard target.hasServiceIdentity else { throw IOSServiceError.mismatch }
        if let index = hosts.firstIndex(where: { $0.hostId == target.hostId }) {
            guard hosts[index].hostPubkeyB64 == target.hostPubkeyB64 else { throw IOSServiceError.mismatch }
            hosts[index] = target
        } else {
            hosts.append(target)
        }
    }

    public func trustedHost(signalUrl: String, hostId: String, hostPubkeyB64: String, deviceId: String) throws -> IOSPairTarget {
        guard service.signalURL.absoluteString == signalUrl, self.deviceId == deviceId,
              let target = hosts.first(where: { $0.hostId == hostId }), target.hasServiceIdentity,
              target.hostPubkeyB64 == hostPubkeyB64 else {
            throw IOSServiceError.mismatch
        }
        return target
    }

    public func pairedHostStatusRequest(hostId: String) -> URLRequest? {
        guard !deviceId.isEmpty, let target = hosts.first(where: { $0.hostId == hostId }), target.hasServiceIdentity,
              var request = try? service.request(.ice(hostId: target.hostId, deviceId: nil)) else { return nil }
        request.timeoutInterval = 5
        return request
    }

    public static func settings(_ profile: IOSServiceProfile?) -> [String: Any] {
        let hosts = profile.map { current in
            current.hosts.map { $0.pairedHost(signalURL: current.service.signalURL, deviceId: current.deviceId) }
        } ?? []
        return ["serverUrl": profile?.service.serverURL.absoluteString ?? "", "configured": profile != nil,
                "hosts": hosts, "sharing": false, "online": false]
    }
}

public enum OpenuuSignalURLMapper {
    fileprivate static func isLoopback(_ host: String) -> Bool {
        ["127.0.0.1", "localhost", "[::1]", "::1"].contains(host.lowercased())
    }

    public static func iceURL(from signalURL: URL, hostId: String, deviceId: String?) -> URL? {
        var items = [URLQueryItem(name: "host_id", value: hostId)]
        if let deviceId { items.insert(URLQueryItem(name: "user", value: deviceId), at: 0) }
        return httpURL(from: signalURL, path: "/v1/ice-config", queryItems: items)
    }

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
        case "ws", "http":
            guard isLoopback(host) else { return nil }
            comps.scheme = "ws"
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
        case "ws", "http":
            guard isLoopback(host) else { return nil }
            comps.scheme = "http"
        case "wss", "https": comps.scheme = "https"
        default: return nil
        }
        comps.path = path
        comps.queryItems = queryItems.isEmpty ? nil : queryItems
        comps.fragment = nil
        return comps.url
    }
}

/// USB HID usage-page 0x07 virtual-key mapping and repeat policy, pure so `swift test` can exercise it.
public enum MacHardwareKeys {
    public static let shift = 1
    public static let control = 2
    public static let option = 4
    public static let command = 8
    public static let capsLockCode: UInt16 = 0x39

    public static let codes: [UInt16?] = [
        0x00, 0x0b, 0x08, 0x02, 0x0e, 0x03, 0x05, 0x04, 0x22, 0x26, 0x28, 0x25, 0x2e, // A to M
        0x2d, 0x1f, 0x23, 0x0c, 0x0f, 0x01, 0x11, 0x20, 0x09, 0x0d, 0x07, 0x10, 0x06, // N to Z
        0x12, 0x13, 0x14, 0x15, 0x17, 0x16, 0x1a, 0x1c, 0x19, 0x1d, // 1 to 0
        0x24, 0x35, 0x33, 0x30, 0x31, // Return, Esc, Delete, Tab, Space
        0x1b, 0x18, 0x21, 0x1e, 0x2a, 0x2a, 0x29, 0x27, 0x32, 0x2b, 0x2f, 0x2c, // - = [ ] \ \ ; ' ` , . /
        0x39, 0x7a, 0x78, 0x63, 0x76, 0x60, 0x61, 0x62, 0x64, 0x65, 0x6d, 0x67, 0x6f, // Caps Lock, F1 to F12
        nil, nil, nil, nil, 0x73, 0x74, 0x75, 0x77, 0x79, // Home, Page Up, Forward Delete, End, Page Down
        0x7c, 0x7b, 0x7d, 0x7e, // Right, Left, Down, Up
    ]

    public static func code(forUsage usage: Int, modifiers: Int) -> UInt16? {
        let index = usage - 4
        guard codes.indices.contains(index), let code = codes[index] else { return nil }
        if usage == 0x29 || usage == 0x2b || usage == 0x39 { return code }
        if usage == 0x28 || usage == 0x2a { return modifiers == 0 ? nil : code }
        if usage > 0x39 { return code }
        return (modifiers & (command | control)) != 0 ? code : nil
    }

    public static func shouldRepeat(code: UInt16, modifiers: Int) -> Bool {
        code != capsLockCode && (modifiers & (command | control)) == 0
    }
}

/// Tracks which pointer touches are down and which button each started with, across overlapping presses.
public struct ButtonPressLedger<Key: Hashable> {
    private var rights: [Key: Bool] = [:]
    public init() {}
    public var isEmpty: Bool { rights.isEmpty }
    public func right(for key: Key) -> Bool? { rights[key] }

    @discardableResult
    public mutating func down(_ key: Key, right: Bool) -> Bool {
        let wasEmpty = rights.isEmpty
        rights[key] = right
        return wasEmpty
    }

    public mutating func release(_ key: Key) -> Bool? {
        rights.removeValue(forKey: key)
    }

    public mutating func drainUps() -> [Bool] {
        let all = Array(rights.values)
        rights.removeAll()
        return all
    }
}

/// Tracks which hardware key is auto-repeating so ending another key never stops its repeat.
public struct HardwareRepeatLedger {
    public private(set) var repeatingHID: Int?
    public init() {}

    public mutating func began(hid: Int) {
        repeatingHID = hid
    }

    public mutating func stop() {
        repeatingHID = nil
    }

    @discardableResult
    public mutating func ended<S: Sequence>(hids: S) -> Bool where S.Element == Int {
        guard let active = repeatingHID, hids.contains(active) else { return false }
        repeatingHID = nil
        return true
    }

    @discardableResult
    public mutating func cancelled() -> Bool {
        guard repeatingHID != nil else { return false }
        repeatingHID = nil
        return true
    }
}

/// A decoded picture is fed when it is due, and its time has no clock to be scheduled against.
public func showImmediately(_ sample: CMSampleBuffer) {
    let attachments = CMSampleBufferGetSampleAttachmentsArray(sample, createIfNecessary: true)
    (attachments as? [NSMutableDictionary])?.first?[kCMSampleAttachmentKey_DisplayImmediately as String] = true
}

/// Whether two pictures have the same shape. The sides of one that was scaled are rounded.
public func sameShape(_ one: CGSize, _ other: CGSize) -> Bool {
    abs(one.width * other.height - other.width * one.height) < one.width * other.height / 100
}
