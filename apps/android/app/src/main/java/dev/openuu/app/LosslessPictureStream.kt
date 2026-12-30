package dev.openuu.app

import android.graphics.Bitmap
import android.os.Handler
import java.util.concurrent.Executors
import java.util.concurrent.RejectedExecutionException
import java.util.concurrent.ScheduledExecutorService
import java.util.concurrent.ScheduledFuture
import java.util.concurrent.TimeUnit

/**
 * A picture the view is handed: the bitmap it was copied into, and the video frames shown when it was made. The view
 * gives it back exactly once: [release] when it stops showing it, [refuse] when it could not take it.
 */
internal class LosslessShown(
    val bitmap: Bitmap,
    val videoCount: Long,
    private val handBack: (refused: Boolean) -> Unit,
) {
    private var handedBack = false

    fun release() = giveBack(refused = false)

    fun refuse() = giveBack(refused = true)

    private fun giveBack(refused: Boolean) {
        if (handedBack) return
        handedBack = true
        handBack(refused)
    }
}

/**
 * The lossless picture of one session (contract C3). Frames arrive from WebRTC on any thread. Decoding, the turns and the
 * copies of pictures run on one worker thread, the only one that touches the engine. The main thread is handed each
 * picture the worker makes, in order, and gives it back when done. At most [SLOTS] pictures are out at a time, so a view
 * that is slow holds the worker back instead of a queue of old pictures building up.
 */
internal class LosslessPictureStream(
    private val engine: LosslessEngine,
    private val main: Handler,
    private val show: (LosslessShown) -> Boolean,
    private val counted: (videoCount: Long) -> Unit,
    private val say: (Map<String, Any>) -> Unit,
    private val nowNanos: () -> Long = System::nanoTime,
) {
    private val worker: ScheduledExecutorService =
        Executors.newSingleThreadScheduledExecutor { Thread(it, "openuu-screen") }

    // From here on, the worker thread only.
    private val slots = arrayOfNulls<Bitmap>(SLOTS)
    private val busy = BooleanArray(SLOTS)
    private var enabled = false
    private var hasTarget = false
    private var viewLost = false
    private var turnQueued = false
    private var timer: ScheduledFuture<*>? = null
    private var videoCount = 0L
    private var closed = false

    /** A frame or a piece of one, as it arrives. Any thread. */
    fun receive(bytes: ByteArray) = post {
        if (engine.message(bytes)) scheduleTurn()
    }

    /** A video frame was shown: a picture made before it is older from now on. Any thread. */
    fun videoShown() = post {
        videoCount++
        engine.videoShown()
        handCount()
        scheduleTurn()
    }

    /** Whether a view is attached where a picture can be shown. A view that is attached takes the count first. Any thread. */
    fun setTarget(available: Boolean) = post {
        hasTarget = available
        if (available) {
            viewLost = true
            handCount()
            scheduleTurn()
        }
    }

    /** Whether pictures are shown at all, which the host's answer decides. Any thread. */
    fun enable(on: Boolean) = post {
        enabled = on
        viewLost = true
        scheduleTurn()
    }

    /** Ends the stream: the engine is freed after what is queued, then the worker stops. Any thread. */
    fun close() = post {
        closed = true
        timer?.cancel(false)
        timer = null
        engine.close()
        worker.shutdown()
    }

    /** The count goes to the main thread behind the pictures handed over before it, so the view takes it in order. */
    private fun handCount() {
        val count = videoCount
        main.post { counted(count) }
    }

    private fun scheduleTurn() {
        if (turnQueued) return
        turnQueued = true
        post {
            turnQueued = false
            turn()
        }
    }

    private fun turn() {
        if (closed) return
        timer?.cancel(false)
        timer = null
        val now = nowNanos()
        val size = engine.pictureSize()
        val slot = if (enabled && hasTarget && size != null) freeSlot(size.first, size.second) else null
        val target = slot?.let { slots[it] }
        val result = engine.turn(target, viewLost, now)
        viewLost = false
        if (slot != null && target != null && result.gave) hand(slot, target)
        result.ack?.let { seq -> tell(mapOf("type" to "screen_ack", "seq" to seq)) }
        result.resend?.let { (first, last) ->
            tell(mapOf("type" to "screen_resend", "first" to first, "last" to last))
        }
        if (result.restart) tell(mapOf("type" to "screen_restart"))
        schedule(engine.nextTurn(now))
    }

    private fun hand(slot: Int, bitmap: Bitmap) {
        busy[slot] = true
        val shown = LosslessShown(bitmap, videoCount) { refused ->
            post {
                if (refused) pictureRefused(slot) else pictureReleased(slot)
            }
        }
        main.post {
            if (!show(shown)) shown.refuse()
        }
    }

    private fun pictureReleased(slot: Int) {
        busy[slot] = false
        scheduleTurn()
    }

    private fun pictureRefused(slot: Int) {
        busy[slot] = false
        viewLost = true
        schedule(REFUSED_RETRY_SECONDS)
    }

    /** A slot that is not out, with a bitmap of the picture's size; null when every slot is out. */
    private fun freeSlot(width: Int, height: Int): Int? {
        for (slot in busy.indices) {
            if (busy[slot]) continue
            val bitmap = slots[slot]
            if (bitmap == null || bitmap.width != width || bitmap.height != height) {
                slots[slot] = Bitmap.createBitmap(width, height, Bitmap.Config.ARGB_8888)
            }
            return slot
        }
        return null
    }

    private fun schedule(afterSeconds: Double?) {
        timer?.cancel(false)
        timer = null
        if (afterSeconds == null) return
        val millis = (afterSeconds * 1000.0).toLong().coerceAtLeast(1L)
        timer = worker.schedule(Runnable { turn() }, millis, TimeUnit.MILLISECONDS)
    }

    private fun tell(message: Map<String, Any>) {
        main.post { say(message) }
    }

    private fun post(task: () -> Unit) {
        try {
            worker.execute { task() }
        } catch (rejected: RejectedExecutionException) {
            // Closed: what is still on its way has nothing left to do.
        }
    }

    companion object {
        /** Pictures out at once: one on the view and one waiting for it. */
        const val SLOTS = 2

        /** A view that refused a picture is offered it again after this. */
        const val REFUSED_RETRY_SECONDS = 0.02
    }
}
