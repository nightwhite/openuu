package dev.openuu.app

import android.os.Looper
import androidx.fragment.app.FragmentActivity
import okhttp3.Protocol
import okhttp3.Request
import okhttp3.Response
import okhttp3.WebSocket
import okhttp3.WebSocketListener
import okio.ByteString
import org.bouncycastle.crypto.params.Ed25519PrivateKeyParameters
import org.bouncycastle.crypto.signers.Ed25519Signer
import org.json.JSONObject
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.webrtc.DataChannel
import org.webrtc.IceCandidate
import org.webrtc.MediaConstraints
import org.webrtc.MediaStreamTrack
import org.webrtc.NativePeerConnectionFactory
import org.webrtc.PeerConnection
import org.webrtc.RTCStatsCollectorCallback
import org.webrtc.RTCStatsReport
import org.webrtc.RtpTransceiver
import org.webrtc.SdpObserver
import org.webrtc.SessionDescription
import java.nio.ByteBuffer
import java.nio.charset.StandardCharsets
import java.security.SecureRandom
import java.time.Duration
import java.util.Base64
import java.util.concurrent.CompletableFuture
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger

private const val HANDSHAKE_PREFIX = "a=openuu-handshake:"
private const val HOST_CANDIDATE = "candidate:2 1 udp 1 10.0.0.3 6000 typ host"
private const val RELAY_CANDIDATE = "candidate:3 1 udp 1 203.0.113.5 3478 typ relay raddr 0.0.0.0 rport 0"
private const val OFFER_SDP = "v=0\r\no=- 1 2 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\nm=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\n"

private class FakeChannel(private val name: String) : DataChannel(1L) {
    private lateinit var observer: DataChannel.Observer
    private var state = DataChannel.State.CONNECTING
    val sent = mutableListOf<String>()

    override fun registerObserver(observer: DataChannel.Observer) {
        this.observer = observer
    }
    override fun label() = name
    override fun state() = state
    override fun send(buffer: DataChannel.Buffer): Boolean {
        val bytes = ByteArray(buffer.data.remaining())
        buffer.data.get(bytes)
        sent.add(String(bytes, StandardCharsets.UTF_8))
        return true
    }
    override fun close() {}

    fun open() = become(DataChannel.State.OPEN)

    fun closedByHost() = become(DataChannel.State.CLOSED)

    private fun become(next: DataChannel.State) {
        state = next
        observer.onStateChange()
    }

    /** A frame as hostd sends it: binary. */
    fun receive(json: String) =
        observer.onMessage(DataChannel.Buffer(ByteBuffer.wrap(json.toByteArray(StandardCharsets.UTF_8)), true))
}

/** A connection that completes each description at once, as the real one does for these steps, unless it refuses the offer. */
private class FakeConnection(val observer: PeerConnection.Observer, private val offerFails: Boolean = false) :
    PeerConnection(NativePeerConnectionFactory { 1L }) {
    val channels = mutableMapOf<String, FakeChannel>()
    val answers = mutableListOf<String>()
    val added = mutableListOf<String>()
    var localDescription = ""

    override fun addTransceiver(
        mediaType: MediaStreamTrack.MediaType,
        init: RtpTransceiver.RtpTransceiverInit?,
    ): RtpTransceiver? = null
    override fun createDataChannel(label: String, init: DataChannel.Init) = FakeChannel(label).also { channels[label] = it }
    override fun createOffer(observer: SdpObserver, constraints: MediaConstraints) =
        if (offerFails) observer.onCreateFailure("offer refused")
        else observer.onCreateSuccess(SessionDescription(SessionDescription.Type.OFFER, OFFER_SDP))
    override fun setLocalDescription(observer: SdpObserver, sdp: SessionDescription) {
        localDescription = sdp.description
        observer.onSetSuccess()
    }
    override fun setRemoteDescription(observer: SdpObserver, sdp: SessionDescription) {
        answers.add(sdp.description)
        observer.onSetSuccess()
    }
    override fun addIceCandidate(candidate: IceCandidate): Boolean {
        added.add(candidate.sdp)
        return true
    }
    override fun getStats(callback: RTCStatsCollectorCallback) = callback.onStatsDelivered(RTCStatsReport(0L, emptyMap()))
    override fun close() {}
}

/** A signaling socket of the test: what the client sends on it, and what the service says back. */
private class FakeSocket(private val listener: WebSocketListener) : WebSocket {
    val sent = mutableListOf<JSONObject>()

    override fun request(): Request = Request.Builder().url("wss://signal.example.com/ws").build()
    override fun queueSize() = 0L
    override fun send(text: String): Boolean {
        sent.add(JSONObject(text))
        return true
    }
    override fun send(bytes: ByteString) = true
    override fun close(code: Int, reason: String?) = true
    override fun cancel() {}

    fun open() = listener.onOpen(
        this,
        Response.Builder().request(request()).protocol(Protocol.HTTP_1_1).code(101).message("Switching Protocols").build(),
    )

    fun receive(json: String) = listener.onMessage(this, json)

