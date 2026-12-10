import Foundation
import OpenuuMacCore

public enum RemoteAppBundleError: Error, LocalizedError {
    /// The identity violates validation rules; nothing was written.
    case invalidIdentity(String)
    /// The installed openuu.app source bundle is missing or malformed.
    case invalidSourceBundle(String)
    /// The destination root does not exist or is not a usable directory.
    case invalidDestinationRoot(String)
    /// Something occupies the managed path that is not a bundle we installed
    /// for this identity (foreign file, symlink, or another identity's bundle).
    /// It is never touched.
    case foreignObjectAtDestination(String)
    /// Another install/uninstall for the same destination root holds the
    /// cross-process operation lock longer than the configured timeout.
    /// Nothing was written.
    case lockUnavailable(String)
    /// The signing operation failed. The partially built bundle was removed
    /// and any pre-existing valid bundle was left untouched.
    case signingFailed(String)
    /// A filesystem operation failed; the associated value names the step.
    case operationFailed(String)

    public var errorDescription: String? {
        switch self {
        case .invalidIdentity(let detail):
            return "Invalid remote app identity: \(detail)"
        case .invalidSourceBundle(let detail):
            return "Invalid openuu source bundle: \(detail)"
        case .invalidDestinationRoot(let detail):
            return "Invalid destination root: \(detail)"
        case .foreignObjectAtDestination(let detail):
            return "Refusing to touch foreign object at destination: \(detail)"
        case .lockUnavailable(let detail):
            return "Destination root is busy: \(detail)"
        case .signingFailed(let detail):
            return "Signing the remote app bundle failed: \(detail)"
        case .operationFailed(let detail):
            return "Remote app bundle operation failed: \(detail)"
        }
    }
}

/// Creates, updates, and removes resident per-remote-app bundles.
///
/// Each remote application on each remote host gets its own independently
/// launchable `.app` clone of the installed openuu bundle, so it surfaces in
/// the Dock and in `⌘Tab` as a separate application with its own name and
/// icon. The clone is a byte copy of the source bundle whose Info.plist is
/// patched with a stable derived bundle identifier and the immutable boot
/// metadata (`OpenuuRemoteApp`: hostId / appId / appName) that the clone reads
/// at launch to know which remote host and window to connect to.
///
/// Safety invariants:
/// - Only ever writes inside the caller-supplied destination root. Every path
///   is canonicalized with `realpath` and verified to stay within it.
/// - Never follows or deletes attacker-controlled symlinks: symlinks at any
///   managed location are treated as foreign objects and left untouched.
/// - The digest-keyed destination path and bundle identifier are fixed-length
///   hex derived from SHA-256; no host/app/display name is ever interpolated
///   into a path component or shell command line. Signing runs through
///   `Process` with an argument array — there is no shell anywhere.
/// - A previously installed valid bundle is preserved on any failure: the new
///   bundle is fully built and signed in a staging directory first, and the
///   swap moves the old bundle aside before moving the new one in, restoring
///   it if the final move fails.
/// - Install and uninstall for the same destination root serialize across
///   processes via an exclusive `flock(2)` on `.openuu-remoteapp.lock` inside
///   the root; the check-then-commit sequence can never interleave.
/// - The default signer preserves the source bundle's code-signing
///   entitlements (e.g. the `com.apple.developer.associated-domains` blob the
///   packaging script embeds when a passkey domain is configured) and fails
///   closed with `signingFailed` if the signed result lost them.
public struct RemoteAppBundleManager: Sendable {
    public typealias SignOperation = @Sendable (URL) throws -> Void

    /// Hidden lock file created inside the destination root. All install and
    /// uninstall operations hold an exclusive `flock(2)` on it for their
    /// whole check-then-commit sequence, so concurrent operations on the same
    /// root serialize across processes (kernel-held: the lock is released
    /// even if a process crashes). The file itself is permanent bookkeeping
    /// and never deleted — deleting lock files reintroduces races.
    public static let lockFileName = ".openuu-remoteapp.lock"

    /// Prefix for derived bundle identifiers. The full identifier is
    /// `<prefix>.<16 hex chars>`, stable per (hostId, appId).
    public let bundleIDPrefix: String

    /// How long install/uninstall wait for the destination-root lock before
    /// giving up with `lockUnavailable`.
    public let lockTimeout: TimeInterval

    private let sign: SignOperation

    public init(
        bundleIDPrefix: String = "dev.openuu.remoteapp",
        lockTimeout: TimeInterval = 30,
        sign: @escaping SignOperation = RemoteAppBundleManager.adHocCodesign
    ) {
        self.bundleIDPrefix = bundleIDPrefix
        self.lockTimeout = lockTimeout
        self.sign = sign
    }

