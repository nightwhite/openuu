package dev.openuu.app

import org.junit.Assert.assertEquals
import org.junit.Test
import java.util.Base64

class HandshakeOfferTest {
    private val emptyJson = "{}".toByteArray()

    @Test
    fun theLineComesRightAfterTheTimeLine() {
        val sdp = "v=0\r\no=- 1 2 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\n"
        val expected = "v=0\r\no=- 1 2 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\na=openuu-handshake:e30=\r\n" +
            "m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n"
        assertEquals(expected, HandshakeOffer.withHandshake(sdp, emptyJson))
    }

    @Test
    fun anOfferWithoutATimeLineIsSentAsItIs() {
        val sdp = "v=0\r\ns=-\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\n"
        assertEquals(sdp, HandshakeOffer.withHandshake(sdp, emptyJson))
    }

    @Test
    fun aTimeLineAfterTheMediaIsNotTheSessionsOne() {
        val sdp = "v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\nt=0 0\r\n"
        assertEquals(sdp, HandshakeOffer.withHandshake(sdp, emptyJson))
    }

    @Test
    fun theLineHoldsTheStandardBase64OfTheJson() {
        val message = """{"type":"handshake","device_id":"d","platform":"android","viewport":{}}"""
        val sdp = HandshakeOffer.withHandshake("t=0 0\r\n", message.toByteArray())
        val encoded = sdp.lines().single { it.startsWith("a=openuu-handshake:") }.removePrefix("a=openuu-handshake:")
        assertEquals(message, String(Base64.getDecoder().decode(encoded)))
    }
}
