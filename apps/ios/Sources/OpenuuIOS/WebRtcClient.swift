import Foundation
import UIKit
#if canImport(OpenuuIOSCore)
import OpenuuIOSCore
#endif
@preconcurrency import WebRTC

@MainActor
public protocol WebRtcClientDelegate: AnyObject {
    func webRtcClient(_ client: WebRtcClient, didUpdateStatus json: [String: Any])
    func webRtcClient(_ client: WebRtcClient, didReceiveControl json: [String: Any])
}

public struct FetchedIceConfig: Sendable {
    public let stunUrls: [String]
    public let turnEntries: [(urls: [String], username: String, credential: String)]
}

private final class RejectSignalRedirects: NSObject, URLSessionTaskDelegate {
    func urlSession(_ session: URLSession, task: URLSessionTask,
                    willPerformHTTPRedirection response: HTTPURLResponse, newRequest request: URLRequest,
                    completionHandler: @escaping (URLRequest?) -> Void) {
        completionHandler(nil)
    }
}

@MainActor
public final class WebRtcClient: NSObject {
    public weak var delegate: WebRtcClientDelegate?

    // Apply the same redirect policy to HTTP and the WebSocket upgrade, without global headers or cookies.
    private static let transport: URLSession = {
        let config = URLSessionConfiguration.ephemeral
        config.httpCookieStorage = nil
        config.urlCredentialStorage = nil
        config.urlCache = nil
        config.timeoutIntervalForRequest = 20
        return URLSession(configuration: config, delegate: RejectSignalRedirects(), delegateQueue: nil)
    }()

    private static let factory: RTCPeerConnectionFactory = {
        RTCInitializeSSL()
        let encoder = RTCDefaultVideoEncoderFactory()
        let decoder = RTCDefaultVideoDecoderFactory()
        return RTCPeerConnectionFactory(encoderFactory: encoder, decoderFactory: decoder)
    }()

    private var peerConnection: RTCPeerConnection?
    private var controlChannel: RTCDataChannel?
    private var pointerChannel: RTCDataChannel?
    private var socketTask: URLSessionWebSocketTask?
    private var iceController: IOSIcePolicyController?
    private var fetchedIce: FetchedIceConfig?
    /// The connection nodes are asked for while the signaling socket opens; the offer waits for both.
    private var iceFetch: Task<Void, Never>?
    private var hello: [String: Any] = [:]
    private var conflicts = 0
    private var macAnswered = false
    private var pointerMove = LatestPointerMove()
    private var link = IOSSessionLink()
    private var probeTimer: Timer?
    private var statsTimer: Timer?
    private var sessionTarget: IOSSessionTarget?
    private var activeHostId: String { sessionTarget?.hostId ?? "" }
    private var activeDeviceId: String = ""
    var activeStreamId: String { sessionTarget?.streamId ?? "" }
    var secondaryStreamId: String { activeStreamId + ":secondary" }
    var supportsWindowPair: Bool {
        guard let answer = peerConnection?.remoteDescription else { return false }
        return answer.sdp.contains("msid:openuu-secondary video-secondary")
    }
    var onDisconnect: (() -> Void)?
    private var activePinnedHostPubkey: Data = Data()
    private var keyStore: DeviceKeyStore?
    private var previousVideoBytes: UInt64 = 0
    private var previousStatsTimestampUs: Double = 0
    private var sessionGen: UInt64 = 0
    private(set) var usesService = false