    /// Default signing operation: ad-hoc `codesign`, the same mechanism the
    /// openuu packaging script uses. Everything runs through `Process` with
    /// argument arrays — no shell anywhere, so no interpolation is possible.
    ///
    /// The packaging script signs the installed openuu.app with
    /// `com.apple.developer.associated-domains` whenever a passkey domain is
    /// configured. A bare `codesign --force --sign -` would silently drop
    /// those entitlements from the clone, so this operation:
    /// 1. extracts the entitlements embedded in the bundle's existing
    ///    signature (the staged copy carries the source's),
    /// 2. re-signs with those exact entitlements, and
    /// 3. re-extracts from the signed result and fails closed with
    ///    `signingFailed` unless the entitlement set survived verbatim.
    /// Any non-zero exit or launch failure also throws `signingFailed`.
    public static func adHocCodesign(bundleURL: URL) throws {
        let before = try extractEntitlements(bundleURL: bundleURL)
        var entitlementsFileURL: URL?
        if let xml = before {
            let file = FileManager.default.temporaryDirectory
                .appendingPathComponent("openuu-entitlements-\(UUID().uuidString).plist")
            do {
                try xml.write(to: file, options: .atomic)
                entitlementsFileURL = file
            } catch {
                throw RemoteAppBundleError.signingFailed(
                    "cannot stage entitlements file: \(error.localizedDescription)"
                )
            }
        }
        defer {
            if let entitlementsFileURL {
                try? FileManager.default.removeItem(at: entitlementsFileURL)
            }
        }

        var arguments = ["--force", "--deep"]
        if let entitlementsFileURL {
            arguments += ["--entitlements", entitlementsFileURL.path]
        }
        arguments += ["--sign", "-", bundleURL.path]
        let result = try runCodesign(arguments)
        guard result.status == 0 else {
            throw RemoteAppBundleError.signingFailed(
                "codesign exited \(result.status): \(result.stderr)"
            )
        }

        // Fail closed: prove the entitlement set survived signing. A bundle
        // that silently lost a passkey entitlement must never be reported as
        // successfully installed.
        let after = try extractEntitlements(bundleURL: bundleURL)
        switch (before, after) {
        case (nil, nil):
            break
        case (let beforeXML?, let afterXML?):
            guard try plistDictionariesEqual(beforeXML, afterXML) else {
                throw RemoteAppBundleError.signingFailed(
                    "codesign dropped or altered entitlements: before=\(String(decoding: beforeXML, as: UTF8.self)) after=\(String(decoding: afterXML, as: UTF8.self))"
                )
            }
        case (.some, nil):
            throw RemoteAppBundleError.signingFailed(
                "codesign dropped the bundle's entitlements entirely"
            )
        case (nil, .some):
            throw RemoteAppBundleError.signingFailed(
                "codesign introduced unexpected entitlements"
            )
        }
    }

    /// Runs `codesign -d --entitlements - --xml` against a bundle and returns
    /// the raw entitlements XML from stdout, or nil when the bundle carries
    /// no signature entitlements. Diagnostics ("Executable=...") go to
    /// stderr; the XML plist goes to stdout. Verification never proceeds
    /// silently: a non-zero exit or an unparseable plist throws.
    private static func extractEntitlements(bundleURL: URL) throws -> Data? {
        let result = try runCodesign([
            "-d", "--entitlements", "-", "--xml", bundleURL.path,
        ])
        guard result.status == 0 else {
            throw RemoteAppBundleError.signingFailed(
                "cannot inspect existing entitlements (codesign -d exited \(result.status)): \(result.stderr)"
            )
        }
        guard let xmlStart = result.stdout.range(of: "<?xml") else {
            return nil
        }
        let xml = Data(String(result.stdout[xmlStart.lowerBound...]).utf8)
        guard let object = try? PropertyListSerialization.propertyList(
            from: xml, options: [], format: nil
        ), object is [String: Any] else {
            throw RemoteAppBundleError.signingFailed(
                "existing entitlements are not a valid plist dictionary"
            )
        }
        return xml
    }

    private static func plistDictionariesEqual(_ a: Data, _ b: Data) throws -> Bool {
        guard let objectA = try? PropertyListSerialization.propertyList(from: a, options: [], format: nil),
              let objectB = try? PropertyListSerialization.propertyList(from: b, options: [], format: nil) else {
            throw RemoteAppBundleError.signingFailed("entitlements became unparseable during signing")
        }
        return (objectA as? NSDictionary) == (objectB as? NSDictionary)
    }

