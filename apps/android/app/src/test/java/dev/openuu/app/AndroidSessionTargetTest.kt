package dev.openuu.app

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class AndroidSessionTargetTest {
    @Test
    fun viewportUpdatesStayWithTheirOriginalHostAndStream() {
        val target = AndroidSessionTarget("mac-a", "stream-a", "portrait")
        assertTrue(target.updateViewport("mac-a", "stream-a", "landscape"))
        assertEquals("landscape", target.viewportJson)
        assertFalse(target.updateViewport("mac-b", "stream-a", "stale-host"))
        assertFalse(target.updateViewport("mac-a", "stream-b", "stale-stream"))
        assertEquals("landscape", target.viewportJson)
    }
}
