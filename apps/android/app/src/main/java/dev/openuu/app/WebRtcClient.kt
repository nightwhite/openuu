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
import kotlin.math.roundToInt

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
    private var iceController: AndroidIcePolicyController? = null
    private var fetchedIce: FetchedIceConfig? = null
    private var authRef: KeystoreBiometricAuth? = null
    private var sessionTarget: AndroidSessionTarget? = null
    private val activeHostId: String get() = sessionTarget?.hostId.orEmpty()
    private var activeDeviceId = ""
    private val activeStreamId: String get() = sessionTarget?.streamId.orEmpty()
    private val activeViewportJson: String get() = sessionTarget?.viewportJson ?: "{}"
    private var activePinnedHostPubkey = ByteArray(0)
    private var probeTimeoutRunnable: Runnable? = null
    private var statsRunnable: Runnable? = null
    private var prevVideoBytes = 0L
    private var prevStatsTimestampUs = 0.0
    private var sessionGen = 0L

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
            onStatusJson(
                mapOf(
                    "phase" to "failed",
                    "path" to "direct",
                    "rttMs" to 0,
                    "fps" to 0,
                    "bitrateKbps" to 0,
                    "reason" to "信令地址无效",
                )
            )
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
            sessionTarget = null
            onStatusJson(
                mapOf(
                    "phase" to "failed",
                    "path" to "direct",
                    "rttMs" to 0,
                    "fps" to 0,
                    "bitrateKbps" to 0,
                    "reason" to "未找到已信任的 Mac 公钥，请先完成配对",
                )
            )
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
                    onStatusJson(
                        mapOf(
                            "phase" to "failed",
                            "path" to "direct",
                            "rttMs" to 0,
                            "fps" to 0,
                            "bitrateKbps" to 0,
                            "reason" to "获取连接节点失败：${err.message}",
                        )
                    )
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
                            if (gen != sessionGen) return@post
                            onStatusJson(
                                mapOf(
                                    "phase" to "failed",
                                    "path" to "direct",
                                    "rttMs" to 0,
                                    "fps" to 0,
                                    "bitrateKbps" to 0,
                                    "reason" to (t.message ?: "信令连接失败"),
                                )
                            )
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
        probeTimeoutRunnable?.let { mainHandler.removeCallbacks(it) }
        probeTimeoutRunnable = null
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

    private fun startPeerConnection(gen: Long, config: AndroidIceConfig) {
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

        val pc = factory.createPeerConnection(rtcConfig, object : PeerConnection.Observer {
            override fun onSignalingChange(state: PeerConnection.SignalingState) {}
            override fun onIceConnectionChange(state: PeerConnection.IceConnectionState) {
                mainHandler.post {
                    if (gen != sessionGen) return@post
                    when (state) {
                        // The direct path works. The control channel may open later than the deadline.
                        PeerConnection.IceConnectionState.CONNECTED,
                        PeerConnection.IceConnectionState.COMPLETED -> {
                            probeTimeoutRunnable?.let { mainHandler.removeCallbacks(it) }
                            probeTimeoutRunnable = null
                        }
                        PeerConnection.IceConnectionState.FAILED -> escalateToRelayIfNeeded(gen)
                        else -> {}
                    }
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
        }) ?: return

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

        if (config.policy == AndroidIcePolicy.ALL) {
            val timeout = Runnable { escalateToRelayIfNeeded(gen) }
            probeTimeoutRunnable = timeout
            mainHandler.postDelayed(timeout, 9_000L)
        }

        val offerConstraints = MediaConstraints().apply {
            mandatory.add(MediaConstraints.KeyValuePair("OfferToReceiveVideo", "true"))
            mandatory.add(MediaConstraints.KeyValuePair("OfferToReceiveAudio", "true"))
        }
        pc.createOffer(object : SdpObserver {
            override fun onCreateSuccess(sdp: SessionDescription) {
                pc.setLocalDescription(object : SdpObserver {
                    override fun onCreateSuccess(p0: SessionDescription?) {}
                    override fun onSetSuccess() {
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

    private fun escalateToRelayIfNeeded(gen: Long) {
        if (gen != sessionGen) return
        val controller = iceController ?: return
        if (controller.current.policy != AndroidIcePolicy.ALL) return
        val next = runCatching { controller.escalateToRelayAfterDirectFailure() }.getOrElse {
            onStatusJson(
                mapOf(
                    "phase" to "failed",
                    "path" to "direct",
                    "rttMs" to 0,
                    "fps" to 0,
                    "bitrateKbps" to 0,
                    "reason" to "未配置中继服务器，且当前网络无法直连",
                )
            )
            return
        }
        statsRunnable?.let { mainHandler.removeCallbacks(it) }
        statsRunnable = null
        peerConnection?.close()
        startPeerConnection(gen, next)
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
                                "path" to if (relayed) "relay" else "direct",
                                "rttMs" to rttMs,
                                "fps" to fps,
                                "bitrateKbps" to kbps,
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
                if (channel.label() == "control" && channel.state() == DataChannel.State.OPEN) {
                    mainHandler.post {
                        if (gen == sessionGen && controlChannel === channel) {
                            sendHandshakeOverControlChannel()
                            reportConnected(gen)
                        }
                    }
                }
            }
            override fun onMessage(buffer: DataChannel.Buffer) {
                if (buffer.binary) return
                val data = ByteArray(buffer.data.remaining())
                buffer.data.get(data)
                val obj = runCatching { JSONObject(String(data, StandardCharsets.UTF_8)) }.getOrNull() ?: return
                val map = jsonObjectToMap(obj)
                mainHandler.post {
                    if (gen == sessionGen && controlChannel === channel) onControlJson(map)
                }
            }
        })
    }

    /** "connected" means the control channel is open: the UI sends its choices right then. */
    private fun reportConnected(gen: Long) {
        probeTimeoutRunnable?.let { mainHandler.removeCallbacks(it) }
        probeTimeoutRunnable = null
        startStatsPolling(gen)
        val path = if (iceController?.current?.policy == AndroidIcePolicy.RELAY) "relay" else "direct"
        onStatusJson(mapOf("phase" to "connected", "path" to path, "rttMs" to 0, "fps" to 0, "bitrateKbps" to 0))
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

    private fun handleInboundSignal(gen: Long, json: JSONObject) {
        when (json.optString("type")) {
            "connect_challenge" -> {
                val nonceB64 = json.optString("nonce_b64")
                val hostPkB64 = json.optString("host_pubkey_b64")
                val hostSigB64 = json.optString("host_sig_b64")
                val nonce = runCatching { Base64.decode(nonceB64, Base64.DEFAULT) }.getOrNull()
                val presentedPk = runCatching { Base64.decode(hostPkB64, Base64.DEFAULT) }.getOrNull()
                val hostSig = runCatching { Base64.decode(hostSigB64, Base64.DEFAULT) }.getOrNull()
                if (nonce == null || presentedPk == null || hostSig == null) {
                    onStatusJson(
                        mapOf(
                            "phase" to "failed",
                            "path" to "direct",
                            "rttMs" to 0,
                            "fps" to 0,
                            "bitrateKbps" to 0,
                            "reason" to "被控端握手质询格式无效",
                        )
                    )
                    return
                }
                if (!AndroidAuthCore.verifyHostHandshake(activePinnedHostPubkey, presentedPk, nonce, activeDeviceId, hostSig)) {
                    onStatusJson(
                        mapOf(
                            "phase" to "failed",
                            "path" to "direct",
                            "rttMs" to 0,
                            "fps" to 0,
                            "bitrateKbps" to 0,
                            "reason" to "被控端 Mac 身份公钥校验不匹配",
                        )
                    )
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
                    onError = { err ->
                        if (gen != sessionGen) return@signChallenge
                        onStatusJson(
                            mapOf(
                                "phase" to "failed",
                                "path" to "direct",
                                "rttMs" to 0,
                                "fps" to 0,
                                "bitrateKbps" to 0,
                                "reason" to err,
                            )
                        )
                    }
                )
            }
            "answer" -> {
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
            "takeover_notice" -> {
                disconnect()
                onStatusJson(
                    mapOf(
                        "phase" to "ended",
                        "path" to "direct",
                        "rttMs" to 0,
                        "fps" to 0,
                        "bitrateKbps" to 0,
                        "reason" to "另一台已配对设备接管了会话",
                    )
                )
            }
            "error" -> {
                // The host turns down a reconnect the app made by itself: it reads as the session end it stands for.
                val ended = when (json.optString("code")) {
                    "session_taken_over" -> "另一台已配对设备接管了会话"
                    "sharing_stopped" -> "对方停止了屏幕共享"
                    else -> null
                }
                // Nothing of the attempt goes on, or its deadline would later put another reason over this one.
                if (ended != null) disconnect()
                val reason = ended ?: json.optString("message").ifEmpty { "连接被拒绝" }
                onStatusJson(
                    mapOf(
                        "phase" to "failed",
                        "path" to "direct",
                        "rttMs" to 0,
                        "fps" to 0,
                        "bitrateKbps" to 0,
                        "reason" to reason,
                    )
                )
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
