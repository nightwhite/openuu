package dev.openuu.app

import android.content.Context
import android.os.Handler
import android.os.Looper
import android.util.Base64
import okhttp3.OkHttpClient
import okhttp3.Request
import okhttp3.Response
import okhttp3.WebSocket
import okhttp3.WebSocketListener
import org.json.JSONArray
import org.json.JSONObject
import org.webrtc.DataChannel
import org.webrtc.DefaultVideoDecoderFactory
import org.webrtc.DefaultVideoEncoderFactory
import org.webrtc.IceCandidate
import org.webrtc.MediaConstraints
import org.webrtc.MediaStream
import org.webrtc.MediaStreamTrack
import org.webrtc.PeerConnection
import org.webrtc.PeerConnectionFactory
import org.webrtc.RtpReceiver
import org.webrtc.RtpTransceiver
import org.webrtc.SdpObserver
import org.webrtc.SessionDescription
import java.nio.ByteBuffer
import java.nio.charset.StandardCharsets
import java.util.concurrent.CompletableFuture
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import kotlin.math.roundToInt

private const val TAKEN_OVER = "另一台已配对设备接管了会话"
private const val CAPTURE_STOPPED = "对方停止了屏幕共享"

data class FetchedTurnEntry(
    val urls: List<String>,
    val username: String,
    val credential: String,
)

data class FetchedIceConfig(
    val stunUrls: List<String>,
    val turnEntries: List<FetchedTurnEntry>,
)

private class UnauthorizedIceConfigException : IllegalStateException("登录会话已过期")

