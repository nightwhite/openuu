package dev.openuu.app

import android.graphics.Bitmap

/** What one turn of the lossless stream made of its events: whether a picture was copied, and what the host is told. */
internal class LosslessTurn(
    val gave: Boolean,
    val ack: Long?,
    val resend: Pair<Long, Long>?,
    val restart: Boolean,
)

/** The lossless stream of one session as the stream uses it. Only the stream's worker thread calls it. */
internal interface LosslessEngine {
    /** A frame or a piece of one. True when it completed a frame, which is then taken in. */
    fun message(bytes: ByteArray): Boolean

    fun videoShown()

    /** One turn. The picture is copied into [target] when it is given, which needs a bitmap of the picture's size. */
    fun turn(target: Bitmap?, viewLost: Boolean, nowNanos: Long): LosslessTurn

    /** The picture's width and height, or null before the first frame. */
    fun pictureSize(): Pair<Int, Int>?

    /** Seconds until the next turn is due even if nothing arrives, or null when none is. */
    fun nextTurn(nowNanos: Long): Double?

    fun close()
}

/** The engine of `libopenuu_screen_jni`: one session per handle, freed once. */
internal class NativeLosslessEngine private constructor(private var handle: Long) : LosslessEngine {
    private val out = IntArray(OUT_SIZE)

    override fun message(bytes: ByteArray): Boolean = ScreenNative.sideMessage(handle, bytes)

    override fun videoShown() = ScreenNative.sideVideoShown(handle)

    override fun turn(target: Bitmap?, viewLost: Boolean, nowNanos: Long): LosslessTurn {
        // The host is asked to send lost frames again, so the keyframe an older stream needs is never asked for.
        val gave = ScreenNative.sideTurn(handle, target, viewLost, true, nowNanos, out)
        return LosslessTurn(
            gave = gave,
            ack = if (out[1] != 0) unsigned(out[2]) else null,
            resend = if (out[3] != 0) unsigned(out[4]) to unsigned(out[5]) else null,
            restart = out[6] != 0,
        )
    }

    override fun pictureSize(): Pair<Int, Int>? {
        val packed = ScreenNative.sidePictureSize(handle)
        if (packed == 0L) return null
        return (packed ushr 32).toInt() to packed.toInt()
    }

    override fun nextTurn(nowNanos: Long): Double? {
        val seconds = ScreenNative.sideNext(handle, nowNanos)
        return if (seconds < 0.0) null else seconds
    }

    override fun close() {
        if (handle == 0L) return
        ScreenNative.sideFree(handle)
        handle = 0L
    }

    private fun unsigned(value: Int): Long = value.toLong() and 0xFFFF_FFFFL

    companion object {
        /** keyframe, ack flag, ack seq, resend flag, resend first, resend last, restart flag */
        private const val OUT_SIZE = 7

        /** A new engine, or null when the native library could not make one. */
        fun create(nowNanos: Long): NativeLosslessEngine? {
            val handle = ScreenNative.sideNew(nowNanos)
            return if (handle == 0L) null else NativeLosslessEngine(handle)
        }
    }
}
