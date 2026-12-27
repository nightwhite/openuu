package dev.openuu.app

import org.json.JSONObject
import org.webrtc.DataChannel
import java.nio.charset.StandardCharsets

/** The control message in [buffer], or null when it holds none. hostd sends its JSON as binary frames. */
internal fun controlMessageOf(buffer: DataChannel.Buffer): JSONObject? {
    val data = ByteArray(buffer.data.remaining())
    buffer.data.get(data)
    return runCatching { JSONObject(String(data, StandardCharsets.UTF_8)) }.getOrNull()
}
