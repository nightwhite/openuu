package dev.openuu.app

internal class AndroidSessionTarget(
    val hostId: String,
    val streamId: String,
    var viewportJson: String,
) {
    fun updateViewport(hostId: String, streamId: String, viewportJson: String): Boolean {
        if (this.hostId != hostId || this.streamId != streamId) return false
        this.viewportJson = viewportJson
        return true
    }
}