    public func connect(
        signalURL: URL,
        hostId: String,
        deviceId: String,
        hostPubkeyB64: String,
        streamId: String,
        viewportJson: String,
        resume: Bool = false,
        keyStore: DeviceKeyStore,
        service: IOSService? = nil,
        sessionToken: String? = nil,
        deviceCertJson: String? = nil,
        knownRevocationSeq: UInt64? = nil,
        refreshSessionToken: (@MainActor () async throws -> String)? = nil
    ) {
        disconnect()
        guard let wsURL = OpenuuSignalURLMapper.wsURL(from: signalURL),
              let pin = Data(base64Encoded: hostPubkeyB64), pin.count == 32,
              !hostId.isEmpty, !deviceId.isEmpty,
              service == nil || (service?.signalURL == signalURL && deviceCertJson == nil && sessionToken == nil
                                 && knownRevocationSeq == nil && refreshSessionToken == nil) else {
            report("failed", reason: "信令地址或设备身份无效", stream: streamId)
            return
        }
        let gen = sessionGen
        usesService = service != nil
        sessionTarget = IOSSessionTarget(hostId: hostId, streamId: streamId, viewportJson: viewportJson)
        activeDeviceId = deviceId
        self.keyStore = keyStore
        activePinnedHostPubkey = pin
        let isAccountMode = !(deviceCertJson?.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ?? true)

        report("probing_direct")

        hello = ["type": "connect_hello", "host_id": hostId, "device_id": deviceId]
        if let cert = deviceCertJson, !cert.isEmpty {
            hello["device_cert_json"] = cert
        }
        if let seq = knownRevocationSeq {
            hello["known_revocation_seq"] = seq
        }
        if resume { hello["resume"] = true }

        iceFetch = Task { @MainActor [weak self] in
            guard let self, self.sessionGen == gen else { return }
            do {
                var activeToken = isAccountMode ? sessionToken : nil
                let openSocket = {
                    let ws = try Self.signalSocket(url: wsURL, service: service)
                    self.socketTask = ws
                    ws.resume()
                    self.receiveSignalLoop()

                    if isAccountMode, let token = activeToken, !token.isEmpty {
                        self.sendSignal([
                            "type": "auth_session",
                            "session_token": token,
                            "device_id": deviceId,
                            "actor": "controller",
                            "last_revocation_seq": knownRevocationSeq ?? 0,
                        ])
                    }
                    self.sendSignal(self.hello)
                }
                // An account's socket waits for this request: it proves the token, and renewing that may ask the person.
                if !isAccountMode { try openSocket() }

                let ice: FetchedIceConfig
                do {
                    ice = try await Self.fetchIceConfig(
                        signalURL: wsURL,
                        hostId: hostId,
                        deviceId: deviceId,
                        sessionToken: activeToken,
                        service: service
                    )
                } catch let err as NSError where err.domain == "openuu" && err.code == 401 && isAccountMode {
                    guard self.sessionGen == gen else { return }
                    guard let refreshSessionToken else { throw err }
                    let refreshed = try await refreshSessionToken()
                    guard self.sessionGen == gen else { return }
                    activeToken = refreshed
                    ice = try await Self.fetchIceConfig(
                        signalURL: wsURL,
                        hostId: hostId,
                        deviceId: deviceId,
                        sessionToken: refreshed
                    )
                }
                guard self.sessionGen == gen else { return }
                self.fetchedIce = ice
                self.iceController = IOSIcePolicyController(
                    stunUrls: ice.stunUrls,
                    turnUrls: ice.turnEntries.flatMap(\.urls)
                )
                if isAccountMode { try openSocket() }
                // The Mac's time to answer starts here: a slow request for the connection nodes is not its silence.
                guard !self.macAnswered else { return }
                let socket = self.socketTask
                self.probeTimer = Timer.scheduledTimer(withTimeInterval: 15, repeats: false) { [weak self] _ in
                    Task { @MainActor [weak self] in
                        guard let self, self.sessionGen == gen, self.socketTask === socket,
                              self.peerConnection == nil, self.probeTimer != nil else { return }
                        self.failConnection("远端 Mac 未响应，请确认对方在线并已开启共享", network: true)
                    }
                }
            } catch {
                guard self.sessionGen == gen else { return }
                if service == nil {
                    self.failConnection("获取连接节点失败：\(error.localizedDescription)", network: true)
                } else {
                    let refused = error as? IOSServiceError
                    self.failConnection(refused?.rawValue ?? "获取连接节点失败，请确认 Mac 在线",
                                        network: refused == nil || refused == .offline || refused == .unavailable)
                }
            }
        }
    }

    public func disconnect() {
        sessionGen &+= 1
        probeTimer?.invalidate()
        probeTimer = nil
        statsTimer?.invalidate()
        statsTimer = nil
        if !activeStreamId.isEmpty {
            onDisconnect?()
            OpenuuVideoRegistry.shared.detach(streamId: activeStreamId)
            OpenuuVideoRegistry.shared.detach(streamId: secondaryStreamId)
        }
        sessionTarget = nil
        usesService = false
        keyStore = nil
        activeDeviceId = ""
        activePinnedHostPubkey = Data()
        iceController = nil
        fetchedIce = nil
        iceFetch?.cancel()
        iceFetch = nil
        conflicts = 0
        macAnswered = false
        pointerMove = LatestPointerMove()
        link = IOSSessionLink()
        controlChannel?.close()
        pointerChannel?.close()
        controlChannel = nil
        pointerChannel = nil
        peerConnection?.close()
        peerConnection = nil
        socketTask?.cancel(with: .goingAway, reason: nil)
        socketTask = nil
    }

    @discardableResult
    public func updateViewport(hostId: String, streamId: String, viewportJson: String) -> Bool {
        guard (try? JSONSerialization.jsonObject(with: Data(viewportJson.utf8))) is [String: Any],
              sessionTarget?.updateViewport(hostId: hostId, streamId: streamId, viewportJson: viewportJson) == true else {
            return false
        }
        // The first handshake will use the latest viewport if the channel is still opening.
        return statsTimer == nil || sendHandshakeOverControlChannel()
    }

