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
import kotlin.math.abs

internal object OpenuuVideoRegistry {
    private val renderers = ConcurrentHashMap<String, VideoSink>()
    private val tracks = ConcurrentHashMap<String, VideoTrack>()
    private val pictureViews = ConcurrentHashMap<String, LosslessPictureView>()
    private val pictureStreams = ConcurrentHashMap<String, LosslessPictureStream>()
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

    fun registerPictureView(streamId: String, view: LosslessPictureView) {
        if (streamId.isEmpty()) return
        pictureViews[streamId] = view
        pictureStreams[streamId]?.setTarget(view.isAttachedToWindow)
    }

    /** Without a view registered the stream makes no picture for it, or it would be refused and asked again without end. */
    fun unregisterPictureView(streamId: String, view: LosslessPictureView) {
        if (!pictureViews.remove(streamId, view)) return
        view.hide()
        pictureStreams[streamId]?.setTarget(false)
    }

    fun attachPictures(streamId: String, stream: LosslessPictureStream) {
        pictureStreams[streamId] = stream
        stream.setTarget(pictureViews[streamId]?.isAttachedToWindow == true)
    }

    fun detachPictures(streamId: String, stream: LosslessPictureStream) {
        if (pictureStreams.remove(streamId, stream)) pictureViews[streamId]?.hide()
    }

    /** The picture of the stream for its view: false when there is no view to take it. */
    fun offerPicture(streamId: String, picture: LosslessShown): Boolean =
        pictureViews[streamId]?.offer(picture) == true

    fun hidePictures(streamId: String) {
        pictureViews[streamId]?.hide()
    }

    /** The count of video frames the stream has shown, handed over on the main thread with each change. */
    fun videoCounted(streamId: String, videoCount: Long) {
        pictureViews[streamId]?.takeCount(videoCount)
    }

    /** A video frame of the stream was shown, which makes any picture made before it older. Any thread. */
    fun videoShown(streamId: String) {
        pictureStreams[streamId]?.videoShown()
    }

    /** A picture view attached or detached: its stream may show pictures where it is attached. */
    fun pictureAttachChanged(view: LosslessPictureView) {
        for ((streamId, registered) in pictureViews) {
            if (registered === view) pictureStreams[streamId]?.setTarget(view.isAttachedToWindow)
        }
    }
}

/**
 * One stream after the other on [renderer], each telling the size of its picture. The video and the lossless picture both
 * give sizes, from different threads, and a size is told only when it differs from the one told last. A Mac from before goes
 * by the video's width when a finger scrolls, so of the lossless picture only another shape is told.
 */
internal class StreamPicture(
    private val renderer: VideoSink,
    private val lossless: LosslessPictureView? = null,
    private val onPictureSize: (streamId: String, width: Int, height: Int) -> Unit,
) {
    private var streamId = ""
    private var sink: VideoSink? = null
    private var told: Triple<String, Int, Int>? = null

    fun show(id: String) {
        if (id == streamId) return
        release()
        streamId = id
        forgetSize()
        sink = PictureSizeSink(renderer, onShown = { OpenuuVideoRegistry.videoShown(id) }) { width, height ->
            tell(id, width, height)
        }.also { OpenuuVideoRegistry.registerRenderer(id, it) }
        lossless?.let { OpenuuVideoRegistry.registerPictureView(id, it) }
    }

    fun release() {
        sink?.let { OpenuuVideoRegistry.unregisterRenderer(streamId, it) }
        sink = null
        lossless?.let { OpenuuVideoRegistry.unregisterPictureView(streamId, it) }
    }

    fun losslessSize(width: Int, height: Int) {
        if (streamId.isNotEmpty()) tell(streamId, width, height, lossless = true)
    }

    @Synchronized
    private fun tell(id: String, width: Int, height: Int, lossless: Boolean = false) {
        val size = Triple(id, width, height)
        if (size == told || lossless && told?.let { sameShape(it.second, it.third, width, height) } == true) return
        told = size
        onPictureSize(id, width, height)
    }

    /** The sides of a picture that was scaled are rounded. */
    private fun sameShape(width: Int, height: Int, otherWidth: Int, otherHeight: Int): Boolean {
        val across = width.toLong() * otherHeight
        return abs(across - otherWidth.toLong() * height) < across / 100
    }

    /** A new stream tells its size even when it is the size of the stream before. */
    @Synchronized
    private fun forgetSize() {
        told = null
    }
}

/**
 * Holds the renderer at the size of its picture, centred, with bars around it. Given an exact size, as NSH gives a
 * component, a renderer fills it and crops the picture whatever its scaling type. The lossless picture, when there is one,
 * covers the box and is drawn at the same place.
 */
internal class LetterboxLayout(context: Context, renderer: View, picture: View? = null) : FrameLayout(context) {
    init {
        // The bars are drawn here: a background on a SurfaceView is painted over its picture.
        setBackgroundColor(Color.rgb(18, 21, 31))
        addView(renderer, LayoutParams(LayoutParams.WRAP_CONTENT, LayoutParams.WRAP_CONTENT, Gravity.CENTER))
        picture?.let { addView(it, LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.MATCH_PARENT)) }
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
    private val pictureView = LosslessPictureView(context.context) { width, height -> reportLosslessSize(width, height) }
    private val box = LetterboxLayout(context.context, surfaceView, pictureView)
    private val picture = StreamPicture(surfaceView, pictureView, onPictureSize)

    override fun view(): View = box

    override fun setProp(name: String, value: Any?) {
        if (name == "streamId" && value is String) picture.show(value)
    }

    override fun destroy() {
        picture.release()
        pictureView.hide()
        surfaceView.release()
    }

    private fun reportLosslessSize(width: Int, height: Int): Unit = picture.losslessSize(width, height)
}
