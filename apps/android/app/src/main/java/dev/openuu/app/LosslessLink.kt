package dev.openuu.app

import android.os.Handler

/**
 * The lossless picture of a session on the app's side: its stream, and the question the app asks the host about it
 * (contract C3). The question goes out once the control channel is open, and the host's answer says whether the picture
 * comes over the "screen" channel.
 */
internal class LosslessLink(
    private val streamId: String,
    private val main: Handler,
    private val makeEngine: () -> LosslessEngine?,
    private val channelVersion: () -> Int,
    private val sendControl: (Map<String, Any>) -> Unit,
    private val sendScreen: (Map<String, Any>) -> Unit,
) {
    @Volatile
    private var stream: LosslessPictureStream? = null
    private var negotiation: ScreenCodecNegotiation? = null

    /** The control channel is open: the stream is made where the native library can, and the host is asked. */
    fun controlOpened() {
        negotiation?.cancel()
        val made = stream ?: makeStream() ?: return
        negotiation = ScreenCodecNegotiation(
            version = channelVersion(),
            send = { version -> sendControl(mapOf("type" to "screen_codec", "version" to version)) },
            after = { millis, task -> delayed(millis, task) },
            setPicture = { on ->
                made.enable(on)
                if (!on) OpenuuVideoRegistry.hidePictures(streamId)
            },
        ).also { it.ask() }
    }

    /** The host's answer: the version it speaks for the picture, 0 for video only. */
    fun hostAnswered(version: Int) {
        negotiation?.answered(version)
    }

    /** A message of the "screen" channel. Any thread. */
    fun screenMessage(bytes: ByteArray) {
        stream?.receive(bytes)
    }

    fun close() {
        negotiation?.cancel()
        negotiation = null
        val ended = stream ?: return
        stream = null
        OpenuuVideoRegistry.detachPictures(streamId, ended)
        ended.close()
    }

    private fun makeStream(): LosslessPictureStream? {
        val engine = makeEngine() ?: return null
        val made = LosslessPictureStream(
            engine = engine,
            main = main,
            show = { OpenuuVideoRegistry.offerPicture(streamId, it) },
            counted = { OpenuuVideoRegistry.videoCounted(streamId, it) },
            say = sendScreen,
        )
        stream = made
        OpenuuVideoRegistry.attachPictures(streamId, made)
        return made
    }

    private fun delayed(millis: Long, task: () -> Unit): () -> Unit {
        val runnable = Runnable { task() }
        main.postDelayed(runnable, millis)
        return { main.removeCallbacks(runnable) }
    }
}
