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

private struct CachedNodes {
    let nodes: FetchedIceConfig
    let validUntil: Date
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
    /// The Mac's lossless picture arrives here, in no order, and `screenInbox` takes it to the session's stream.
    private var screenChannel: RTCDataChannel?
    nonisolated private let screenInbox = ScreenInbox()
    private var screenStream: ScreenStream?
    /// What is asked for: the lossless picture over `screenChannel`. The Mac's answer says the way it sends it.
    private static let screenAsk = Int(OPENUU_SCREEN_CHANNEL_EXCHANGE)
    private var screenWay: IOSScreenWay?
    private var screenAsked = 0
    private var screenAnswerTimer: Timer?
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
    /// The offer of the current peer connection, as made; it is sent once the Mac is proven, with the handshake in it.
    private var localOffer: String?
    private var offerProven = false
    private var offerSent = false
    /// Candidates wait for the offer to go out, and the Mac's wait for its answer to be applied.
    private var localCandidates = IOSCandidateGate<RTCIceCandidate>()
    private var remoteCandidates = IOSCandidateGate<RTCIceCandidate>()
    /// How long the control channel may take to open after the offer went out.
    private var iceTimer: Timer?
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
    /// The connection nodes of each Mac, by server, host and device, for as long as their TURN credentials last.
    private var nodesCache: [String: CachedNodes] = [:]
    /// Which of them this attempt goes by. They are not kept if it fails.
    private var nodesInUse: String?
    /// The signaling socket opened ahead of a connect, and what it was opened for. No hello is sent on it until a
    /// connect adopts it.
    private var idleSocket: (task: URLSessionWebSocketTask, url: URL, service: IOSService?)?
    /// Connects once more with nothing kept from before. Set while this attempt uses something kept, a socket or
    /// connection nodes, that has yet to prove itself: it may have gone stale without a word.
    private var startOver: (() -> Void)?
    /// The account's session token since it was renewed in this attempt: the one given no longer counts.
    private var renewedToken: String?
    /// An adopted socket that answers no ping for this long is taken for dead.
    private static let idleSocketAnswers: TimeInterval = 2
    private var pingTimer: Timer?

    /// Asks ahead for the connection nodes of the Macs in the list, which stay usable while their TURN credentials last.
    /// A failure shows nothing: the connect asks again.
    public func prefetchConnectionNodes(signalURL: URL, hostIds: [String], deviceId: String,
                                        sessionToken: String?, service: IOSService?) {
        guard let wsURL = OpenuuSignalURLMapper.wsURL(from: signalURL) else { return }
        for hostId in hostIds where cachedNodes(Self.nodesKey(wsURL, hostId, deviceId)) == nil {
            Task { @MainActor [weak self] in
                guard let nodes = try? await Self.fetchIceConfig(
                    signalURL: wsURL, hostId: hostId, deviceId: deviceId, sessionToken: sessionToken, service: service
                ) else { return }
                self?.rememberNodes(nodes, as: Self.nodesKey(wsURL, hostId, deviceId))
            }
        }
    }

    /// Opens the signaling socket ahead of a connect, while the list of Macs is on the screen. At most one is kept, with
    /// no hello sent: a connect adopts it, and one that died unnoticed is simply opened again.
    public func warmSignaling(signalURL: URL, service: IOSService?) {
        guard idleSocket == nil, socketTask == nil, let wsURL = OpenuuSignalURLMapper.wsURL(from: signalURL),
              let task = try? Self.signalSocket(url: wsURL, service: service) else { return }
        idleSocket = (task, wsURL, service)
        task.resume()
        receiveSignalLoop(task)
    }

    /// Drops what was got ready for the next connect. The server or the account it was for is another now.
    public func forgetPrepared() {
        idleSocket?.task.cancel(with: .goingAway, reason: nil)
        idleSocket = nil
        nodesCache = [:]
    }

