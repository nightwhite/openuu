package dev.openuu.app

import android.graphics.Bitmap
import java.util.concurrent.CopyOnWriteArrayList

/**
 * A stand-in for the native stream. Every frame completes a picture of 4 x 2, and a turn copies the picture into the target
 * when one is given, as the native turn does when the view takes it.
 */
internal class FakeLosslessEngine : LosslessEngine {
    @Volatile
    var frames = 0

    @Volatile
    var ack: Long? = null

    @Volatile
    var closed = false

    val gives: MutableList<Boolean> = CopyOnWriteArrayList()

    override fun message(bytes: ByteArray): Boolean {
        frames++
        return true
    }

    override fun videoShown() {}

    override fun turn(target: Bitmap?, viewLost: Boolean, nowNanos: Long): LosslessTurn {
        gives.add(target != null)
        val seq = ack
        ack = null
        return LosslessTurn(gave = target != null, ack = seq, resend = null, restart = false)
    }

    override fun pictureSize(): Pair<Int, Int>? = if (frames == 0) null else 4 to 2

    override fun nextTurn(nowNanos: Long): Double? = null

    override fun close() {
        closed = true
    }
}
