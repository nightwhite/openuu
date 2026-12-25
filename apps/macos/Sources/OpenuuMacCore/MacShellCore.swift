import Foundation

public enum IceTransportPolicyMode: String, Equatable, Sendable {
    case all
    case relay
}

public struct WebRtcIceConfiguration: Equatable, Sendable {
    public let policy: IceTransportPolicyMode
    public let iceServers: [String]

    public init(policy: IceTransportPolicyMode, iceServers: [String]) {
        self.policy = policy
        self.iceServers = iceServers
    }
}

public enum WebRtcConfigurationBuilder {
    public static func build(
        policy: IceTransportPolicyMode,
        stunUrls: [String],
        turnUrls: [String]
    ) -> WebRtcIceConfiguration {
        switch policy {
        case .all:
            return WebRtcIceConfiguration(policy: .all, iceServers: stunUrls)
        case .relay:
            return WebRtcIceConfiguration(policy: .relay, iceServers: turnUrls)
        }
    }
}

public enum ShortcutPassthroughFilter {
    private static let interceptedKeyCodes: Set<UInt16> = [
        0x30, // Tab (⌘Tab)
        0x0D, // W (⌘W)
        0x0C, // Q (⌘Q)
        0x31, // Space (⌘Space)
        0x04, // H (⌘H)
        0x2E, // M (⌘M)
    ]

    public static func shouldForwardSystemShortcut(
        keyCode: UInt16,
        commandHeld: Bool,
        viewerIsKeyWindow: Bool,
        passthroughEnabled: Bool
    ) -> Bool {
        guard passthroughEnabled, viewerIsKeyWindow, commandHeld else { return false }
        return interceptedKeyCodes.contains(keyCode)
    }
}

public enum LaunchAgentPlistBuilder {
    public static func render(
        label: String,
        hostdExecutablePath: String,
        dataDirPath: String,
        installedFile: String
    ) -> String {
        """
        <?xml version="1.0" encoding="UTF-8"?>
        <!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
        <!-- openuu-hostd \(installedFile) -->
        <plist version="1.0">
        <dict>
          <key>Label</key><string>\(label)</string>
          <key>ProgramArguments</key>
          <array>
            <string>\(hostdExecutablePath)</string>
          </array>
          <key>EnvironmentVariables</key>
          <dict>
            <key>OPENUU_DATA_DIR</key><string>\(dataDirPath)</string>
          </dict>
          <key>RunAtLoad</key><true/>
          <key>ProcessType</key><string>Interactive</string>
          <key>ExitTimeOut</key><integer>20</integer>
          <key>KeepAlive</key><true/>
        </dict>
        </plist>
        """
    }
}

public enum LaunchAgentPathResolver {
    public static func plistURL(
        label: String = "dev.openuu.hostd",
        homeDirectory: URL = FileManager.default.homeDirectoryForCurrentUser
    ) -> URL {
        homeDirectory
            .appendingPathComponent("Library", isDirectory: true)
            .appendingPathComponent("LaunchAgents", isDirectory: true)
            .appendingPathComponent("\(label).plist", isDirectory: false)
    }
}

public enum AnnexBNaluParser {
    /// Splits an Annex-B byte stream (3-byte `00 00 01` or 4-byte `00 00 00 01` start codes) into raw NAL units.
    public static func splitUnits(_ data: Data) -> [Data] {
        let bytes = [UInt8](data)
        guard bytes.count >= 4 else { return [] }
        var ranges: [(start: Int, end: Int)] = []
        var i = 0
        var currentStart: Int?

        while i < bytes.count {
            let startCodeLen: Int?
            if i + 3 < bytes.count,
               bytes[i] == 0, bytes[i + 1] == 0, bytes[i + 2] == 0, bytes[i + 3] == 1 {
                startCodeLen = 4
            } else if i + 2 < bytes.count,
                      bytes[i] == 0, bytes[i + 1] == 0, bytes[i + 2] == 1 {
                startCodeLen = 3
            } else {
                startCodeLen = nil
            }

            if let len = startCodeLen {
                if let prev = currentStart, prev < i {
                    ranges.append((prev, i))
                }
                i += len
                currentStart = i
            } else {
                i += 1
            }
        }

        if let prev = currentStart, prev < bytes.count {
            ranges.append((prev, bytes.count))
        }

        return ranges.map { Data(bytes[$0.start..<$0.end]) }
    }
}
