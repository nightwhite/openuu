package dev.openuu.app

import org.junit.Assert.assertEquals
import org.junit.Test
import org.webrtc.VideoFrame
import org.webrtc.VideoSink

private class Pixels(private val width: Int, private val height: Int) : VideoFrame.Buffer {
    override fun getWidth() = width
    override fun getHeight() = height
    override fun toI420(): VideoFrame.I420Buffer = error("not drawn here")
    override fun retain() {}
    override fun release() {}
    override fun cropAndScale(x: Int, y: Int, w: Int, h: Int, scaleWidth: Int, scaleHeight: Int): VideoFrame.Buffer =
        error("not drawn here")
}

/** A decoded frame with only a size: nothing here draws it. */
internal fun frameOf(width: Int, height: Int, rotation: Int = 0) = VideoFrame(Pixels(width, height), rotation, 0L)

class PictureSizeSinkTest {
    private val drawn = mutableListOf<VideoFrame>()
    private val sizes = mutableListOf<Pair<Int, Int>>()
    private val renderer = VideoSink { drawn.add(it) }
    private fun sink() = PictureSizeSink(renderer) { width, height -> sizes.add(width to height) }

    @Test
    fun saysASizeOnceAndAgainOnlyWhenItChanges() {
        val sink = sink()
        sink.onFrame(frameOf(2560, 1440))
        sink.onFrame(frameOf(2560, 1440))
        sink.onFrame(frameOf(1170, 2532))
        assertEquals(listOf(2560 to 1440, 1170 to 2532), sizes)
        assertEquals(3, drawn.size)
    }

    @Test
    fun saysTheSizeAsItIsDrawn() {
        sink().onFrame(frameOf(1920, 1080, rotation = 90))
        assertEquals(listOf(1080 to 1920), sizes)
    }

    @Test
    fun saysThatEveryFrameWasShown() {
        var shown = 0
        val counting = PictureSizeSink(renderer, onShown = { shown++ }) { _, _ -> }
        counting.onFrame(frameOf(2, 2))
        counting.onFrame(frameOf(2, 2))
        assertEquals(2, shown)
    }
}