    fun sentOfType(type: String): List<JSONObject> = sent.filter { it.optString("type") == type }
}

/** The client as it runs, with only WebRTC's native objects stood in for. */
@RunWith(RobolectricTestRunner::class)
class ConnectionWiringTest {
    private val statuses = mutableListOf<Map<String, Any>>()
    private val messages = mutableListOf<Map<String, Any>>()
    private val connections = mutableListOf<FakeConnection>()
    private val signals = mutableListOf<JSONObject>()
    private val relayFailed = "中继连接失败，请检查网络后重试"
    private val cutOff = "连接已中断，请重新连接"
    private val locked = """{"type":"session_locked","locked":true}"""
    private val windows = """{"type":"window_list","windows":[]}"""

    private fun client(
        turnUrls: List<String> = listOf("turns:turn.example.com:5349"),
        offerFails: Boolean = false,
    ) =
        WebRtcClient(RuntimeEnvironment.getApplication(), { statuses.add(it) }, { messages.add(it) }).apply {
            createPeerConnection = { _, observer -> FakeConnection(observer, offerFails).also { connections.add(it) } }
            signalTransport = { signals.add(it) }
            iceController = AndroidIcePolicyController(listOf("stun:stun.example.com:3478"), turnUrls)
        }

    /** What the client does once it has signed the Mac's challenge: the offer goes out, and nothing is left waiting. */
    private fun WebRtcClient.startDirect() {
        startPeerConnection(0, iceController!!.current)
        idle()
        onChallengeAnswered(0)
        idle()
    }

    private fun idle() = shadowOf(Looper.getMainLooper()).idle()

    private fun advance(seconds: Long) = shadowOf(Looper.getMainLooper()).idleFor(Duration.ofSeconds(seconds))

    private fun phases() = statuses.map { it["phase"] }

    private fun failures() = statuses.filter { it["phase"] == "failed" }.map { it["reason"] }

    private fun control() = connections.last().channels.getValue("control")

    private fun open() {
        control().open()
        idle()
    }

    private fun receive(vararg json: String) {
        json.forEach { control().receive(it) }
        idle()
    }

    private fun iceOfFirstAttempt(state: PeerConnection.IceConnectionState) {
        connections.first().observer.onIceConnectionChange(state)
        idle()
    }

    @Test
    fun theRelayAttemptTheClientStartsGetsItsDeadline() {
        client().startDirect()
        advance(14)
        assertEquals(1, connections.size)
        advance(1)
        assertEquals(2, connections.size)
        assertEquals(listOf("switching_relay"), phases())
        advance(14)
        assertEquals(emptyList<Any>(), failures())
        advance(1)
        assertEquals(listOf(relayFailed), failures())
    }

    private fun WebRtcClient.answer(sdp: String) =
        handleInboundSignal(0, JSONObject().put("type", "answer").put("sdp", sdp))

    @Test
    fun theDirectAttemptsLateAnswerIsNotGivenToTheRelay() {
        val client = client()
        client.startDirect()
        advance(15)
        client.answer("to the direct offer")
        client.answer("to the relay offer")
        assertEquals(listOf("to the relay offer"), connections.last().answers)
    }

    @Test
    fun aCancelledSessionsAnswerCountsForNoOffer() {
        val client = client()
        client.answer("of a cancelled session")
        client.startDirect()
        advance(15)
        client.answer("to the direct offer")
        client.answer("to the relay offer")
        assertEquals(listOf("to the relay offer"), connections.last().answers)
    }

    @Test
    fun anAnswerThatCameInTimeLeavesTheRelaysOwnToBeApplied() {
        val client = client()
        client.startDirect()
        client.answer("to the direct offer")
        iceOfFirstAttempt(PeerConnection.IceConnectionState.FAILED)
        client.answer("to the relay offer")
        assertEquals(listOf(listOf("to the direct offer"), listOf("to the relay offer")), connections.map { it.answers })
    }

    @Test
    fun aStateOfTheDirectAttemptDoesNotTouchTheRelay() {
        client().startDirect()
        advance(15)
        iceOfFirstAttempt(PeerConnection.IceConnectionState.CONNECTED)
        iceOfFirstAttempt(PeerConnection.IceConnectionState.FAILED)
        assertEquals(listOf("switching_relay"), phases())
        advance(16)
        assertEquals(listOf(relayFailed), failures())
    }

    @Test
    fun aConnectionThatCannotBeMadeEndsTheSession() {
        val client = client()
        client.startDirect()
        client.createPeerConnection = { _, _ -> null }
        advance(15)
        assertEquals(listOf("failed"), phases())
        assertEquals(listOf("无法建立远程连接，请重试"), failures())
    }

    @Test
    fun aDirectSessionThatDropsIsNotSentToTheRelay() {
        client().startDirect()
        open()
        iceOfFirstAttempt(PeerConnection.IceConnectionState.FAILED)
        assertEquals(1, connections.size)
        assertEquals(listOf("connected", "failed"), phases().distinct())
        assertEquals(listOf(cutOff), failures())
    }