    private func sendHandshakeOverControlChannel() -> Bool {
        guard let target = sessionTarget,
              let viewport = try? JSONSerialization.jsonObject(with: Data(target.viewportJson.utf8)) as? [String: Any] else {
            return false
        }
        let platform = UIDevice.current.userInterfaceIdiom == .pad ? "ipad_os" : "ios"
        return sendControl([
            "type": "handshake",
            "device_id": activeDeviceId,
            "platform": platform,
            "viewport": viewport,
        ])
    }

    @discardableResult
    public func sendControl(_ payload: [String: Any]) -> Bool {
        guard !link.drops(payload) else { return false }
        // A click lands where the pointer is, so the move that was waiting goes first.
        if payload["type"] as? String == "mouse_button" { flushPointerMove() }
        guard let channel = controlChannel,
              channel.readyState == .open,
              let data = try? JSONSerialization.data(withJSONObject: payload, options: []) else {
            return false
        }
        return channel.sendData(RTCDataBuffer(data: data, isBinary: false))
    }

    public func sendTextCommit(_ text: String) throws {
        let data = try IOSTextCommitBuilder.buildPayload(text: text)
        guard let channel = controlChannel, channel.readyState == .open, !link.lost else { return }
        channel.sendData(RTCDataBuffer(data: data, isBinary: false))
    }

    public func sendPointer(_ payload: [String: Any]) {
        guard let channel = pointerChannel,
              channel.readyState == .open,
              !link.drops(payload),
              let data = try? JSONSerialization.data(withJSONObject: payload, options: []) else {
            return
        }
        if payload["type"] as? String != "mouse_move" {
            flushPointerMove()
        } else if pointerMove.offer(data, buffered: channel.bufferedAmount) == nil {
            return
        }
        channel.sendData(RTCDataBuffer(data: data, isBinary: false))
    }

    private func flushPointerMove() {
        guard let channel = pointerChannel, channel.readyState == .open, let data = pointerMove.take() else { return }
        channel.sendData(RTCDataBuffer(data: data, isBinary: false))
    }

    private static func signalSocket(url: URL, service: IOSService?) throws -> URLSessionWebSocketTask {
        var request: URLRequest
        if let service {
            guard url == service.signalURL else { throw IOSServiceError.mismatch }
            request = try service.request(.socket)
        } else {
            request = URLRequest(url: url)
        }
        request.setValue("1", forHTTPHeaderField: "x-openuu-windows-platform")
        return transport.webSocketTask(with: request)
    }

    private static func serviceResponse(_ request: URLRequest) async throws -> (Data, Int) {
        guard let (data, response) = try? await transport.data(for: request),
              let http = response as? HTTPURLResponse, http.url == request.url else { throw IOSServiceError.unavailable }
        return (data, http.statusCode)
    }

    static func pairedHostStatus(_ hostId: String, profile: IOSServiceProfile) async -> IOSPairedHostStatus {
        guard let request = profile.pairedHostStatusRequest(hostId: hostId) else { return .unknown }
        // URLRequest's idle timeout alone can be extended by a trickling response.
        return await withTaskGroup(of: IOSPairedHostStatus.self) { group in
            group.addTask {
                guard let (data, code) = try? await serviceResponse(request) else { return .unknown }
                return .parse(statusCode: code, data: data)
            }
            group.addTask {
                try? await Task.sleep(nanoseconds: UInt64(request.timeoutInterval * 1_000_000_000))
                return .unknown
            }
            defer { group.cancelAll() }
            return await group.next() ?? .unknown
        }
    }

    private static func serviceData(_ service: IOSService, _ endpoint: IOSService.Endpoint) async throws -> Data {
        let (data, statusCode) = try await serviceResponse(service.request(endpoint))
        switch statusCode {
        case 200: return data
        case 401: throw IOSServiceError.unauthorized
        case 403:
            if case .ice = endpoint { throw IOSServiceError.offline }
            throw IOSServiceError.unauthorized
        case 404:
            if case .resolve = endpoint { throw IOSServiceError.expired }
            throw IOSServiceError.incompatible
        case 429: throw IOSServiceError.rateLimited
        default: throw IOSServiceError.unavailable
        }
    }

    static func validateService(_ service: IOSService) async throws {
        struct Capabilities: Decodable { let pairing_version: Int }
        let data = try await serviceData(service, .check)
        guard let info = try? JSONDecoder().decode(Capabilities.self, from: data), info.pairing_version == 1 else {
            throw IOSServiceError.incompatible
        }
    }

