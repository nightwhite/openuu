package dev.openuu.app

/**
 * The lossless picture is asked for once the control channel is up, with the version this app speaks. The Mac answers
 * with the version it speaks, and the picture is on only when that is one this app speaks too. A Mac that does not answer
 * within [ANSWER_WAIT_MILLIS], or answers less, is told to send video only. A late answer after that asks again: the Mac
 * reads the question only once the handshake is done.
 */
internal class ScreenCodecNegotiation(
    private val version: Int,
    private val send: (version: Int) -> Unit,
    private val after: (delayMillis: Long, task: () -> Unit) -> (() -> Unit),
    private val setPicture: (on: Boolean) -> Unit,
) {
    private var asked = false
    private var declined = false
    private var pictureOn = false
    private var cancelWait: (() -> Unit)? = null

    fun ask() {
        if (asked) return
        asked = true
        send(version)
        cancelWait = after(ANSWER_WAIT_MILLIS) {
            cancelWait = null
            decline()
        }
    }

    /** The version the Mac answered with. */
    fun answered(answer: Int) {
        stopWaiting()
        if (answer < version) {
            decline()
            return
        }
        if (declined) {
            declined = false
            send(version)
        }
        if (!pictureOn) {
            pictureOn = true
            setPicture(true)
        }
    }

    fun cancel() {
        stopWaiting()
    }

    private fun stopWaiting() {
        cancelWait?.invoke()
        cancelWait = null
    }

    private fun decline() {
        if (pictureOn) {
            pictureOn = false
            setPicture(false)
        }
        if (!declined) {
            declined = true
            send(0)
        }
    }

    companion object {
        const val ANSWER_WAIT_MILLIS = 1_500L
    }
}