    private static func nodesKey(_ server: URL, _ hostId: String, _ deviceId: String) -> String {
        "\(server)|\(hostId)|\(deviceId)"
    }

    private func cachedNodes(_ key: String) -> FetchedIceConfig? {
        guard let entry = nodesCache[key],
              IOSConnectionNodes.isUsable(validUntil: entry.validUntil, at: Date()) else { return nil }
        return entry.nodes
    }

    private func rememberNodes(_ nodes: FetchedIceConfig, as key: String) {
        let validUntil = IOSConnectionNodes.validUntil(turnUsernames: nodes.turnEntries.map(\.username), fetchedAt: Date())
        nodesCache[key] = CachedNodes(nodes: nodes, validUntil: validUntil)
    }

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
        refreshSessionToken: (@MainActor () async throws -> String)? = nil,
        fresh: Bool = false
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
        let nodesKey = Self.nodesKey(wsURL, hostId, deviceId)
        nodesInUse = nodesKey

        report("probing_direct")
        startScreenStream()

        hello = ["type": "connect_hello", "host_id": hostId, "device_id": deviceId]
        if let cert = deviceCertJson, !cert.isEmpty {
            hello["device_cert_json"] = cert
        }
        if let seq = knownRevocationSeq {
            hello["known_revocation_seq"] = seq
        }
        if resume { hello["resume"] = true }
        let again: () -> Void = { [weak self] in
            self?.connect(
                signalURL: signalURL, hostId: hostId, deviceId: deviceId, hostPubkeyB64: hostPubkeyB64,
                streamId: streamId, viewportJson: viewportJson, resume: resume, keyStore: keyStore, service: service,
                sessionToken: self?.renewedToken ?? sessionToken, deviceCertJson: deviceCertJson,
                knownRevocationSeq: knownRevocationSeq, refreshSessionToken: refreshSessionToken, fresh: true
            )
        }