    /// Launches `/usr/bin/codesign` and collects its output in temporary files.
    /// The CI watchdog caught concurrent signers blocked in the pipe-reader
    /// group wait after compilation. Regular files tie completion to process
    /// exit, not EOF, and cannot fill a pipe and block the child.
    static func runCodesign(
        _ arguments: [String]
    ) throws -> (status: Int32, stdout: String, stderr: String) {
        let process = Process()
        process.executableURL = URL(fileURLWithPath: "/usr/bin/codesign")
        process.arguments = arguments
        process.standardInput = FileHandle.nullDevice

        let outputDirectory = FileManager.default.temporaryDirectory
            .appendingPathComponent("openuu-codesign-\(UUID().uuidString)", isDirectory: true)
        do {
            try FileManager.default.createDirectory(
                at: outputDirectory, withIntermediateDirectories: false
            )
        } catch {
            throw RemoteAppBundleError.signingFailed(
                "cannot create codesign output directory: \(error.localizedDescription)"
            )
        }
        defer { try? FileManager.default.removeItem(at: outputDirectory) }

        let stdoutURL = outputDirectory.appendingPathComponent("stdout")
        let stderrURL = outputDirectory.appendingPathComponent("stderr")
        do {
            try Data().write(to: stdoutURL)
            try Data().write(to: stderrURL)
        } catch {
            throw RemoteAppBundleError.signingFailed(
                "cannot create codesign output files: \(error.localizedDescription)"
            )
        }
        let stdoutHandle: FileHandle
        do {
            stdoutHandle = try FileHandle(forWritingTo: stdoutURL)
        } catch {
            throw RemoteAppBundleError.signingFailed(
                "cannot open codesign stdout: \(error.localizedDescription)"
            )
        }
        defer { try? stdoutHandle.close() }
        let stderrHandle: FileHandle
        do {
            stderrHandle = try FileHandle(forWritingTo: stderrURL)
        } catch {
            throw RemoteAppBundleError.signingFailed(
                "cannot open codesign stderr: \(error.localizedDescription)"
            )
        }
        defer { try? stderrHandle.close() }
        process.standardOutput = stdoutHandle
        process.standardError = stderrHandle
        do {
            try process.run()
        } catch {
            throw RemoteAppBundleError.signingFailed(
                "failed to run codesign: \(error.localizedDescription)"
            )
        }
        process.waitUntilExit()

        do {
            let stdout = try Data(contentsOf: stdoutURL)
            let stderr = try Data(contentsOf: stderrURL)
            return (
                process.terminationStatus,
                String(data: stdout, encoding: .utf8) ?? "",
                String(data: stderr, encoding: .utf8) ?? ""
            )
        } catch {
            throw RemoteAppBundleError.signingFailed(
                "cannot read codesign output: \(error.localizedDescription)"
            )
        }
    }

    // MARK: - Path resolution (read-only, no side effects)

    /// The canonical path the clone for this identity lives at — or will live
    /// at after `install`. Pure function of (root, hostId, appId); performs no
    /// filesystem access. Callers that only display the path can use this.
    public func unmanagedBundlePath(
        identity: OpenuuRemoteAppIdentity,
        destinationRoot: URL
    ) -> URL {
        destinationRoot.appendingPathComponent(
            OpenuuRemoteAppDigest.directoryName(hostId: identity.hostId, appId: identity.appId),
            isDirectory: true
        )
    }

    public func bundleIdentifier(for identity: OpenuuRemoteAppIdentity) -> String {
        OpenuuRemoteAppDigest.bundleIdentifier(
            prefix: bundleIDPrefix,
            hostId: identity.hostId,
            appId: identity.appId
        )
    }

    /// Boot metadata of the installed clone for this identity, or nil when no
    /// valid clone is installed. Read-only. Foreign objects occupying the
    /// path report as nil here; `install`/`uninstall` surface them as errors.
    public func installedMetadata(
        identity: OpenuuRemoteAppIdentity,
        destinationRoot: URL
    ) throws -> OpenuuRemoteAppBootMetadata? {
        try validateIdentity(identity)
        let root = try canonicalRoot(destinationRoot)
        let finalURL = bundleURL(for: identity, under: root)
        guard let entry = try inspectExistingEntry(
            at: finalURL,
            expectedBundleID: bundleIdentifier(for: identity),
            identity: identity
        ) else {
            return nil
        }
        switch entry {
        case .validClone(let metadata):
            return metadata
        case .foreign:
            return nil
        }
    }

    // MARK: - Install / update

    /// Installs or updates the resident bundle for `identity`.
    ///
    /// - Copies `sourceBundleURL` (the installed openuu.app, which already has
    ///   its compiled NSH runner embedded) into a staging directory inside the
    ///   destination root. The source is only read, never modified.
    /// - Patches the copy's Info.plist: derived stable `CFBundleIdentifier`,
    ///   the remote app's display name, and the immutable `OpenuuRemoteApp`
    ///   boot metadata.
    /// - When `iconFileURL` is supplied, replaces the bundle icon with it;
    ///   otherwise the source bundle's icon is retained.
    /// - Signs the copy. Signing failure throws `signingFailed` and leaves any
    ///   pre-existing valid bundle fully intact.
    /// - Atomically-ish swaps the copy into place: the old valid bundle is
    ///   moved aside first and restored if the final move fails, so a failure
    ///   never leaves the user with neither old nor new bundle.
    ///
    /// - Returns: the canonical URL of the installed bundle.
    /// - Throws: `invalidIdentity`, `invalidSourceBundle`,
    ///   `invalidDestinationRoot`, `foreignObjectAtDestination`,
    ///   `signingFailed`, or `operationFailed`.
    @discardableResult
    public func install(
        identity: OpenuuRemoteAppIdentity,
        sourceBundleURL: URL,
        destinationRoot: URL,
        iconFileURL: URL? = nil
    ) throws -> URL {
        try validateIdentity(identity)
        let root = try canonicalRoot(destinationRoot)
        // Serialize with any other process installing into the same root.
        // Everything from the destination inspection to the final swap runs
        // under one exclusive flock, so the check-then-commit sequence can
        // no longer interleave with a concurrent operation.
        return try withRootLock(root) {
            try installLocked(
                identity: identity,
                sourceBundleURL: sourceBundleURL,
                root: root,
                iconFileURL: iconFileURL
            )
        }
    }

