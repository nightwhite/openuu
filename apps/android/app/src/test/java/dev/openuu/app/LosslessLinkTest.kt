package dev.openuu.app

import android.os.Handler
import android.os.Looper
import org.junit.Assert.assertEquals
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner

@RunWith(RobolectricTestRunner::class)
class LosslessLinkTest {
    private val sent = mutableListOf<Map<String, Any>>()

    private fun link(engine: LosslessEngine?) = LosslessLink(
        streamId = "stream",
        main = Handler(Looper.getMainLooper()),
        makeEngine = { engine },
        channelVersion = { 3 },
        sendControl = { sent.add(it) },
        sendScreen = {},
    )

    @Test
    fun withoutANativeEngineNothingIsAskedOfTheHost() {
        link(null).controlOpened()
        assertEquals(emptyList<Map<String, Any>>(), sent)
    }

    @Test
    fun withAnEngineTheHostIsAskedForTheChannelVersion() {
        val link = link(FakeLosslessEngine())
        link.controlOpened()
        assertEquals(listOf(mapOf("type" to "screen_codec", "version" to 3)), sent)
        link.close()
    }
}
