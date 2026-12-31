package dev.openuu.app

import java.util.Base64

/**
 * The handshake a controller puts into its offer (contract C1): one session-level line right after the `t=` line,
 * holding the standard base64 of the handshake message's JSON. The host takes it only for the device it has
 * authenticated, and the control channel stays the authority, so this is an early copy and nothing more.
 */
internal object HandshakeOffer {
    private const val PREFIX = "a=openuu-handshake:"

    /** The offer with the handshake's line added, or the offer as it is when it has no `t=` line before its media. */
    fun withHandshake(sdp: String, handshakeJson: ByteArray): String {
        var start = 0
        while (start < sdp.length) {
            val newline = sdp.indexOf('\n', start)
            if (newline < 0) break
            val end = newline + 1
            val line = sdp.substring(start, end)
            if (line.startsWith("m=")) break
            if (line.startsWith("t=")) {
                val handshake = PREFIX + Base64.getEncoder().encodeToString(handshakeJson) + "\r\n"
                return sdp.substring(0, end) + handshake + sdp.substring(end)
            }
            start = end
        }
        return sdp
    }
}
