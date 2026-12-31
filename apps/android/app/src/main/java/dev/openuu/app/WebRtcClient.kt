package dev.openuu.app

import android.content.Context
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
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

private const val TAKEN_OVER = "另一台已配对设备接管了会话"
private const val CAPTURE_STOPPED = "对方停止了屏幕共享"
private const val AUTH_TIMED_OUT = "连接认证超时，请检查网络和目标电脑状态"
private const val SETUP_FAILED = "无法建立远程连接，请重试"

/** An attempt has this long to connect, counted from its offer. After it, the relay is tried only when the attempt gathered no relay. */
private const val ATTEMPT_MILLIS = 15_000L

/** The Mac's challenge is waited for this long once the signaling socket has said hello. */
private const val CHALLENGE_WAIT_MILLIS = 15_000L

/** While a refresh asks the person for a fingerprint or PIN, the attempt waits this long for the answer. */
private const val REFRESH_WAIT_MILLIS = 120_000L

/** The refusals of the session token that a fresh one can get past: it is out of date, or there is none. */
private val TOKEN_REFUSALS = setOf("session_expired", "auth_required")

/** The service's word for a token it has forgotten, refused with the code "unauthorized". */
private const val FORGOTTEN_TOKEN = "invalid session token"

data class FetchedTurnEntry(
    val urls: List<String>,
    val username: String,
    val credential: String,
    val ttlSecs: Long,
)

data class FetchedIceConfig(
    val stunUrls: List<String>,
    val turnEntries: List<FetchedTurnEntry>,
)

internal class UnauthorizedIceConfigException : IllegalStateException("登录会话已过期")

/** The fresh session token of one connect() call. It may ask the person for a fingerprint, so it is fetched once, for every asker. */
private class TokenRefresh(private val started: () -> Unit, refresh: () -> String) {
    private val result by lazy(LazyThreadSafetyMode.SYNCHRONIZED) {
        started()
        runCatching { refresh() }
    }

    /** Waits for the token while it is still being fetched: call it on the I/O thread only. */
    fun get(): String = result.getOrThrow()
}

