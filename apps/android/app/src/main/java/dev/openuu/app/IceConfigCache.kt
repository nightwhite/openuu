package dev.openuu.app

/** Which connection-nodes answer a session may reuse: the same signaling server, host, device and session. */
internal data class IceCacheKey(
    val signalUrl: String,
    val hostId: String,
    val deviceId: String,
    val sessionToken: String?,
)

/**
 * The connection-nodes answer, kept for as long as its TURN credentials last. The service mints them with the answer,
 * good for `ttl_secs`, so the answer is reused until [MARGIN_NANOS] before that time is up, and a connection started then
 * still has its credentials. An answer whose TURN entries give no lifetime is not kept: there is nothing to measure it by.
 */
internal class IceConfigCache(private val nowNanos: () -> Long) {
    private var key: IceCacheKey? = null
    private var config: FetchedIceConfig? = null
    private var storedAt = 0L
    private var lifetimeNanos = 0L

    fun get(key: IceCacheKey): FetchedIceConfig? {
        val held = config ?: return null
        if (this.key != key) return null
        return if (nowNanos() - storedAt < lifetimeNanos - MARGIN_NANOS) held else null
    }

    fun put(key: IceCacheKey, config: FetchedIceConfig) {
        val seconds = config.turnEntries.minOfOrNull { it.ttlSecs } ?: 0L
        if (seconds <= 0L) {
            clear()
            return
        }
        this.key = key
        this.config = config
        storedAt = nowNanos()
        lifetimeNanos = seconds * NANOS_PER_SECOND
    }

    fun clear() {
        key = null
        config = null
    }

    companion object {
        private const val NANOS_PER_SECOND = 1_000_000_000L
        const val MARGIN_NANOS = 60L * NANOS_PER_SECOND
    }
}
