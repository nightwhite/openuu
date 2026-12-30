import Foundation

/// Contract C1: the controller puts its handshake into the offer as one session-level attribute, right after the `t=`
/// line. The local description is set without it, and only the copy that is sent carries it.
public enum IOSOfferHandshake {
    static let attributeName = "openuu-handshake"

    /// `sdp` with the handshake after its `t=` line, or nil when the SDP has no such line.
    public static func insert(_ handshake: Data, into sdp: String) -> String? {
        let eol = sdp.range(of: "\r\n") != nil ? "\r\n" : "\n"
        var lines = sdp.components(separatedBy: eol)
        guard let at = lines.firstIndex(where: { $0.hasPrefix("t=") }) else { return nil }
        lines.insert("a=\(attributeName):\(handshake.base64EncodedString())", at: at + 1)
        return lines.joined(separator: eol)
    }
}

/// How long an answer about the connection nodes is kept: until the TURN credentials it carries lapse.
public enum IOSConnectionNodes {
    /// What a credential without a readable expiry is kept for.
    public static let unknownLifetime: TimeInterval = 300
    /// The last seconds before a lapse are not used: a session that starts then may fail at its relay.
    public static let margin: TimeInterval = 10

    /// The service mints usernames as `<expiry in unix seconds>:<user>`. The first credential to lapse decides.
    public static func validUntil(turnUsernames: [String], fetchedAt: Date) -> Date {
        let fallback = fetchedAt.addingTimeInterval(unknownLifetime)
        let lapses = turnUsernames.map { name -> Date in
            guard let colon = name.firstIndex(of: ":"), let seconds = Double(name[..<colon]), seconds > 0 else {
                return fallback
            }
            return Date(timeIntervalSince1970: seconds)
        }
        return lapses.min() ?? fallback
    }

    public static func isUsable(validUntil: Date, at now: Date) -> Bool {
        now.addingTimeInterval(margin) < validUntil
    }
}

/// Items that wait until the gate opens, then go out in the order they came. Once it is open, each goes at once.
public struct IOSCandidateGate<Item> {
    private var waiting: [Item] = []
    private var isOpen = false

    public init() {}

    /// What may go now: this item when the gate is open, else nothing yet.
    public mutating func submit(_ item: Item) -> [Item] {
        guard isOpen else {
            waiting.append(item)
            return []
        }
        return [item]
    }

    /// Opens the gate and returns what waited. Opening it again returns nothing.
    public mutating func open() -> [Item] {
        guard !isOpen else { return [] }
        isOpen = true
        defer { waiting = [] }
        return waiting
    }
}

/// Which signaling messages are about the session. The server hands this device every message meant for it, and one
/// about a Mac it has just left can still be on its way.
public enum IOSSignalAddress {
    public static func isForSession(_ message: [String: Any], hostId: String, deviceId: String) -> Bool {
        let host = message["host_id"] as? String
        switch message["type"] as? String {
        case "connect_challenge", "answer", "ice_candidate":
            return host == hostId && message["device_id"] as? String == deviceId
        default:
            // The server's own refusals name no Mac.
            return host == nil || host == hostId
        }
    }
}

/// One entry of a WebRTC statistics report, with the values it names.
public struct IOSStatEntry {
    public let id: String
    public let type: String
    public let values: [String: Any]

    public init(id: String, type: String, values: [String: Any]) {
        self.id = id
        self.type = type
        self.values = values
    }
}

/// The route in use: through a TURN relay or direct, and its round trip in milliseconds.
public struct IOSPathReading: Equatable, Sendable {
    public let relayed: Bool
    public let rttMs: Int

    public init(relayed: Bool, rttMs: Int) {
        self.relayed = relayed
        self.rttMs = rttMs
    }
}

public enum IOSPathStats {
    /// The route ICE has selected. The transport names its pair; without a transport report, the nominated pair is it.
    /// A pair that only succeeded is not in use.
    public static func read(_ entries: [IOSStatEntry]) -> IOSPathReading? {
        let byId = Dictionary(entries.map { ($0.id, $0) }, uniquingKeysWith: { first, _ in first })
        let pair: IOSStatEntry?
        if let selected = entries.first(where: { $0.type == "transport" })?.values["selectedCandidatePairId"] as? String {
            pair = byId[selected]
        } else {
            pair = entries.first { $0.type == "candidate-pair" && $0.values["nominated"] as? Bool == true }
        }
        guard let pair, pair.type == "candidate-pair" else { return nil }
        // Either end may be the one behind the relay.
        let relayed = ["localCandidateId", "remoteCandidateId"].contains { end in
            (pair.values[end] as? String).flatMap { byId[$0] }?.values["candidateType"] as? String == "relay"
        }
        let seconds = pair.values["currentRoundTripTime"] as? Double ?? 0
        return IOSPathReading(relayed: relayed, rttMs: Int((seconds * 1000).rounded()))
    }
}

/// The connection state ICE reports, as far as the session acts on it.
public enum IOSIceState: Equatable, Sendable {
    case connected
    case disconnected
    case failed
    case other
}

/// What an ICE state, or the lack of one, means for the session.
public enum IOSIceStep: Equatable, Sendable {
    case none
    /// The path of an open session is gone for now: the session waits, as on a lost network.
    case lost
    /// The path that was gone is back.
    case resumed
    /// Nothing has connected yet: one fresh attempt over the relay alone.
    case retryRelay
    /// Given up. `network`: the page may try again by itself.
    case fail(network: Bool)

    public static func after(_ state: IOSIceState, sessionOpen: Bool, policy: IOSIcePolicy) -> IOSIceStep {
        switch state {
        case .connected: return sessionOpen ? .resumed : .none
        case .disconnected: return sessionOpen ? .lost : .none
        case .failed: return sessionOpen ? .fail(network: true) : beforeOpen(policy)
        case .other: return .none
        }
    }

    /// The time given to an outcome ran out. Silence before the session opens counts as a failure.
    public static func unanswered(policy: IOSIcePolicy, sessionOpen: Bool) -> IOSIceStep {
        sessionOpen ? .none : beforeOpen(policy)
    }

    private static func beforeOpen(_ policy: IOSIcePolicy) -> IOSIceStep {
        policy == .all ? .retryRelay : .fail(network: true)
    }
}
