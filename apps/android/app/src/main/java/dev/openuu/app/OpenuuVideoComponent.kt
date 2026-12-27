package dev.openuu.app

import android.content.Context
import android.graphics.Color
import android.view.Gravity
import android.view.View
import android.widget.FrameLayout
import com.longbridge.nsh.NshComponent
import com.longbridge.nsh.NshComponentContext
import org.webrtc.EglBase
import org.webrtc.RendererCommon
import org.webrtc.SurfaceViewRenderer
import org.webrtc.VideoSink
import org.webrtc.VideoTrack
import java.util.concurrent.ConcurrentHashMap

object OpenuuVideoRegistry {
    private val renderers = ConcurrentHashMap<String, VideoSink>()
    private val tracks = ConcurrentHashMap<String, VideoTrack>()
    val eglBase: EglBase by lazy { EglBase.create() }

    fun registerRenderer(streamId: String, renderer: VideoSink) {
        if (streamId.isEmpty()) return
        renderers[streamId] = renderer
        tracks[streamId]?.addSink(renderer)
    }

    fun attachTrack(streamId: String, track: VideoTrack) {
        val previous = tracks.put(streamId, track)
        renderers[streamId]?.let { renderer ->
            // The same video arrives twice, wrapped twice, and each wrapper removes only what it added.
            previous?.removeSink(renderer)
            track.addSink(renderer)
        }
    }

    fun detach(streamId: String) {
        val track = tracks.remove(streamId)
        val renderer = renderers[streamId]
        if (track != null && renderer != null) {
            track.removeSink(renderer)
        }
    }

    fun unregisterRenderer(streamId: String, renderer: VideoSink) {
        tracks[streamId]?.removeSink(renderer)
        renderers.remove(streamId, renderer)
    }
}

/** One stream after the other on [renderer], each telling the size of its picture. */
internal class StreamPicture(
    private val renderer: VideoSink,
    private val onPictureSize: (streamId: String, width: Int, height: Int) -> Unit,
) {
    private var streamId = ""
    private var sink: VideoSink? = null

    fun show(id: String) {
        if (id == streamId) return
        release()
        streamId = id
        // A sink for each stream: the app forgot the last size, so this one's is news even when it is the same.
        sink = PictureSizeSink(renderer) { width, height -> onPictureSize(id, width, height) }
            .also { OpenuuVideoRegistry.registerRenderer(id, it) }
    }

    fun release() {
        sink?.let { OpenuuVideoRegistry.unregisterRenderer(streamId, it) }
    }
}

/**
 * Holds the renderer at the size of its picture, centred, with bars around it. Given an exact size, as NSH gives a
 * component, a renderer fills it and crops the picture whatever its scaling type.
 */
internal class LetterboxLayout(context: Context, renderer: View) : FrameLayout(context) {
    init {
        // The bars are drawn here: a background on a SurfaceView is painted over its picture.
        setBackgroundColor(Color.rgb(18, 21, 31))
        addView(renderer, LayoutParams(LayoutParams.WRAP_CONTENT, LayoutParams.WRAP_CONTENT, Gravity.CENTER))
    }
}

class OpenuuVideoComponent(
    context: NshComponentContext,
    onPictureSize: (streamId: String, width: Int, height: Int) -> Unit,
) : NshComponent {
    private val surfaceView = SurfaceViewRenderer(context.context).apply {
        init(OpenuuVideoRegistry.eglBase.eglBaseContext, null)
        setScalingType(RendererCommon.ScalingType.SCALE_ASPECT_FIT)
        setEnableHardwareScaler(true)
        setZOrderMediaOverlay(false)
    }
    private val box = LetterboxLayout(context.context, surfaceView)
    private val picture = StreamPicture(surfaceView, onPictureSize)

    override fun view(): View = box

    override fun setProp(name: String, value: Any?) {
        if (name == "streamId" && value is String) picture.show(value)
    }

    override fun destroy() {
        picture.release()
        surfaceView.release()
    }
}
