package dev.rsdesk.app

import android.graphics.Color
import android.view.View
import com.longbridge.nsh.NshComponent
import com.longbridge.nsh.NshComponentContext
import org.webrtc.EglBase
import org.webrtc.RendererCommon
import org.webrtc.SurfaceViewRenderer
import org.webrtc.VideoTrack
import java.util.concurrent.ConcurrentHashMap

object RsdeskVideoRegistry {
    private val renderers = ConcurrentHashMap<String, SurfaceViewRenderer>()
    private val tracks = ConcurrentHashMap<String, VideoTrack>()
    val eglBase: EglBase by lazy { EglBase.create() }

    fun registerRenderer(streamId: String, renderer: SurfaceViewRenderer) {
        if (streamId.isEmpty()) return
        renderers[streamId] = renderer
        tracks[streamId]?.addSink(renderer)
    }

    fun attachTrack(streamId: String, track: VideoTrack) {
        tracks[streamId] = track
        renderers[streamId]?.let { renderer ->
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

    fun unregisterRenderer(streamId: String, renderer: SurfaceViewRenderer) {
        tracks[streamId]?.removeSink(renderer)
        renderers.remove(streamId, renderer)
    }
}

class RsdeskVideoComponent(private val context: NshComponentContext) : NshComponent {
    private val surfaceView = SurfaceViewRenderer(context.context).apply {
        setBackgroundColor(Color.rgb(18, 21, 31))
        init(RsdeskVideoRegistry.eglBase.eglBaseContext, null)
        setScalingType(RendererCommon.ScalingType.SCALE_ASPECT_FIT)
        setEnableHardwareScaler(true)
        setZOrderMediaOverlay(false)
    }
    private var streamId: String = ""

    override fun view(): View = surfaceView

    override fun setProp(name: String, value: Any?) {
        if (name == "streamId" && value is String) {
            if (streamId.isNotEmpty() && streamId != value) {
                RsdeskVideoRegistry.unregisterRenderer(streamId, surfaceView)
            }
            streamId = value
            RsdeskVideoRegistry.registerRenderer(streamId, surfaceView)
        }
    }

    override fun destroy() {
        if (streamId.isNotEmpty()) {
            RsdeskVideoRegistry.unregisterRenderer(streamId, surfaceView)
        }
        surfaceView.release()
    }
}
