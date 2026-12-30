package dev.openuu.app

import android.os.Looper
import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Test
import org.junit.runner.RunWith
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
import java.time.Duration
import java.util.Base64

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

/** A connection that completes each description at once, as the real one does for these steps. */
private class FakeConnection(val observer: PeerConnection.Observer) :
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
        observer.onCreateSuccess(SessionDescription(SessionDescription.Type.OFFER, OFFER_SDP))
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

    private fun client(turnUrls: List<String> = listOf("turns:turn.example.com:5349")) =
        WebRtcClient(RuntimeEnvironment.getApplication(), { statuses.add(it) }, { messages.add(it) }).apply {
            createPeerConnection = { _, observer -> FakeConnection(observer).also { connections.add(it) } }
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
}
