package dev.openuu.app

import org.junit.Assert.assertEquals
import org.junit.Test

class SignalGateTest {
    @Test
    fun whatIsSentBeforeTheGateOpensIsHeldAndGoesOutInOrder() {
        val delivered = mutableListOf<String>()
        val gate = SignalGate<String> { delivered.add(it) }
        gate.send("first")
        gate.send("second")
        assertEquals(emptyList<String>(), delivered)
        gate.open()
        assertEquals(listOf("first", "second"), delivered)
    }

    @Test
    fun aGateThatIsOpenDeliversAtOnceAndOpeningItAgainDeliversNothingTwice() {
        val delivered = mutableListOf<String>()
        val gate = SignalGate<String> { delivered.add(it) }
        gate.open()
        gate.send("now")
        gate.open()
        assertEquals(listOf("now"), delivered)
    }
}