    private func installLocked(
        identity: OpenuuRemoteAppIdentity,
        sourceBundleURL: URL,
        root: URL,
        iconFileURL: URL?
    ) throws -> URL {
        let source = try validatedSourceBundle(at: sourceBundleURL)
        if let iconFileURL {
            try validateIconFile(at: iconFileURL)
        }

        let finalURL = bundleURL(for: identity, under: root)
        let bundleID = bundleIdentifier(for: identity)

        // Decide what currently occupies the destination before writing
        // anything. Foreign objects stop the install before any mutation.
        var hadValidClone = false
        if let entry = try inspectExistingEntry(at: finalURL, expectedBundleID: bundleID, identity: identity) {
            switch entry {
            case .validClone:
                hadValidClone = true
            case .foreign(let detail):
                throw RemoteAppBundleError.foreignObjectAtDestination(detail)
            }
        }

        // Build the complete new bundle in a private staging directory. Any
        // failure in this phase leaves the existing installation untouched.
        let stagingURL = root.appendingPathComponent(
            ".openuu-remoteapp-staging-\(UUID().uuidString)",
            isDirectory: true
        )
        var stagingStands = false
        defer {
            if stagingStands {
                Self.removeTree(at: stagingURL)
            }
        }

        do {
            try FileManager.default.createDirectory(at: stagingURL, withIntermediateDirectories: false)
        } catch {
            throw RemoteAppBundleError.operationFailed(
                "cannot create staging directory: \(error.localizedDescription)"
            )
        }
        stagingStands = true

        let stagedBundleURL = stagingURL.appendingPathComponent(
            OpenuuRemoteAppDigest.directoryName(hostId: identity.hostId, appId: identity.appId),
            isDirectory: true
        )
        do {
            try FileManager.default.copyItem(at: source, to: stagedBundleURL)
        } catch {
            throw RemoteAppBundleError.operationFailed(
                "cannot copy source bundle: \(error.localizedDescription)"
            )
        }

        try patchInfoPlist(
            bundleURL: stagedBundleURL,
            identity: identity,
            bundleIdentifier: bundleID,
            iconFileURL: iconFileURL
        )

        // Sign the staged bundle. A failure here — including the injected
        // signing operation used by tests — is reported explicitly, the
        // staging directory is removed by the defer above, and the previous
        // valid bundle (if any) is exactly as it was.
        do {
            try sign(stagedBundleURL)
        } catch let error as RemoteAppBundleError {
            throw error
        } catch {
            throw RemoteAppBundleError.signingFailed(error.localizedDescription)
        }

        // Commit phase: everything below can no longer be prevented, only
        // rolled back. The old valid bundle moves aside first and is restored
        // if the new bundle cannot be moved into place.
        var backupURL: URL?
        if hadValidClone {
            let aside = root.appendingPathComponent(
                ".openuu-remoteapp-backup-\(UUID().uuidString)",
                isDirectory: true
            )
            do {
                try FileManager.default.moveItem(at: finalURL, to: aside)
                backupURL = aside
            } catch {
                throw RemoteAppBundleError.operationFailed(
                    "cannot move existing bundle aside: \(error.localizedDescription)"
                )
            }
        }

        do {
            try FileManager.default.moveItem(at: stagedBundleURL, to: finalURL)
        } catch {
            let moveError = error
            if let backupURL {
                do {
                    try FileManager.default.moveItem(at: backupURL, to: finalURL)
                } catch {
                    // Never swallow a failed restore: the user must learn
                    // exactly where their previous bundle is preserved.
                    throw RemoteAppBundleError.operationFailed(
                        "cannot move new bundle into place (\(moveError.localizedDescription)); the previous bundle is preserved at \(backupURL.path) but could not be restored automatically (\(error.localizedDescription)) — move it back to \(finalURL.path) manually"
                    )
                }
            }
            throw RemoteAppBundleError.operationFailed(
                "cannot move new bundle into place: \(moveError.localizedDescription)"
            )
        }

        if let backupURL {
            Self.removeTree(at: backupURL)
        }
        stagingStands = false
        Self.removeTree(at: stagingURL)
        return finalURL
    }

    // MARK: - Uninstall

