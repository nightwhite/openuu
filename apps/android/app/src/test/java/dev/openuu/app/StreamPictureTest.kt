package dev.openuu.app

import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Test
import org.webrtc.VideoFrame
import org.webrtc.VideoSink
import org.webrtc.VideoTrack

class StreamPictureTest {
    private class FakeTrack : VideoTrack(1L) {
        val sinks = mutableListOf<VideoSink>()
        override fun addSink(sink: VideoSink) {
            sinks.add(sink)
        }
        override fun removeSink(sink: VideoSink) {
            sinks.remove(sink)
        }
        fun play(frame: VideoFrame) = sinks.forEach { it.onFrame(frame) }
    }

    private val sizes = mutableListOf<String>()
    private val picture = StreamPicture(VideoSink { }) { stream, width, height -> sizes.add("$stream ${width}x$height") }

    /** The registry outlives a test. */
    @After
    fun clear() {
        picture.release()
        OpenuuVideoRegistry.detach("first")
        OpenuuVideoRegistry.detach("second")
    }

    /** The app forgets the size with every session, so the next one's is news even when it is the same. */
    @Test
    fun aNewStreamHearsTheSameSizeAgain() {
        val first = FakeTrack()
        val second = FakeTrack()
        OpenuuVideoRegistry.attachTrack("first", first)
        OpenuuVideoRegistry.attachTrack("second", second)

        picture.show("first")
        first.play(frameOf(1920, 1080))
        picture.show("second")
        second.play(frameOf(1920, 1080))

        assertEquals(listOf("first 1920x1080", "second 1920x1080"), sizes)
        assertEquals(0, first.sinks.size)
    }

    /** onAddStream and onAddTrack each hand over the same video, in a wrapper of its own. */
    @Test
    fun theSameVideoWrappedTwiceIsShownOnce() {
        val fromStream = FakeTrack()
        val fromReceiver = FakeTrack()
        picture.show("first")
        OpenuuVideoRegistry.attachTrack("first", fromStream)
        OpenuuVideoRegistry.attachTrack("first", fromReceiver)
        assertEquals(0, fromStream.sinks.size)
        assertEquals(1, fromReceiver.sinks.size)

        picture.release()
        assertEquals(0, fromReceiver.sinks.size)
    }

    /**
     * Fingers are placed on what is on screen, and the Mac may turn its picture with no video in between. A Mac from before
     * goes by the video's width when a finger scrolls, so a lossless picture of the same shape changes nothing.
     */
    @Test
    fun aLosslessPictureTellsOnlyAnotherShape() {
        val track = FakeTrack()
        OpenuuVideoRegistry.attachTrack("first", track)
        picture.show("first")
        track.play(frameOf(2268, 1472))
        picture.losslessSize(3024, 1964)
        picture.losslessSize(1964, 3024)
        picture.losslessSize(1964, 3024)
        track.play(frameOf(2268, 1472))
        assertEquals(listOf("first 2268x1472", "first 1964x3024", "first 2268x1472"), sizes)
    }

    /** Without any video yet, the lossless picture is what there is to go by. */
    @Test
    fun aLosslessPictureThatComesFirstTellsItsSize() {
        val track = FakeTrack()
        OpenuuVideoRegistry.attachTrack("first", track)
        picture.show("first")
        picture.losslessSize(2560, 1440)
        track.play(frameOf(1920, 1080))
        assertEquals(listOf("first 2560x1440", "first 1920x1080"), sizes)
    }

    /** Two pictures of one size are one size: the app is told it once. */
    @Test
    fun twoPicturesOfTheSameSizeAreTheSizeOnce() {
        val track = FakeTrack()
        OpenuuVideoRegistry.attachTrack("first", track)
        picture.show("first")
        track.play(frameOf(1920, 1080))
        track.play(frameOf(1920, 1080))
        assertEquals(listOf("first 1920x1080"), sizes)
    }
}
