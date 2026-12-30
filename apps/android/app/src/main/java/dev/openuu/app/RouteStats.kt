package dev.openuu.app

import org.webrtc.RTCStats
import org.webrtc.RTCStatsReport
import kotlin.math.roundToInt

/** The parts of one candidate pair that tell which route it takes. */
internal data class PairReading(
    val id: String,
    val nominated: Boolean,
    val succeeded: Boolean,
    val localRelay: Boolean,
    val remoteRelay: Boolean,
    val rttSeconds: Double?,
)

/** The route the connection takes now, and its round trip. */
internal data class RouteReading(val relayed: Boolean, val rttMs: Int)

/**
 * The route the connection takes now: the pair the transport has selected. Only a report that names no selection falls
 * back to the first pair nominated and succeeded. The selection is what counts because a pair that succeeded earlier and
 * was left behind by a better path still reads as succeeded. A relay at either end makes it relayed, as hostd counts it.
 * Null when there is no such pair.
 */
internal fun routeOf(selectedPairId: String?, pairs: List<PairReading>): RouteReading? {
    val pair = if (selectedPairId != null) {
        pairs.firstOrNull { it.id == selectedPairId }
    } else {
        pairs.firstOrNull { it.nominated && it.succeeded }
    }
    if (pair == null) return null
    return RouteReading(
        relayed = pair.localRelay || pair.remoteRelay,
        rttMs = ((pair.rttSeconds ?: 0.0) * 1000.0).roundToInt(),
    )
}

/** What one statistics report says of the route and of the video. */
internal class StatsSample(
    val selectedPairId: String?,
    val pairs: List<PairReading>,
    val fps: Int,
    val bytesReceived: Long,
    val timestampUs: Double,
)

internal fun statsSample(report: RTCStatsReport): StatsSample {
    val all = report.statsMap
    val selected = all.values.firstOrNull { it.type == "transport" }
        ?.members?.get("selectedCandidatePairId") as? String
    val pairs = all.entries
        .filter { it.value.type == "candidate-pair" }
        .map { (id, pair) -> pairReading(id, pair.members, all) }
    val video = all.values.firstOrNull { it.type == "inbound-rtp" && it.members["kind"] == "video" }
    return StatsSample(
        selectedPairId = selected,
        pairs = pairs,
        fps = (video?.members?.get("framesPerSecond") as? Number)?.toDouble()?.roundToInt() ?: 0,
        bytesReceived = (video?.members?.get("bytesReceived") as? Number)?.toLong() ?: 0L,
        timestampUs = video?.timestampUs ?: 0.0,
    )
}

private fun pairReading(id: String, members: Map<String, Any?>, all: Map<String, RTCStats>): PairReading =
    PairReading(
        id = id,
        nominated = members["nominated"] == true,
        succeeded = members["state"] == "succeeded",
        localRelay = candidateType(all, members["localCandidateId"]) == "relay",
        remoteRelay = candidateType(all, members["remoteCandidateId"]) == "relay",
        rttSeconds = (members["currentRoundTripTime"] as? Number)?.toDouble(),
    )

private fun candidateType(all: Map<String, RTCStats>, id: Any?): String? {
    val key = id as? String ?: return null
    return all[key]?.members?.get("candidateType") as? String
}

/** The video's bitrate from the bytes received between two statistics reports. */
internal class VideoRate {
    private var bytes = 0L
    private var timestampUs = 0.0

    /** Kilobits per second since the report before, 0 when there is none to compare with. */
    fun kbps(bytesReceived: Long, tsUs: Double): Int {
        var kbps = 0
        if (timestampUs > 0.0 && tsUs > timestampUs && bytesReceived >= bytes) {
            val seconds = (tsUs - timestampUs) / 1_000_000.0
            kbps = (((bytesReceived - bytes).toDouble() * 8.0) / seconds / 1000.0).roundToInt()
        }
        bytes = bytesReceived
        timestampUs = tsUs
        return kbps
    }
}
