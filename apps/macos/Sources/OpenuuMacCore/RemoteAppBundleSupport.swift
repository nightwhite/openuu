import CryptoKit
import Foundation

/// Identity of one remote application window on one remote host.
///
/// `hostId` and `appId` are opaque identifiers assigned by openuu's signaling
/// and remote-application inventory layers. They are device/app correlation
/// identifiers only: they must never carry account secrets, credentials, or
/// session tokens, because they are written into world-readable app bundle
/// metadata. `appName` is the human-facing display name shown in the Dock.
public struct OpenuuRemoteAppIdentity: Sendable, Equatable {
    public let hostId: String
    public let appId: String
    public let appName: String

    public init(hostId: String, appId: String, appName: String) {
        self.hostId = hostId
        self.appId = appId
        self.appName = appName
    }
}

/// Boot metadata read back from a resident remote-app bundle's Info.plist.
public struct OpenuuRemoteAppBootMetadata: Sendable, Equatable {
    public let hostId: String
    public let appId: String
    public let appName: String
    public let bundleIdentifier: String
}

public enum OpenuuRemoteAppValidation {
    /// Validates an identity before any path or digest is derived from it.
    ///
    /// Rules keep every consumer safe by construction: no control characters
    /// means the values are safe inside plist strings, and nothing derived
    /// from them is ever interpolated into a shell command line. Length caps
    /// bound plist size; digests are fixed-length regardless of input length.
    public static func validate(_ identity: OpenuuRemoteAppIdentity) -> String? {
        if let problem = validateIdentifier(identity.hostId, label: "hostId") {
            return problem
        }
        if let problem = validateIdentifier(identity.appId, label: "appId") {
            return problem
        }
        let name = identity.appName
        if name.isEmpty {
            return "appName must not be empty"
        }
        if name.count > 128 {
            return "appName exceeds 128 characters"
        }
        if name.unicodeScalars.contains(where: { CharacterSet.controlCharacters.contains($0) }) {
            return "appName must not contain control characters"
        }
        return nil
    }

    private static func validateIdentifier(_ value: String, label: String) -> String? {
        if value.isEmpty {
            return "\(label) must not be empty"
        }
        if value.count > 256 {
            return "\(label) exceeds 256 characters"
        }
        if value.unicodeScalars.contains(where: { CharacterSet.controlCharacters.contains($0) }) {
            return "\(label) must not contain control characters"
        }
        return nil
    }
}

/// Derives stable, collision-resistant filesystem and bundle-identifier names
/// for one (hostId, appId) pair. The digest is deterministic across launches,
/// machines, and openuu versions for a fixed digest domain, so reinstalling or
/// updating the same remote app always lands on the same destination path.
public enum OpenuuRemoteAppDigest {
    /// Domain separator baked into every digest. Changing this value rotates
    /// all derived paths and bundle identifiers, so it is versioned.
    public static let digestDomain = "dev.openuu.remoteapp.v1"

    /// First 16 lowercase hex characters (64 bits) of SHA-256 over the
    /// length-prefixed, domain-separated UTF-8 encoding of (hostId, appId).
    /// Length prefixes make the encoding injective even if identifiers were
    /// ever allowed to contain separator characters.
    public static func stableDigest(hostId: String, appId: String) -> String {
        var input = Data(digestDomain.utf8)
        input.append(0)
        appendLengthPrefixed(&input, hostId)
        appendLengthPrefixed(&input, appId)
        let digest = SHA256.hash(data: input)
        return digest.prefix(8).map { String(format: "%02x", $0) }.joined()
    }

    public static func bundleIdentifier(
        prefix: String,
        hostId: String,
        appId: String
    ) -> String {
        "\(prefix).\(stableDigest(hostId: hostId, appId: appId))"
    }

    /// Directory leaf name for the resident bundle. Hash-keyed rather than
    /// name-keyed so that renaming the remote app (or hostile characters in
    /// its display name) can never change where the bundle lives.
    public static func directoryName(hostId: String, appId: String) -> String {
        "openuu-remote-\(stableDigest(hostId: hostId, appId: appId)).app"
    }

    private static func appendLengthPrefixed(_ data: inout Data, _ value: String) {
        let utf8 = Array(value.utf8)
        var length = UInt32(utf8.count).bigEndian
        withUnsafeBytes(of: &length) { data.append(contentsOf: $0) }
        data.append(contentsOf: utf8)
    }
}

/// Reads and validates the boot metadata contract embedded in a resident
/// remote-app bundle. The boot/FFI side depends on exactly this shape:
///
/// ```
/// OpenuuRemoteApp = {
///     hostId  = "<opaque host id>";
///     appId   = "<opaque remote app id>";
///     appName = "<display name>";
/// }
/// ```
public enum OpenuuRemoteAppPlist {
    public static let metadataKey = "OpenuuRemoteApp"
    public static let hostIdKey = "hostId"
    public static let appIdKey = "appId"
    public static let appNameKey = "appName"

    /// Parses `Contents/Info.plist` of the bundle at `bundleURL`. Returns nil
    /// when the plist is missing, unreadable, or the metadata block does not
    /// match the contract exactly (all three keys present as strings).
    public static func bootMetadata(
        bundleURL: URL,
        fileManager: FileManager = .default
    ) -> OpenuuRemoteAppBootMetadata? {
        let plistURL = bundleURL
            .appendingPathComponent("Contents", isDirectory: true)
            .appendingPathComponent("Info.plist", isDirectory: false)
        guard let data = fileManager.contents(atPath: plistURL.path),
              let object = try? PropertyListSerialization.propertyList(
                  from: data,
                  options: [],
                  format: nil
              ),
              let plist = object as? [String: Any],
              let metadata = plist[metadataKey] as? [String: Any],
              let hostId = metadata[hostIdKey] as? String,
              let appId = metadata[appIdKey] as? String,
              let appName = metadata[appNameKey] as? String,
              let bundleIdentifier = plist["CFBundleIdentifier"] as? String
        else {
            return nil
        }
        return OpenuuRemoteAppBootMetadata(
            hostId: hostId,
            appId: appId,
            appName: appName,
            bundleIdentifier: bundleIdentifier
        )
    }
}