    static func resolve(_ code: String, service: IOSService) async throws -> IOSPairTarget {
        let data = try await serviceData(service, .resolve(code: code))
        return try service.resolvedTarget(from: data)
    }

    public static func fetchOnlineHosts(signalURL: URL) async throws -> [[String: Any]] {
        guard let httpUrl = OpenuuSignalURLMapper.httpURL(from: signalURL, path: "/v1/hosts") else {
            throw NSError(domain: "openuu", code: 1, userInfo: [NSLocalizedDescriptionKey: "信令地址无效"])
        }
        let (data, resp) = try await transport.data(from: httpUrl)
        guard let http = resp as? HTTPURLResponse, (200..<300).contains(http.statusCode) else {
            throw NSError(domain: "openuu", code: 2, userInfo: [NSLocalizedDescriptionKey: "查询在线主机失败"])
        }
        return (try JSONSerialization.jsonObject(with: data) as? [[String: Any]]) ?? []
    }

    public static func fetchIceConfig(
        signalURL: URL,
        hostId: String,
        deviceId: String,
        sessionToken: String? = nil,
        service: IOSService? = nil
    ) async throws -> FetchedIceConfig {
        let data: Data
        if let service {
            guard service.signalURL == signalURL, sessionToken == nil else { throw IOSServiceError.mismatch }
            data = try await serviceData(service, .ice(hostId: hostId, deviceId: deviceId))
        } else {
            guard let url = OpenuuSignalURLMapper.iceURL(from: signalURL, hostId: hostId, deviceId: deviceId) else {
                throw NSError(domain: "openuu", code: 1, userInfo: [NSLocalizedDescriptionKey: "信令地址无效"])
            }
            var request = URLRequest(url: url)
            if let token = sessionToken, !token.isEmpty {
                request.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
            }
            let (body, resp) = try await transport.data(for: request)
            let status = (resp as? HTTPURLResponse)?.statusCode ?? 0
            if status == 401 {
                throw NSError(domain: "openuu", code: 401, userInfo: [NSLocalizedDescriptionKey: "登录会话已过期"])
            }
            guard (200..<300).contains(status) else {
                throw NSError(domain: "openuu", code: 3, userInfo: [NSLocalizedDescriptionKey: "目标 Mac 当前未在线或拒绝连接"])
            }
            data = body
        }
        guard let json = try JSONSerialization.jsonObject(with: data) as? [String: Any] else {
            throw NSError(domain: "openuu", code: 4, userInfo: [NSLocalizedDescriptionKey: "连接配置格式异常"])
        }
        let stun = json["stun"] as? [String] ?? []
        let turnRaw = json["turn"] as? [[String: Any]] ?? []
        let turns: [(urls: [String], username: String, credential: String)] = turnRaw.compactMap { entry in
            guard let urls = entry["urls"] as? [String],
                  let user = entry["username"] as? String,
                  let cred = entry["credential"] as? String else {
                return nil
            }
            return (urls, user, cred)
        }
        return FetchedIceConfig(stunUrls: stun, turnEntries: turns)
    }

    static func pair(
        signalURL: URL,
        target: IOSPairTarget,
        deviceId: String,
        deviceName: String,
        keyStore: DeviceKeyStore,
        code: String,
        service: IOSService? = nil
    ) async throws -> [String: String] {
        guard IOSService.isValidCode(code, digits: service == nil ? 6 : 8),
              let wsURL = OpenuuSignalURLMapper.wsURL(from: signalURL),
              try keyStore.persistentDeviceId() == deviceId else { throw IOSServiceError.mismatch }
        let deviceKey = try await keyStore.ensurePublicKeySpkiBase64(reason: "验证本机身份以配对 Mac")
        let payload = try JSONEncoder().encode([
            "type": "pair_request",
            "host_id": target.hostId,
            "device_id": deviceId,
            "device_name": deviceName,
            "platform": UIDevice.current.userInterfaceIdiom == .pad ? "ipad_os" : "ios",
            "device_pubkey_b64": deviceKey,
            "code_6digit": code,
        ])
        let task = try signalSocket(url: wsURL, service: service)
        task.resume()
        let deadline = Task {
            try await Task.sleep(nanoseconds: 30_000_000_000)
            task.cancel(with: .goingAway, reason: nil)
        }
        defer {
            deadline.cancel()
            task.cancel(with: .goingAway, reason: nil)
        }
        let message: URLSessionWebSocketTask.Message
        do {
            try await task.send(.string(String(decoding: payload, as: UTF8.self)))
            message = try await task.receive()
        } catch {
            throw IOSServiceError.unavailable
        }
        guard case .string(let text) = message else { throw IOSServiceError.rejected }
        try target.validateApproval(Data(text.utf8), deviceId: deviceId)
        return target.pairedHost(signalURL: wsURL, deviceId: deviceId)
    }

