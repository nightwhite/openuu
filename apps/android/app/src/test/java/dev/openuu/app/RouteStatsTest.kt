package dev.openuu.app

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class RouteStatsTest {
    private val direct = PairReading(
        id = "direct",
        nominated = true,
        succeeded = true,
        localRelay = false,
        remoteRelay = false,
        rttSeconds = 0.02,
    )
    private val relay = PairReading(
        id = "relay",
        nominated = false,
        succeeded = true,
        localRelay = true,
        remoteRelay = false,
        rttSeconds = 0.1,
    )

    @Test
    fun theSelectedPairIsTheRouteWhateverElseSucceeded() {
        assertEquals(RouteReading(relayed = false, rttMs = 20), routeOf("direct", listOf(relay, direct)))
        assertEquals(RouteReading(relayed = true, rttMs = 100), routeOf("relay", listOf(direct, relay)))
    }

    /** Once ICE has moved to the direct pair, the relay pair it left still reads as succeeded: the route must follow the move. */
    @Test
    fun aRouteThatMovedFromTheRelayToTheDirectPathReadsDirect() {
        assertEquals(true, routeOf("relay", listOf(relay, direct))?.relayed)
        assertEquals(false, routeOf("direct", listOf(relay, direct))?.relayed)
    }

    @Test
    fun aRelayAtEitherEndIsARelayedRoute() {
        val viaRemote = PairReading(
            id = "remote",
            nominated = true,
            succeeded = true,
            localRelay = false,
            remoteRelay = true,
            rttSeconds = null,
        )
        assertEquals(RouteReading(relayed = true, rttMs = 0), routeOf("remote", listOf(viaRemote)))
    }

    @Test
    fun withoutASelectionTheNominatedPairCounts() {
        assertEquals(RouteReading(relayed = false, rttMs = 20), routeOf(null, listOf(relay, direct)))
    }

    @Test
    fun noPairMeansNoRoute() {
        assertNull(routeOf("missing", listOf(direct)))
        assertNull(routeOf(null, listOf(relay)))
    }

    @Test
    fun theBitrateIsTheBytesBetweenTwoReports() {
        val rate = VideoRate()
        assertEquals(0, rate.kbps(0L, 1_000_000.0))
        assertEquals(1000, rate.kbps(125_000L, 2_000_000.0))
    }
}
