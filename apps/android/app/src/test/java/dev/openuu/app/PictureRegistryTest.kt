package dev.openuu.app

import android.os.Handler
import android.os.Looper
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf

@RunWith(RobolectricTestRunner::class)
class PictureRegistryTest {
    private companion object {
        const val STREAM_ID = "stream"
    }

    private val view = LosslessPictureView(RuntimeEnvironment.getApplication()) { _, _ -> }
    private val engine = FakeLosslessEngine()
    private val stream = LosslessPictureStream(
        engine = engine,
        main = Handler(Looper.getMainLooper()),
        show = { OpenuuVideoRegistry.offerPicture(STREAM_ID, it) },
        say = {},
    )

    init {
        OpenuuVideoRegistry.registerPictureView(STREAM_ID, view)
        OpenuuVideoRegistry.attachPictures(STREAM_ID, stream)
        // Outside a window the view refuses each picture, so the stream keeps asking: that is the case that must stop.
        stream.setTarget(true)
        stream.enable(true)
    }

    @After
    fun stop() {
        OpenuuVideoRegistry.unregisterPictureView(STREAM_ID, view)
        OpenuuVideoRegistry.detachPictures(STREAM_ID, stream)
        stream.close()
        eventually { engine.closed }
    }

    @Test
    fun aStreamWhoseViewIsUnregisteredMakesNoMorePictures() {
        stream.receive(byteArrayOf(1))
        eventually { engine.gives.contains(true) }
        OpenuuVideoRegistry.unregisterPictureView(STREAM_ID, view)
        settle()
        val given = engine.gives.count { it }
        settle()
        assertEquals(given, engine.gives.count { it })
    }

    private fun eventually(condition: () -> Boolean) {
        val until = System.currentTimeMillis() + 3_000
        while (!condition() && System.currentTimeMillis() < until) {
            shadowOf(Looper.getMainLooper()).idle()
            Thread.sleep(5)
        }
        shadowOf(Looper.getMainLooper()).idle()
        assertTrue(condition())
    }

    private fun settle() {
        repeat(20) {
            shadowOf(Looper.getMainLooper()).idle()
            Thread.sleep(5)
        }
        shadowOf(Looper.getMainLooper()).idle()
    }
}
