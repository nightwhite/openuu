import Foundation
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

@MainActor
public final class WebRtcClient: NSObject {
    public weak var delegate: WebRtcClientDelegate?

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
    private var probeTimer: Timer?
    private var statsTimer: Timer?
    private var sessionTarget: IOSSessionTarget?
    private var activeHostId: String { sessionTarget?.hostId ?? "" }
    private var activeDeviceId: String = ""
    private var activeStreamId: String { sessionTarget?.streamId ?? "" }
    private var activePinnedHostPubkey: Data = Data()
    private var keyStore: DeviceKeyStore?
    private var previousVideoBytes: UInt64 = 0
    private var previousStatsTimestampUs: Double = 0
    private var sessionGen: UInt64 = 0

    public func connect(
        signalURL: URL,
        hostId: String,
        deviceId: String,
        hostPubkeyB64: String,
        streamId: String,
        viewportJson: String,
        keyStore: DeviceKeyStore,
        sessionToken: String? = nil,
        deviceCertJson: String? = nil,
        knownRevocationSeq: UInt64? = nil,
        refreshSessionToken: (@MainActor () async throws -> String)? = nil
    ) {
        disconnect()
        guard let wsURL = OpenuuSignalURLMapper.wsURL(from: signalURL) else {
            delegate?.webRtcClient(self, didUpdateStatus: [
                "phase": "failed",
                "path": "direct",
                "rttMs": 0,
                "fps": 0,
                "bitrateKbps": 0,
                "reason": "信令地址无效",
            ])
            return
        }
        let gen = sessionGen
        sessionTarget = IOSSessionTarget(hostId: hostId, streamId: streamId, viewportJson: viewportJson)
        activeDeviceId = deviceId
        self.keyStore = keyStore
        activePinnedHostPubkey = Data(base64Encoded: hostPubkeyB64) ?? Data()
        let isAccountMode = !(deviceCertJson?.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ?? true)

        delegate?.webRtcClient(self, didUpdateStatus: [
            "phase": "probing_direct",
            "path": "direct",
            "rttMs": 0,
            "fps": 0,
            "bitrateKbps": 0,
        ])

        Task { @MainActor [weak self] in
            guard let self else { return }
            do {
                var activeToken = isAccountMode ? sessionToken : nil
                let ice: FetchedIceConfig
                do {
                    ice = try await Self.fetchIceConfig(
                        signalURL: wsURL,
                        hostId: hostId,
                        deviceId: deviceId,
                        sessionToken: activeToken
                    )
                } catch let err as NSError where err.domain == "openuu" && err.code == 401 && isAccountMode {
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

                var request = URLRequest(url: wsURL)
                request.setValue("1", forHTTPHeaderField: "x-openuu-windows-platform")
                let ws = URLSession(configuration: .default).webSocketTask(with: request)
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
                var hello: [String: Any] = [
                    "type": "connect_hello",
                    "host_id": hostId,
                    "device_id": deviceId,
                ]
                if let cert = deviceCertJson, !cert.isEmpty {
                    hello["device_cert_json"] = cert
                }
                if let seq = knownRevocationSeq {
                    hello["known_revocation_seq"] = seq
                }
                self.sendSignal(hello)
            } catch {
                guard self.sessionGen == gen else { return }
                self.delegate?.webRtcClient(self, didUpdateStatus: [
                    "phase": "failed",
                    "path": "direct",
                    "rttMs": 0,
                    "fps": 0,
                    "bitrateKbps": 0,
                    "reason": "获取连接节点失败：\(error.localizedDescription)",
                ])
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
            OpenuuVideoRegistry.shared.detach(streamId: activeStreamId)
        }
        sessionTarget = nil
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
        sendHandshakeOverControlChannel()
        return true
    }

    private func sendHandshakeOverControlChannel() {
        guard let target = sessionTarget,
              let viewport = try? JSONSerialization.jsonObject(with: Data(target.viewportJson.utf8)) as? [String: Any] else {
            return
        }
        let platform = UIDevice.current.userInterfaceIdiom == .pad ? "ipad_os" : "ios"
        sendControl([
            "type": "handshake",
            "device_id": activeDeviceId,
            "platform": platform,
            "viewport": viewport,
        ])
    }

    @discardableResult
    public func sendControl(_ payload: [String: Any]) -> Bool {
        guard let channel = controlChannel,
              channel.readyState == .open,
              let data = try? JSONSerialization.data(withJSONObject: payload, options: []) else {
            return false
        }
        return channel.sendData(RTCDataBuffer(data: data, isBinary: false))
    }

    public func sendTextCommit(_ text: String) throws {
        let data = try IOSTextCommitBuilder.buildPayload(text: text)
        guard let channel = controlChannel, channel.readyState == .open else { return }
        channel.sendData(RTCDataBuffer(data: data, isBinary: false))
    }

    public func sendPointer(_ payload: [String: Any]) {
        guard let channel = pointerChannel,
              channel.readyState == .open,
              let data = try? JSONSerialization.data(withJSONObject: payload, options: []) else {
            return
        }
        channel.sendData(RTCDataBuffer(data: data, isBinary: false))
    }

    public static func fetchOnlineHosts(signalURL: URL) async throws -> [[String: Any]] {
        guard let httpUrl = OpenuuSignalURLMapper.httpURL(from: signalURL, path: "/v1/hosts") else {
            throw NSError(domain: "openuu", code: 1, userInfo: [NSLocalizedDescriptionKey: "信令地址无效"])
        }
        let (data, resp) = try await URLSession.shared.data(from: httpUrl)
        guard let http = resp as? HTTPURLResponse, (200..<300).contains(http.statusCode) else {
            throw NSError(domain: "openuu", code: 2, userInfo: [NSLocalizedDescriptionKey: "查询在线主机失败"])
        }
        return (try JSONSerialization.jsonObject(with: data) as? [[String: Any]]) ?? []
    }

    public static func fetchIceConfig(
        signalURL: URL,
        hostId: String,
        deviceId: String,
        sessionToken: String? = nil
    ) async throws -> FetchedIceConfig {
        guard let httpUrl = OpenuuSignalURLMapper.httpURL(
            from: signalURL,
            path: "/v1/ice-config",
            queryItems: [
                URLQueryItem(name: "user", value: deviceId),
                URLQueryItem(name: "host_id", value: hostId),
            ]
        ) else {
            throw NSError(domain: "openuu", code: 1, userInfo: [NSLocalizedDescriptionKey: "信令地址无效"])
        }
        var request = URLRequest(url: httpUrl)
        if let token = sessionToken, !token.isEmpty {
            request.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
        }
        let (data, resp) = try await URLSession.shared.data(for: request)
        guard let http = resp as? HTTPURLResponse else {
            throw NSError(domain: "openuu", code: 3, userInfo: [NSLocalizedDescriptionKey: "目标 Mac 当前未在线或拒绝连接"])
        }
        if http.statusCode == 401 {
            throw NSError(domain: "openuu", code: 401, userInfo: [NSLocalizedDescriptionKey: "登录会话已过期"])
        }
        guard (200..<300).contains(http.statusCode) else {
            throw NSError(domain: "openuu", code: 3, userInfo: [NSLocalizedDescriptionKey: "目标 Mac 当前未在线或拒绝连接"])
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

    public static func pair(
        signalURL: URL,
        hostId: String,
        deviceId: String,
        deviceName: String,
        devicePubkeySpkiB64: String,
        code6Digit: String
    ) async throws -> [String: Any] {
        guard let wsURL = OpenuuSignalURLMapper.wsURL(from: signalURL) else {
            throw NSError(domain: "openuu", code: 1, userInfo: [NSLocalizedDescriptionKey: "信令地址无效"])
        }
        let task = URLSession(configuration: .default).webSocketTask(with: wsURL)
        task.resume()
        defer { task.cancel(with: .goingAway, reason: nil) }

        let req: [String: Any] = [
            "type": "pair_request",
            "host_id": hostId,
            "device_id": deviceId,
            "device_name": deviceName,
            "platform": "ios",
            "device_pubkey_b64": devicePubkeySpkiB64,
            "code_6digit": code6Digit,
        ]
        let reqData = try JSONSerialization.data(withJSONObject: req, options: [])
        guard let reqStr = String(data: reqData, encoding: .utf8) else {
            throw NSError(domain: "openuu", code: 5, userInfo: [NSLocalizedDescriptionKey: "配对请求编码失败"])
        }
        try await task.send(.string(reqStr))

        while true {
            let msg = try await task.receive()
            guard case .string(let text) = msg,
                  let data = text.data(using: .utf8),
                  let json = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
                  let type = json["type"] as? String else {
                continue
            }
            if type == "pair_approve" {
                let approved = json["approved"] as? Bool ?? false
                if !approved {
                    let reason = json["reason"] as? String ?? "配对码无效或被拒绝"
                    throw NSError(domain: "openuu", code: 6, userInfo: [NSLocalizedDescriptionKey: reason])
                }
                let hostPkB64 = json["host_pubkey_b64"] as? String ?? ""
                let pkData = Data(base64Encoded: hostPkB64) ?? Data()
                let fp = OpenuuCryptoTranscript.fingerprint(forHostPubkey: pkData)
                return [
                    "hostId": json["host_id"] as? String ?? hostId,
                    "hostName": hostId,
                    "hostPubkeyB64": hostPkB64,
                    "fingerprint": fp,
                    "signalUrl": wsURL.absoluteString,
                ]
            } else if type == "error" {
                let reason = json["message"] as? String ?? "配对请求失败"
                throw NSError(domain: "openuu", code: 7, userInfo: [NSLocalizedDescriptionKey: reason])
            }
        }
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

        if policy == .all {
            probeTimer?.invalidate()
            probeTimer = Timer.scheduledTimer(withTimeInterval: 9.0, repeats: false) { [weak self] _ in
                Task { @MainActor [weak self] in
                    self?.escalateToRelayIfNeeded()
                }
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
                    self?.sendSignal([
                        "type": "offer",
                        "host_id": self?.activeHostId ?? "",
                        "device_id": self?.activeDeviceId ?? "",
                        "sdp": sdp.sdp,
                    ])
                }
            }
        }
    }

    private func escalateToRelayIfNeeded() {
        guard var controller = iceController, controller.current.policy == .all else { return }
        do {
            let next = try controller.escalateToRelayAfterDirectFailure()
            iceController = controller
            peerConnection?.close()
            startPeerConnection(policy: next.policy)
            delegate?.webRtcClient(self, didUpdateStatus: [
                "phase": "switching_relay",
                "path": "relay",
                "rttMs": 0,
                "fps": 0,
                "bitrateKbps": 0,
            ])
        } catch {
            delegate?.webRtcClient(self, didUpdateStatus: [
                "phase": "failed",
                "path": "direct",
                "rttMs": 0,
                "fps": 0,
                "bitrateKbps": 0,
                "reason": "未配置中继服务器，且当前网络无法直连",
            ])
        }
    }

    private func startStatsPolling() {
        statsTimer?.invalidate()
        statsTimer = Timer.scheduledTimer(withTimeInterval: 1.0, repeats: true) { [weak self] _ in
            Task { @MainActor [weak self] in
                guard let self, let pc = self.peerConnection else { return }
                var relayed = self.iceController?.current.policy == .relay
                let report = await pc.statistics()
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
                            fps = Int(f.rounded())
                        }
                        if let b = stats.values["bytesReceived"] as? NSNumber {
                            bytesRecv = b.uint64Value
                            tsUs = stats.timestamp_us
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
                self.delegate?.webRtcClient(self, didUpdateStatus: [
                    "phase": "connected",
                    "path": relayed ? "relay" : "direct",
                    "rttMs": rttMs,
                    "fps": fps,
                    "bitrateKbps": kbps,
                ])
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

    private func receiveSignalLoop() {
        socketTask?.receive { [weak self] result in
            guard let self else { return }
            switch result {
            case .success(.string(let text)):
                if let data = text.data(using: .utf8),
                   let json = try? JSONSerialization.jsonObject(with: data) as? [String: Any] {
                    Task { @MainActor [weak self] in
                        self?.handleInboundSignal(json)
                    }
                }
                Task { @MainActor [weak self] in
                    self?.receiveSignalLoop()
                }
            default:
                break
            }
        }
    }

    private func handleInboundSignal(_ json: [String: Any]) {
        guard let type = json["type"] as? String else { return }
        if type == "connect_challenge",
           let nonceB64 = json["nonce_b64"] as? String,
           let hostPkB64 = json["host_pubkey_b64"] as? String,
           let hostSigB64 = json["host_sig_b64"] as? String,
           let nonce = Data(base64Encoded: nonceB64),
           let presentedPk = Data(base64Encoded: hostPkB64),
           let hostSig = Data(base64Encoded: hostSigB64) {
            guard activePinnedHostPubkey.count == 32 else {
                delegate?.webRtcClient(self, didUpdateStatus: [
                    "phase": "failed",
                    "path": "direct",
                    "rttMs": 0,
                    "fps": 0,
                    "bitrateKbps": 0,
                    "reason": "未找到已信任的 Mac 公钥，请先完成配对",
                ])
                return
            }
            guard OpenuuCryptoTranscript.verifyHostHandshake(
                pinnedPubkey: activePinnedHostPubkey,
                presentedPubkey: presentedPk,
                nonce: nonce,
                controllerId: activeDeviceId,
                signature: hostSig
            ) else {
                delegate?.webRtcClient(self, didUpdateStatus: [
                    "phase": "failed",
                    "path": "direct",
                    "rttMs": 0,
                    "fps": 0,
                    "bitrateKbps": 0,
                    "reason": "被控端 Mac 身份公钥校验不匹配",
                ])
                return
            }
            Task { @MainActor [weak self] in
                guard let self, let ks = self.keyStore else { return }
                do {
                    let signed = try await ks.signChallenge(
                        deviceId: self.activeDeviceId,
                        nonceBase64: nonceB64,
                        reason: "验证本机身份以连接 Mac"
                    )
                    self.sendSignal([
                        "type": "connect_response",
                        "host_id": self.activeHostId,
                        "device_id": self.activeDeviceId,
                        "nonce_b64": nonceB64,
                        "device_sig_b64": signed.signatureB64,
                    ])
                    self.startPeerConnection(policy: .all)
                } catch {
                    self.delegate?.webRtcClient(self, didUpdateStatus: [
                        "phase": "failed",
                        "path": "direct",
                        "rttMs": 0,
                        "fps": 0,
                        "bitrateKbps": 0,
                        "reason": error.localizedDescription,
                    ])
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
            disconnect()
            delegate?.webRtcClient(self, didUpdateStatus: [
                "phase": "ended",
                "path": "direct",
                "rttMs": 0,
                "fps": 0,
                "bitrateKbps": 0,
                "reason": "另一台已配对设备接管了会话",
            ])
        } else if type == "error" {
            let reason = json["message"] as? String ?? "连接被拒绝"
            delegate?.webRtcClient(self, didUpdateStatus: [
                "phase": "failed",
                "path": "direct",
                "rttMs": 0,
                "fps": 0,
                "bitrateKbps": 0,
                "reason": reason,
            ])
        }
    }
}

extension WebRtcClient: RTCPeerConnectionDelegate {
    nonisolated public func peerConnection(_ peerConnection: RTCPeerConnection, didChange stateChanged: RTCSignalingState) {}
    nonisolated public func peerConnection(_ peerConnection: RTCPeerConnection, didAdd stream: RTCMediaStream) {
        if let videoTrack = stream.videoTracks.first {
            Task { @MainActor [weak self] in
                guard let self, !self.activeStreamId.isEmpty else { return }
                OpenuuVideoRegistry.shared.attach(track: videoTrack, streamId: self.activeStreamId)
            }
        }
    }
    nonisolated public func peerConnection(_ peerConnection: RTCPeerConnection, didAdd rtpReceiver: RTCRtpReceiver, streams: [RTCMediaStream]) {
        if let videoTrack = rtpReceiver.track as? RTCVideoTrack {
            Task { @MainActor [weak self] in
                guard let self, !self.activeStreamId.isEmpty else { return }
                OpenuuVideoRegistry.shared.attach(track: videoTrack, streamId: self.activeStreamId)
            }
        }
    }
    nonisolated public func peerConnection(_ peerConnection: RTCPeerConnection, didRemove stream: RTCMediaStream) {}
    nonisolated public func peerConnectionShouldNegotiate(_ peerConnection: RTCPeerConnection) {}
    nonisolated public func peerConnection(_ peerConnection: RTCPeerConnection, didChange newState: RTCIceConnectionState) {
        Task { @MainActor [weak self] in
            guard let self else { return }
            switch newState {
            case .connected, .completed:
                self.probeTimer?.invalidate()
                self.startStatsPolling()
            case .failed:
                self.escalateToRelayIfNeeded()
            default:
                break
            }
        }
    }
    nonisolated public func peerConnection(_ peerConnection: RTCPeerConnection, didChange newState: RTCIceGatheringState) {}
    nonisolated public func peerConnection(_ peerConnection: RTCPeerConnection, didGenerate candidate: RTCIceCandidate) {
        Task { @MainActor [weak self] in
            guard let self else { return }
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
        guard dataChannel.label == "control", dataChannel.readyState == .open else { return }
        Task { @MainActor [weak self, dataChannel] in
            guard let self, self.controlChannel === dataChannel else { return }
            self.sendHandshakeOverControlChannel()
        }
    }

    nonisolated public func dataChannel(_ dataChannel: RTCDataChannel, didReceiveMessageWith buffer: RTCDataBuffer) {
        guard dataChannel.label == "control", !buffer.isBinary,
              let json = try? JSONSerialization.jsonObject(with: buffer.data) as? [String: Any] else {
            return
        }
        Task { @MainActor [weak self, dataChannel] in
            guard let self, self.controlChannel === dataChannel else { return }
            self.delegate?.webRtcClient(self, didReceiveControl: json)
        }
    }
}