    private func startPeerConnection(policy: IOSIcePolicy) {
        let rtcConfig = RTCConfiguration()
        rtcConfig.sdpSemantics = .unifiedPlan
        rtcConfig.iceTransportPolicy = policy == .all ? .all : .relay

        var servers: [RTCIceServer] = []
        if let ice = fetchedIce {
            if policy == .all && !ice.stunUrls.isEmpty {
                servers.append(RTCIceServer(urlStrings: ice.stunUrls))
            }
            for turn in ice.turnEntries {
                servers.append(RTCIceServer(urlStrings: turn.urls, username: turn.username, credential: turn.credential))
            }
        }
        rtcConfig.iceServers = servers

        let constraints = RTCMediaConstraints(mandatoryConstraints: nil, optionalConstraints: nil)
        guard let pc = Self.factory.peerConnection(with: rtcConfig, constraints: constraints, delegate: self) else {
            failConnection("无法建立远程连接，请重试")
            return
        }
        peerConnection = pc

        let ctrlCfg = RTCDataChannelConfiguration()
        ctrlCfg.isOrdered = true
        controlChannel = pc.dataChannel(forLabel: "control", configuration: ctrlCfg)
        controlChannel?.delegate = self

        let ptrCfg = RTCDataChannelConfiguration()
        ptrCfg.isOrdered = false
        ptrCfg.maxRetransmits = 0
        pointerChannel = pc.dataChannel(forLabel: "pointer", configuration: ptrCfg)
        pointerChannel?.delegate = self

        let recvInit = RTCRtpTransceiverInit()
        recvInit.direction = .recvOnly
        pc.addTransceiver(of: .video, init: recvInit)
        pc.addTransceiver(of: .audio, init: recvInit)
        if UIDevice.current.userInterfaceIdiom == .pad {
            pc.addTransceiver(of: .video, init: recvInit)
        }

        probeTimer?.invalidate()
        probeTimer = Timer.scheduledTimer(withTimeInterval: policy == .all ? 9 : 15, repeats: false) { [weak self] _ in
            Task { @MainActor [weak self] in
                guard let self, self.peerConnection === pc, self.statsTimer == nil else { return }
                self.escalateToRelayIfNeeded()
            }
        }

        let offerConstraints = RTCMediaConstraints(
            mandatoryConstraints: [
                kRTCMediaConstraintsOfferToReceiveVideo: kRTCMediaConstraintsValueTrue,
                kRTCMediaConstraintsOfferToReceiveAudio: kRTCMediaConstraintsValueTrue,
            ],
            optionalConstraints: nil
        )
        pc.offer(for: offerConstraints) { [weak self] sdp, _ in
            guard let sdp, let self else { return }
            pc.setLocalDescription(sdp) { _ in
                Task { @MainActor [weak self] in
                    guard let self, self.peerConnection === pc else { return }
                    self.sendSignal([
                        "type": "offer",
                        "host_id": self.activeHostId,
                        "device_id": self.activeDeviceId,
                        "sdp": sdp.sdp,
                    ])
                }
            }
        }
    }

    private func escalateToRelayIfNeeded() {
        guard var controller = iceController else { return }
        guard controller.current.policy == .all else {
            failConnection("中继连接失败，请检查网络后重试", network: true)
            return
        }
        do {
            let next = try controller.escalateToRelayAfterDirectFailure()
            iceController = controller
            statsTimer?.invalidate()
            statsTimer = nil
            peerConnection?.close()
            startPeerConnection(policy: next.policy)
            guard peerConnection != nil else { return }
            report("switching_relay", relayed: true)
        } catch {
            failConnection("当前网络无法直连，服务器未配置中继", network: true)
        }
    }

