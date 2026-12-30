package dev.openuu.app

import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Test

class IceConfigCacheTest {
    private var now = 0L
    private val cache = IceConfigCache { now }
    private val key = IceCacheKey("wss://signal.example", "host", "device", "token")

    private fun seconds(count: Long) = count * 1_000_000_000L

    private fun answer(ttlSecs: Long) = FetchedIceConfig(
        listOf("stun:stun.example:3478"),
        listOf(FetchedTurnEntry(listOf("turns:turn.example:5349"), "user", "secret", ttlSecs)),
    )

    @Test
    fun anAnswerIsReusedWhileItsCredentialsLastLessTheMargin() {
        val fetched = answer(3600)
        cache.put(key, fetched)
        now = seconds(3540) - 1
        assertSame(fetched, cache.get(key))
    }

    @Test
    fun anAnswerIsNotReusedInTheMarginBeforeItsCredentialsEnd() {
        cache.put(key, answer(3600))
        now = seconds(3540)
        assertNull(cache.get(key))
    }

    @Test
    fun aTtlThatIsNoLongerThanTheMarginIsNotKept() {
        cache.put(key, answer(60))
        assertNull(cache.get(key))
    }

    @Test
    fun anotherSessionDoesNotReuseTheAnswer() {
        cache.put(key, answer(3600))
        assertNull(cache.get(key.copy(sessionToken = "other")))
    }

    @Test
    fun anAnswerWithoutTurnCredentialsOrWithoutALifetimeIsNotKept() {
        cache.put(key, FetchedIceConfig(listOf("stun:stun.example:3478"), emptyList()))
        assertNull(cache.get(key))
        cache.put(key, answer(0))
        assertNull(cache.get(key))
    }

    @Test
    fun theShortestCredentialSetsTheLifetime() {
        val mixed = FetchedIceConfig(
            emptyList(),
            listOf(
                FetchedTurnEntry(listOf("turn:a.example"), "u", "c", 3600),
                FetchedTurnEntry(listOf("turn:b.example"), "u", "c", 600),
            ),
        )
        cache.put(key, mixed)
        now = seconds(540) - 1
        assertNotNull(cache.get(key))
        now = seconds(540)
        assertNull(cache.get(key))
    }
}