    @Test
    fun aDirectSessionThatDropsWithoutARelayWasCutOffToo() {
        client(turnUrls = emptyList()).startDirect()
        open()
        iceOfFirstAttempt(PeerConnection.IceConnectionState.FAILED)
        assertEquals(listOf(cutOff), failures())
    }

    @Test
    fun theReasonFromTheServerStays() {
        val client = client()
        client.startDirect()
        client.handleInboundSignal(0, JSONObject().put("type", "error").put("message", "目标电脑离线"))
        advance(60)
        assertEquals(1, connections.size)
        assertEquals(listOf("目标电脑离线"), failures())
    }

    @Test
    fun aLostSignalingServerEndsAnAttemptStillBeingMade() {
        val client = client()
        client.startDirect()
        client.onSignalingLost("Socket closed")
        advance(60)
        assertEquals(listOf("Socket closed"), failures())
    }

    @Test
    fun aConnectedSessionOutlivesTheSignalingServer() {
        val client = client()
        client.startDirect()
        open()
        client.onSignalingLost("Socket closed")
        assertEquals(listOf("connected"), phases().distinct())
    }

    @Test
    fun onlyARevocationFromTheServerEndsAConnectedSession() {
        val client = client()
        client.startDirect()
        open()
        fun error(code: String) =
            client.handleInboundSignal(0, JSONObject().put("type", "error").put("code", code).put("message", code))
        // Sent just before the server drops a socket it has given up on.
        error("slow_consumer")
        error("connection_replaced")
        assertEquals(emptyList<Any>(), failures())
        error("device_revoked")
        assertEquals(listOf("device_revoked"), failures())
    }

    @Test
    fun aControlChannelThatNeverOpensEndsTheAttemptWithoutTryingTheRelay() {
        client().startDirect()
        iceOfFirstAttempt(PeerConnection.IceConnectionState.CONNECTED)
        advance(29)
        assertEquals(emptyList<Any>(), phases())
        advance(2)
        assertEquals(1, connections.size)
        assertEquals(listOf("控制通道未能打开，请重新连接"), failures())
    }

    @Test
    fun aControlChannelThatOpensLateIsKept() {
        client().startDirect()
        iceOfFirstAttempt(PeerConnection.IceConnectionState.CONNECTED)
        advance(20)
        open()
        iceOfFirstAttempt(PeerConnection.IceConnectionState.COMPLETED)
        advance(60)
        assertEquals(emptyList<Any>(), failures())
    }

    @Test
    fun aHostThatClosesTheControlChannelEndsTheSession() {
        client().startDirect()
        open()
        control().closedByHost()
        advance(13)
        assertEquals(listOf("控制通道已关闭，请重新连接"), failures())
    }

    @Test
    fun aTakeoverNoticeIsHeardAfterTheHostHasClosedTheChannel() {
        val client = client()
        client.startDirect()
        open()
        control().closedByHost()
        // As long as the host may take to gather for the device that takes over.
        advance(9)
        client.handleInboundSignal(0, JSONObject().put("type", "takeover_notice"))
        advance(13)
        assertEquals(listOf("connected", "ended"), phases().distinct())
    }

    @Test
    fun theMacsReasonForEndingASessionIsShownAtOnce() {
        for ((reason, shown) in listOf("taken_over" to "另一台已配对设备接管了会话", "capture_stopped" to "对方停止了屏幕共享")) {
            statuses.clear()
            client().startDirect()
            open()
            receive("""{"type":"session_ended","reason":"$reason"}""")
            control().closedByHost()
            advance(13)
            assertEquals(listOf("connected", "ended"), phases().distinct())
            assertEquals(shown, statuses.last()["reason"])
        }
        assertEquals(emptyList<Any>(), messages)
    }

    @Test
    fun theHostsBinaryMessagesReachTheApp() {
        client().startDirect()
        open()
        receive(windows)
        assertEquals(listOf("window_list"), messages.map { it["type"] })
    }

    @Test
    fun theRouteIsTheOneTheHostSeesAndItsNumbersAreNotPassedOn() {
        client().startDirect()
        open()
        assertEquals("direct", statuses.last()["path"])
        receive("""{"type":"path_report","relayed":true,"rtt_ms":0,"fps":30.0,"bitrate_kbps":900}""")
        advance(1)
        assertEquals("relay", statuses.last()["path"])
        assertEquals(emptyList<Any>(), messages)
    }

    @Test
    fun aHandshakeRefusedByALockedMacEndsTheSession() {
        client().startDirect()
        open()
        receive(locked)
        assertEquals(listOf("请先在远端 Mac 上解锁，再重新连接"), failures())
        assertEquals(emptyList<Any>(), messages)
    }

    @Test
    fun aMacThatLocksDuringTheSessionStaysInView() {
        client().startDirect()
        open()
        receive(windows, locked)
        assertEquals(listOf("window_list", "session_locked"), messages.map { it["type"] })
        assertEquals(emptyList<Any>(), failures())
    }

