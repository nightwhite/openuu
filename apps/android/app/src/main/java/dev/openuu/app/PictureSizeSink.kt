package dev.openuu.app

import org.webrtc.VideoFrame
import org.webrtc.VideoSink

/** Passes frames on to [renderer], says each one was shown through [onShown], and says the size of each one as drawn. */
internal class PictureSizeSink(
    private val renderer: VideoSink,
    private val onShown: () -> Unit = {},
    private val onSize: (width: Int, height: Int) -> Unit,
) : VideoSink {
    override fun onFrame(frame: VideoFrame) {
        renderer.onFrame(frame)
        onShown()
        onSize(frame.rotatedWidth, frame.rotatedHeight)
    }
}
