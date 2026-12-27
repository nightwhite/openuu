package dev.openuu.app

import org.junit.Assert.assertEquals
import org.junit.Test
import org.webrtc.VideoFrame
import org.webrtc.VideoSink

class PictureSizeSinkTest {
    private class Pixels(private val width: Int, private val height: Int) : VideoFrame.Buffer {
        override fun getWidth() = width
        override fun getHeight() = height
        override fun toI420(): VideoFrame.I420Buffer = error("not drawn here")
        override fun retain() {}
        override fun release() {}
        override fun cropAndScale(x: Int, y: Int, w: Int, h: Int, scaleWidth: Int, scaleHeight: Int): VideoFrame.Buffer =
            error("not drawn here")
    }

    private fun frame(width: Int, height: Int, rotation: Int = 0) = VideoFrame(Pixels(width, height), rotation, 0L)

    private val drawn = mutableListOf<VideoFrame>()
    private val sizes = mutableListOf<Pair<Int, Int>>()
    private val renderer = VideoSink { drawn.add(it) }
    private fun sink() = PictureSizeSink(renderer) { width, height -> sizes.add(width to height) }

    @Test
    fun saysASizeOnceAndAgainOnlyWhenItChanges() {
        val sink = sink()
        sink.onFrame(frame(2560, 1440))
        sink.onFrame(frame(2560, 1440))
        sink.onFrame(frame(1170, 2532))
        assertEquals(listOf(2560 to 1440, 1170 to 2532), sizes)
        assertEquals(3, drawn.size)
    }

    @Test
    fun saysTheSizeAsItIsDrawn() {
        sink().onFrame(frame(1920, 1080, rotation = 90))
        assertEquals(listOf(1080 to 1920), sizes)
    }

    /** The app forgets the size with every session, so the next one's is news even when it is the same. */
    @Test
    fun aNewStreamHearsTheSameSizeAgain() {
        sink().onFrame(frame(1920, 1080))
        sink().onFrame(frame(1920, 1080))
        assertEquals(listOf(1920 to 1080, 1920 to 1080), sizes)
    }
}
