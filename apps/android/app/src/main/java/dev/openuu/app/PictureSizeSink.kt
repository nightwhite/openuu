package dev.openuu.app

import org.webrtc.VideoFrame
import org.webrtc.VideoSink

/**
 * Passes frames on to [renderer], says each one was shown through [onShown], and says their size as drawn: with the first
 * one, then when it changes.
 */
internal class PictureSizeSink(
    private val renderer: VideoSink,
    private val onShown: () -> Unit = {},
    private val onSize: (width: Int, height: Int) -> Unit,
) : VideoSink {
    private var width = 0
    private var height = 0

    override fun onFrame(frame: VideoFrame) {
        renderer.onFrame(frame)
        onShown()
        if (frame.rotatedWidth == width && frame.rotatedHeight == height) return
        width = frame.rotatedWidth
        height = frame.rotatedHeight
        onSize(width, height)
    }
}