    @Test
    fun aControllableLockedMacBeforeTheHandshakeIsKept() {
        client().startDirect()
        open()
        receive("""{"type":"session_locked","locked":true,"controllable":true}""")
        assertEquals(listOf("session_locked"), messages.map { it["type"] })
        assertEquals(emptyList<Any>(), failures())
        advance(1)
        assertEquals("connected", statuses.last()["phase"])
        assertEquals(true, statuses.last()["lockScreen"])
        receive("""{"type":"session_locked","locked":false}""")
        advance(1)
        assertEquals(false, statuses.last()["lockScreen"])
    }

    @Test
    fun privacyScreenRequestsAndAnswersPassThrough() {
        val client = client()
        client.startDirect()
        open()
        assertEquals(true, client.sendControl(mapOf("type" to "privacy_screen", "enabled" to true)))
        val request = JSONObject(control().sent.last())
        assertEquals("privacy_screen", request.getString("type"))
        assertEquals(true, request.getBoolean("enabled"))
        receive("""{"type":"privacy_screen","enabled":true}""")
        assertEquals(1, messages.size)
        assertEquals("privacy_screen", messages[0]["type"])
        assertEquals(true, messages[0]["enabled"])
    }

    /** The host refuses an offer that comes before its device's challenge answer, so none is sent before it. */
    @Test
    fun theOfferWaitsForTheHostsIdentity() {
        val client = client()
        client.startPeerConnection(0, client.iceController!!.current)
        idle()
        assertEquals(emptyList<String>(), signals.map { it.getString("type") })
        client.onChallengeAnswered(0)
        idle()
        assertEquals(listOf("offer"), signals.map { it.getString("type") })
    }

    @Test
    fun theHandshakeRidesInTheOfferAndNotInTheLocalDescription() {
        client().startDirect()
        val offer = signals.single { it.getString("type") == "offer" }.getString("sdp")
        val line = offer.lines().single { it.startsWith(HANDSHAKE_PREFIX) }
        val handshake = String(Base64.getDecoder().decode(line.removePrefix(HANDSHAKE_PREFIX)), StandardCharsets.UTF_8)
        assertEquals("handshake", JSONObject(handshake).getString("type"))
        assertEquals(false, connections.last().localDescription.contains(HANDSHAKE_PREFIX))
    }

    @Test
    fun theDeviceNetworkIsSentOnlyOnceTheHostHasProvedItsIdentity() {
        val client = client()
        client.startPeerConnection(0, client.iceController!!.current)
        idle()
        connections.last().observer.onIceCandidate(IceCandidate("0", 0, "candidate:1 1 udp 2122 10.0.0.2 5000 typ host"))
        idle()
        assertEquals(emptyList<String>(), signals.map { it.getString("type") })
        client.onChallengeAnswered(0)
        idle()
        assertEquals(listOf("offer", "ice_candidate"), signals.map { it.getString("type") })
    }

    @Test
    fun aCandidateOfTheHostIsAddedOnlyOnceItsAnswerIsApplied() {
        val client = client()
        client.startDirect()
        client.handleInboundSignal(
            0,
            JSONObject().put("type", "ice_candidate").put("candidate", HOST_CANDIDATE).put("sdp_mid", "0").put("sdp_mline_index", 0),
        )
        idle()
        assertEquals(emptyList<String>(), connections.last().added)
        client.answer("the host's answer")
        idle()
        assertEquals(listOf(HOST_CANDIDATE), connections.last().added)
    }

    /** A relay that was gathered and still failed: a relay-only attempt would only repeat it. */
    @Test
    fun anAttemptThatGatheredARelayIsNotRetriedWithARelayOnly() {
        val client = client()
        client.startDirect()
        connections.last().observer.onIceCandidate(IceCandidate("0", 0, RELAY_CANDIDATE))
        idle()
        advance(15)
        assertEquals(1, connections.size)
        assertEquals(listOf("直连与中继都未能连通，请检查网络后重试"), failures())
    }

    /**
     * The attempt's time starts with its offer. The fingerprint the person gives before the offer does not count against
     * it, so the direct attempt is not sent to the relay for that time.
     */
    @Test
    fun theAttemptClockStartsWhenTheOfferGoesOut() {
        val client = client()
        client.startPeerConnection(0, client.iceController!!.current)
        idle()
        advance(20)
        client.onChallengeAnswered(0)
        idle()
        advance(14)
        assertEquals(1, connections.size)
        assertEquals(emptyList<Any>(), failures())
        advance(1)
        assertEquals(2, connections.size)
    }

    /** An offer that cannot be made ends the attempt as soon as it is refused, as a peer connection that cannot be set up does. */
    @Test
    fun anAttemptWhoseOfferCannotBeMadeStillEnds() {
        val client = client(offerFails = true)
        client.startPeerConnection(0, client.iceController!!.current)
        idle()
        assertEquals(listOf("无法建立远程连接，请重试"), failures())
    }