    /// Removes the resident bundle for `identity`.
    ///
    /// Returns true when a managed bundle was removed, false when no bundle
    /// was installed. Throws `foreignObjectAtDestination` — and removes
    /// nothing — when the path exists but is not exactly the bundle this
    /// manager installed for this identity (foreign file, symlink, or a
    /// bundle whose metadata does not match).
    @discardableResult
    public func uninstall(
        identity: OpenuuRemoteAppIdentity,
        destinationRoot: URL
    ) throws -> Bool {
        try validateIdentity(identity)
        let root = try canonicalRoot(destinationRoot)
        return try withRootLock(root) {
            let finalURL = bundleURL(for: identity, under: root)
            let bundleID = bundleIdentifier(for: identity)

            guard let entry = try inspectExistingEntry(
                at: finalURL,
                expectedBundleID: bundleID,
                identity: identity
            ) else {
                return false
            }
            switch entry {
            case .foreign(let detail):
                throw RemoteAppBundleError.foreignObjectAtDestination(detail)
            case .validClone:
                // Restore owner-write bits best-effort first: the user may have
                // chmodded their installed clone read-only, and unlinking entries
                // out of a read-only directory fails. The tree is verified ours
                // at this point, so touching permissions is safe.
                Self.restoreWriteBits(at: finalURL)
                do {
                    try FileManager.default.removeItem(at: finalURL)
                } catch {
                    throw RemoteAppBundleError.operationFailed(
                        "cannot remove installed bundle: \(error.localizedDescription)"
                    )
                }
                return true
            }
        }
    }

    // MARK: - Cross-process operation lock

    /// Holds an exclusive `flock(2)` on `<root>/.openuu-remoteapp.lock` for
    /// the duration of `body`, serializing install/uninstall against other
    /// processes targeting the same destination root. The lock lives in the
    /// kernel and is released even if a process crashes mid-operation.
    /// `flock` locks attach to the open file description, so two separately
    /// opened descriptors conflict even within one process — the same
    /// semantics that make this work across processes.
    private func withRootLock<T>(_ root: URL, _ body: () throws -> T) throws -> T {
        let lockURL = root.appendingPathComponent(Self.lockFileName, isDirectory: false)
        let fd = open(lockURL.path, O_CREAT | O_RDWR, 0o644)
        guard fd >= 0 else {
            throw RemoteAppBundleError.operationFailed(
                "cannot open operation lock \(lockURL.path): errno \(errno)"
            )
        }
        defer { close(fd) }

        let deadline = Date().addingTimeInterval(lockTimeout)
        while flock(fd, LOCK_EX | LOCK_NB) != 0 {
            if errno == EINTR { continue }
            if errno != EWOULDBLOCK {
                throw RemoteAppBundleError.operationFailed(
                    "cannot lock destination root: errno \(errno)"
                )
            }
            if Date() >= deadline {
                throw RemoteAppBundleError.lockUnavailable(
                    "another openuu bundle operation is holding \(root.path) (waited \(Int(lockTimeout))s)"
                )
            }
            usleep(50_000)
        }
        defer { flock(fd, LOCK_UN) }
        return try body()
    }

    // MARK: - Internals

    /// Best-effort recursive removal that first restores owner-write
    /// permission on directories. `copyItem` preserves POSIX permissions, so
    /// a cloned tree may contain read-only directories (the realistic shape
    /// of a quarantined or DMG-sourced bundle); a plain removeItem would
    /// then fail to unlink their contents and leak debris. Only ever invoked
    /// on trees this manager created or validated as its own.
    private static func removeTree(at url: URL) {
        restoreWriteBits(at: url)
        try? FileManager.default.removeItem(at: url)
    }

