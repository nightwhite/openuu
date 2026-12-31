package dev.openuu.app

import android.os.Handler
import android.os.Looper
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows.shadowOf

@RunWith(RobolectricTestRunner::class)
class LosslessPictureStreamTest {
    private val engine = FakeLosslessEngine()
    private val shown = mutableListOf<LosslessShown>()
    private val said = mutableListOf<Map<String, Any>>()
    private val counts = mutableListOf<Long>()
    private var accepting = true
    private var attempts = 0
    private val stream = LosslessPictureStream(
        engine = engine,
        main = Handler(Looper.getMainLooper()),
        show = { picture ->
            attempts++
            if (accepting) shown.add(picture)
            accepting
        },
        counted = { counts.add(it) },
        say = { said.add(it) },
    )

    @After
    fun stop() {
        stream.close()
        eventually { engine.closed }
    }

    /** Lets the worker and the main thread run until [condition] holds: each is waited for in turn, not by a fixed delay. */
    private fun eventually(condition: () -> Boolean) {
        val until = System.currentTimeMillis() + 3_000
        while (!condition() && System.currentTimeMillis() < until) {
            shadowOf(Looper.getMainLooper()).idle()
            Thread.sleep(5)
        }
        shadowOf(Looper.getMainLooper()).idle()
        assertTrue(condition())
    }

    /** Lets what is queued run for a while, for the cases where nothing is expected to happen. */
    private fun settle() {
        repeat(20) {
            shadowOf(Looper.getMainLooper()).idle()
            Thread.sleep(5)
        }
        shadowOf(Looper.getMainLooper()).idle()
    }

    @Test
    fun aPictureIsHandedToTheViewWhenItIsMade() {
        stream.enable(true)
        stream.setTarget(true)
        stream.receive(byteArrayOf(1))
        eventually { shown.size == 1 }
        assertEquals(4, shown[0].bitmap.width)
        assertEquals(2, shown[0].bitmap.height)
        assertEquals(0L, shown[0].videoCount)
    }

    @Test
    fun aPictureTheViewRefusesIsGivenAgain() {
        accepting = false
        stream.enable(true)
        stream.setTarget(true)
        stream.receive(byteArrayOf(1))
        eventually { attempts >= 2 }
        accepting = true
        eventually { shown.size == 1 }
    }

    /** Each frame gets a turn of its own here: frames that arrive in one burst are turned into a single picture. */
    @Test
    fun atMostTwoPicturesAreOutAtOnceAndAReleasedOneIsGivenAgain() {
        stream.enable(true)
        stream.setTarget(true)
        repeat(3) {
            stream.receive(byteArrayOf(it.toByte()))
            settle()
        }
        assertEquals(2, shown.size)
        shown[0].release()
        eventually { shown.size == 3 }
    }

    @Test
    fun aPictureCarriesTheVideoFramesShownBeforeIt() {
        stream.enable(true)
        stream.setTarget(true)
        stream.receive(byteArrayOf(1))
        eventually { shown.size == 1 }
        stream.videoShown()
        stream.receive(byteArrayOf(2))
        eventually { shown.size == 2 }
        assertEquals(0L, shown[0].videoCount)
        assertEquals(1L, shown[1].videoCount)
    }

    /** A view that is attached takes the stream's count at once, so a stream that starts again at 0 is not refused. */
    @Test
    fun aViewIsToldTheStreamsCountWhenItIsAttached() {
        stream.setTarget(true)
        settle()
        assertEquals(listOf(0L), counts)
    }

    /** Each video frame shown hands its new count over, in the order the frames came. */
    @Test
    fun eachVideoFrameHandsItsNewCountOver() {
        stream.setTarget(true)
        stream.videoShown()
        stream.videoShown()
        settle()
        assertEquals(listOf(0L, 1L, 2L), counts)
    }

    @Test
    fun nothingIsShownBeforeTheHostHasAgreed() {
        stream.setTarget(true)
        stream.receive(byteArrayOf(1))
        eventually { engine.frames == 1 }
        settle()
        assertTrue(shown.isEmpty())
    }

    @Test
    fun anAckIsSaidToTheHostOnTheStream() {
        engine.ack = 7
        stream.receive(byteArrayOf(1))
        eventually { said.isNotEmpty() }
        assertEquals(mapOf("type" to "screen_ack", "seq" to 7L), said[0])
    }

    @Test
    fun closingFreesTheEngine() {
        stream.close()
        eventually { engine.closed }
    }
}