    /** A Mac that never sends its challenge fails the attempt after 15 s, as a silent one does on the other clients. */
    @Test
    fun aChallengeThatNeverComesEndsTheAttemptInTime() {
        accountClient().connectAccount(null)
        waitUntil { sockets.size == 1 && connections.size == 1 }
        sockets.single().open()
        idle()
        advance(14)
        assertEquals(emptyList<Any>(), failures())
        advance(1)
        assertEquals(listOf("连接认证超时，请检查网络和目标电脑状态"), failures())
    }

    /**
     * A stored token the service no longer takes is replaced once, and nothing is said to the person about it. A fresh token
     * that the service refuses as well is shown as the refusal it is.
     */
    @Test
    fun anExpiredStoredTokenIsReplacedOnceAndASecondRefusalIsShown() {
        accountClient().connectAccount("stored") { refreshes.incrementAndGet(); "fresh" }
        waitUntil { sockets.size == 1 && connections.size == 1 }
        sockets.single().open()
        idle()
        assertEquals(listOf("stored"), sockets.single().sentOfType("auth_session").map { it.getString("session_token") })

        sockets.single().receive(expired)
        waitUntil { sockets.size == 2 || failures().isNotEmpty() }
        assertEquals(emptyList<Any>(), failures())
        assertEquals(1, refreshes.get())

        sockets[1].open()
        idle()
        assertEquals(listOf("fresh"), sockets[1].sentOfType("auth_session").map { it.getString("session_token") })
        sockets[1].receive(expired)
        idle()
        assertEquals(listOf("session token expired"), failures())
        assertEquals(1, refreshes.get())
        assertEquals(2, sockets.size)
    }

    /** A token the service has forgotten is replaced once, as an expired one is, and the attempt goes on. */
    @Test
    fun aForgottenTokenIsReplacedOnceLikeAnExpiredOne() {
        accountClient().connectAccount("stored") { refreshes.incrementAndGet(); "fresh" }
        waitUntil { sockets.size == 1 && connections.size == 1 }
        sockets.single().open()
        idle()
        sockets.single().receive(forgotten)
        waitUntil { sockets.size == 2 || failures().isNotEmpty() }
        assertEquals(emptyList<Any>(), failures())
        assertEquals(1, refreshes.get())
        sockets[1].open()
        idle()
        assertEquals(listOf("fresh"), sockets[1].sentOfType("auth_session").map { it.getString("session_token") })
        // The reopened socket waits for its challenge for 15 s, as any new connect does.
        advance(14)
        assertEquals(emptyList<Any>(), failures())
        advance(1)
        assertEquals(listOf(authTimedOut), failures())
    }

    /** Any other refusal of the account's session is shown as it is, and no fresh token is asked for. */
    @Test
    fun otherUnauthorizedRefusalsAreShownAtOnce() {
        accountClient().connectAccount("stored") { refreshes.incrementAndGet(); "fresh" }
        waitUntil { sockets.size == 1 && connections.size == 1 }
        sockets.single().open()
        idle()
        sockets.single().receive(otherRefusal)
        idle()
        assertEquals(listOf("session device_id mismatch"), failures())
        assertEquals(0, refreshes.get())
    }

    /** A refresh that hands back the refused token is tried once, and the second refusal is shown. */
    @Test
    fun aRefreshReturningTheRefusedTokenIsTriedOnceThenShown() {
        accountClient().connectAccount("stored") { refreshes.incrementAndGet(); "stored" }
        waitUntil { sockets.size == 1 && connections.size == 1 }
        sockets.single().open()
        idle()
        sockets.single().receive(expired)
        waitUntil { sockets.size == 2 }
        sockets[1].open()
        idle()
        sockets[1].receive(expired)
        waitUntil { failures().isNotEmpty() || sockets.size > 2 }
        assertEquals(listOf("session token expired"), failures())
        assertEquals(1, refreshes.get())
        assertEquals(2, sockets.size)
    }

    /** The connection nodes refuse the stored token: it is refreshed once, and the attempt goes on with the fresh one. */
    @Test
    fun aRefusedConnectionNodesRequestIsRefreshedOnceAndTheAttemptGoesOn() {
        accountClient().refusing("stored").connectAccount("stored") { refreshes.incrementAndGet(); "fresh" }
        waitUntil { sockets.size == 2 && connections.size == 1 }
        assertEquals(1, refreshes.get())
        assertEquals(emptyList<Any>(), failures())
        sockets[1].open()
        idle()
        assertEquals(listOf("fresh"), sockets[1].sentOfType("auth_session").map { it.getString("session_token") })
        advance(14)
        assertEquals(emptyList<Any>(), failures())
        advance(1)
        assertEquals(listOf(authTimedOut), failures())
    }