    private static func restoreWriteBits(at url: URL) {
        if let enumerator = FileManager.default.enumerator(
            at: url,
            includingPropertiesForKeys: [.isDirectoryKey, .isSymbolicLinkKey]
        ) {
            for case let item as URL in enumerator {
                guard let values = try? item.resourceValues(forKeys: [.isDirectoryKey, .isSymbolicLinkKey]),
                      values.isDirectory == true,
                      values.isSymbolicLink != true
                else {
                    continue
                }
                try? FileManager.default.setAttributes(
                    [.posixPermissions: 0o755],
                    ofItemAtPath: item.path
                )
            }
        }
        try? FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: url.path)
    }

    private enum ExistingEntry {
        case validClone(OpenuuRemoteAppBootMetadata)
        case foreign(String)
    }

    private func validateIdentity(_ identity: OpenuuRemoteAppIdentity) throws {
        if let problem = OpenuuRemoteAppValidation.validate(identity) {
            throw RemoteAppBundleError.invalidIdentity(problem)
        }
    }

    /// Canonicalizes the destination root and proves it is a real directory
    /// we may write into. The root itself may be reached through symlinks
    /// (as `/tmp` is on macOS); canonicalization collapses them once, up
    /// front, so every later comparison happens in canonical space.
    private func canonicalRoot(_ destinationRoot: URL) throws -> URL {
        guard let resolved = canonicalPath(of: destinationRoot) else {
            throw RemoteAppBundleError.invalidDestinationRoot(
                "path does not exist: \(destinationRoot.path)"
            )
        }
        var statBuf = stat()
        guard lstat(resolved.path, &statBuf) == 0, (statBuf.st_mode & S_IFMT) == S_IFDIR else {
            throw RemoteAppBundleError.invalidDestinationRoot(
                "not a directory: \(destinationRoot.path)"
            )
        }
        return URL(fileURLWithPath: resolved.path, isDirectory: true)
    }

    /// Resolves symlinks in the path itself. Returns nil when the path does
    /// not exist. The result is the canonical absolute form used for every
    /// containment decision.
    private func canonicalPath(of url: URL) -> URL? {
        let resolved = url.path.withCString { realpath($0, nil) }
        guard let cString = resolved else { return nil }
        defer { free(cString) }
        let path = String(cString: cString)
        var isDirectory: ObjCBool = false
        let exists = FileManager.default.fileExists(atPath: path, isDirectory: &isDirectory)
        return URL(fileURLWithPath: path, isDirectory: exists ? isDirectory.boolValue : url.hasDirectoryPath)
    }

    private func bundleURL(for identity: OpenuuRemoteAppIdentity, under root: URL) -> URL {
        root.appendingPathComponent(
            OpenuuRemoteAppDigest.directoryName(hostId: identity.hostId, appId: identity.appId),
            isDirectory: true
        )
    }

    /// Classifies whatever occupies `url` without following symlinks at the
    /// leaf. Returns nil when nothing is there.
    private func inspectExistingEntry(
        at url: URL,
        expectedBundleID: String? = nil,
        identity: OpenuuRemoteAppIdentity? = nil
    ) throws -> ExistingEntry? {
        var statBuf = stat()
        guard lstat(url.path, &statBuf) == 0 else {
            if errno == ENOENT { return nil }
            throw RemoteAppBundleError.operationFailed(
                "cannot inspect \(url.path): errno \(errno)"
            )
        }

        if (statBuf.st_mode & S_IFMT) == S_IFLNK {
            // A symlink at the managed path is never followed and never
            // removed by us: we cannot know who placed it or what it targets.
            return .foreign("symlink at \(url.path) is not managed by openuu")
        }
        guard (statBuf.st_mode & S_IFMT) == S_IFDIR else {
            return .foreign("non-directory file at \(url.path)")
        }

        // Containment proof: the canonical form of the entry must be the
        // canonical path we computed — i.e. no intermediate path component
        // may resolve outside the destination root.
        guard let canonical = canonicalPath(of: url), canonical.path == url.path else {
            return .foreign("path \(url.path) does not resolve to itself")
        }

        guard let metadata = OpenuuRemoteAppPlist.bootMetadata(bundleURL: url) else {
            return .foreign("no valid openuu boot metadata in \(url.path)")
        }

        // The digest chain already guarantees the same (hostId, appId) pair,
        // because the path itself is derived from them. The explicit metadata
        // comparison additionally rejects hand-planted or tampered bundles,
        // and the optional bundle-identifier check catches clones signed by a
        // different manager configuration.
        if let identity {
            guard metadata.hostId == identity.hostId, metadata.appId == identity.appId else {
                return .foreign("boot metadata at \(url.path) belongs to a different identity")
            }
        }
        if let expectedBundleID {
            guard metadata.bundleIdentifier == expectedBundleID else {
                return .foreign("bundle identifier mismatch at \(url.path)")
            }
        }
        return .validClone(metadata)
    }

    /// Validates the source bundle minimally but strictly: it must be a real
    /// directory (not a symlink) containing a non-symlink Info.plist that
    /// names an executable which exists, is a regular non-symlink file, and
    /// is executable. Anything less is not something we may clone.
    private func validatedSourceBundle(at url: URL) throws -> URL {
        guard let canonical = canonicalPath(of: url) else {
            throw RemoteAppBundleError.invalidSourceBundle("does not exist: \(url.path)")
        }
        var statBuf = stat()
        guard lstat(url.path, &statBuf) == 0 else {
            throw RemoteAppBundleError.invalidSourceBundle("cannot inspect: \(url.path)")
        }
        if (statBuf.st_mode & S_IFMT) == S_IFLNK {
            throw RemoteAppBundleError.invalidSourceBundle("source must not be a symlink: \(url.path)")
        }
        guard (statBuf.st_mode & S_IFMT) == S_IFDIR else {
            throw RemoteAppBundleError.invalidSourceBundle("not a directory: \(url.path)")
        }

        let plistURL = canonical
            .appendingPathComponent("Contents", isDirectory: true)
            .appendingPathComponent("Info.plist", isDirectory: false)
        guard let data = FileManager.default.contents(atPath: plistURL.path),
              let object = try? PropertyListSerialization.propertyList(from: data, options: [], format: nil),
              let plist = object as? [String: Any],
              let executableName = plist["CFBundleExecutable"] as? String,
              !executableName.isEmpty,
              !executableName.contains("/")
        else {
            throw RemoteAppBundleError.invalidSourceBundle(
                "missing or invalid Contents/Info.plist in \(url.path)"
            )
        }
        try rejectSymlink(at: plistURL, context: "source Info.plist")

        let execURL = canonical
            .appendingPathComponent("Contents", isDirectory: true)
            .appendingPathComponent("MacOS", isDirectory: true)
            .appendingPathComponent(executableName, isDirectory: false)
        var execStat = stat()
        guard lstat(execURL.path, &execStat) == 0 else {
            throw RemoteAppBundleError.invalidSourceBundle(
                "executable missing: Contents/MacOS/\(executableName)"
            )
        }
        if (execStat.st_mode & S_IFMT) == S_IFLNK {
            throw RemoteAppBundleError.invalidSourceBundle(
                "executable must not be a symlink: Contents/MacOS/\(executableName)"
            )
        }
        guard (execStat.st_mode & S_IFMT) == S_IFREG else {
            throw RemoteAppBundleError.invalidSourceBundle(
                "executable is not a regular file: Contents/MacOS/\(executableName)"
            )
        }
        guard (execStat.st_mode & S_IXUSR) != 0 else {
            throw RemoteAppBundleError.invalidSourceBundle(
                "executable is not executable: Contents/MacOS/\(executableName)"
            )
        }

        // Leaf-only checks are not enough: a symlinked intermediate directory
        // (e.g. Contents itself) lets every leaf check pass while the staged
        // copy's write-through points — the patched Info.plist, the icon
        // replacement, codesign's in-place rewrites — would follow the link
        // outside the staging area and modify unrelated real targets.
        // Two rules close that hole:
        // 1. The directory components this manager writes through must be
        //    real directories in the source (if present at all).
        for component in ["Contents", "Contents/MacOS", "Contents/Resources"] {
            let componentURL = canonical.appendingPathComponent(component, isDirectory: true)
            var componentStat = stat()
            // Absent components are fine here: Info.plist and the executable
            // are already required above, and Resources is created on demand
            // when an icon is supplied.
            guard lstat(componentURL.path, &componentStat) == 0 else { continue }
            if (componentStat.st_mode & S_IFMT) == S_IFLNK {
                throw RemoteAppBundleError.invalidSourceBundle(
                    "\(component) must be a real directory, not a symlink: \(componentURL.path)"
                )
            }
        }
        // 2. Every remaining symlink in the tree must be relative and resolve
        //    back inside the bundle. copyItem preserves symlinks verbatim, so
        //    this is exactly the invariant that keeps them pointing inside
        //    the staged clone too; an absolute target would keep referencing
        //    the original app after cloning, and a dangling link cannot be
        //    signed. Legitimate layout links — framework
        //    Versions/Current -> A and friends — are relative and internal
        //    and remain allowed.
        try validateInternalSymlinks(bundleCanonical: canonical)
        return canonical
    }

    private func validateInternalSymlinks(bundleCanonical: URL) throws {
        guard let enumerator = FileManager.default.enumerator(
            at: bundleCanonical,
            includingPropertiesForKeys: [.isSymbolicLinkKey]
        ) else {
            throw RemoteAppBundleError.invalidSourceBundle(
                "cannot enumerate source bundle: \(bundleCanonical.path)"
            )
        }
        let bundlePath = bundleCanonical.path
        let bundlePrefix = bundlePath.hasSuffix("/") ? bundlePath : bundlePath + "/"
        for case let entry as URL in enumerator {
            guard let values = try? entry.resourceValues(forKeys: [.isSymbolicLinkKey]),
                  values.isSymbolicLink == true else {
                continue
            }
            guard let target = try? FileManager.default.destinationOfSymbolicLink(atPath: entry.path) else {
                throw RemoteAppBundleError.invalidSourceBundle(
                    "unreadable symlink in source bundle: \(entry.path)"
                )
            }
            let relativePath = String(entry.path.dropFirst(bundlePath.count + 1))
            guard !(target as NSString).isAbsolutePath else {
                throw RemoteAppBundleError.invalidSourceBundle(
                    "symlink Contents/\(relativePath.dropFirst("Contents/".count)) must have a relative target, not '\(target)'"
                )
            }
            // A link may leave the source bundle and re-enter by its original
            // name. It resolves inside the source but would escape a clone with
            // a different name, so reject any traversal above the bundle root.
            var depth = relativePath.split(separator: "/").count - 1
            for component in target.split(separator: "/") {
                if component == ".." {
                    guard depth > 0 else {
                        throw RemoteAppBundleError.invalidSourceBundle(
                            "symlink \(relativePath) traverses outside the bundle"
                        )
                    }
                    depth -= 1
                } else if component != "." {
                    depth += 1
                }
            }
            let joined = entry.deletingLastPathComponent().appendingPathComponent(target)
            guard let resolved = canonicalPath(of: joined) else {
                throw RemoteAppBundleError.invalidSourceBundle(
                    "dangling symlink Contents/\(relativePath.dropFirst("Contents/".count)) (target '\(target)' does not resolve)"
                )
            }
            guard resolved.path == bundlePath || resolved.path.hasPrefix(bundlePrefix) else {
                throw RemoteAppBundleError.invalidSourceBundle(
                    "symlink Contents/\(relativePath.dropFirst("Contents/".count)) escapes the bundle: resolves to \(resolved.path)"
                )
            }
        }
    }

    private func validateIconFile(at url: URL) throws {
        var statBuf = stat()
        guard lstat(url.path, &statBuf) == 0 else {
            throw RemoteAppBundleError.invalidSourceBundle(
                "icon file does not exist: \(url.path)"
            )
        }
        if (statBuf.st_mode & S_IFMT) == S_IFLNK {
            throw RemoteAppBundleError.invalidSourceBundle(
                "icon file must not be a symlink: \(url.path)"
            )
        }
        guard (statBuf.st_mode & S_IFMT) == S_IFREG else {
            throw RemoteAppBundleError.invalidSourceBundle(
                "icon file is not a regular file: \(url.path)"
            )
        }
        guard let data = FileManager.default.contents(atPath: url.path),
              data.count >= 4,
              data.prefix(4) == Data([0x69, 0x63, 0x6E, 0x73]) // "icns" magic
        else {
            throw RemoteAppBundleError.invalidSourceBundle(
                "icon file is not a valid .icns image: \(url.path)"
            )
        }
    }

    private func rejectSymlink(at url: URL, context: String) throws {
        var statBuf = stat()
        guard lstat(url.path, &statBuf) == 0 else {
            throw RemoteAppBundleError.invalidSourceBundle("\(context) missing: \(url.path)")
        }
        if (statBuf.st_mode & S_IFMT) == S_IFLNK {
            throw RemoteAppBundleError.invalidSourceBundle("\(context) must not be a symlink: \(url.path)")
        }
    }

    /// Rewrites the staged copy's Info.plist in place. Values are written
    /// through PropertyListSerialization, which performs all necessary XML
    /// escaping — there is no string interpolation into any shell or markup
    /// template anywhere in the pipeline.
    private func patchInfoPlist(
        bundleURL: URL,
        identity: OpenuuRemoteAppIdentity,
        bundleIdentifier: String,
        iconFileURL: URL?
    ) throws {
        let plistURL = bundleURL
            .appendingPathComponent("Contents", isDirectory: true)
            .appendingPathComponent("Info.plist", isDirectory: false)
        guard let data = FileManager.default.contents(atPath: plistURL.path),
              let object = try? PropertyListSerialization.propertyList(from: data, options: [], format: nil),
              var plist = object as? [String: Any]
        else {
            throw RemoteAppBundleError.operationFailed(
                "cannot read staged Info.plist — bundle copy is corrupted"
            )
        }

        plist["CFBundleIdentifier"] = bundleIdentifier
        plist["CFBundleName"] = identity.appName
        plist["CFBundleDisplayName"] = identity.appName
        plist[OpenuuRemoteAppPlist.metadataKey] = [
            OpenuuRemoteAppPlist.hostIdKey: identity.hostId,
            OpenuuRemoteAppPlist.appIdKey: identity.appId,
            OpenuuRemoteAppPlist.appNameKey: identity.appName,
        ]

        if let iconFileURL {
            let resourcesURL = bundleURL
                .appendingPathComponent("Contents", isDirectory: true)
                .appendingPathComponent("Resources", isDirectory: true)
            let iconDest = resourcesURL.appendingPathComponent("openuu-remoteapp.icns", isDirectory: false)
            do {
                try FileManager.default.createDirectory(at: resourcesURL, withIntermediateDirectories: true)
                if FileManager.default.fileExists(atPath: iconDest.path) {
                    try FileManager.default.removeItem(at: iconDest)
                }
                try FileManager.default.copyItem(at: iconFileURL, to: iconDest)
            } catch {
                throw RemoteAppBundleError.operationFailed(
                    "cannot install icon file: \(error.localizedDescription)"
                )
            }
            // CFBundleIconName (asset-catalog icon) takes precedence over
            // CFBundleIconFile when both are present, so it must be dropped
            // for the supplied .icns to actually surface in the Dock.
            plist["CFBundleIconFile"] = "openuu-remoteapp.icns"
            plist.removeValue(forKey: "CFBundleIconName")
        }
        // Without a caller-supplied icon the source bundle's icon file and
        // CFBundleIcon* keys are retained byte-for-byte.

        guard let rendered = try? PropertyListSerialization.data(
            fromPropertyList: plist,
            format: .xml,
            options: 0
        ) else {
            throw RemoteAppBundleError.operationFailed("cannot serialize patched Info.plist")
        }
        do {
            try rendered.write(to: plistURL, options: .atomic)
        } catch {
            throw RemoteAppBundleError.operationFailed(
                "cannot write patched Info.plist: \(error.localizedDescription)"
            )
        }
    }
}
