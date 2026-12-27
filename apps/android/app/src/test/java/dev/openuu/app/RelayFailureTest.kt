package dev.openuu.app

import android.os.Looper
import org.junit.Assert.assertEquals
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.webrtc.PeerConnection
import java.time.Duration

@RunWith(RobolectricTestRunner::class)
class RelayFailureTest {
    private val statuses = mutableListOf<Map<String, Any>>()
    private val cutOff = "连接已中断，请重新连接"
    private val relayFailed = "中继连接失败，请检查网络后重试"

    private fun client(turnUrls: List<String> = listOf("turns:turn.example.com:5349")) =
        WebRtcClient(RuntimeEnvironment.getApplication(), { statuses.add(it) }, {}).apply {
            iceController = AndroidIcePolicyController(listOf("stun:stun.example.com:3478"), turnUrls)
        }

    /** A client past its direct attempt: what fails now is the relay. */
    private fun clientOnRelay() = client().apply { iceController!!.escalateToRelayAfterDirectFailure() }

    private fun advance(seconds: Long) = shadowOf(Looper.getMainLooper()).idleFor(Duration.ofSeconds(seconds))

    private fun said() = statuses.map { it["phase"] to it["reason"] }

    @Test
    fun aRelayThatFailsEndsTheSessionWithAReason() {
        clientOnRelay().escalateToRelayIfNeeded(0)
        assertEquals(listOf("failed" to relayFailed), said())
    }

    @Test
    fun aRelayThatNeverConnectsIsGivenUpInTime() {
        clientOnRelay().armProbeTimeout(0, AndroidIcePolicy.RELAY)
        advance(14)
        assertEquals(emptyList<Any>(), said())
        advance(2)
        assertEquals(listOf("failed" to relayFailed), said())
    }

    @Test
    fun theDirectAttemptsTimerDoesNotCutTheRelayShort() {
        val client = clientOnRelay()
        client.armProbeTimeout(0, AndroidIcePolicy.ALL)
        advance(3)
        client.armProbeTimeout(0, AndroidIcePolicy.RELAY)
        advance(10)
        assertEquals(emptyList<Any>(), said())
    }

    @Test
    fun aRelayThatConnectedInTimeIsLeftAlone() {
        val client = clientOnRelay()
        client.armProbeTimeout(0, AndroidIcePolicy.RELAY)
        client.reportConnected(0)
        advance(20)
        assertEquals(listOf("connected" to null), said())
    }

    @Test
    fun aDirectPathThatWorksIsNotSwitchedToTheRelay() {
        // Without a relay, leaving the direct path shows as the end of the session.
        val client = client(turnUrls = emptyList())
        client.armProbeTimeout(0, AndroidIcePolicy.ALL)
        client.onIceState(0, PeerConnection.IceConnectionState.CONNECTED)
        advance(20)
        assertEquals(emptyList<Any>(), said())
    }

    @Test
    fun aRelayPathThatWorksMayOpenItsControlChannelLate() {
        val client = clientOnRelay()
        client.armProbeTimeout(0, AndroidIcePolicy.RELAY)
        client.onIceState(0, PeerConnection.IceConnectionState.COMPLETED)
        advance(20)
        assertEquals(emptyList<Any>(), said())
        // The deadline is gone, a path that then fails still ends the session.
        client.onIceState(0, PeerConnection.IceConnectionState.FAILED)
        assertEquals(listOf("failed" to relayFailed), said())
    }

    @Test
    fun aRelayedSessionThatDropsSaysItWasCutOff() {
        val client = clientOnRelay()
        client.reportConnected(0)
        client.escalateToRelayIfNeeded(0)
        assertEquals(listOf("connected" to null, "failed" to cutOff), said())
    }

    @Test
    fun aFailureWithoutARelayClosesTheSession() {
        val client = client(turnUrls = emptyList())
        client.escalateToRelayIfNeeded(0)
        client.escalateToRelayIfNeeded(0)
        assertEquals(listOf("failed" to "未配置中继服务器，且当前网络无法直连"), said())
    }
}