    /**
     * The connection nodes refuse the stored token, and while its refresh waits for the person the socket is refused with the
     * token the service forgot. That is one prompt, and the attempt goes on.
     */
    @Test
    fun aForgottenTokenWhileARefreshAsksForAFingerprintPromptsOnce() {
        accountClient().refusing("stored").connectAccount("stored") {
            refreshes.incrementAndGet()
            gate.await(30, TimeUnit.SECONDS)
            "fresh"
        }
        waitUntil { sockets.size == 1 && refreshes.get() == 1 }
        sockets.single().open()
        idle()
        sockets.single().receive(forgotten)
        idle()
        assertEquals(emptyList<Any>(), failures())
        gate.countDown()
        waitUntil { sockets.size == 2 && connections.size == 1 }
        assertEquals(1, refreshes.get())
        assertEquals(emptyList<Any>(), failures())
    }

    /** A refresh may take longer than the Mac's challenge is waited for. The next socket has its own 15 s. */
    @Test
    fun aRefreshLongerThanTheChallengeWaitDoesNotEndTheAttempt() {
        accountClient().refusing("stored").connectAccount("stored") {
            refreshes.incrementAndGet()
            gate.await(30, TimeUnit.SECONDS)
            "fresh"
        }
        waitUntil { sockets.size == 1 && refreshes.get() == 1 }
        sockets.single().open()
        idle()
        advance(20)
        assertEquals(emptyList<Any>(), failures())
        gate.countDown()
        waitUntil { sockets.size == 2 && connections.size == 1 }
        sockets[1].open()
        idle()
        advance(14)
        assertEquals(emptyList<Any>(), failures())
        advance(1)
        assertEquals(listOf(authTimedOut), failures())
    }

    /** A refresh the person never answers ends the attempt two minutes after it began, and the refused socket's wait does not cut it short. */
    @Test
    fun aRefreshThatNeverAnswersEndsTheAttemptTwoMinutesLater() {
        accountClient().connectAccount("stored") {
            refreshes.incrementAndGet()
            gate.await(30, TimeUnit.SECONDS)
            "fresh"
        }
        waitUntil { sockets.size == 1 && connections.size == 1 }
        sockets.single().open()
        idle()
        advance(5)
        sockets.single().receive(expired)
        waitUntil { refreshes.get() == 1 }
        advance(20)
        assertEquals(emptyList<Any>(), failures())
        advance(99)
        assertEquals(emptyList<Any>(), failures())
        advance(1)
        assertEquals(listOf(authTimedOut), failures())
    }

    /** A challenge answered while a refresh is under way leaves the refresh's deadline in place. */
    @Test
    fun aChallengeAnsweredDuringARefreshKeepsTheRefreshDeadline() {
        val client = accountClient().refusing("stored")
        client.connectAccount("stored") {
            refreshes.incrementAndGet()
            gate.await(30, TimeUnit.SECONDS)
            "fresh"
        }
        waitUntil { refreshes.get() == 1 }
        // connect() makes generation 2 on a new client.
        client.onChallengeAnswered(2)
        idle()
        advance(120)
        assertEquals(listOf(authTimedOut), failures())
    }

    /** Once connected, the host's challenge is not answered: it gets no signature, and it does not end the session. */
    @Test
    fun aChallengeOnAConnectedSessionIsNotAnswered() {
        accountClient().connectAccount(null)
        waitUntil { sockets.size == 1 && connections.size == 1 }
        sockets.single().open()
        open()
        assertEquals("connected", statuses.last()["phase"])
        sockets.single().receive(challenge)
        idle()
        assertEquals(emptyList<Any>(), failures())
        assertEquals(emptyList<JSONObject>(), sockets.single().sentOfType("connect_response"))
    }

    /** A challenge answered after the session has connected does not start the attempt's clock, which would end it. */
    @Test
    fun aChallengeAnsweredAfterTheConnectionDoesNotEndIt() {
        val client = client()
        client.startDirect()
        open()
        assertEquals("connected", statuses.last()["phase"])
        client.onChallengeAnswered(0)
        advance(15)
        assertEquals(emptyList<Any>(), failures())
    }

    /** A person who disconnects while the connection nodes are asked for is not asked for a fingerprint for that attempt. */
    @Test
    fun aDisconnectedAttemptAsksForNoFingerprint() {
        val client = accountClient().refusing("stored", iceGate)
        client.connectAccount("stored") { refreshes.incrementAndGet(); "fresh" }
        client.disconnect()
        iceGate.countDown()
        settle()
        assertEquals(0, refreshes.get())
    }

    /** The service may take its time before the fingerprint is asked for. A refresh hears when nobody waits for it any more. */
    @Test
    fun aRefreshHearsThatItsAttemptIsOver() {
        val client = accountClient().refusing("stored")
        val wantedThen = CompletableFuture<Boolean>()
        client.connectAccount("stored") { wanted ->
            if (wanted()) refreshes.incrementAndGet()
            gate.await(30, TimeUnit.SECONDS)
            wantedThen.complete(wanted())
            "fresh"
        }
        waitUntil { refreshes.get() == 1 }
        client.disconnect()
        gate.countDown()
        assertEquals(false, wantedThen.get(10, TimeUnit.SECONDS))
    }

