package dev.openuu.app

import android.app.Activity
import android.os.Handler
import android.os.Looper
import android.view.View
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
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
        counted = { OpenuuVideoRegistry.videoCounted(STREAM_ID, it) },
        say = {},
    )
    private var laterStream: LosslessPictureStream? = null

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
        laterStream?.let {
            OpenuuVideoRegistry.detachPictures(STREAM_ID, it)
            it.close()
        }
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

    /**
     * The view is in a window, as the app has it: only there is a picture taken. A frame of the old stream hides the picture
     * the view had, and a new stream starts its count again at 0, so its first picture must be taken.
     */
    @Test
    fun aNewStreamsPictureIsTakenAfterTheOldStreamShowedAFrame() {
        Robolectric.buildActivity(Activity::class.java).setup().get().setContentView(view)
        stream.receive(byteArrayOf(1))
        assertTrue("the old stream's picture is shown", until { view.visibility == View.VISIBLE })
        // The old stream makes no picture after the frame, so the frame alone is what hides the picture.
        stream.enable(false)
        OpenuuVideoRegistry.videoShown(STREAM_ID)
        assertTrue("a frame of the old stream hides its picture", until { view.visibility == View.GONE })

        OpenuuVideoRegistry.detachPictures(STREAM_ID, stream)
        stream.close()
        val next = LosslessPictureStream(
            engine = FakeLosslessEngine(),
            main = Handler(Looper.getMainLooper()),
            show = { OpenuuVideoRegistry.offerPicture(STREAM_ID, it) },
            counted = { OpenuuVideoRegistry.videoCounted(STREAM_ID, it) },
            say = {},
        )
        laterStream = next
        OpenuuVideoRegistry.attachPictures(STREAM_ID, next)
        next.enable(true)
        next.receive(byteArrayOf(1))
        assertTrue("the new stream's first picture is taken", until { view.visibility == View.VISIBLE })
    }

    /** Waits, for three seconds at most, until [condition] holds: true when it does. */
    private fun until(condition: () -> Boolean): Boolean {
        val end = System.currentTimeMillis() + 3_000
        while (!condition() && System.currentTimeMillis() < end) {
            shadowOf(Looper.getMainLooper()).idle()
            Thread.sleep(5)
        }
        shadowOf(Looper.getMainLooper()).idle()
        return condition()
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