class WebRtcClient(
    private val appContext: Context,
    private val onStatusJson: (Map<String, Any>) -> Unit,
    private val onControlJson: (Map<String, Any>) -> Unit,
) {
    private val mainHandler = Handler(Looper.getMainLooper())
    private val httpClient = OkHttpClient.Builder()
        .connectTimeout(10, TimeUnit.SECONDS)
        .readTimeout(15, TimeUnit.SECONDS)
        .build()
    private val ioExecutor = Executors.newCachedThreadPool()

    private val factory: PeerConnectionFactory by lazy {
        PeerConnectionFactory.initialize(
            PeerConnectionFactory.InitializationOptions.builder(appContext).createInitializationOptions()
        )
        val egl = OpenuuVideoRegistry.eglBase.eglBaseContext
        PeerConnectionFactory.builder()
            .setVideoEncoderFactory(DefaultVideoEncoderFactory(egl, true, true))
            .setVideoDecoderFactory(DefaultVideoDecoderFactory(egl))
            .createPeerConnectionFactory()
    }

    private var peerConnection: PeerConnection? = null
    private var controlChannel: DataChannel? = null
    private var pointerChannel: DataChannel? = null
    private var webSocket: WebSocket? = null
    internal var iceController: AndroidIcePolicyController? = null
    private var fetchedIce: FetchedIceConfig? = null
    private var authRef: KeystoreBiometricAuth? = null
    private var sessionTarget: AndroidSessionTarget? = null
    private val activeHostId: String get() = sessionTarget?.hostId.orEmpty()
    private var activeDeviceId = ""
    private val activeStreamId: String get() = sessionTarget?.streamId.orEmpty()
    private val activeViewportJson: String get() = sessionTarget?.viewportJson ?: "{}"
    private var activePinnedHostPubkey = ByteArray(0)
    private var deadline: Runnable? = null
    private var statsRunnable: Runnable? = null
    private var prevVideoBytes = 0L
    private var prevStatsTimestampUs = 0.0
    private var sessionGen = 0L
    /** What hostd says of the route, once it has. It sees both ends of the path, this side only its own. */
    private var hostRelayed: Boolean? = null
    /** hostd has answered the handshake with its windows. */
    private var handshakeAccepted = false
    /** The Mac's lock screen is in the picture and takes input, so the session is still usable. */
    private var lockScreen = false
    /** Offers hostd has yet to answer. It answers them in the order they were sent. */
    private var unansweredOffers = AtomicInteger()

    /** Tests put a connection of their own here: the real one needs WebRTC's native library. */
    internal var createPeerConnection: (PeerConnection.RTCConfiguration, PeerConnection.Observer) -> PeerConnection? =
        { config, observer -> factory.createPeerConnection(config, observer) }

    fun fetchOnlineHosts(signalUrl: String): List<Map<String, Any>> {
        val url = AndroidAuthCore.signalHttpUrl(signalUrl, "/v1/hosts")
        val req = Request.Builder().url(url).get().build()
        httpClient.newCall(req).execute().use { resp ->
            if (!resp.isSuccessful) {
                throw IllegalStateException("查询在线主机失败（HTTP ${resp.code}）")
            }
            val body = resp.body?.string() ?: "[]"
            val arr = JSONArray(body)
            val list = ArrayList<Map<String, Any>>(arr.length())
            for (i in 0 until arr.length()) {
                val obj = arr.optJSONObject(i) ?: continue
                list.add(jsonObjectToMap(obj))
            }
            return list
        }
    }

    fun fetchIceConfig(
        signalUrl: String,
        hostId: String,
        deviceId: String,
        sessionToken: String? = null,
    ): FetchedIceConfig {
        val url = AndroidAuthCore.signalHttpUrl(
            signalUrl,
            "/v1/ice-config",
            linkedMapOf("user" to deviceId, "host_id" to hostId),
        )
        val reqBuilder = Request.Builder().url(url).get()
        if (!sessionToken.isNullOrEmpty()) {
            reqBuilder.header("Authorization", "Bearer $sessionToken")
        }
        val req = reqBuilder.build()
        httpClient.newCall(req).execute().use { resp ->
            if (resp.code == 401) {
                throw UnauthorizedIceConfigException()
            }
            if (!resp.isSuccessful) {
                throw IllegalStateException("目标 Mac 当前未在线或拒绝连接（HTTP ${resp.code}）")
            }
            val body = resp.body?.string() ?: "{}"
            val json = JSONObject(body)
            val stunArr = json.optJSONArray("stun") ?: JSONArray()
            val stun = ArrayList<String>(stunArr.length())
            for (i in 0 until stunArr.length()) {
                val s = stunArr.optString(i)
                if (s.isNotEmpty()) stun.add(s)
            }
            val turnArr = json.optJSONArray("turn") ?: JSONArray()
            val turns = ArrayList<FetchedTurnEntry>(turnArr.length())
            for (i in 0 until turnArr.length()) {
                val obj = turnArr.optJSONObject(i) ?: continue
                val urlsArr = obj.optJSONArray("urls") ?: continue
                val urls = ArrayList<String>(urlsArr.length())
                for (j in 0 until urlsArr.length()) {
                    val u = urlsArr.optString(j)
                    if (u.isNotEmpty()) urls.add(u)
                }
                val user = obj.optString("username")
                val cred = obj.optString("credential")
                if (urls.isNotEmpty() && user.isNotEmpty() && cred.isNotEmpty()) {
                    turns.add(FetchedTurnEntry(urls, user, cred))
                }
            }
            return FetchedIceConfig(stun, turns)
        }
    }

    fun pair(
        signalUrl: String,
        hostId: String,
        deviceId: String,
        deviceName: String,
        devicePubkeySpkiB64: String,
        code6Digit: String,
    ): Map<String, Any> {
        val future = CompletableFuture<Map<String, Any>>()
        val wsUrl = AndroidAuthCore.normalizeWsUrl(signalUrl)
        val req = Request.Builder().url(wsUrl).build()
        val ws = httpClient.newWebSocket(req, object : WebSocketListener() {
            override fun onOpen(webSocket: WebSocket, response: Response) {
                val payload = JSONObject()
                    .put("type", "pair_request")
                    .put("host_id", hostId)
                    .put("device_id", deviceId)
                    .put("device_name", deviceName)
                    .put("platform", "android")
                    .put("device_pubkey_b64", devicePubkeySpkiB64)
                    .put("code_6digit", code6Digit)
                webSocket.send(payload.toString())
            }

            override fun onMessage(webSocket: WebSocket, text: String) {
                val json = runCatching { JSONObject(text) }.getOrNull() ?: return
                when (json.optString("type")) {
                    "pair_approve" -> {
                        val approved = json.optBoolean("approved", false)
                        if (!approved) {
                            val reason = json.optString("reason").ifEmpty { "配对码无效或被拒绝" }
                            future.completeExceptionally(IllegalStateException(reason))
                            webSocket.close(1000, "rejected")
                            return
                        }
                        val hostPkB64 = json.optString("host_pubkey_b64")
                        val pkBytes = runCatching { Base64.decode(hostPkB64, Base64.DEFAULT) }.getOrNull()
                        if (pkBytes == null || pkBytes.size != 32) {
                            future.completeExceptionally(IllegalStateException("主机公钥格式无效"))
                            webSocket.close(1000, "invalid_key")
                            return
                        }
                        val fp = AndroidAuthCore.fingerprint(pkBytes)
                        future.complete(
                            mapOf(
                                "hostId" to json.optString("host_id").ifEmpty { hostId },
                                "hostName" to hostId,
                                "hostPubkeyB64" to hostPkB64,
                                "fingerprint" to fp,
                                "signalUrl" to wsUrl,
                            )
                        )
                        webSocket.close(1000, "paired")
                    }
                    "error" -> {
                        val reason = json.optString("message").ifEmpty { "配对请求失败" }
                        future.completeExceptionally(IllegalStateException(reason))
                        webSocket.close(1000, "error")
                    }
                }
            }

            override fun onFailure(webSocket: WebSocket, t: Throwable, response: Response?) {
                future.completeExceptionally(IllegalStateException(t.message ?: "配对连接失败"))
            }
        })
        return try {
            future.get(15, TimeUnit.SECONDS)
        } finally {
            ws.cancel()
        }
    }

    fun connect(
        signalUrl: String,
        hostId: String,
        deviceId: String,
        hostPubkeyB64: String,
        streamId: String,
        viewportJson: String,
        auth: KeystoreBiometricAuth,
        resume: Boolean = false,
        sessionToken: String? = null,
        deviceCertJson: String? = null,
        knownRevocationSeq: Long? = null,
        refreshSessionToken: (() -> String)? = null,
    ) {
        disconnect()
        val wsUrl = runCatching { AndroidAuthCore.normalizeWsUrl(signalUrl) }.getOrElse {
            failConnection("信令地址无效")
            return
        }
        val gen = ++sessionGen
        sessionTarget = AndroidSessionTarget(hostId, streamId, viewportJson)
        activeDeviceId = deviceId
        authRef = auth
        prevVideoBytes = 0L
        prevStatsTimestampUs = 0.0
        activePinnedHostPubkey = runCatching { Base64.decode(hostPubkeyB64, Base64.DEFAULT) }.getOrDefault(ByteArray(0))
        val isAccountMode = !deviceCertJson.isNullOrBlank()

        if (activePinnedHostPubkey.size != 32) {
            failConnection("未找到已信任的 Mac 公钥，请先完成配对")
            return
        }

        onStatusJson(
            mapOf(
                "phase" to "probing_direct",
                "path" to "direct",
                "rttMs" to 0,
                "fps" to 0,
                "bitrateKbps" to 0,
            )
        )

        ioExecutor.execute {
            var activeToken = if (isAccountMode) sessionToken else null
            val ice = runCatching {
                try {
                    fetchIceConfig(wsUrl, hostId, deviceId, activeToken)
                } catch (err: UnauthorizedIceConfigException) {
                    if (isAccountMode && refreshSessionToken != null) {
                        val refreshed = refreshSessionToken.invoke()
                        activeToken = refreshed
                        fetchIceConfig(wsUrl, hostId, deviceId, refreshed)
                    } else {
                        throw err
                    }
                }
            }.getOrElse { err ->
                mainHandler.post {
                    if (gen != sessionGen) return@post
                    failConnection("获取连接节点失败：${err.message}")
                }
                return@execute
            }

            mainHandler.post {
                if (gen != sessionGen) return@post
                fetchedIce = ice
                iceController = AndroidIcePolicyController(
                    stunUrls = ice.stunUrls,
                    turnUrls = ice.turnEntries.flatMap { it.urls },
                )

                val req = Request.Builder().url(wsUrl).header("x-openuu-windows-platform", "1").build()
                webSocket = httpClient.newWebSocket(req, object : WebSocketListener() {
                    override fun onOpen(webSocket: WebSocket, response: Response) {
                        if (isAccountMode && !activeToken.isNullOrEmpty()) {
                            webSocket.send(
                                JSONObject()
                                    .put("type", "auth_session")
                                    .put("session_token", activeToken)
                                    .put("device_id", activeDeviceId)
                                    .put("actor", "controller")
                                    .put("last_revocation_seq", knownRevocationSeq ?: 0L)
                                    .toString()
                            )
                        }
                        val hello = JSONObject()
                            .put("type", "connect_hello")
                            .put("host_id", activeHostId)
                            .put("device_id", activeDeviceId)
                        if (!deviceCertJson.isNullOrEmpty()) {
                            hello.put("device_cert_json", deviceCertJson)
                        }
                        if (knownRevocationSeq != null) {
                            hello.put("known_revocation_seq", knownRevocationSeq)
                        }
                        if (resume) hello.put("resume", true)
                        webSocket.send(hello.toString())
                    }

                    override fun onMessage(webSocket: WebSocket, text: String) {
                        val json = runCatching { JSONObject(text) }.getOrNull() ?: return
                        mainHandler.post {
                            if (gen != sessionGen) return@post
                            handleInboundSignal(gen, json)
                        }
                    }

                    override fun onFailure(webSocket: WebSocket, t: Throwable, response: Response?) {
                        mainHandler.post {
                            if (gen == sessionGen) onSignalingLost(t.message ?: "信令连接失败")
                        }
                    }
                })
            }
        }
    }

    fun updateViewport(hostId: String, streamId: String, viewportJson: String): Boolean {
        if (runCatching { JSONObject(viewportJson) }.getOrNull() == null) return false
        if (sessionTarget?.updateViewport(hostId, streamId, viewportJson) != true) return false
        sendHandshakeOverControlChannel()
        return true
    }

    fun disconnect() {
        sessionGen++
        cancelDeadline()
        hostRelayed = null
        handshakeAccepted = false
        lockScreen = false
        unansweredOffers = AtomicInteger()
        statsRunnable?.let { mainHandler.removeCallbacks(it) }
        statsRunnable = null
        if (activeStreamId.isNotEmpty()) {
            OpenuuVideoRegistry.detach(activeStreamId)
        }
        sessionTarget = null
        controlChannel?.close()
        pointerChannel?.close()
        controlChannel = null
        pointerChannel = null
        peerConnection?.close()
        peerConnection = null
        webSocket?.close(1000, "closed")
        webSocket = null
        fetchedIce = null
        iceController = null
    }

    fun sendControl(payload: Map<String, Any?>): Boolean {
        val dc = controlChannel ?: return false
        if (dc.state() != DataChannel.State.OPEN) return false
        val bytes = runCatching { JSONObject(payload).toString().toByteArray(StandardCharsets.UTF_8) }
            .getOrNull() ?: return false
        return dc.send(DataChannel.Buffer(ByteBuffer.wrap(bytes), false))
    }

    fun sendTextCommit(text: String) {
        val dc = controlChannel ?: return
        if (dc.state() != DataChannel.State.OPEN) return
        val bytes = AndroidTextCommitCodec.encodePayload(text)
        dc.send(DataChannel.Buffer(ByteBuffer.wrap(bytes), false))
    }

    fun sendPointer(payload: Map<String, Any?>) {
        val dc = pointerChannel ?: return
        if (dc.state() != DataChannel.State.OPEN) return
        val bytes = JSONObject(payload).toString().toByteArray(StandardCharsets.UTF_8)
        dc.send(DataChannel.Buffer(ByteBuffer.wrap(bytes), false))
    }

    internal fun startPeerConnection(gen: Long, config: AndroidIceConfig) {
        val servers = ArrayList<PeerConnection.IceServer>()
        val ice = fetchedIce
        if (ice != null) {
            if (config.policy == AndroidIcePolicy.ALL && ice.stunUrls.isNotEmpty()) {
                servers.add(PeerConnection.IceServer.builder(ice.stunUrls).createIceServer())
            }
            for (turn in ice.turnEntries) {
                servers.add(
                    PeerConnection.IceServer.builder(turn.urls)
                        .setUsername(turn.username)
                        .setPassword(turn.credential)
                        .createIceServer()
                )
            }
        }
        val rtcConfig = PeerConnection.RTCConfiguration(servers).apply {
            sdpSemantics = PeerConnection.SdpSemantics.UNIFIED_PLAN
            iceTransportsType = if (config.policy == AndroidIcePolicy.ALL) {
                PeerConnection.IceTransportsType.ALL
            } else {
                PeerConnection.IceTransportsType.RELAY
            }
        }

        val offers = unansweredOffers
        var attempt: PeerConnection? = null
        val pc = createPeerConnection(rtcConfig, object : PeerConnection.Observer {
            override fun onSignalingChange(state: PeerConnection.SignalingState) {}
            override fun onIceConnectionChange(state: PeerConnection.IceConnectionState) {
                mainHandler.post {
                    // A state of the direct attempt may still be on its way after the relay has taken over.
                    if (gen != sessionGen || peerConnection !== attempt) return@post
                    onIceState(gen, state)
                }
            }
            override fun onIceConnectionReceivingChange(receiving: Boolean) {}
            override fun onIceGatheringChange(state: PeerConnection.IceGatheringState) {}
            override fun onIceCandidate(candidate: IceCandidate) {
                sendSignal(
                    JSONObject()
                        .put("type", "ice_candidate")
                        .put("host_id", activeHostId)
                        .put("device_id", activeDeviceId)
                        .put("candidate", candidate.sdp)
                        .put("sdp_mid", candidate.sdpMid ?: "")
                        .put("sdp_mline_index", candidate.sdpMLineIndex)
                )
            }
            override fun onIceCandidatesRemoved(candidates: Array<out IceCandidate>) {}
            override fun onAddStream(stream: MediaStream) {
                val track = stream.videoTracks.firstOrNull() ?: return
                if (activeStreamId.isNotEmpty()) {
                    mainHandler.post {
                        if (gen == sessionGen) OpenuuVideoRegistry.attachTrack(activeStreamId, track)
                    }
                }
            }
            override fun onRemoveStream(stream: MediaStream) {}
            override fun onAddTrack(receiver: RtpReceiver, mediaStreams: Array<out MediaStream>) {
                val track = receiver.track() as? org.webrtc.VideoTrack ?: return
                if (activeStreamId.isNotEmpty()) {
                    mainHandler.post {
                        if (gen == sessionGen) OpenuuVideoRegistry.attachTrack(activeStreamId, track)
                    }
                }
            }
            override fun onTrack(transceiver: RtpTransceiver) {}
            override fun onDataChannel(channel: DataChannel) {
                registerInboundChannel(gen, channel)
            }
            override fun onRenegotiationNeeded() {}
        }) ?: return failConnection("无法建立远程连接，请重试")

        attempt = pc
        peerConnection = pc

        val recvInit = RtpTransceiver.RtpTransceiverInit(RtpTransceiver.RtpTransceiverDirection.RECV_ONLY)
        pc.addTransceiver(MediaStreamTrack.MediaType.MEDIA_TYPE_VIDEO, recvInit)
        pc.addTransceiver(MediaStreamTrack.MediaType.MEDIA_TYPE_AUDIO, recvInit)

        controlChannel = pc.createDataChannel("control", DataChannel.Init().apply { ordered = true }).also {
            registerInboundChannel(gen, it)
        }
        pointerChannel = pc.createDataChannel("pointer", DataChannel.Init().apply {
            ordered = false
            maxRetransmits = 0
        }).also {
            registerInboundChannel(gen, it)
        }

        armProbeTimeout(gen, config.policy)

        val offerConstraints = MediaConstraints().apply {
            mandatory.add(MediaConstraints.KeyValuePair("OfferToReceiveVideo", "true"))
            mandatory.add(MediaConstraints.KeyValuePair("OfferToReceiveAudio", "true"))
        }
        pc.createOffer(object : SdpObserver {
            override fun onCreateSuccess(sdp: SessionDescription) {
                pc.setLocalDescription(object : SdpObserver {
                    override fun onCreateSuccess(p0: SessionDescription?) {}
                    override fun onSetSuccess() {
                        offers.incrementAndGet()
                        sendSignal(
                            JSONObject()
                                .put("type", "offer")
                                .put("host_id", activeHostId)
                                .put("device_id", activeDeviceId)
                                .put("sdp", sdp.description)
                        )
                    }
                    override fun onCreateFailure(p0: String?) {}
                    override fun onSetFailure(p0: String?) {}
                }, sdp)
            }
            override fun onSetSuccess() {}
            override fun onCreateFailure(err: String?) {}
            override fun onSetFailure(err: String?) {}
        }, offerConstraints)
    }

    /** The direct attempt has 9 s to find a path before the relay is tried, the relay 15 s before giving up. */
    internal fun armProbeTimeout(gen: Long, policy: AndroidIcePolicy) {
        setDeadline(gen, if (policy == AndroidIcePolicy.ALL) 9_000L else 15_000L) { escalateToRelayIfNeeded(gen) }
    }

    /** One deadline runs at a time: what is left of the one before must not cut the next one short. */
    private fun setDeadline(gen: Long, millis: Long, onTimeout: () -> Unit) {
        cancelDeadline()
        deadline = Runnable { if (gen == sessionGen) onTimeout() }.also { mainHandler.postDelayed(it, millis) }
    }

    private fun cancelDeadline() {
        deadline?.let { mainHandler.removeCallbacks(it) }
        deadline = null
    }

    internal fun onIceState(gen: Long, state: PeerConnection.IceConnectionState) {
        when (state) {
            // The path works: the attempt's time no longer moves it to the relay. The control channel may open later
            // than that, but not for ever.
            PeerConnection.IceConnectionState.CONNECTED,
            PeerConnection.IceConnectionState.COMPLETED -> if (statsRunnable == null) {
                setDeadline(gen, 30_000L) { failConnection("控制通道未能打开，请重新连接") }
            }
            PeerConnection.IceConnectionState.FAILED -> escalateToRelayIfNeeded(gen)
            else -> {}
        }
    }

    internal fun escalateToRelayIfNeeded(gen: Long) {
        if (gen != sessionGen) return
        val controller = iceController ?: return
        // Statistics are polled once a session has connected. One that drops after that is over, as on iOS and the
        // Mac: the host takes a new offer only shortly after the sign-in.
        if (statsRunnable != null) return failConnection("连接已中断，请重新连接")
        if (controller.current.policy != AndroidIcePolicy.ALL) return failConnection("中继连接失败，请检查网络后重试")
        val next = runCatching { controller.escalateToRelayAfterDirectFailure() }
            .getOrElse { return failConnection("未配置中继服务器，且当前网络无法直连") }
        peerConnection?.close()
        startPeerConnection(gen, next)
        if (gen != sessionGen) return
        onStatusJson(
            mapOf(
                "phase" to "switching_relay",
                "path" to "relay",
                "rttMs" to 0,
                "fps" to 0,
                "bitrateKbps" to 0,
            )
        )
    }

    /** A connected session goes directly or through the relay, so it outlives the signaling server. */
    internal fun onSignalingLost(reason: String) {
        if (statsRunnable == null) failConnection(reason)
    }

    private fun failConnection(reason: String) {
        disconnect()
        onStatusJson(mapOf("phase" to "failed", "path" to "direct", "rttMs" to 0, "fps" to 0, "bitrateKbps" to 0, "reason" to reason))
    }

    private fun endSession(reason: String) {
        disconnect()
        onStatusJson(mapOf("phase" to "ended", "path" to "direct", "rttMs" to 0, "fps" to 0, "bitrateKbps" to 0, "reason" to reason))
    }

    private fun startStatsPolling(gen: Long) {
        statsRunnable?.let { mainHandler.removeCallbacks(it) }
        val task = object : Runnable {
            override fun run() {
                if (gen != sessionGen) return
                val pc = peerConnection ?: return
                pc.getStats { report ->
                    var relayed = iceController?.current?.policy == AndroidIcePolicy.RELAY
                    var rttMs = 0
                    var fps = 0
                    var bytesRecv = 0L
                    var tsUs = 0.0

                    val statsMap = report.statsMap
                    for (stats in statsMap.values) {
                        if (stats.type == "candidate-pair") {
                            val nominated = stats.members["nominated"] as? Boolean == true
                            val state = stats.members["state"] as? String
                            if (nominated || state == "succeeded") {
                                val rttSec = (stats.members["currentRoundTripTime"] as? Number)?.toDouble()
                                if (rttSec != null) {
                                    rttMs = (rttSec * 1000.0).roundToInt()
                                }
                                val localId = stats.members["localCandidateId"] as? String
                                val localStats = if (localId != null) statsMap[localId] else null
                                if (localStats?.members?.get("candidateType") as? String == "relay") {
                                    relayed = true
                                }
                            }
                        } else if (stats.type == "inbound-rtp" && stats.members["kind"] as? String == "video") {
                            val f = (stats.members["framesPerSecond"] as? Number)?.toDouble()
                            if (f != null) fps = f.roundToInt()
                            val b = (stats.members["bytesReceived"] as? Number)?.toLong()
                            if (b != null) {
                                bytesRecv = b
                                tsUs = stats.timestampUs
                            }
                        }
                    }

                    var kbps = 0
                    if (prevStatsTimestampUs > 0.0 && tsUs > prevStatsTimestampUs && bytesRecv >= prevVideoBytes) {
                        val dt = (tsUs - prevStatsTimestampUs) / 1_000_000.0
                        val db = bytesRecv - prevVideoBytes
                        kbps = ((db.toDouble() * 8.0) / dt / 1000.0).roundToInt()
                    }
                    prevVideoBytes = bytesRecv
                    prevStatsTimestampUs = tsUs

                    mainHandler.post {
                        if (gen != sessionGen || peerConnection !== pc) return@post
                        onStatusJson(
                            mapOf(
                                "phase" to "connected",
                                "path" to route(relayed),
                                "rttMs" to rttMs,
                                "fps" to fps,
                                "bitrateKbps" to kbps,
                                "lockScreen" to lockScreen,
                            )
                        )
                    }
                }
                mainHandler.postDelayed(this, 1_000L)
            }
        }
        statsRunnable = task
        mainHandler.postDelayed(task, 1_000L)
    }

    private fun registerInboundChannel(gen: Long, channel: DataChannel) {
        channel.registerObserver(object : DataChannel.Observer {
            override fun onBufferedAmountChange(previousAmount: Long) {}
            override fun onStateChange() {
                if (channel.label() != "control") return
                val state = channel.state()
                if (state == DataChannel.State.OPEN) {
                    mainHandler.post {
                        if (gen == sessionGen && controlChannel === channel) {
                            sendHandshakeOverControlChannel()
                            reportConnected(gen)
                        }
                    }
                } else if (state == DataChannel.State.CLOSED) {
                    // A host that ends the session closes this channel long before ICE notices. A takeover's notice comes
                    // through the signaling server, and only once the host has set up the other connection, which takes
                    // it up to 8 s: wait longer than that.
                    mainHandler.postDelayed({
                        if (gen == sessionGen && controlChannel === channel && statsRunnable != null) {
                            failConnection("控制通道已关闭，请重新连接")
                        }
                    }, 12_000L)
                }
            }
            override fun onMessage(buffer: DataChannel.Buffer) {
                val obj = controlMessageOf(buffer) ?: return
                val map = jsonObjectToMap(obj)
                mainHandler.post {
                    if (gen == sessionGen && controlChannel === channel) onHostMessage(map)
                }
            }
        })
    }

    /** "connected" means the control channel is open: the UI sends its choices right then. */
    internal fun reportConnected(gen: Long) {
        cancelDeadline()
        startStatsPolling(gen)
        val path = route(iceController?.current?.policy == AndroidIcePolicy.RELAY)
        onStatusJson(
            mapOf(
                "phase" to "connected",
                "path" to path,
                "rttMs" to 0,
                "fps" to 0,
                "bitrateKbps" to 0,
                "lockScreen" to lockScreen,
            )
        )
    }

    /** hostd's word on the route, or this side's own until it has said. */
    private fun route(relayedHere: Boolean) = if (hostRelayed ?: relayedHere) "relay" else "direct"

    private fun onHostMessage(message: Map<String, Any>) {
        val type = message["type"]
        // Only its view of the route is taken. The rest the UI hears from the statistics polled here: the round trip
        // hostd reports is always 0.
        if (type == "path_report") {
            hostRelayed = message["relayed"] as? Boolean
            return
        }
        // The Mac says why before it ends a session on purpose.
        if (type == "session_ended") {
            when (message["reason"]) {
                "taken_over" -> return endSession(TAKEN_OVER)
                "capture_stopped" -> return endSession(CAPTURE_STOPPED)
            }
        }
        if (type == "window_list") handshakeAccepted = true
        if (type == "session_locked") {
            val locked = message["locked"] == true
            val controllable = message["controllable"] == true
            // A refused handshake: hostd says nothing when that Mac is unlocked, so end here with the reason.
            // A lock screen that takes input is not a refusal: the person can sign in from here.
            if (locked && !controllable && !handshakeAccepted) {
                return failConnection("请先在远端 Mac 上解锁，再重新连接")
            }
            lockScreen = locked && controllable
        }
        onControlJson(message)
    }

    private fun sendHandshakeOverControlChannel() {
        val vpObj = runCatching { JSONObject(activeViewportJson) }.getOrNull() ?: return
        val dc = controlChannel ?: return
        if (dc.state() != DataChannel.State.OPEN) return
        val payload = JSONObject()
            .put("type", "handshake")
            .put("device_id", activeDeviceId)
            .put("platform", "android")
            .put("viewport", vpObj)
            .toString()
            .toByteArray(StandardCharsets.UTF_8)
        dc.send(DataChannel.Buffer(ByteBuffer.wrap(payload), false))
    }

    internal fun handleInboundSignal(gen: Long, json: JSONObject) {
        when (json.optString("type")) {
            "connect_challenge" -> {
                val nonceB64 = json.optString("nonce_b64")
                val hostPkB64 = json.optString("host_pubkey_b64")
                val hostSigB64 = json.optString("host_sig_b64")
                val nonce = runCatching { Base64.decode(nonceB64, Base64.DEFAULT) }.getOrNull()
                val presentedPk = runCatching { Base64.decode(hostPkB64, Base64.DEFAULT) }.getOrNull()
                val hostSig = runCatching { Base64.decode(hostSigB64, Base64.DEFAULT) }.getOrNull()
                if (nonce == null || presentedPk == null || hostSig == null) {
                    failConnection("被控端握手质询格式无效")
                    return
                }
                if (!AndroidAuthCore.verifyHostHandshake(activePinnedHostPubkey, presentedPk, nonce, activeDeviceId, hostSig)) {
                    failConnection("被控端 Mac 身份公钥校验不匹配")
                    return
                }
                val auth = authRef ?: return
                auth.signChallenge(
                    deviceId = activeDeviceId,
                    nonceBase64 = nonceB64,
                    reason = "验证本机身份以连接 Mac",
                    onSuccess = { signed ->
                        if (gen != sessionGen) return@signChallenge
                        sendSignal(
                            JSONObject()
                                .put("type", "connect_response")
                                .put("host_id", activeHostId)
                                .put("device_id", activeDeviceId)
                                .put("nonce_b64", nonceB64)
                                .put("device_sig_b64", signed.signatureB64)
                        )
                        val ctrl = iceController ?: return@signChallenge
                        startPeerConnection(gen, ctrl.current)
                    },
                    onError = { err -> if (gen == sessionGen) failConnection(err) }
                )
            }
            "answer" -> {
                // The direct attempt's answer may arrive after the relay has taken over: applied there, it breaks it.
                // One that finds no offer waiting is a cancelled session's.
                if (unansweredOffers.get() == 0 || unansweredOffers.decrementAndGet() > 0) return
                val sdp = json.optString("sdp")
                if (sdp.isNotEmpty()) {
                    peerConnection?.setRemoteDescription(
                        object : SdpObserver {
                            override fun onCreateSuccess(p0: SessionDescription?) {}
                            override fun onSetSuccess() {}
                            override fun onCreateFailure(p0: String?) {}
                            override fun onSetFailure(p0: String?) {}
                        },
                        SessionDescription(SessionDescription.Type.ANSWER, sdp)
                    )
                }
            }
            "ice_candidate" -> {
                val candidate = json.optString("candidate")
                val mid = json.optString("sdp_mid")
                val idx = json.optInt("sdp_mline_index", 0)
                if (candidate.isNotEmpty()) {
                    peerConnection?.addIceCandidate(IceCandidate(mid, idx, candidate))
                }
            }
            "takeover_notice" -> endSession(TAKEN_OVER)
            "error" -> {
                // The host turns down a reconnect the app made by itself: it reads as the session end it stands for.
                val ended = when (json.optString("code")) {
                    "session_taken_over" -> TAKEN_OVER
                    "sharing_stopped" -> CAPTURE_STOPPED
                    else -> null
                }
                val reason = ended ?: json.optString("message").ifEmpty { "连接被拒绝" }
                // A revocation or a refused reconnect ends a session in any state. Anything else said to a
                // connected one is about its signaling socket, which it no longer needs.
                if (ended != null || json.optString("code") == "device_revoked") failConnection(reason) else onSignalingLost(reason)
            }
        }
    }

    private fun sendSignal(obj: JSONObject) {
        webSocket?.send(obj.toString())
    }

    private fun jsonObjectToMap(obj: JSONObject): Map<String, Any> {
        val map = LinkedHashMap<String, Any>()
        val keys = obj.keys()
        while (keys.hasNext()) {
            val k = keys.next()
            val v = obj.get(k)
            map[k] = when (v) {
                is JSONObject -> jsonObjectToMap(v)
                is JSONArray -> jsonArrayToList(v)
                JSONObject.NULL -> ""
                else -> v
            }
        }
        return map
    }

    private fun jsonArrayToList(arr: JSONArray): List<Any> {
        val list = ArrayList<Any>(arr.length())
        for (i in 0 until arr.length()) {
            val v = arr.get(i)
            list.add(
                when (v) {
                    is JSONObject -> jsonObjectToMap(v)
                    is JSONArray -> jsonArrayToList(v)
                    JSONObject.NULL -> ""
                    else -> v
                }
            )
        }
        return list
    }
}