    /** A refresh still waiting for the person does not hold the next attempt: its hello sets the 15 s, as any hello does. */
    @Test
    fun aNewAttemptIsTimedFromItsOwnHelloWhileAnOldRefreshIsHeld() {
        val client = accountClient().refusing("stored")
        client.connectAccount("stored") { refreshes.incrementAndGet(); gate.await(30, TimeUnit.SECONDS); "fresh" }
        waitUntil { refreshes.get() == 1 }
        client.disconnect()
        // The next attempt's connection nodes wait, so its hello is the first thing to set the wait.
        val answer = client.requestIceConfig
        client.requestIceConfig = { url, hostId, deviceId, token ->
            iceGate.await(30, TimeUnit.SECONDS)
            answer(url, hostId, deviceId, token)
        }
        client.connectAccount(null)
        waitUntil { sockets.size == 2 }
        sockets[1].open()
        idle()
        advance(14)
        assertEquals(emptyList<Any>(), failures())
        advance(1)
        assertEquals(listOf(authTimedOut), failures())
    }

    /** The opening of a socket that a refresh reopens is not cut short by the refresh's two minutes. */
    @Test
    fun aRefreshEndingLateLeavesTheOpeningItsOwnTime() {
        accountClient().connectAccount("stored") { refreshes.incrementAndGet(); gate.await(30, TimeUnit.SECONDS); "fresh" }
        waitUntil { sockets.size == 1 && connections.size == 1 }
        sockets.single().open()
        idle()
        sockets.single().receive(expired)
        waitUntil { refreshes.get() == 1 }
        advance(119)
        assertEquals(emptyList<Any>(), failures())
        gate.countDown()
        waitUntil { sockets.size == 2 }
        advance(10)
        assertEquals(emptyList<Any>(), failures())
    }

    /** A session that has connected while its refresh was open is left alone when the person answers the refresh. */
    @Test
    fun aPromptAnsweredAfterTheSessionConnectedLeavesItAlone() {
        accountClient().connectAccount("stored") { refreshes.incrementAndGet(); gate.await(30, TimeUnit.SECONDS); "fresh" }
        waitUntil { sockets.size == 1 && connections.size == 1 }
        sockets.single().open()
        idle()
        sockets.single().receive(expired)
        waitUntil { refreshes.get() == 1 }
        open()
        assertEquals("connected", statuses.last()["phase"])
        gate.countDown()
        settle()
        assertEquals(1, sockets.size)
        assertEquals(emptyList<Any>(), failures())
        assertEquals("connected", statuses.last()["phase"])
    }

    /** A session that has connected while its refresh was open is left alone when the refresh is cancelled. */
    @Test
    fun aPromptCancelledAfterTheSessionConnectedLeavesItAlone() {
        accountClient().connectAccount("stored") {
            refreshes.incrementAndGet()
            gate.await(30, TimeUnit.SECONDS)
            throw IllegalStateException("prompt cancelled")
        }
        waitUntil { sockets.size == 1 && connections.size == 1 }
        sockets.single().open()
        idle()
        sockets.single().receive(expired)
        waitUntil { refreshes.get() == 1 }
        open()
        assertEquals("connected", statuses.last()["phase"])
        gate.countDown()
        settle()
        assertEquals(1, sockets.size)
        assertEquals(emptyList<Any>(), failures())
        assertEquals("connected", statuses.last()["phase"])
    }

    /** An offer that goes out during a refresh does not start the attempt's 15 s over the refresh's two minutes. */
    @Test
    fun anOfferGoingOutDuringARefreshDoesNotCutItShort() {
        val client = accountClient()
        client.connectAccount("stored") { refreshes.incrementAndGet(); gate.await(30, TimeUnit.SECONDS); "fresh" }
        waitUntil { sockets.size == 1 && connections.size == 1 }
        sockets.single().open()
        idle()
        sockets.single().receive(expired)
        waitUntil { refreshes.get() == 1 }
        // connect() makes generation 2 on a new client.
        client.onChallengeAnswered(2)
        idle()
        advance(15)
        assertEquals(1, connections.size)
        assertEquals(emptyList<Any>(), failures())
        advance(104)
        assertEquals(emptyList<Any>(), failures())
        advance(1)
        assertEquals(listOf(authTimedOut), failures())
    }

    /** A connection that comes up during a refresh does not cut its two minutes short with the 30 s for the control channel. */
    @Test
    fun aConnectionUpDuringARefreshDoesNotCutItShort() {
        accountClient().connectAccount("stored") { refreshes.incrementAndGet(); gate.await(30, TimeUnit.SECONDS); "fresh" }
        waitUntil { sockets.size == 1 && connections.size == 1 }
        sockets.single().open()
        idle()
        sockets.single().receive(expired)
        waitUntil { refreshes.get() == 1 }
        iceOfFirstAttempt(PeerConnection.IceConnectionState.CONNECTED)
        advance(30)
        assertEquals(emptyList<Any>(), failures())
        advance(89)
        assertEquals(emptyList<Any>(), failures())
        advance(1)
        assertEquals(listOf(authTimedOut), failures())
    }

