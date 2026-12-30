package dev.openuu.app

import android.graphics.Bitmap
import android.util.Log

/**
 * The lossless screen codec's native library, `libopenuu_screen_jni.so` (crates/openuu-screen-jni). It is optional: without
 * it the app shows video only, and says so once in the log. The natives are thin: one session per handle, used by one
 * thread only, freed once.
 */
internal object ScreenNative {
    private const val TAG = "openuu"

    val loaded: Boolean = load()

    private fun load(): Boolean {
        return try {
            System.loadLibrary("openuu_screen_jni")
            true
        } catch (err: UnsatisfiedLinkError) {
            Log.w(TAG, "lossless screen unavailable, showing video only: ${err.message}")
            false
        }
    }

    /** The CHANNEL_EXCHANGE version of openuu_screen: the frames over the "screen" data channel. */
    external fun channelExchange(): Int

    /** A session whose clock says [nowNanos], or 0 when it could not be made. */
    external fun sideNew(nowNanos: Long): Long

    external fun sideFree(handle: Long)

    /** True when the message completed a frame, which is then taken in. */
    external fun sideMessage(handle: Long, message: ByteArray): Boolean

    external fun sideVideoShown(handle: Long)

    /**
     * One turn. The picture is copied into [target] when it is given, which needs an ARGB_8888 Bitmap of the picture's
     * size, or null when there is no view for it. [out] gets: keyframe, ack flag, ack seq, resend flag, resend first,
     * resend last, restart flag. Returns whether the picture was copied.
     */
    external fun sideTurn(
        handle: Long,
        target: Bitmap?,
        viewLost: Boolean,
        repairs: Boolean,
        nowNanos: Long,
        out: IntArray,
    ): Boolean

    /** The width in the high 32 bits, the height in the low ones; 0 before the first frame. */
    external fun sidePictureSize(handle: Long): Long

    /** Seconds until the next turn is due, 0 when it is due already, -1 when none is. */
    external fun sideNext(handle: Long, nowNanos: Long): Double
}