    private func startStatsPolling() {
        statsTimer?.invalidate()
        previousVideoBytes = 0
        previousStatsTimestampUs = 0
        statsTimer = Timer.scheduledTimer(withTimeInterval: 1.0, repeats: true) { [weak self] _ in
            Task { @MainActor [weak self] in
                guard let self, let pc = self.peerConnection else { return }
                var relayed = self.iceController?.current.policy == .relay
                let report = await pc.statistics()
                guard self.peerConnection === pc else { return }
                var rttMs = 0
                var fps = 0
                var bytesRecv: UInt64 = 0
                var tsUs: Double = 0

                for (_, stats) in report.statistics {
                    if stats.type == "candidate-pair",
                       (stats.values["nominated"] as? Bool == true || stats.values["state"] as? String == "succeeded") {
                        if let rttSec = stats.values["currentRoundTripTime"] as? Double {
                            rttMs = Int((rttSec * 1000.0).rounded())
                        }
                        if let localId = stats.values["localCandidateId"] as? String,
                           let local = report.statistics[localId],
                           (local.values["candidateType"] as? String) == "relay" {
                            relayed = true
                        }
                    } else if stats.type == "inbound-rtp",
                              (stats.values["kind"] as? String) == "video" {
                        if let f = stats.values["framesPerSecond"] as? Double {
                            fps = max(fps, Int(f.rounded()))
                        }
                        if let b = stats.values["bytesReceived"] as? NSNumber {
                            bytesRecv += b.uint64Value
                            tsUs = max(tsUs, stats.timestamp_us)
                        }
                    }
                }

                var kbps = 0
                if self.previousStatsTimestampUs > 0 && tsUs > self.previousStatsTimestampUs && bytesRecv >= self.previousVideoBytes {
                    let dt = (tsUs - self.previousStatsTimestampUs) / 1_000_000.0
                    let db = bytesRecv - self.previousVideoBytes
                    kbps = Int(((Double(db) * 8.0) / dt / 1000.0).rounded())
                }
                self.previousVideoBytes = bytesRecv
                self.previousStatsTimestampUs = tsUs
                self.report(self.link.phase, relayed: relayed, rttMs: rttMs, fps: fps, kbps: kbps)
            }
        }
    }

    private func sendSignal(_ dict: [String: Any]) {
        guard let data = try? JSONSerialization.data(withJSONObject: dict, options: []),
              let text = String(data: data, encoding: .utf8) else {
            return
        }
        socketTask?.send(.string(text)) { _ in }
    }

    /// Every report names its session, so that one which arrives after a switch is not taken for the next Mac's.
    private func report(_ phase: String, relayed: Bool = false, rttMs: Int = 0, fps: Int = 0, kbps: Int = 0,
                        reason: String? = nil, network: Bool = false, stream: String? = nil) {
        var status: [String: Any] = [
            "phase": phase, "path": relayed ? "relay" : "direct", "rttMs": rttMs, "fps": fps,
            "bitrateKbps": kbps, "streamId": stream ?? activeStreamId,
        ]
        status["lockScreen"] = link.lockScreen
        if let reason { status["reason"] = reason }
        if network { status["network"] = true }
        delegate?.webRtcClient(self, didUpdateStatus: status)
    }

    /// `network`: trouble on the way to the Mac, which the page may try again by itself.
    private func failConnection(_ reason: String, network: Bool = false) {
        let stream = activeStreamId
        disconnect()
        report("failed", reason: reason, network: network, stream: stream)
    }

    private func receiveSignalLoop() {
        guard let socket = socketTask else { return }
        socket.receive { [weak self] result in
            Task { @MainActor [weak self] in
                guard let self, self.socketTask === socket else { return }
                switch result {
                case .success(.string(let text)):
                    if let json = try? JSONSerialization.jsonObject(with: Data(text.utf8)) as? [String: Any] {
                        self.handleInboundSignal(json)
                    }
                case .success: break
                case .failure:
                    // When the request for the connection nodes fails as well, it says why more exactly.
                    await self.iceFetch?.value
                    if self.socketTask === socket, self.peerConnection?.remoteDescription == nil {
                        self.failConnection("信令连接失败，请检查服务设置和网络", network: true)
                    }
                    return
                }
                if self.socketTask === socket { self.receiveSignalLoop() }
            }
        }
    }