    /** A challenge that comes during a refresh is taken without taking the refresh's two minutes away. */
    @Test
    fun aChallengeThatArrivesDuringARefreshKeepsTheRefreshWait() {
        val hostKeys = Ed25519PrivateKeyParameters(SecureRandom())
        val hostPub = hostKeys.generatePublicKey().encoded
        val nonce = ByteArray(32) { 5 }
        val signer = Ed25519Signer()
        signer.init(true, hostKeys)
        val payload = AndroidAuthCore.hostHandshakePayload(nonce, "android-1")
        signer.update(payload, 0, payload.size)
        val signedChallenge = JSONObject()
            .put("type", "connect_challenge")
            .put("nonce_b64", Base64.getEncoder().encodeToString(nonce))
            .put("host_pubkey_b64", Base64.getEncoder().encodeToString(hostPub))
            .put("host_sig_b64", Base64.getEncoder().encodeToString(signer.generateSignature()))
            .toString()
        val client = accountClient().refusing("stored")
        // The fingerprint prompt for the signing stays open in this test.
        client.signChallenge = { _, _, _, _ -> }
        client.connectAccount("stored", hostPub) { refreshes.incrementAndGet(); gate.await(30, TimeUnit.SECONDS); "fresh" }
        waitUntil { refreshes.get() == 1 }
        sockets.single().open()
        idle()
        sockets.single().receive(signedChallenge)
        idle()
        advance(119)
        assertEquals(emptyList<Any>(), failures())
        advance(1)
        assertEquals(listOf(authTimedOut), failures())
    }

    /**
     * The connection nodes answer a request with [refused] as the service answers a token it has run out of. A request waits
     * for [hold] first, when one is given.
     */
    private fun WebRtcClient.refusing(refused: String, hold: CountDownLatch? = null) = apply {
        val answer = requestIceConfig
        requestIceConfig = { url, hostId, deviceId, token ->
            hold?.await(30, TimeUnit.SECONDS)
            if (token == refused) throw UnauthorizedIceConfigException() else answer(url, hostId, deviceId, token)
        }
    }

    private val sockets = mutableListOf<FakeSocket>()
    private val refreshes = AtomicInteger()
    private val expired = """{"type":"error","code":"session_expired","message":"session token expired"}"""
    private val forgotten = """{"type":"error","code":"unauthorized","message":"invalid session token"}"""
    private val otherRefusal = """{"type":"error","code":"unauthorized","message":"session device_id mismatch"}"""
    private val authTimedOut = "连接认证超时，请检查网络和目标电脑状态"
    private val gate = CountDownLatch(1)
    private val iceGate = CountDownLatch(1)
    private val challenge = JSONObject()
        .put("type", "connect_challenge")
        .put("nonce_b64", Base64.getEncoder().encodeToString(ByteArray(16)))
        .put("host_pubkey_b64", Base64.getEncoder().encodeToString(ByteArray(32) { 7 }))
        .put("host_sig_b64", Base64.getEncoder().encodeToString(ByteArray(64)))
        .toString()

    /** A refresh or a request the test leaves waiting must not hold its thread. */
    @After
    fun releaseRefresh() {
        gate.countDown()
        iceGate.countDown()
    }

    /** The client with its signaling socket and connection nodes stood in for: the network is not used. */
    private fun accountClient() = client().apply {
        openSocket = { _, listener -> FakeSocket(listener).also { sockets.add(it) } }
        requestIceConfig = { _, _, _, _ ->
            FetchedIceConfig(
                listOf("stun:stun.example.com:3478"),
                listOf(FetchedTurnEntry(listOf("turns:turn.example.com:5349"), "user", "secret", 3600)),
            )
        }
    }

    /**
     * A connect as an account's device makes it: with a session token, the Mac's key it is pinned to, and a way to fetch a
     * fresh token.
     */
    private fun WebRtcClient.connectAccount(
        token: String?,
        hostKey: ByteArray = ByteArray(32) { 7 },
        refresh: ((wanted: () -> Boolean) -> String)? = null,
    ) = connect(
        signalUrl = "wss://signal.example.com/ws",
        hostId = "mac-studio",
        deviceId = "android-1",
        hostPubkeyB64 = Base64.getEncoder().encodeToString(hostKey),
        streamId = "stream",
        viewportJson = "{}",
        auth = KeystoreBiometricAuth(Robolectric.buildActivity(FragmentActivity::class.java).setup().get()),
        sessionToken = token,
        deviceCertJson = "{}",
        refreshSessionToken = refresh,
    )

    /** Lets the background fetches and the main thread run until [condition] holds, for three seconds at most. */
    private fun waitUntil(condition: () -> Boolean) {
        val end = System.currentTimeMillis() + 3_000
        while (!condition() && System.currentTimeMillis() < end) {
            idle()
            Thread.sleep(5)
        }
        idle()
    }

    /** Lets the background work and the main thread finish, for a check that nothing happens. */
    private fun settle() {
        val end = System.currentTimeMillis() + 300
        while (System.currentTimeMillis() < end) {
            idle()
            Thread.sleep(5)
        }
    }
}
