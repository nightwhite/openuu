package dev.openuu.app

import org.junit.Assert.assertEquals
import org.junit.Test

class ScreenCodecNegotiationTest {
    private class Wait(val task: () -> Unit)

    private val sent = mutableListOf<Int>()
    private val pictures = mutableListOf<Boolean>()
    private val waits = mutableListOf<Wait>()

    private fun negotiation() = ScreenCodecNegotiation(
        version = 3,
        send = { sent.add(it) },
        after = { _, task ->
            val wait = Wait(task)
            waits.add(wait)
            val cancel: () -> Unit = { waits.remove(wait) }
            cancel
        },
        setPicture = { pictures.add(it) },
    )

    @Test
    fun theVersionIsAskedOnce() {
        val negotiation = negotiation()
        negotiation.ask()
        negotiation.ask()
        assertEquals(listOf(3), sent)
    }

    @Test
    fun aMacThatDoesNotAnswerInTimeGetsVideoOnly() {
        negotiation().ask()
        waits.single().task()
        assertEquals(listOf(3, 0), sent)
        assertEquals(emptyList<Boolean>(), pictures)
    }

    @Test
    fun aMacThatAnswersWithTheChannelTurnsThePictureOnAndTheWaitEnds() {
        val negotiation = negotiation()
        negotiation.ask()
        negotiation.answered(3)
        assertEquals(listOf(true), pictures)
        assertEquals(listOf(3), sent)
        assertEquals(0, waits.size)
    }

    @Test
    fun aMacThatAnswersWithLessGetsVideoOnly() {
        negotiation().apply {
            ask()
            answered(2)
        }
        assertEquals(listOf(3, 0), sent)
        assertEquals(emptyList<Boolean>(), pictures)
    }

    @Test
    fun aLateAnswerAsksAgainAndTurnsThePictureOn() {
        val negotiation = negotiation()
        negotiation.ask()
        waits.single().task()
        negotiation.answered(3)
        assertEquals(listOf(3, 0, 3), sent)
        assertEquals(listOf(true), pictures)
    }

    @Test
    fun aPictureTurnedOnIsTurnedOffWhenTheMacSaysLess() {
        val negotiation = negotiation()
        negotiation.ask()
        negotiation.answered(3)
        negotiation.answered(2)
        assertEquals(listOf(true, false), pictures)
        assertEquals(listOf(3, 0), sent)
    }
}