    private func handleInboundSignal(_ json: [String: Any]) {
        guard let type = json["type"] as? String else { return }
        if ["connect_challenge", "answer", "ice_candidate"].contains(type) {
            guard json["host_id"] as? String == activeHostId, json["device_id"] as? String == activeDeviceId else {
                failConnection(IOSServiceError.mismatch.rawValue)
                return
            }
        }
        if type == "connect_challenge" {
            // A host that does not know `resume` would reopen a session the person at it had ended.
            if hello["resume"] as? Bool == true && json["resume"] as? Bool != true {
                failConnection("被控端版本较旧，请手动重新连接")
                return
            }
            guard let nonceB64 = json["nonce_b64"] as? String,
                  let hostPkB64 = json["host_pubkey_b64"] as? String,
                  let hostSigB64 = json["host_sig_b64"] as? String,
                  let nonce = Data(base64Encoded: nonceB64), nonce.count == 32,
                  let presentedPk = Data(base64Encoded: hostPkB64),
                  let hostSig = Data(base64Encoded: hostSigB64),
                  OpenuuCryptoTranscript.verifyHostHandshake(
                    pinnedPubkey: activePinnedHostPubkey, presentedPubkey: presentedPk,
                    nonce: nonce, controllerId: activeDeviceId, signature: hostSig
                  ) else {
                failConnection("被控端 Mac 身份公钥校验不匹配")
                return
            }
            // The Mac has responded. Local device authentication is not a network timeout.
            macAnswered = true
            probeTimer?.invalidate()
            probeTimer = nil
            let generation = sessionGen
            Task { @MainActor [weak self] in
                guard let self, self.sessionGen == generation, let ks = self.keyStore else { return }
                do {
                    let signed = try await ks.signChallenge(
                        deviceId: self.activeDeviceId,
                        nonceBase64: nonceB64,
                        reason: "验证本机身份以连接 Mac"
                    )
                    guard self.sessionGen == generation else { return }
                    self.sendSignal([
                        "type": "connect_response",
                        "host_id": self.activeHostId,
                        "device_id": self.activeDeviceId,
                        "nonce_b64": nonceB64,
                        "device_sig_b64": signed.signatureB64,
                    ])
                    await self.iceFetch?.value
                    guard self.sessionGen == generation else { return }
                    self.startPeerConnection(policy: .all)
                } catch {
                    guard self.sessionGen == generation else { return }
                    // A prompt the system took down, as when the screen locks, was not refused: a later try may
                    // go through.
                    let interrupted = if case DeviceKeyStoreError.authenticationInterrupted = error { true } else { false }
                    self.failConnection(error.localizedDescription, network: interrupted)
                }
            }
        } else if type == "answer", let sdp = json["sdp"] as? String {
            let remote = RTCSessionDescription(type: .answer, sdp: sdp)
            peerConnection?.setRemoteDescription(remote) { _ in }
        } else if type == "ice_candidate",
                  let candidate = json["candidate"] as? String {
            let sdpMid = json["sdp_mid"] as? String ?? ""
            let mLineIndex = (json["sdp_mline_index"] as? NSNumber)?.int32Value ?? 0
            peerConnection?.add(RTCIceCandidate(sdp: candidate, sdpMLineIndex: mLineIndex, sdpMid: sdpMid)) { _ in }
        } else if type == "takeover_notice" {
            let stream = activeStreamId
            disconnect()
            report("ended", reason: IOSSessionEnd.takenOver, stream: stream)
        } else if type == "error" {
            switch IOSSignalRefusal.of(code: json["code"] as? String, message: json["message"] as? String,
                                       service: usesService, retried: conflicts) {
            case .fail(let reason):
                failConnection(reason, network: IOSSignalRefusal.passes(code: json["code"] as? String))
            case .retry:
                conflicts += 1
                let generation = sessionGen
                Task { @MainActor [weak self] in
                    try? await Task.sleep(nanoseconds: 1_000_000_000)
                    guard let self, self.sessionGen == generation else { return }
                    self.sendSignal(self.hello)
                }
            }
        }
    }
}

extension WebRtcClient: RTCPeerConnectionDelegate {
    nonisolated public func peerConnection(_ peerConnection: RTCPeerConnection, didChange stateChanged: RTCSignalingState) {}
    nonisolated public func peerConnection(_ peerConnection: RTCPeerConnection, didAdd stream: RTCMediaStream) {
        for track in stream.videoTracks {
            receiveVideo(track, secondary: stream.streamId == "openuu-secondary", from: peerConnection)
        }
    }
    nonisolated public func peerConnection(_ peerConnection: RTCPeerConnection, didAdd rtpReceiver: RTCRtpReceiver, streams: [RTCMediaStream]) {
        if let track = rtpReceiver.track as? RTCVideoTrack {
            receiveVideo(track, secondary: streams.contains { $0.streamId == "openuu-secondary" }, from: peerConnection)
        }
    }
    nonisolated private func receiveVideo(_ track: RTCVideoTrack, secondary: Bool, from pc: RTCPeerConnection) {
        Task { @MainActor [weak self] in
            guard let self, self.peerConnection === pc, !self.activeStreamId.isEmpty else { return }
            let id = secondary || track.trackId == "video-secondary" ? self.secondaryStreamId : self.activeStreamId
            OpenuuVideoRegistry.shared.attach(track: track, streamId: id)
        }
    }
    nonisolated public func peerConnection(_ peerConnection: RTCPeerConnection, didRemove stream: RTCMediaStream) {}
    nonisolated public func peerConnectionShouldNegotiate(_ peerConnection: RTCPeerConnection) {}
    nonisolated public func peerConnection(_ peerConnection: RTCPeerConnection, didChange newState: RTCIceConnectionState) {
        Task { @MainActor [weak self] in
            guard let self, self.peerConnection === peerConnection else { return }
            switch newState {
            case .failed where self.statsTimer != nil:
                self.failConnection("连接已中断，请重新连接", network: true)
            case .failed:
                self.escalateToRelayIfNeeded()
            case .disconnected, .connected, .completed:
                // An open session waits out a lost network, until ICE gives up on it.
                guard let stats = self.statsTimer, self.link.changed(lost: newState == .disconnected) else { return }
                // A move still waiting for the channel would arrive long after it was made.
                if self.link.lost { self.pointerMove = LatestPointerMove() }
                // Said now rather than with the next second.
                stats.fire()
            default: break
            }
        }
    }
    nonisolated public func peerConnection(_ peerConnection: RTCPeerConnection, didChange newState: RTCIceGatheringState) {}
    nonisolated public func peerConnection(_ peerConnection: RTCPeerConnection, didGenerate candidate: RTCIceCandidate) {
        Task { @MainActor [weak self] in
            guard let self, self.peerConnection === peerConnection else { return }
            self.sendSignal([
                "type": "ice_candidate",
                "host_id": self.activeHostId,
                "device_id": self.activeDeviceId,
                "candidate": candidate.sdp,
                "sdp_mid": candidate.sdpMid ?? "",
                "sdp_mline_index": candidate.sdpMLineIndex,
            ])
        }
    }
    nonisolated public func peerConnection(_ peerConnection: RTCPeerConnection, didRemove candidates: [RTCIceCandidate]) {}
    nonisolated public func peerConnection(_ peerConnection: RTCPeerConnection, didOpen dataChannel: RTCDataChannel) {
        dataChannel.delegate = self
    }
}

