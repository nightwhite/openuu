package dev.openuu.app

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.webrtc.DataChannel
import java.nio.ByteBuffer
import java.nio.charset.StandardCharsets

/** Robolectric, because the org.json of plain unit tests only throws. */
@RunWith(RobolectricTestRunner::class)
class ControlMessagesTest {
    private fun frame(text: String, binary: Boolean) =
        DataChannel.Buffer(ByteBuffer.wrap(text.toByteArray(StandardCharsets.UTF_8)), binary)

    /** hostd sends its JSON with `send`, which makes binary frames. */
    @Test
    fun readsTheHostsBinaryFrames() {
        val message = controlMessageOf(frame("""{"type":"path_report","relayed":true}""", binary = true))
        assertEquals("path_report", message?.getString("type"))
    }

    @Test
    fun readsTextFramesToo() {
        val message = controlMessageOf(frame("""{"type":"session_locked","locked":true}""", binary = false))
        assertEquals("session_locked", message?.getString("type"))
    }

    @Test
    fun readsTheHostsPrivacyScreenAnswer() {
        val message = controlMessageOf(frame("""{"type":"privacy_screen","enabled":true}""", binary = true))
        assertEquals("privacy_screen", message?.getString("type"))
        assertEquals(true, message?.getBoolean("enabled"))
    }

    @Test
    fun ignoresAFrameThatHoldsNoMessage() {
        assertNull(controlMessageOf(frame("not json", binary = true)))
        assertNull(controlMessageOf(frame("", binary = true)))
    }
}