/** What a signaling socket says to the host when it opens: the connect hello, and the session's certificate. */
private class SignalSpec(
    val wsUrl: String,
    val hostId: String,
    val deviceId: String,
    val deviceCertJson: String?,
    val knownRevocationSeq: Long?,
    val resume: Boolean,
)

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
    private val iceCache = IceConfigCache(SystemClock::elapsedRealtimeNanos)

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

    /** The attempt in progress; a relay attempt replaces the direct one. Main thread only. */
    private var attempt: Attempt? = null
    private var controlChannel: DataChannel? = null
    private var pointerChannel: DataChannel? = null
    private var screenChannel: DataChannel? = null
    private var webSocket: WebSocket? = null
    private var signalSpec: SignalSpec? = null
    /** The session token connect() was given, and the one the signaling socket was last opened with. */
    private var storedToken: String? = null
    private var socketToken: String? = null
    /** The fresh token of this connect() call; null when there is no account to refresh for. */
    private var freshToken: TokenRefresh? = null
    /** The socket has been opened again with a fresh token: a refusal after that is shown as it is. */
    private var tokenRetried = false
    /** A refresh is asking the person: the attempt's deadline is the refresh's until it is over. */
    private var refreshing = false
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
    private var videoRate = VideoRate()
    // Read by the I/O thread before it asks for a fresh session token.
    @Volatile private var sessionGen = 0L
    /** What hostd says of the route, once it has. It sees both ends of the path, this side only its own. */
    private var hostRelayed: Boolean? = null
    /** hostd has answered the handshake with its windows. */
    private var handshakeAccepted = false
    /** The Mac's lock screen is in the picture and takes input, so the session is still usable. */
    private var lockScreen = false
    /** Offers hostd has yet to answer. It answers them in the order they were sent. */
    private var unansweredOffers = AtomicInteger()
    /** The host has proved its identity and this device has answered its challenge: only then does this side send its network. */
    private var identityProven = false
    /** Read on the WebRTC thread too, where the screen channel's frames arrive. */
    @Volatile
    private var lossless: LosslessLink? = null

    /** Tests put a connection of their own here: the real one needs WebRTC's native library. */
    internal var createPeerConnection: (PeerConnection.RTCConfiguration, PeerConnection.Observer) -> PeerConnection? =
        { config, observer -> factory.createPeerConnection(config, observer) }

    /** Tests put a lossless engine of their own here: without the native library there is none. */
    internal var screenEngine: () -> LosslessEngine? = {
        if (ScreenNative.loaded) NativeLosslessEngine.create(System.nanoTime()) else null
    }

    /** Where the signaling messages go: the socket, or a test's list. */
    internal var signalTransport: (JSONObject) -> Unit = { webSocket?.send(it.toString()) }

    /** Tests put a signaling socket of their own here: the real one is opened over the network. */
    internal var openSocket: (Request, WebSocketListener) -> WebSocket = { request, listener ->
        httpClient.newWebSocket(request, listener)
    }

    /** Tests put the connection nodes of their own here: the real ones are fetched over the network. */
    internal var requestIceConfig: (String, String, String, String?) -> FetchedIceConfig =
        { signalUrl, hostId, deviceId, sessionToken -> fetchIceConfig(signalUrl, hostId, deviceId, sessionToken) }

    /** Tests put the signing of the Mac's challenge of their own here: the real one asks the person for a fingerprint or PIN. */
    internal var signChallenge: (String, String, (KeystoreBiometricAuth.SignedDeviceChallenge) -> Unit, (String) -> Unit) -> Unit =
        { deviceId, nonceB64, onSuccess, onError ->
            authRef?.signChallenge(
                deviceId = deviceId,
                nonceBase64 = nonceB64,
                reason = "验证本机身份以连接 Mac",
                onSuccess = onSuccess,
                onError = onError,
            )
        }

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
                val ttl = obj.optLong("ttl_secs", 0L)
                if (urls.isNotEmpty() && user.isNotEmpty() && cred.isNotEmpty()) {
                    turns.add(FetchedTurnEntry(urls, user, cred, ttl))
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
        refreshSessionToken: ((wanted: () -> Boolean) -> String)? = null,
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
        videoRate = VideoRate()
        activePinnedHostPubkey = runCatching { Base64.decode(hostPubkeyB64, Base64.DEFAULT) }.getOrDefault(ByteArray(0))
        if (activePinnedHostPubkey.size != 32) {
            failConnection("未找到已信任的 Mac 公钥，请先完成配对")
            return
        }
        val isAccountMode = !deviceCertJson.isNullOrBlank()
        val token = if (isAccountMode) sessionToken else null
        storedToken = token
        freshToken = if (isAccountMode) {
            refreshSessionToken?.let { refresh ->
                TokenRefresh(
                    started = { mainHandler.post { if (gen == sessionGen) startRefreshWait(gen) } },
                    refresh = { refresh { gen == sessionGen } },
                )
            }
        } else {
            null
        }
        signalSpec = SignalSpec(wsUrl, hostId, deviceId, deviceCertJson, knownRevocationSeq, resume)
        lossless = LosslessLink(
            streamId = streamId,
            main = mainHandler,
            makeEngine = screenEngine,
            channelVersion = { ScreenNative.channelExchange() },
            sendControl = { sendControl(it) },
            sendScreen = { sendScreen(it) },
        )
        onStatusJson(
            mapOf(
                "phase" to "probing_direct",
                "path" to "direct",
                "rttMs" to 0,
                "fps" to 0,
                "bitrateKbps" to 0,
            )
        )
        // The connection nodes and the socket are asked for at once: the peer connection needs the first, and the
        // challenge that comes over the second is answered while the peer connection gathers.
        fetchIce(gen, token)
        openSignaling(gen, token)
    }

    /** The connection nodes: from the cache while their TURN credentials last, otherwise fetched on the I/O thread. */
    private fun fetchIce(gen: Long, token: String?) {
        val spec = signalSpec ?: return
        val cached = iceCache.get(IceCacheKey(spec.wsUrl, spec.hostId, spec.deviceId, token))
        if (cached != null) {
            onIceConfig(gen, cached)
            return
        }
        val refresh = freshToken
        ioExecutor.execute {
            val fetched = runCatching { fetchRefreshing(gen, spec, token, refresh) }
            mainHandler.post {
                if (gen != sessionGen) return@post
                refreshing = false
                fetched.onSuccess { (ice, usedToken) ->
                    iceCache.put(IceCacheKey(spec.wsUrl, spec.hostId, spec.deviceId, usedToken), ice)
                    // A refreshed session token has to reach the socket too: the one it opened with is out of date.
                    if (usedToken != token) reopenSignaling(gen, usedToken)
                    onIceConfig(gen, ice)
                }.onFailure { err ->
                    failConnection("获取连接节点失败：${err.message}")
                }
            }
        }
    }

    /** The connection nodes with the session token they were fetched with. A token the service refuses is refreshed once. */
    private fun fetchRefreshing(
        gen: Long,
        spec: SignalSpec,
        token: String?,
        refresh: TokenRefresh?,
    ): Pair<FetchedIceConfig, String?> = try {
        requestIceConfig(spec.wsUrl, spec.hostId, spec.deviceId, token) to token
    } catch (err: UnauthorizedIceConfigException) {
        // An attempt that is over asks the person for nothing.
        if (refresh == null || gen != sessionGen) throw err
        val refreshed = refresh.get()
        requestIceConfig(spec.wsUrl, spec.hostId, spec.deviceId, refreshed) to refreshed
    }

    private fun onIceConfig(gen: Long, ice: FetchedIceConfig) {
        fetchedIce = ice
        val controller = AndroidIcePolicyController(
            stunUrls = ice.stunUrls,
            turnUrls = ice.turnEntries.flatMap { it.urls },
        )
        iceController = controller
        startPeerConnection(gen, controller.current)
    }

    /** The signaling socket for [token]. A socket that is replaced is closed, and its messages are ignored. */
    private fun openSignaling(gen: Long, token: String?) {
        val spec = signalSpec ?: return
        val previous = webSocket
        val listener = object : WebSocketListener() {
            override fun onOpen(webSocket: WebSocket, response: Response) {
                mainHandler.post { if (isCurrentSocket(gen, webSocket)) sendConnectHello(gen, webSocket, spec, token) }
            }

            override fun onMessage(webSocket: WebSocket, text: String) {
                val json = runCatching { JSONObject(text) }.getOrNull() ?: return
                mainHandler.post { if (isCurrentSocket(gen, webSocket)) handleInboundSignal(gen, json) }
            }

            override fun onFailure(webSocket: WebSocket, t: Throwable, response: Response?) {
                mainHandler.post { if (isCurrentSocket(gen, webSocket)) onSignalingLost(t.message ?: "信令连接失败") }
            }
        }
        val request = Request.Builder().url(spec.wsUrl).header("x-openuu-windows-platform", "1").build()
        webSocket = openSocket(request, listener)
        socketToken = token
        previous?.close(1000, "replaced")
    }

    private fun isCurrentSocket(gen: Long, socket: WebSocket): Boolean = gen == sessionGen && socket === webSocket

    private fun sendConnectHello(gen: Long, socket: WebSocket, spec: SignalSpec, token: String?) {
        if (!token.isNullOrEmpty()) {
            socket.send(
                JSONObject()
                    .put("type", "auth_session")
                    .put("session_token", token)
                    .put("device_id", activeDeviceId)
                    .put("actor", "controller")
                    .put("last_revocation_seq", spec.knownRevocationSeq ?: 0L)
                    .toString()
            )
        }
        val hello = JSONObject()
            .put("type", "connect_hello")
            .put("host_id", activeHostId)
            .put("device_id", activeDeviceId)
        if (!spec.deviceCertJson.isNullOrEmpty()) {
            hello.put("device_cert_json", spec.deviceCertJson)
        }
        val revocation = spec.knownRevocationSeq
        if (revocation != null) {
            hello.put("known_revocation_seq", revocation)
        }
        if (spec.resume) hello.put("resume", true)
        socket.send(hello.toString())
        // The Mac's challenge is the next thing it says: a Mac that stays silent must not hold the attempt for ever.
        // A refresh under way keeps its own deadline.
        if (!refreshing) setDeadline(gen, CHALLENGE_WAIT_MILLIS) { failConnection(AUTH_TIMED_OUT) }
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
        identityProven = false
        unansweredOffers = AtomicInteger()
        statsRunnable?.let { mainHandler.removeCallbacks(it) }
        statsRunnable = null
        if (activeStreamId.isNotEmpty()) {
            OpenuuVideoRegistry.detach(activeStreamId)
        }
        lossless?.close()
        lossless = null
        sessionTarget = null
        controlChannel?.close()
        pointerChannel?.close()
        screenChannel?.close()
        controlChannel = null
        pointerChannel = null
        screenChannel = null
        attempt?.pc?.close()
        attempt = null
        webSocket?.close(1000, "closed")
        webSocket = null
        signalSpec = null
        fetchedIce = null
        iceController = null
        storedToken = null
        socketToken = null
        freshToken = null
        tokenRetried = false
        refreshing = false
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

    /** The screen channel carries the host's answers to the picture: unordered, so a lost one holds nothing else back. */
    private fun sendScreen(payload: Map<String, Any>) {
        val dc = screenChannel ?: return
        if (dc.state() != DataChannel.State.OPEN) return
        val bytes = JSONObject(payload).toString().toByteArray(StandardCharsets.UTF_8)
        dc.send(DataChannel.Buffer(ByteBuffer.wrap(bytes), false))
    }

    internal fun startPeerConnection(gen: Long, config: AndroidIceConfig) {
        val rtcConfig = PeerConnection.RTCConfiguration(iceServers(config)).apply {
            sdpSemantics = PeerConnection.SdpSemantics.UNIFIED_PLAN
            iceTransportsType = if (config.policy == AndroidIcePolicy.ALL) {
                PeerConnection.IceTransportsType.ALL
            } else {
                PeerConnection.IceTransportsType.RELAY
            }
            // Candidates keep coming as the path changes, one transport carries every stream, and RTCP shares the RTP
            // port: each of these saves checks and handshakes.
            continualGatheringPolicy = PeerConnection.ContinualGatheringPolicy.GATHER_CONTINUALLY
            bundlePolicy = PeerConnection.BundlePolicy.MAXBUNDLE
            rtcpMuxPolicy = PeerConnection.RtcpMuxPolicy.REQUIRE
        }
        val next = Attempt()
        val pc = createPeerConnection(rtcConfig, PeerObserver(gen, next))
            ?: return failConnection(SETUP_FAILED)
        next.pc = pc
        attempt = next
        addChannels(gen, pc)
        createOffer(gen, next)
    }

    private fun iceServers(config: AndroidIceConfig): List<PeerConnection.IceServer> {
        val ice = fetchedIce ?: return emptyList()
        val servers = ArrayList<PeerConnection.IceServer>()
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
        return servers
    }

    private fun addChannels(gen: Long, pc: PeerConnection) {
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
        if (ScreenNative.loaded) {
            screenChannel = pc.createDataChannel("screen", DataChannel.Init().apply { ordered = false }).also {
                registerInboundChannel(gen, it)
            }
        }
    }

    private fun createOffer(gen: Long, owner: Attempt) {
        val constraints = MediaConstraints().apply {
            mandatory.add(MediaConstraints.KeyValuePair("OfferToReceiveVideo", "true"))
            mandatory.add(MediaConstraints.KeyValuePair("OfferToReceiveAudio", "true"))
        }
        owner.pc.createOffer(object : SdpObserver {
            override fun onCreateSuccess(sdp: SessionDescription) {
                owner.pc.setLocalDescription(object : SdpObserver {
                    override fun onCreateSuccess(p0: SessionDescription?) {}
                    override fun onSetSuccess() {
                        mainHandler.post {
                            if (gen != sessionGen || attempt !== owner) return@post
                            owner.localSdp = sdp.description
                            flushOffer(gen, owner)
                        }
                    }
                    override fun onCreateFailure(p0: String?) {}
                    override fun onSetFailure(p0: String?) { failOffer(gen, owner) }
                }, sdp)
            }
            override fun onSetSuccess() {}
            override fun onCreateFailure(err: String?) { failOffer(gen, owner) }
            override fun onSetFailure(err: String?) {}
        }, constraints)
    }

    private fun failOffer(gen: Long, owner: Attempt) {
        mainHandler.post {
            if (gen != sessionGen || attempt !== owner) return@post
            failConnection(SETUP_FAILED)
        }
    }

    /** The offer goes out once the host has proved its identity; the candidates follow it. */
    private fun flushOffer(gen: Long, owner: Attempt) {
        val sdp = owner.localSdp ?: return
        if (!identityProven || owner.offerSent) return
        owner.offerSent = true
        // The attempt's time starts with its offer: what the person does before it is not the network's.
        if (!refreshing) armProbeTimeout(gen)
        unansweredOffers.incrementAndGet()
        sendSignal(
            JSONObject()
                .put("type", "offer")
                .put("host_id", activeHostId)
                .put("device_id", activeDeviceId)
                .put("sdp", withHandshake(sdp))
        )
        owner.outbound.open()
    }

    /** The offer as it is sent: the handshake rides in it, the local description does not carry it. */
    private fun withHandshake(sdp: String): String {
        val handshake = handshakeMessage() ?: return sdp
        return HandshakeOffer.withHandshake(sdp, handshake.toString().toByteArray(StandardCharsets.UTF_8))
    }

    /** The device's challenge answer is on its way: the offer and the candidates may now follow it. */
    internal fun onChallengeAnswered(gen: Long) {
        if (gen != sessionGen || statsRunnable != null) return
        identityProven = true
        // Without an offer the clock still runs, unless a refresh is holding the deadline.
        if (!refreshing) armProbeTimeout(gen)
        attempt?.let { flushOffer(gen, it) }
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
                            lossless?.controlOpened()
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
                if (channel.label() == "screen") {
                    val bytes = ByteArray(buffer.data.remaining())
                    buffer.data.get(bytes)
                    lossless?.screenMessage(bytes)
                    return
                }
                val obj = controlMessageOf(buffer) ?: return
                val map = jsonObjectToMap(obj)
                mainHandler.post {
                    if (gen == sessionGen && controlChannel === channel) onHostMessage(map)
                }
            }
        })
    }

    internal fun armProbeTimeout(gen: Long) {
        setDeadline(gen, ATTEMPT_MILLIS) { escalateToRelayIfNeeded(gen) }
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
            PeerConnection.IceConnectionState.COMPLETED -> if (statsRunnable == null && !refreshing) {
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
        // The attempt had a relay among its candidates and still failed: another attempt would only repeat it.
        if (attempt?.relayGathered == true) return failConnection("直连与中继都未能连通，请检查网络后重试")
        val next = runCatching { controller.escalateToRelayAfterDirectFailure() }
            .getOrElse { return failConnection("未配置中继服务器，且当前网络无法直连") }
        attempt?.pc?.close()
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
                val pc = attempt?.pc
                if (gen != sessionGen || pc == null) return
                pc.getStats { report ->
                    val sample = statsSample(report)
                    mainHandler.post { applyStats(gen, pc, sample) }
                }
                mainHandler.postDelayed(this, 1_000L)
            }
        }
        statsRunnable = task
        mainHandler.post(task)
    }

    /** The route is the one the transport has selected now, so it follows ICE when the path moves. */
    private fun applyStats(gen: Long, pc: PeerConnection, sample: StatsSample) {
        if (gen != sessionGen || attempt?.pc !== pc) return
        val reading = routeOf(sample.selectedPairId, sample.pairs)
        val relayedHere = reading?.relayed ?: (iceController?.current?.policy == AndroidIcePolicy.RELAY)
        val kbps = videoRate.kbps(sample.bytesReceived, sample.timestampUs)
        onStatusJson(status("connected", route(relayedHere), reading?.rttMs ?: 0, sample.fps, kbps))
    }

    private fun status(phase: String, path: String, rttMs: Int, fps: Int, kbps: Int): Map<String, Any> = mapOf(
        "phase" to phase,
        "path" to path,
        "rttMs" to rttMs,
        "fps" to fps,
        "bitrateKbps" to kbps,
        "lockScreen" to lockScreen,
    )

    /** "connected" means the control channel is open: the UI sends its choices right then. */
    internal fun reportConnected(gen: Long) {
        cancelDeadline()
        startStatsPolling(gen)
        // The route is the attempt's own until the first statistics name the path ICE chose.
        val relayedHere = iceController?.current?.policy == AndroidIcePolicy.RELAY
        onStatusJson(status("connected", route(relayedHere), 0, 0, 0))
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
        if (type == "screen_codec") {
            lossless?.hostAnswered((message["version"] as? Number)?.toInt() ?: 0)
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

    /** The handshake message: the device, its platform, and the viewport. Null when the viewport is not JSON. */
    private fun handshakeMessage(): JSONObject? {
        val viewport = runCatching { JSONObject(activeViewportJson) }.getOrNull() ?: return null
        return JSONObject()
            .put("type", "handshake")
            .put("device_id", activeDeviceId)
            .put("platform", "android")
            .put("viewport", viewport)
    }

    private fun sendHandshakeOverControlChannel() {
        val message = handshakeMessage() ?: return
        val dc = controlChannel ?: return
        if (dc.state() != DataChannel.State.OPEN) return
        dc.send(DataChannel.Buffer(ByteBuffer.wrap(message.toString().toByteArray(StandardCharsets.UTF_8)), false))
    }

    internal fun handleInboundSignal(gen: Long, json: JSONObject) {
        when (json.optString("type")) {
            "connect_challenge" -> if (statsRunnable == null) answerChallenge(gen, json)
            "answer" -> applyAnswer(json)
            "ice_candidate" -> addInboundCandidate(json)
            "takeover_notice" -> endSession(TAKEN_OVER)
            "error" -> hostError(gen, json)
        }
    }

    /** The host's challenge: its identity is checked against the one pinned for it, then this device signs the nonce. */
    private fun answerChallenge(gen: Long, json: JSONObject) {
        // The Mac's challenge has come: its wait is over, and the answer may take as long as the person needs.
        // A refresh under way keeps its deadline, so the attempt never waits without one.
        if (!refreshing) cancelDeadline()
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
        signChallenge(
            activeDeviceId,
            nonceB64,
            { signed ->
                if (gen != sessionGen) return@signChallenge
                sendSignal(
                    JSONObject()
                        .put("type", "connect_response")
                        .put("host_id", activeHostId)
                        .put("device_id", activeDeviceId)
                        .put("nonce_b64", nonceB64)
                        .put("device_sig_b64", signed.signatureB64)
                )
                onChallengeAnswered(gen)
            },
            { err -> if (gen == sessionGen) failConnection(err) },
        )
    }

    /** An answer goes to the oldest offer still waiting. One that finds no offer waiting is a cancelled session's. */
    private fun applyAnswer(json: JSONObject) {
        // The direct attempt's answer may arrive after the relay has taken over: applied there, it breaks it.
        if (unansweredOffers.get() == 0 || unansweredOffers.decrementAndGet() > 0) return
        val sdp = json.optString("sdp")
        val owner = attempt ?: return
        if (sdp.isEmpty()) return
        owner.pc.setRemoteDescription(
            object : SdpObserver {
                override fun onCreateSuccess(p0: SessionDescription?) {}
                override fun onSetSuccess() {
                    mainHandler.post { owner.inbound.open() }
                }
                override fun onCreateFailure(p0: String?) {}
                override fun onSetFailure(p0: String?) {}
            },
            SessionDescription(SessionDescription.Type.ANSWER, sdp),
        )
    }

    private fun addInboundCandidate(json: JSONObject) {
        val candidate = json.optString("candidate")
        if (candidate.isEmpty()) return
        val mid = json.optString("sdp_mid")
        val index = json.optInt("sdp_mline_index", 0)
        attempt?.inbound?.send(IceCandidate(mid, index, candidate))
    }

    private fun hostError(gen: Long, json: JSONObject) {
        // The host turns down a reconnect the app made by itself: it reads as the session end it stands for.
        val ended = when (json.optString("code")) {
            "session_taken_over" -> TAKEN_OVER
            "sharing_stopped" -> CAPTURE_STOPPED
            else -> null
        }
        val reason = ended ?: json.optString("message").ifEmpty { "连接被拒绝" }
        if (isTokenRefusal(json) && retryWithFreshToken(gen, reason)) return
        // A revocation or a refused reconnect ends a session in any state. Anything else said to a
        // connected one is about its signaling socket, which it no longer needs.
        if (ended != null || json.optString("code") == "device_revoked") failConnection(reason) else onSignalingLost(reason)
    }

    /** A refusal a fresh session token gets past: an expired one, or one the service has forgotten. */
    private fun isTokenRefusal(json: JSONObject): Boolean {
        val code = json.optString("code")
        return code in TOKEN_REFUSALS || (code == "unauthorized" && json.optString("message") == FORGOTTEN_TOKEN)
    }

    /** A refresh may ask the person for a fingerprint or PIN: the attempt waits for it, and not for the Mac. */
    private fun startRefreshWait(gen: Long) {
        refreshing = true
        setDeadline(gen, REFRESH_WAIT_MILLIS) { failConnection(AUTH_TIMED_OUT) }
    }

    /**
     * A socket the service refuses for its session token is opened again with a fresh one: once per connect(), and only while
     * the attempt has not connected. The refused socket is let go at once, so nothing more it says is taken. The fresh token is
     * fetched on the I/O thread; if that fails, the refusal's own reason is shown.
     */
    private fun retryWithFreshToken(gen: Long, reason: String): Boolean {
        val refresh = freshToken ?: return false
        if (statsRunnable != null || tokenRetried || socketToken != storedToken) return false
        tokenRetried = true
        // Set before the refused socket is let go, so its own deadline cannot end the attempt in between.
        startRefreshWait(gen)
        val refused = webSocket
        webSocket = null
        refused?.close(1000, "token refused")
        ioExecutor.execute {
            // An attempt that is over asks the person for nothing.
            if (gen != sessionGen) return@execute
            val fresh = runCatching { refresh.get() }
            mainHandler.post {
                if (gen != sessionGen) return@post
                refreshing = false
                // A connected session needs no signaling, so the end of its refresh neither reopens it nor ends it.
                if (statsRunnable != null) return@post
                fresh.onSuccess { reopenSignaling(gen, it) }
                    .onFailure { err -> failConnection(err.message ?: reason) }
            }
        }
        return true
    }

    /** The signaling socket is open with [token] afterwards; one that is open with it already is kept. */
    private fun reopenSignaling(gen: Long, token: String?) {
        if (webSocket != null && token == socketToken) return
        // The refresh's wait ends here: the opening has the socket's own limits, and its hello sets the challenge wait.
        cancelDeadline()
        openSignaling(gen, token)
    }

    private fun sendSignal(obj: JSONObject) = signalTransport(obj)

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

    /**
     * One peer connection and what its ICE gathered and was told. A relay attempt replaces the direct one, and the
     * attempt is the one whose messages are still taken.
     */
    private inner class Attempt {
        lateinit var pc: PeerConnection
        /** The offer as this attempt set it locally. It goes out with the handshake once the host has proved its identity. */
        var localSdp: String? = null
        var offerSent = false
        /** Whether ICE gathered a relay candidate: then a relay attempt would only repeat it. */
        var relayGathered = false
        /** This attempt's candidates, held back until its offer is out. */
        val outbound = SignalGate<JSONObject> { signalTransport(it) }
        /** The host's candidates, held back until its answer is applied: a candidate given earlier is dropped. */
        val inbound = SignalGate<IceCandidate> { pc.addIceCandidate(it) }
    }

    private inner class PeerObserver(private val gen: Long, private val owner: Attempt) : PeerConnection.Observer {
        override fun onSignalingChange(state: PeerConnection.SignalingState) {}

        override fun onIceConnectionChange(state: PeerConnection.IceConnectionState) {
            mainHandler.post {
                // A state of an attempt that was replaced may still be on its way.
                if (gen == sessionGen && attempt === owner) onIceState(gen, state)
            }
        }

        override fun onIceConnectionReceivingChange(receiving: Boolean) {}

        override fun onIceGatheringChange(state: PeerConnection.IceGatheringState) {}

        override fun onIceCandidate(candidate: IceCandidate) {
            mainHandler.post {
                if (gen != sessionGen || attempt !== owner) return@post
                if (candidate.sdp.contains(" typ relay")) owner.relayGathered = true
                owner.outbound.send(
                    JSONObject()
                        .put("type", "ice_candidate")
                        .put("host_id", activeHostId)
                        .put("device_id", activeDeviceId)
                        .put("candidate", candidate.sdp)
                        .put("sdp_mid", candidate.sdpMid ?: "")
                        .put("sdp_mline_index", candidate.sdpMLineIndex)
                )
            }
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
    }
}