        iceFetch = Task { @MainActor [weak self] in
            guard let self, self.sessionGen == gen else { return }
            do {
                var activeToken = isAccountMode ? sessionToken : nil
                let openSocket = {
                    let idle = self.idleSocket
                    self.idleSocket = nil
                    if !fresh, let idle, idle.url == wsURL, idle.service == service {
                        self.startOver = again
                        self.socketTask = idle.task
                        self.startOverUnlessAnswered(idle.task)
                    } else {
                        idle?.task.cancel(with: .goingAway, reason: nil)
                        let ws = try Self.signalSocket(url: wsURL, service: service)
                        self.socketTask = ws
                        ws.resume()
                        self.receiveSignalLoop(ws)
                    }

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
                if !fresh, let cached = self.cachedNodes(nodesKey) {
                    self.startOver = again
                    ice = cached
                } else {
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
                        self.renewedToken = refreshed
                        ice = try await Self.fetchIceConfig(
                            signalURL: wsURL,
                            hostId: hostId,
                            deviceId: deviceId,
                            sessionToken: refreshed
                        )
                    }
                    self.rememberNodes(ice, as: nodesKey)
                }
                guard self.sessionGen == gen else { return }
                self.fetchedIce = ice
                self.iceController = IOSIcePolicyController(
                    stunUrls: ice.stunUrls,
                    turnUrls: ice.turnEntries.flatMap(\.urls)
                )
                // The offer is made while the Mac's challenge is on its way.
                self.startPeerConnection(policy: .all)
                guard self.sessionGen == gen else { return }
                if isAccountMode { try openSocket() }
                // The Mac's time to answer starts here: a slow request for the connection nodes is not its silence.
                guard !self.macAnswered else { return }
                let socket = self.socketTask
                self.probeTimer = Timer.scheduledTimer(withTimeInterval: 15, repeats: false) { [weak self] _ in
                    Task { @MainActor [weak self] in
                        guard let self, self.sessionGen == gen, self.socketTask === socket,
                              !self.macAnswered, self.probeTimer != nil else { return }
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

    /// The socket was idle, and one whose network went away may never say so.
    private func startOverUnlessAnswered(_ socket: URLSessionWebSocketTask) {
        pingTimer = Timer.scheduledTimer(withTimeInterval: Self.idleSocketAnswers, repeats: false) { [weak self] _ in
            Task { @MainActor [weak self] in
                guard let self, self.pingTimer != nil, self.socketTask === socket else { return }
                self.startOver?()
            }
        }
        socket.sendPing { [weak self] error in
            guard error == nil else { return }
            Task { @MainActor [weak self] in
                guard let self, self.socketTask === socket else { return }
                self.pingTimer?.invalidate()
                self.pingTimer = nil
            }
        }
    }

    public func disconnect() {
        sessionGen &+= 1
        startOver = nil
        renewedToken = nil
        nodesInUse = nil
        pingTimer?.invalidate()
        pingTimer = nil
        probeTimer?.invalidate()
        probeTimer = nil
        statsTimer?.invalidate()
        statsTimer = nil
        if !activeStreamId.isEmpty {
            onDisconnect?()
            OpenuuVideoRegistry.shared.stopListeningForPictures(streamId: activeStreamId)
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
        iceTimer?.invalidate()
        iceTimer = nil
        localOffer = nil
        offerProven = false
        offerSent = false
        localCandidates = IOSCandidateGate()
        remoteCandidates = IOSCandidateGate()
        conflicts = 0
        macAnswered = false
        pointerMove = LatestPointerMove()
        link = IOSSessionLink()
        controlChannel?.close()
        pointerChannel?.close()
        screenChannel?.close()
        controlChannel = nil
        pointerChannel = nil
        screenChannel = nil
        screenAnswerTimer?.invalidate()
        screenAnswerTimer = nil
        screenAsked = 0
        screenWay = nil
        screenInbox.set(nil)
        screenStream?.close()
        screenStream = nil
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
        guard let handshake = handshakeMessage() else { return false }
        return sendControl(handshake)
    }

    /// The handshake the Mac takes this device by: in the offer, and over the control channel once it is open.
    private func handshakeMessage() -> [String: Any]? {
        guard let target = sessionTarget,
              let viewport = try? JSONSerialization.jsonObject(with: Data(target.viewportJson.utf8)) as? [String: Any] else {
            return nil
        }
        let platform = UIDevice.current.userInterfaceIdiom == .pad ? "ipad_os" : "ios"
        return ["type": "handshake", "device_id": activeDeviceId, "platform": platform, "viewport": viewport]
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

    /// Asks for the lossless picture once the handshake is out. The Mac reads a question only after its own start-up,
    /// so a question that is not answered in time is asked once more.
    private func askScreen() {
        guard screenAsked == 0 else { return }
        sendScreenQuestion()
        let session = sessionGen
        screenAnswerTimer = Timer.scheduledTimer(withTimeInterval: 2, repeats: false) { [weak self] _ in
            Task { @MainActor [weak self] in
                guard let self, self.sessionGen == session, self.screenWay == nil else { return }
                self.sendScreenQuestion()
            }
        }
    }

    private func sendScreenQuestion() {
        screenAsked += 1
        sendControl(["type": "screen_codec", "version": Self.screenAsk])
        if screenAsked > 1 {
            screenAnswerTimer?.invalidate()
            screenAnswerTimer = nil
        }
    }

    /// The Mac answers with the version it speaks. Only the channel is read here: a Mac that answers with the video
    /// track is told to end its lossless stream, once.
    private func screenAnswered(_ version: Int) {
        screenAnswerTimer?.invalidate()
        screenAnswerTimer = nil
        let way = IOSScreenWay.answered(version, channel: Self.screenAsk, exchange: Int(OPENUU_SCREEN_EXCHANGE))
        if way == .videoTrack, screenWay != .videoTrack {
            sendControl(["type": "screen_codec", "version": 0])
        }
        screenWay = way
    }

    /// The session's lossless stream: its frames come in on the WebRTC thread, its pictures go to the view in a window.
    private func startScreenStream() {
        let session = sessionGen
        guard let stream = ScreenStream(
            deliver: { [weak self] picture in self?.showScreen(picture, session: session) },
            send: { [weak self] message in self?.sendScreenMessage(message) }
        ) else { return }
        screenStream = stream
        screenInbox.set(stream)
        let id = activeStreamId
        OpenuuVideoRegistry.shared.listenForPictures(streamId: id, OpenuuVideoRegistry.PictureListener(
            videoShown: { [weak stream] in stream?.videoShown() },
            targetChanged: { [weak stream] in
                stream?.setTarget(available: OpenuuVideoRegistry.shared.pictureTarget(streamId: id) != nil)
            }
        ))
        stream.setTarget(available: OpenuuVideoRegistry.shared.pictureTarget(streamId: id) != nil)
    }

    /// The newest picture goes to the view in the window, if no video frame was shown since it was made.
    private func showScreen(_ picture: ScreenStream.Picture, session: UInt64) {
        guard let stream = screenStream, sessionGen == session, picture.videoCount == stream.videoCount,
              let view = OpenuuVideoRegistry.shared.pictureTarget(streamId: activeStreamId) else { return }
        if !view.showPicture(picture.buffer) { stream.pictureRefused() }
    }

    /// The stream's messages go over the screen channel, beside the keys and clicks, or else over the control channel.
    private func sendScreenMessage(_ data: Data) {
        for channel in [screenChannel, controlChannel] {
            if let channel, channel.readyState == .open {
                channel.sendData(RTCDataBuffer(data: data, isBinary: false))
                return
            }
        }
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

    private func iceServers(for policy: IOSIcePolicy) -> [RTCIceServer] {
        guard let ice = fetchedIce else { return [] }
        var servers: [RTCIceServer] = []
        if policy == .all && !ice.stunUrls.isEmpty {
            servers.append(RTCIceServer(urlStrings: ice.stunUrls))
        }
        for turn in ice.turnEntries {
            servers.append(RTCIceServer(urlStrings: turn.urls, username: turn.username, credential: turn.credential))
        }
        return servers
    }

    /// The peer connection and its offer are made while the Mac's challenge is on its way. Nothing about this device
    /// reaches the Mac before the challenge is answered: candidates wait for the offer, which waits for the challenge.
    private func startPeerConnection(policy: IOSIcePolicy) {
        let rtcConfig = RTCConfiguration()
        rtcConfig.sdpSemantics = .unifiedPlan
        rtcConfig.iceTransportPolicy = policy == .all ? .all : .relay
        // One transport and one set of candidates for every stream, so that ICE has one check list.
        rtcConfig.bundlePolicy = .maxBundle
        rtcConfig.rtcpMuxPolicy = .require
        // Gathered before the offer is made, and again whenever the network changes.
        rtcConfig.continualGatheringPolicy = .gatherContinually
        rtcConfig.iceCandidatePoolSize = 1
        // A path that stops answering is judged in 5 s, not 30 s, and a backup pair is checked so that it can take over.
        rtcConfig.iceConnectionReceivingTimeout = 5_000
        rtcConfig.iceBackupCandidatePairPingInterval = 2_000
        rtcConfig.iceServers = iceServers(for: policy)

        let constraints = RTCMediaConstraints(mandatoryConstraints: nil, optionalConstraints: nil)
        guard let pc = Self.factory.peerConnection(with: rtcConfig, constraints: constraints, delegate: self) else {
            failConnection("无法建立远程连接，请重试")
            return
        }
        peerConnection = pc
        localOffer = nil
        offerSent = false
        localCandidates = IOSCandidateGate()
        remoteCandidates = IOSCandidateGate()
        iceTimer?.invalidate()
        iceTimer = nil

        let ctrlCfg = RTCDataChannelConfiguration()
        ctrlCfg.isOrdered = true
        controlChannel = pc.dataChannel(forLabel: "control", configuration: ctrlCfg)
        controlChannel?.delegate = self

        let ptrCfg = RTCDataChannelConfiguration()
        ptrCfg.isOrdered = false
        ptrCfg.maxRetransmits = 0
        pointerChannel = pc.dataChannel(forLabel: "pointer", configuration: ptrCfg)
        pointerChannel?.delegate = self

        let scrCfg = RTCDataChannelConfiguration()
        scrCfg.isOrdered = false
        screenChannel = pc.dataChannel(forLabel: "screen", configuration: scrCfg)
        screenChannel?.delegate = self

        let recvInit = RTCRtpTransceiverInit()
        recvInit.direction = .recvOnly
        pc.addTransceiver(of: .video, init: recvInit)
        pc.addTransceiver(of: .audio, init: recvInit)
        if UIDevice.current.userInterfaceIdiom == .pad {
            pc.addTransceiver(of: .video, init: recvInit)
        }

        let offerConstraints = RTCMediaConstraints(
            mandatoryConstraints: [
                kRTCMediaConstraintsOfferToReceiveVideo: kRTCMediaConstraintsValueTrue,
                kRTCMediaConstraintsOfferToReceiveAudio: kRTCMediaConstraintsValueTrue,
            ],
            optionalConstraints: nil
        )
        pc.offer(for: offerConstraints) { [weak self] sdp, _ in
            let made: (Error?) -> Void = { error in
                Task { @MainActor [weak self] in
                    guard let self, self.peerConnection === pc else { return }
                    guard let sdp, error == nil else { return self.failConnection("无法建立远程连接，请重试") }
                    self.localOffer = sdp.sdp
                    self.sendOfferIfReady()
                }
            }
            guard let sdp else { return made(nil) }
            pc.setLocalDescription(sdp, completionHandler: made)
        }
    }

    /// The offer goes out once the Mac is proven and the offer is made, with the handshake in it (contract C1). The
    /// candidates gathered meanwhile follow it, and ICE gets its time from here.
    private func sendOfferIfReady() {
        guard offerProven, !offerSent, let sdp = localOffer else { return }
        guard let handshake = handshakeMessage(),
              let json = try? JSONSerialization.data(withJSONObject: handshake),
              let text = IOSOfferHandshake.insert(json, into: sdp) else {
            return failConnection("无法建立远程连接，请重试")
        }
        offerSent = true
        sendSignal(["type": "offer", "host_id": activeHostId, "device_id": activeDeviceId, "sdp": text])
        for candidate in localCandidates.open() { sendCandidate(candidate) }
        iceTimer?.invalidate()
        let policy = iceController?.current.policy ?? .all
        iceTimer = Timer.scheduledTimer(withTimeInterval: policy == .all ? 9 : 15, repeats: false) { [weak self] _ in
            Task { @MainActor [weak self] in self?.iceUnanswered() }
        }
    }

    private func sendCandidate(_ candidate: RTCIceCandidate) {
        sendSignal([
            "type": "ice_candidate",
            "host_id": activeHostId,
            "device_id": activeDeviceId,
            "candidate": candidate.sdp,
            "sdp_mid": candidate.sdpMid ?? "",
            "sdp_mline_index": candidate.sdpMLineIndex,
        ])
    }

    /// ICE had its time after the offer and did not connect: the same as a failure before the session opens.
    private func iceUnanswered() {
        iceTimer = nil
        guard peerConnection != nil else { return }
        iceStepped(IOSIceStep.unanswered(policy: iceController?.current.policy ?? .all, sessionOpen: statsTimer != nil))
    }

    /// The answer is applied: the candidates the Mac sent behind it are added now, in the order they came.
    private func remoteAnswerApplied(_ error: Error?, on pc: RTCPeerConnection) {
        guard peerConnection === pc else { return }
        guard error == nil else { return failConnection("被控端连接描述无效，请重新连接") }
        for candidate in remoteCandidates.open() { pc.add(candidate) { _ in } }
    }

    /// Acts on what ICE reported. An open session waits for a path that is gone; one that never opened gets one
    /// attempt over the relay, and then gives up.
    private func iceStepped(_ step: IOSIceStep) {
        switch step {
        case .none:
            break
        case .lost, .resumed:
            guard let stats = statsTimer, link.changed(lost: step == .lost) else { return }
            // A move still waiting for the channel would arrive long after it was made.
            if link.lost { pointerMove = LatestPointerMove() }
            // Said now rather than with the next second.
            stats.fire()
        case .retryRelay:
            escalateToRelayIfNeeded()
        case .fail(let network):
            failConnection(statsTimer == nil ? "中继连接失败，请检查网络后重试" : "连接已中断，请重新连接", network: network)
        }
    }

    private func escalateToRelayIfNeeded() {
        guard var controller = iceController else { return }
        guard controller.current.policy == .all else {
            failConnection("中继连接失败，请检查网络后重试", network: true)
            return
        }
        guard socketTask != nil else {
            failConnection("信令连接失败，请检查服务设置和网络", network: true)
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
            Task { @MainActor [weak self] in await self?.pollStats() }
        }
        // The first report, with the route ICE has selected, is not a second late.
        statsTimer?.fire()
    }

    /// The route ICE has selected, and the numbers of the video, as the status reports them.
    private func pollStats() async {
        guard let pc = peerConnection else { return }
        let statistics = await pc.statistics()
        guard peerConnection === pc else { return }
        let entries = statistics.statistics.map { IOSStatEntry(id: $0.key, type: $0.value.type, values: $0.value.values) }
        let path = IOSPathStats.read(entries)
        var fps = 0
        var bytesRecv: UInt64 = 0
        var tsUs: Double = 0
        for (_, stats) in statistics.statistics where stats.type == "inbound-rtp" && (stats.values["kind"] as? String) == "video" {
            if let f = stats.values["framesPerSecond"] as? Double {
                fps = max(fps, Int(f.rounded()))
            }
            if let b = stats.values["bytesReceived"] as? NSNumber {
                bytesRecv += b.uint64Value
                tsUs = max(tsUs, stats.timestamp_us)
            }
        }
        var kbps = 0
        if previousStatsTimestampUs > 0 && tsUs > previousStatsTimestampUs && bytesRecv >= previousVideoBytes {
            let dt = (tsUs - previousStatsTimestampUs) / 1_000_000.0
            let db = bytesRecv - previousVideoBytes
            kbps = Int(((Double(db) * 8.0) / dt / 1000.0).rounded())
        }
        previousVideoBytes = bytesRecv
        previousStatsTimestampUs = tsUs
        let relayed = path?.relayed ?? (iceController?.current.policy == .relay)
        report(link.phase, relayed: relayed, rttMs: path?.rttMs ?? 0, fps: fps, kbps: kbps)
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
        if let nodesInUse { nodesCache[nodesInUse] = nil }
        disconnect()
        report("failed", reason: reason, network: network, stream: stream)
    }

    /// Receives on a signaling socket for as long as it is the session's or the idle one. A failure of the idle one is no
    /// news; a failure of the session's before the answer ends the connect, and later the session goes on without it.
    private func receiveSignalLoop(_ socket: URLSessionWebSocketTask) {
        socket.receive { [weak self] result in
            Task { @MainActor [weak self] in
                guard let self else { return }
                let isSession = self.socketTask === socket
                guard isSession || self.idleSocket?.task === socket else { return }
                switch result {
                case .success(.string(let text)):
                    if isSession, let json = try? JSONSerialization.jsonObject(with: Data(text.utf8)) as? [String: Any] {
                        self.handleInboundSignal(json)
                    }
                case .success:
                    break
                case .failure:
                    if !isSession {
                        self.idleSocket = nil
                        return
                    }
                    // When the request for the connection nodes fails as well, it says why more exactly.
                    await self.iceFetch?.value
                    guard self.socketTask === socket else { return }
                    guard self.peerConnection?.remoteDescription == nil else {
                        self.socketTask = nil
                        return
                    }
                    if let startOver = self.startOver { return startOver() }
                    self.failConnection("信令连接失败，请检查服务设置和网络", network: true)
                    return
                }
                self.receiveSignalLoop(socket)
            }
        }
    }

    private func handleInboundSignal(_ json: [String: Any]) {
        guard let type = json["type"] as? String,
              IOSSignalAddress.isForSession(json, hostId: activeHostId, deviceId: activeDeviceId) else { return }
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
            startOver = nil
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
                    guard self.sessionGen == generation else { return }
                    self.offerProven = true
                    self.sendOfferIfReady()
                } catch {
                    guard self.sessionGen == generation else { return }
                    // A prompt the system took down, as when the screen locks, was not refused: a later try may
                    // go through.
                    let interrupted = if case DeviceKeyStoreError.authenticationInterrupted = error { true } else { false }
                    self.failConnection(error.localizedDescription, network: interrupted)
                }
            }
        } else if type == "answer", let sdp = json["sdp"] as? String, let pc = peerConnection {
            let remote = RTCSessionDescription(type: .answer, sdp: sdp)
            pc.setRemoteDescription(remote) { error in
                Task { @MainActor [weak self] in self?.remoteAnswerApplied(error, on: pc) }
            }
        } else if type == "ice_candidate",
                  let candidate = json["candidate"] as? String {
            let sdpMid = json["sdp_mid"] as? String ?? ""
            let mLineIndex = (json["sdp_mline_index"] as? NSNumber)?.int32Value ?? 0
            let remote = RTCIceCandidate(sdp: candidate, sdpMLineIndex: mLineIndex, sdpMid: sdpMid)
            for ready in remoteCandidates.submit(remote) { peerConnection?.add(ready) { _ in } }
        } else if type == "takeover_notice" {
            let stream = activeStreamId
            disconnect()
            report("ended", reason: IOSSessionEnd.takenOver, stream: stream)
        } else if type == "error" {
            if IOSSignalRefusal.deniesPass(code: json["code"] as? String), let startOver { return startOver() }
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
            self.iceStepped(IOSIceStep.after(IOSIceState(newState), sessionOpen: self.statsTimer != nil,
                                             policy: self.iceController?.current.policy ?? .all))
        }
    }
    nonisolated public func peerConnection(_ peerConnection: RTCPeerConnection, didChange newState: RTCIceGatheringState) {}
    nonisolated public func peerConnection(_ peerConnection: RTCPeerConnection, didGenerate candidate: RTCIceCandidate) {
        Task { @MainActor [weak self] in
            guard let self, self.peerConnection === peerConnection else { return }
            for ready in self.localCandidates.submit(candidate) { self.sendCandidate(ready) }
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
                self.iceTimer?.invalidate()
                self.iceTimer = nil
                self.startStatsPolling()
                self.askScreen()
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
        if dataChannel.label == "screen" {
            screenInbox.receive(buffer.data)
            return
        }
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
            if json["type"] as? String == "screen_codec" {
                self.screenAnswered((json["version"] as? NSNumber)?.intValue ?? 0)
                return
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

extension IOSIceState {
    init(_ state: RTCIceConnectionState) {
        switch state {
        case .connected, .completed: self = .connected
        case .disconnected: self = .disconnected
        case .failed: self = .failed
        default: self = .other
        }
    }
}