extension WebRtcClient: RTCDataChannelDelegate {
    nonisolated public func dataChannelDidChangeState(_ dataChannel: RTCDataChannel) {
        guard dataChannel.label == "control" else { return }
        Task { @MainActor [weak self, dataChannel] in
            guard let self, self.controlChannel === dataChannel else { return }
            if dataChannel.readyState == .open {
                guard self.statsTimer == nil else { return }
                guard self.sendHandshakeOverControlChannel() else {
                    self.failConnection("无法发送控制请求，请重新连接")
                    return
                }
                self.probeTimer?.invalidate()
                self.probeTimer = nil
                self.startStatsPolling()
                // The Mac can be used from here on. Numbers follow with the first statistics.
                self.report("connected", relayed: self.iceController?.current.policy == .relay)
            } else if dataChannel.readyState == .closed {
                if self.statsTimer != nil {
                    self.failClosedUnlessExplained(dataChannel)
                } else {
                    self.escalateToRelayIfNeeded()
                }
            }
        }
    }

    /// A Mac that ends a session on purpose says so before it closes the channel, an older one over
    /// signaling just after. With neither, it was restarted or lost, which the page may try again.
    private func failClosedUnlessExplained(_ channel: RTCDataChannel) {
        let attempt = sessionGen
        Task { @MainActor [weak self] in
            try? await Task.sleep(nanoseconds: 4_000_000_000)
            guard let self, self.sessionGen == attempt, self.controlChannel === channel else { return }
            self.failConnection("控制通道已关闭，请重新连接", network: true)
        }
    }

    nonisolated public func dataChannel(_ dataChannel: RTCDataChannel, didReceiveMessageWith buffer: RTCDataBuffer) {
        // hostd sends JSON as binary data; other peers may use a text frame.
        guard dataChannel.label == "control", buffer.data.count <= 65_536,
              let json = try? JSONSerialization.jsonObject(with: buffer.data) as? [String: Any] else {
            return
        }
        Task { @MainActor [weak self, dataChannel] in
            guard let self, self.controlChannel === dataChannel else { return }
            if let reason = IOSSessionEnd.reason(of: json) {
                // The Mac is about to close this on purpose.
                let stream = self.activeStreamId
                self.disconnect()
                self.report("ended", reason: reason, stream: stream)
                return
            }
            if self.link.applyLock(json), let stats = self.statsTimer {
                stats.fire()
            }
            var message = json
            message["streamId"] = self.activeStreamId
            self.delegate?.webRtcClient(self, didReceiveControl: message)
        }
    }

    /// The amount given here is what just left. What still waits is read from the channel.
    nonisolated public func dataChannel(_ dataChannel: RTCDataChannel, didChangeBufferedAmount _: UInt64) {
        guard dataChannel.label == "pointer" else { return }
        Task { @MainActor [weak self, dataChannel] in
            guard let self, self.pointerChannel === dataChannel, dataChannel.bufferedAmount == 0 else { return }
            self.flushPointerMove()
        }
    }
}
