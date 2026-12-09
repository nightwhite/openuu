import Foundation
import Testing
import os
@testable import OpenuuMacCore
@testable import OpenuuMacKit

// MARK: - Test fixture helpers

private enum FixtureError: Error {
    case setupFailed(String)
}

private func makeTempDir(_ label: String) throws -> URL {
    let url = URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
        .appendingPathComponent("openuu-remoteapp-tests-\(label)-\(UUID().uuidString)", isDirectory: true)
    try FileManager.default.createDirectory(at: url, withIntermediateDirectories: true)
    // NSTemporaryDirectory() is behind /var -> /private/var on macOS, while
    // the manager canonicalizes every path with realpath. Returning the
    // canonical form here keeps path comparisons exact.
    if let resolved = url.path.withCString({ realpath($0, nil) }) {
        defer { free(resolved) }
        return URL(fileURLWithPath: String(cString: resolved), isDirectory: true)
    }
    return url
}

private func cleanup(_ url: URL) {
    try? FileManager.default.removeItem(at: url)
}

/// Builds a minimal but structurally valid fake openuu.app: Info.plist
/// naming a CFBundleExecutable, the executable file itself, a resources
/// tree with an icon, and some nested payload content.
@discardableResult
private func makeFakeSourceBundle(
    in dir: URL,
    name: String = "openuu.app",
    useRealMachO: Bool = false,
    includeIconKeys: Bool = true
) throws -> URL {
    let bundle = dir.appendingPathComponent(name, isDirectory: true)
    let contents = bundle.appendingPathComponent("Contents", isDirectory: true)
    let macOS = contents.appendingPathComponent("MacOS", isDirectory: true)
    let resources = contents.appendingPathComponent("Resources", isDirectory: true)
    let nshDir = resources.appendingPathComponent("nsh", isDirectory: true)
    for sub in [macOS, resources, nshDir] {
        try FileManager.default.createDirectory(at: sub, withIntermediateDirectories: true)
    }

    var plist: [String: Any] = [
        "CFBundleExecutable": "openuu",
        "CFBundleIdentifier": "dev.openuu.app",
        "CFBundleName": "openuu",
        "CFBundleDisplayName": "openuu",
        "CFBundleShortVersionString": "1.0",
        "CFBundleVersion": "42",
        "LSMinimumSystemVersion": "14.0",
    ]
    if includeIconKeys {
        plist["CFBundleIconFile"] = "AppIcon"
        plist["CFBundleIconName"] = "AppIcon"
    }
    let plistData = try PropertyListSerialization.data(
        fromPropertyList: plist, format: .xml, options: 0
    )
    try plistData.write(to: contents.appendingPathComponent("Info.plist"))

    let execURL = macOS.appendingPathComponent("openuu")
    if useRealMachO {
        // /bin/cat is a tiny system Mach-O already present on every macOS
        // installation; copying it never executes anything.
        try FileManager.default.copyItem(
            at: URL(fileURLWithPath: "/bin/cat"),
            to: execURL
        )
    } else {
        let script = "#!/bin/sh\necho fake openuu runner\n"
        try script.write(to: execURL, atomically: true, encoding: .utf8)
    }
    try FileManager.default.setAttributes(
        [.posixPermissions: 0o755],
        ofItemAtPath: execURL.path
    )

    // Minimal .icns: magic header + length + filler. Never parsed by tests.
    var icns = Data([0x69, 0x63, 0x6E, 0x73, 0x00, 0x00, 0x10, 0x00])
    icns.append(Data(repeating: 0xAB, count: 64))
    try icns.write(to: resources.appendingPathComponent("AppIcon.icns"))

    try "{\"application\":true}".write(
        to: nshDir.appendingPathComponent("capabilities.json"),
        atomically: true,
        encoding: .utf8
    )
    return bundle
}

private func makeIconFile(in dir: URL, name: String = "custom.icns") throws -> URL {
    var icns = Data([0x69, 0x63, 0x6E, 0x73, 0x00, 0x00, 0x08, 0x00])
    icns.append(Data(repeating: 0xCD, count: 32))
    let url = dir.appendingPathComponent(name)
    try icns.write(to: url)
    return url
}

/// Recursive fingerprint of every file's relative path, size, and content
/// hash inside a directory, plus symlink targets. Used to prove the source
/// bundle is byte-for-byte untouched and that clones carry source content.
private func fingerprintTree(at root: URL) throws -> [String: String] {
    var result: [String: String] = [:]
    guard let enumerator = FileManager.default.enumerator(
        at: root,
        includingPropertiesForKeys: [.isSymbolicLinkKey, .isDirectoryKey],
        options: []
    ) else {
        throw FixtureError.setupFailed("cannot enumerate \(root.path)")
    }
    for case let url as URL in enumerator {
        let rel = String(url.path.dropFirst(root.path.count + 1))
        let values = try url.resourceValues(forKeys: [.isSymbolicLinkKey, .isDirectoryKey])
        if values.isSymbolicLink == true {
            let dest = try FileManager.default.destinationOfSymbolicLink(atPath: url.path)
            result[rel] = "symlink:\(dest)"
        } else if values.isDirectory == true {
            result[rel] = "dir"
        } else {
            let data = try Data(contentsOf: url)
            var hasher = Hasher()
            data.withUnsafeBytes { hasher.combine(bytes: $0) }
            result[rel] = "file:\(data.count):\(hasher.finalize())"
        }
    }
    return result
}

private func entries(in dir: URL) throws -> [String] {
    try FileManager.default.contentsOfDirectory(atPath: dir.path)
        // The cross-process operation lock file is permanent bookkeeping.
        .filter { $0 != ".openuu-remoteapp.lock" }
        .sorted()
}

private func readPlist(bundleURL: URL) throws -> [String: Any] {
    let data = try Data(
        contentsOf: bundleURL
            .appendingPathComponent("Contents", isDirectory: true)
            .appendingPathComponent("Info.plist")
    )
    let object = try PropertyListSerialization.propertyList(from: data, options: [], format: nil)
    guard let plist = object as? [String: Any] else {
        throw FixtureError.setupFailed("plist is not a dictionary")
    }
    return plist
}

private let noopSign: RemoteAppBundleManager.SignOperation = { _ in }

private func makeManager(
    sign: @escaping RemoteAppBundleManager.SignOperation = noopSign
) -> RemoteAppBundleManager {
    RemoteAppBundleManager(sign: sign)
}

private let finderIdentity = OpenuuRemoteAppIdentity(
    hostId: "host-6f3a9c1e",
    appId: "com.example.finder",
    appName: "Finder on Workstation"
)
private let safariIdentity = OpenuuRemoteAppIdentity(
    hostId: "host-6f3a9c1e",
    appId: "com.example.safari",
    appName: "Safari on Workstation"
)

// MARK: - Digest determinism

@Test func digestMatchesIndependentSha256Vectors() {
    // Vectors computed independently with python3 hashlib.sha256 over the
    // canonical input: "dev.openuu.remoteapp.v1" NUL, then each of hostId and
    // appId as a big-endian UInt32 length prefix followed by its UTF-8 bytes.
    #expect(
        OpenuuRemoteAppDigest.stableDigest(hostId: "host-6f3a9c1e", appId: "com.example.finder")
            == "b614eb9548adeb3f"
    )
    #expect(
        OpenuuRemoteAppDigest.stableDigest(hostId: "host-6f3a9c1e", appId: "com.example.safari")
            == "dfc7bca60e2b7a11"
    )
    #expect(
        OpenuuRemoteAppDigest.stableDigest(hostId: "host-b7712d04", appId: "com.example.finder")
            == "c423f1e15108c09c"
    )
    // Order sensitivity: swapping host and app must not collide.
    #expect(
        OpenuuRemoteAppDigest.stableDigest(hostId: "com.example.finder", appId: "host-6f3a9c1e")
            == "9dd0e8f5d0c4709d"
    )
    // Non-ASCII identifiers digest over UTF-8 bytes.
    #expect(
        OpenuuRemoteAppDigest.stableDigest(hostId: "主机-ABC123", appId: "应用-XYZ789")
            == "1972c1086d38231f"
    )
}

@Test func digestDerivesStableDistinctBundleIdsAndPaths() {
    let a = OpenuuRemoteAppDigest.stableDigest(hostId: "host-6f3a9c1e", appId: "com.example.finder")
    let b = OpenuuRemoteAppDigest.stableDigest(hostId: "host-6f3a9c1e", appId: "com.example.safari")
    let c = OpenuuRemoteAppDigest.stableDigest(hostId: "host-b7712d04", appId: "com.example.finder")
    #expect(a != b)
    #expect(a != c)
    #expect(b != c)
    // Same input, same digest — stability across calls.
    #expect(a == OpenuuRemoteAppDigest.stableDigest(hostId: "host-6f3a9c1e", appId: "com.example.finder"))
    #expect(a.count == 16)
    #expect(a.allSatisfy { $0.isHexDigit && !$0.isUppercase })

    let bundleID = OpenuuRemoteAppDigest.bundleIdentifier(
        prefix: "dev.openuu.remoteapp",
        hostId: "host-6f3a9c1e",
        appId: "com.example.finder"
    )
    #expect(bundleID == "dev.openuu.remoteapp.b614eb9548adeb3f")
    let dirName = OpenuuRemoteAppDigest.directoryName(hostId: "host-6f3a9c1e", appId: "com.example.finder")
    #expect(dirName == "openuu-remote-b614eb9548adeb3f.app")
}

// MARK: - Identity validation

@Test func validationRejectsEmptyOverlongAndControlCharacterInputs() {
    #expect(OpenuuRemoteAppValidation.validate(
        OpenuuRemoteAppIdentity(hostId: "", appId: "a", appName: "n")
    ) != nil)
    #expect(OpenuuRemoteAppValidation.validate(
        OpenuuRemoteAppIdentity(hostId: "h", appId: "", appName: "n")
    ) != nil)
    #expect(OpenuuRemoteAppValidation.validate(
        OpenuuRemoteAppIdentity(hostId: "h", appId: "a", appName: "")
    ) != nil)
    #expect(OpenuuRemoteAppValidation.validate(
        OpenuuRemoteAppIdentity(hostId: String(repeating: "h", count: 257), appId: "a", appName: "n")
    ) != nil)
    #expect(OpenuuRemoteAppValidation.validate(
        OpenuuRemoteAppIdentity(hostId: "h", appId: String(repeating: "a", count: 257), appName: "n")
    ) != nil)
    #expect(OpenuuRemoteAppValidation.validate(
        OpenuuRemoteAppIdentity(hostId: "h", appId: "a", appName: String(repeating: "n", count: 129))
    ) != nil)
    #expect(OpenuuRemoteAppValidation.validate(
        OpenuuRemoteAppIdentity(hostId: "h\u{0}zero", appId: "a", appName: "n")
    ) != nil)
    #expect(OpenuuRemoteAppValidation.validate(
        OpenuuRemoteAppIdentity(hostId: "h", appId: "a\nb", appName: "n")
    ) != nil)
    #expect(OpenuuRemoteAppValidation.validate(
        OpenuuRemoteAppIdentity(hostId: "h", appId: "a", appName: "n\twith\ttabs")
    ) != nil)
    // Boundary values pass.
    #expect(OpenuuRemoteAppValidation.validate(
        OpenuuRemoteAppIdentity(
            hostId: String(repeating: "h", count: 256),
            appId: String(repeating: "a", count: 256),
            appName: String(repeating: "n", count: 128)
        )
    ) == nil)
}

// MARK: - Install: plist identity contract

@Test func installProducesExactPlistIdentityContract() throws {
    let tmp = try makeTempDir("plist")
    defer { cleanup(tmp) }
    let source = try makeFakeSourceBundle(in: tmp)
    let root = try makeTempDir("plist-root")
    defer { cleanup(root) }

    let manager = makeManager()
    let installed = try manager.install(
        identity: finderIdentity,
        sourceBundleURL: source,
        destinationRoot: root
    )

    let expectedLeaf = "openuu-remote-b614eb9548adeb3f.app"
    #expect(installed.lastPathComponent == expectedLeaf)
    #expect(installed.deletingLastPathComponent().path == root.path)

    let plist = try readPlist(bundleURL: installed)
    #expect(plist["CFBundleIdentifier"] as? String == "dev.openuu.remoteapp.b614eb9548adeb3f")
    #expect(plist["CFBundleName"] as? String == "Finder on Workstation")
    #expect(plist["CFBundleDisplayName"] as? String == "Finder on Workstation")

    // The boot/FFI contract: exactly hostId, appId, appName strings under
    // the OpenuuRemoteApp key.
    let metadata = try #require(plist["OpenuuRemoteApp"] as? [String: Any])
    #expect(metadata.count == 3)
    #expect(metadata["hostId"] as? String == "host-6f3a9c1e")
    #expect(metadata["appId"] as? String == "com.example.finder")
    #expect(metadata["appName"] as? String == "Finder on Workstation")

    // Round-trip through the same parser the boot side will use.
    let boot = try #require(OpenuuRemoteAppPlist.bootMetadata(bundleURL: installed))
    #expect(boot.hostId == "host-6f3a9c1e")
    #expect(boot.appId == "com.example.finder")
    #expect(boot.appName == "Finder on Workstation")
    #expect(boot.bundleIdentifier == "dev.openuu.remoteapp.b614eb9548adeb3f")

    // Untouched keys survive the patch.
    #expect(plist["CFBundleShortVersionString"] as? String == "1.0")
    #expect(plist["CFBundleExecutable"] as? String == "openuu")

    // The executable came across and stays executable.
    let execURL = installed
        .appendingPathComponent("Contents", isDirectory: true)
        .appendingPathComponent("MacOS", isDirectory: true)
        .appendingPathComponent("openuu")
    #expect(FileManager.default.isExecutableFile(atPath: execURL.path))
}

@Test func installedMetadataReadsBackWhatWasInstalled() throws {
    let tmp = try makeTempDir("readback")
    defer { cleanup(tmp) }
    let source = try makeFakeSourceBundle(in: tmp)
    let root = try makeTempDir("readback-root")
    defer { cleanup(root) }

    let manager = makeManager()
    #expect(try manager.installedMetadata(identity: finderIdentity, destinationRoot: root) == nil)
    try manager.install(identity: finderIdentity, sourceBundleURL: source, destinationRoot: root)
    let readBack = try manager.installedMetadata(identity: finderIdentity, destinationRoot: root)
    let metadata = try #require(readBack)
    #expect(metadata.hostId == finderIdentity.hostId)
    #expect(metadata.appId == finderIdentity.appId)
    #expect(metadata.appName == finderIdentity.appName)
    #expect(metadata.bundleIdentifier == manager.bundleIdentifier(for: finderIdentity))
}

// MARK: - Source bundle preservation

@Test func installNeverModifiesTheSourceBundle() throws {
    let tmp = try makeTempDir("preserve")
    defer { cleanup(tmp) }
    let source = try makeFakeSourceBundle(in: tmp)
    let before = try fingerprintTree(at: source)
    let plistBefore = try Data(contentsOf: source.appendingPathComponent("Contents/Info.plist"))

    let root = try makeTempDir("preserve-root")
    defer { cleanup(root) }
    try makeManager().install(identity: finderIdentity, sourceBundleURL: source, destinationRoot: root)

    let after = try fingerprintTree(at: source)
    #expect(after == before)
    let plistAfter = try Data(contentsOf: source.appendingPathComponent("Contents/Info.plist"))
    #expect(plistAfter == plistBefore)
}

// MARK: - Multiple identities

@Test func multipleIdentitiesCoexistAtDistinctStablePaths() throws {
    let tmp = try makeTempDir("multi")
    defer { cleanup(tmp) }
    let source = try makeFakeSourceBundle(in: tmp)
    let root = try makeTempDir("multi-root")
    defer { cleanup(root) }
    let manager = makeManager()

    let urlA = try manager.install(identity: finderIdentity, sourceBundleURL: source, destinationRoot: root)
    let urlB = try manager.install(identity: safariIdentity, sourceBundleURL: source, destinationRoot: root)

    #expect(urlA != urlB)
    #expect(urlA.lastPathComponent == "openuu-remote-b614eb9548adeb3f.app")
    #expect(urlB.lastPathComponent == "openuu-remote-dfc7bca60e2b7a11.app")

    let plistA = try readPlist(bundleURL: urlA)
    let plistB = try readPlist(bundleURL: urlB)
    #expect(plistA["CFBundleIdentifier"] as? String != plistB["CFBundleIdentifier"] as? String)
    #expect((plistA["OpenuuRemoteApp"] as? [String: Any])?["appId"] as? String == "com.example.finder")
    #expect((plistB["OpenuuRemoteApp"] as? [String: Any])?["appId"] as? String == "com.example.safari")

    #expect(try entries(in: root) == [
        "openuu-remote-b614eb9548adeb3f.app",
        "openuu-remote-dfc7bca60e2b7a11.app",
    ])

    // Removing one leaves the other fully intact.
    #expect(try manager.uninstall(identity: safariIdentity, destinationRoot: root) == true)
    #expect(FileManager.default.fileExists(atPath: urlA.path))
    #expect(!FileManager.default.fileExists(atPath: urlB.path))
    let survivorInfo = try manager.installedMetadata(identity: finderIdentity, destinationRoot: root)
    let survivor = try #require(survivorInfo)
    #expect(survivor.appName == "Finder on Workstation")
}

@Test func pathsAreStableAcrossManagerInstances() throws {
    let tmp = try makeTempDir("stable")
    defer { cleanup(tmp) }
    let source = try makeFakeSourceBundle(in: tmp)
    let root = try makeTempDir("stable-root")
    defer { cleanup(root) }

    let first = try makeManager().install(
        identity: finderIdentity, sourceBundleURL: source, destinationRoot: root
    )
    // A brand-new manager instance (as a later app launch would construct)
    // resolves the identical destination — stability is a pure function of
    // (hostId, appId), not of process state.
    let second = try makeManager().install(
        identity: finderIdentity, sourceBundleURL: source, destinationRoot: root
    )
    #expect(first == second)
    let predicted = makeManager().unmanagedBundlePath(identity: finderIdentity, destinationRoot: root)
    #expect(predicted.lastPathComponent == first.lastPathComponent)
}

// MARK: - Dangerous names and paths

@Test func hostileDisplayNamesNeverEscapeIntoPathsOrShells() throws {
    let tmp = try makeTempDir("hostile")
    defer { cleanup(tmp) }
    let source = try makeFakeSourceBundle(in: tmp)
    let root = try makeTempDir("hostile-root")
    defer { cleanup(root) }

    // Every shell-active character class that would be catastrophic if any
    // interpolation into a shell command line existed: command substitution,
    // path traversal, globbing, quoting, whitespace, redirection.
    let hostile = OpenuuRemoteAppIdentity(
        hostId: "host-6f3a9c1e",
        appId: "com.example.evil",
        appName: "$(rm -rf ~)`id`/../../etc; rm *|sh \"'&<>\\ global"
    )
    #expect(OpenuuRemoteAppValidation.validate(hostile) == nil)

    let installed = try makeManager().install(
        identity: hostile, sourceBundleURL: source, destinationRoot: root
    )

    // The destination is the hash-keyed leaf and nothing else. Nothing in
    // the filesystem reflects the display name.
    #expect(installed.lastPathComponent.hasPrefix("openuu-remote-"))
    #expect(installed.lastPathComponent.hasSuffix(".app"))
    #expect(!installed.path.contains("rm"))
    #expect(!installed.path.contains(".."))
    #expect(try entries(in: root) == [installed.lastPathComponent])

    // The plist carries the string verbatim — PropertyListSerialization does
    // the XML escaping, and no shell ever sees it.
    let metadata = try #require(OpenuuRemoteAppPlist.bootMetadata(bundleURL: installed))
    #expect(metadata.appName == hostile.appName)
}

@Test func installRejectsControlCharactersBeforeTouchingDisk() throws {
    let tmp = try makeTempDir("ctrl")
    defer { cleanup(tmp) }
    let source = try makeFakeSourceBundle(in: tmp)
    let root = try makeTempDir("ctrl-root")
    defer { cleanup(root) }

    let bad = OpenuuRemoteAppIdentity(hostId: "h\n", appId: "a", appName: "n")
    do {
        _ = try makeManager().install(identity: bad, sourceBundleURL: source, destinationRoot: root)
        Issue.record("expected invalidIdentity")
    } catch let RemoteAppBundleError.invalidIdentity(detail) {
        #expect(detail.contains("control characters"))
    }
    #expect(try entries(in: root).isEmpty)
}

@Test func symlinkAtDestinationIsForeignAndNeverFollowedOrRemoved() throws {
    let tmp = try makeTempDir("symlink")
    defer { cleanup(tmp) }
    let source = try makeFakeSourceBundle(in: tmp)
    let root = try makeTempDir("symlink-root")
    defer { cleanup(root) }
    let manager = makeManager()

    // An attacker-controlled symlink sitting exactly where the bundle would
    // be installed, pointing at a victim directory.
    let victim = try makeTempDir("victim")
    defer { cleanup(victim) }
    try "precious".write(
        to: victim.appendingPathComponent("keepme.txt"), atomically: true, encoding: .utf8
    )
    let leaf = OpenuuRemoteAppDigest.directoryName(
        hostId: finderIdentity.hostId, appId: finderIdentity.appId
    )
    let linkURL = root.appendingPathComponent(leaf, isDirectory: true)
    try FileManager.default.createSymbolicLink(at: linkURL, withDestinationURL: victim)

    do {
        _ = try manager.install(identity: finderIdentity, sourceBundleURL: source, destinationRoot: root)
        Issue.record("expected foreignObjectAtDestination")
    } catch let RemoteAppBundleError.foreignObjectAtDestination(detail) {
        #expect(detail.contains("symlink"))
    }

    // The symlink and its target are both untouched.
    var statBuf = stat()
    #expect(lstat(linkURL.path, &statBuf) == 0)
    #expect((statBuf.st_mode & S_IFMT) == S_IFLNK)
    #expect(FileManager.default.fileExists(atPath: victim.appendingPathComponent("keepme.txt").path))
    // Nothing was written through the symlink into the victim directory.
    #expect(try entries(in: victim) == ["keepme.txt"])

    // Uninstall likewise refuses and removes nothing.
    do {
        _ = try manager.uninstall(identity: finderIdentity, destinationRoot: root)
        Issue.record("expected foreignObjectAtDestination on uninstall")
    } catch is RemoteAppBundleError {
        // expected
    }
    #expect(lstat(linkURL.path, &statBuf) == 0)
    #expect((statBuf.st_mode & S_IFMT) == S_IFLNK)
    #expect(FileManager.default.fileExists(atPath: victim.appendingPathComponent("keepme.txt").path))
}

@Test func foreignBundleDirectoryAtDestinationIsNeverOverwritten() throws {
    let tmp = try makeTempDir("foreign")
    defer { cleanup(tmp) }
    let source = try makeFakeSourceBundle(in: tmp)
    let root = try makeTempDir("foreign-root")
    defer { cleanup(root) }
    let manager = makeManager()

    // Some other .app directory that happens to sit at the digest path —
    // it has Contents/Info.plist but no openuu boot metadata.
    let leaf = OpenuuRemoteAppDigest.directoryName(
        hostId: finderIdentity.hostId, appId: finderIdentity.appId
    )
    let squatter = root.appendingPathComponent(leaf, isDirectory: true)
    let foreignMarker = squatter.appendingPathComponent("contents.txt")
    try FileManager.default.createDirectory(at: squatter, withIntermediateDirectories: true)
    try "not yours".write(to: foreignMarker, atomically: true, encoding: .utf8)

    do {
        _ = try manager.install(identity: finderIdentity, sourceBundleURL: source, destinationRoot: root)
        Issue.record("expected foreignObjectAtDestination")
    } catch let RemoteAppBundleError.foreignObjectAtDestination(detail) {
        #expect(detail.contains("metadata"))
    }
    #expect(try String(contentsOf: foreignMarker, encoding: .utf8) == "not yours")

    do {
        _ = try manager.uninstall(identity: finderIdentity, destinationRoot: root)
        Issue.record("expected foreignObjectAtDestination on uninstall")
    } catch is RemoteAppBundleError {
        // expected
    }
    #expect(try String(contentsOf: foreignMarker, encoding: .utf8) == "not yours")
}

@Test func regularFileAtDestinationIsForeign() throws {
    let tmp = try makeTempDir("fileforeign")
    defer { cleanup(tmp) }
    let source = try makeFakeSourceBundle(in: tmp)
    let root = try makeTempDir("fileforeign-root")
    defer { cleanup(root) }

    let leaf = OpenuuRemoteAppDigest.directoryName(
        hostId: finderIdentity.hostId, appId: finderIdentity.appId
    )
    let fileURL = root.appendingPathComponent(leaf)
    try "plain file".write(to: fileURL, atomically: true, encoding: .utf8)

    do {
        _ = try makeManager().install(
            identity: finderIdentity, sourceBundleURL: source, destinationRoot: root
        )
        Issue.record("expected foreignObjectAtDestination")
    } catch let RemoteAppBundleError.foreignObjectAtDestination(detail) {
        #expect(detail.contains("non-directory"))
    }
    #expect(try String(contentsOf: fileURL, encoding: .utf8) == "plain file")
}

@Test func tamperedCloneMetadataIsTreatedAsForeign() throws {
    let tmp = try makeTempDir("tampered")
    defer { cleanup(tmp) }
    let source = try makeFakeSourceBundle(in: tmp)
    let root = try makeTempDir("tampered-root")
    defer { cleanup(root) }
    let manager = makeManager()

    let installed = try manager.install(
        identity: finderIdentity, sourceBundleURL: source, destinationRoot: root
    )
    // Hand-edit the installed clone's metadata to claim a different identity.
    // A same-path bundle whose metadata does not match the identity being
    // managed must never be overwritten or removed by that identity.
    let plistURL = installed
        .appendingPathComponent("Contents", isDirectory: true)
        .appendingPathComponent("Info.plist")
    var plist = try readPlist(bundleURL: installed)
    var metadata = try #require(plist["OpenuuRemoteApp"] as? [String: Any])
    metadata["hostId"] = "attacker-controlled-host"
    plist["OpenuuRemoteApp"] = metadata
    let data = try PropertyListSerialization.data(fromPropertyList: plist, format: .xml, options: 0)
    try data.write(to: plistURL)

    do {
        _ = try manager.install(identity: finderIdentity, sourceBundleURL: source, destinationRoot: root)
        Issue.record("expected foreignObjectAtDestination for tampered metadata")
    } catch let RemoteAppBundleError.foreignObjectAtDestination(detail) {
        #expect(detail.contains("different identity"))
    }
    do {
        _ = try manager.uninstall(identity: finderIdentity, destinationRoot: root)
        Issue.record("expected foreignObjectAtDestination for tampered uninstall")
    } catch is RemoteAppBundleError {
        // expected
    }
    // The tampered bundle still stands.
    #expect(FileManager.default.fileExists(atPath: installed.path))
}

@Test func symlinkedSourceBundleIsRejected() throws {
    let tmp = try makeTempDir("srclink")
    defer { cleanup(tmp) }
    let source = try makeFakeSourceBundle(in: tmp)
    let root = try makeTempDir("srclink-root")
    defer { cleanup(root) }

    let link = tmp.appendingPathComponent("linked.app", isDirectory: true)
    try FileManager.default.createSymbolicLink(at: link, withDestinationURL: source)
    do {
        _ = try makeManager().install(
            identity: finderIdentity, sourceBundleURL: link, destinationRoot: root
        )
        Issue.record("expected invalidSourceBundle")
    } catch let RemoteAppBundleError.invalidSourceBundle(detail) {
        #expect(detail.contains("symlink"))
    }
    #expect(try entries(in: root).isEmpty)
}

@Test func malformedSourceBundlesAreRejected() throws {
    let tmp = try makeTempDir("badsource")
    defer { cleanup(tmp) }
    let root = try makeTempDir("badsource-root")
    defer { cleanup(root) }
    let manager = makeManager()

    // Not a bundle at all.
    let notABundle = tmp.appendingPathComponent("empty.app", isDirectory: true)
    try FileManager.default.createDirectory(at: notABundle, withIntermediateDirectories: true)
    do {
        _ = try manager.install(identity: finderIdentity, sourceBundleURL: notABundle, destinationRoot: root)
        Issue.record("expected invalidSourceBundle for empty directory")
    } catch is RemoteAppBundleError {
        // expected
    }

    // Missing executable.
    let noExec = tmp.appendingPathComponent("noexec.app", isDirectory: true)
    let contents = noExec.appendingPathComponent("Contents", isDirectory: true)
    try FileManager.default.createDirectory(at: contents, withIntermediateDirectories: true)
    let plistData = try PropertyListSerialization.data(
        fromPropertyList: ["CFBundleExecutable": "openuu"], format: .xml, options: 0
    )
    try plistData.write(to: contents.appendingPathComponent("Info.plist"))
    do {
        _ = try manager.install(identity: finderIdentity, sourceBundleURL: noExec, destinationRoot: root)
        Issue.record("expected invalidSourceBundle for missing executable")
    } catch let RemoteAppBundleError.invalidSourceBundle(detail) {
        #expect(detail.contains("executable"))
    }

    // Nonexistent path.
    do {
        _ = try manager.install(
            identity: finderIdentity,
            sourceBundleURL: tmp.appendingPathComponent("ghost.app"),
            destinationRoot: root
        )
        Issue.record("expected invalidSourceBundle for missing bundle")
    } catch is RemoteAppBundleError {
        // expected
    }
    #expect(try entries(in: root).isEmpty)
}

@Test func invalidDestinationRootsAreRejected() throws {
    let tmp = try makeTempDir("badroot")
    defer { cleanup(tmp) }
    let source = try makeFakeSourceBundle(in: tmp)
    let manager = makeManager()

    // Nonexistent root.
    do {
        _ = try manager.install(
            identity: finderIdentity,
            sourceBundleURL: source,
            destinationRoot: tmp.appendingPathComponent("no-such-dir", isDirectory: true)
        )
        Issue.record("expected invalidDestinationRoot")
    } catch is RemoteAppBundleError {
        // expected
    }

    // Root is a regular file.
    let fileRoot = tmp.appendingPathComponent("afile")
    try "x".write(to: fileRoot, atomically: true, encoding: .utf8)
    do {
        _ = try manager.install(
            identity: finderIdentity, sourceBundleURL: source, destinationRoot: fileRoot
        )
        Issue.record("expected invalidDestinationRoot for file root")
    } catch is RemoteAppBundleError {
        // expected
    }
}

@Test func symlinkedDestinationRootCanonicalizesInsideRealRoot() throws {
    let tmp = try makeTempDir("rootlink")
    defer { cleanup(tmp) }
    let source = try makeFakeSourceBundle(in: tmp)
    let realRoot = try makeTempDir("rootlink-real")
    defer { cleanup(realRoot) }

    // Reach the destination root through a symlink, the way /tmp itself is
    // a symlink on macOS. The bundle must physically land inside the real
    // directory — canonicalization happens once, up front.
    let link = tmp.appendingPathComponent("root-link", isDirectory: true)
    try FileManager.default.createSymbolicLink(at: link, withDestinationURL: realRoot)

    let installed = try makeManager().install(
        identity: finderIdentity, sourceBundleURL: source, destinationRoot: link
    )
    #expect(installed.deletingLastPathComponent().path == realRoot.path)
    #expect(try entries(in: realRoot) == [installed.lastPathComponent])
}

// MARK: - Reinstall / update

@Test func reinstallUpdatesInPlaceAtSamePath() throws {
    let tmp = try makeTempDir("update")
    defer { cleanup(tmp) }
    let source = try makeFakeSourceBundle(in: tmp)
    let root = try makeTempDir("update-root")
    defer { cleanup(root) }
    let manager = makeManager()

    let first = try manager.install(identity: finderIdentity, sourceBundleURL: source, destinationRoot: root)

    // Mutate the source: new payload content, new display name.
    try "v2 payload".write(
        to: source
            .appendingPathComponent("Contents/Resources", isDirectory: true)
            .appendingPathComponent("build-marker.txt"),
        atomically: true,
        encoding: .utf8
    )
    let renamed = OpenuuRemoteAppIdentity(
        hostId: finderIdentity.hostId,
        appId: finderIdentity.appId,
        appName: "Finder (renamed)"
    )
    let second = try manager.install(identity: renamed, sourceBundleURL: source, destinationRoot: root)

    // Same stable path and bundle identifier; exactly one bundle exists.
    #expect(first == second)
    #expect(try entries(in: root) == [first.lastPathComponent])
    #expect(manager.bundleIdentifier(for: renamed) == manager.bundleIdentifier(for: finderIdentity))

    // New content and new display name are live.
    let marker = second
        .appendingPathComponent("Contents/Resources/build-marker.txt")
    #expect(try String(contentsOf: marker, encoding: .utf8) == "v2 payload")
    let renamedInfo = try manager.installedMetadata(identity: renamed, destinationRoot: root)
    let metadata = try #require(renamedInfo)
    #expect(metadata.appName == "Finder (renamed)")
}

@Test func failedUpdatePreservesThePreviousValidBundle() throws {
    let tmp = try makeTempDir("rollback")
    defer { cleanup(tmp) }
    let source = try makeFakeSourceBundle(in: tmp)
    let root = try makeTempDir("rollback-root")
    defer { cleanup(root) }

    try makeManager().install(identity: finderIdentity, sourceBundleURL: source, destinationRoot: root)
    let leaf = OpenuuRemoteAppDigest.directoryName(
        hostId: finderIdentity.hostId, appId: finderIdentity.appId
    )
    let installed = root.appendingPathComponent(leaf, isDirectory: true)
    let before = try fingerprintTree(at: installed)

    // Reinstall with a signer that always fails — the update must not
    // disturb the installed bundle in any way.
    let failing = RemoteAppBundleManager { _ in
        throw RemoteAppBundleError.signingFailed("injected failure for test")
    }
    do {
        _ = try failing.install(identity: finderIdentity, sourceBundleURL: source, destinationRoot: root)
        Issue.record("expected signingFailed")
    } catch let RemoteAppBundleError.signingFailed(detail) {
        #expect(detail.contains("injected failure"))
    }

    let after = try fingerprintTree(at: installed)
    #expect(after == before)
    // No staging or backup debris left behind.
    #expect(try entries(in: root) == [leaf])
}

// MARK: - Failure cleanup

@Test func signingFailureOnFreshInstallLeavesNoTrace() throws {
    let tmp = try makeTempDir("signfail")
    defer { cleanup(tmp) }
    let source = try makeFakeSourceBundle(in: tmp)
    let root = try makeTempDir("signfail-root")
    defer { cleanup(root) }

    let failing = RemoteAppBundleManager { _ in
        throw RemoteAppBundleError.signingFailed("injected failure for test")
    }
    do {
        _ = try failing.install(identity: finderIdentity, sourceBundleURL: source, destinationRoot: root)
        Issue.record("expected signingFailed")
    } catch let RemoteAppBundleError.signingFailed(detail) {
        #expect(detail.contains("injected failure"))
    }
    // No bundle, no staging directories, nothing at all.
    #expect(try entries(in: root).isEmpty)

    // After the signer recovers, the same install succeeds — failures are
    // not sticky.
    let installed = try makeManager().install(
        identity: finderIdentity, sourceBundleURL: source, destinationRoot: root
    )
    #expect(FileManager.default.fileExists(atPath: installed.path))
}

@Test func signerErrorsNotOfOurTypeAreWrappedAsSigningFailed() throws {
    let tmp = try makeTempDir("signwrap")
    defer { cleanup(tmp) }
    let source = try makeFakeSourceBundle(in: tmp)
    let root = try makeTempDir("signwrap-root")
    defer { cleanup(root) }

    struct PlainError: Error {}
    let failing = RemoteAppBundleManager { _ in throw PlainError() }
    do {
        _ = try failing.install(identity: finderIdentity, sourceBundleURL: source, destinationRoot: root)
        Issue.record("expected signingFailed")
    } catch is RemoteAppBundleError {
        // expected — any signer error surfaces as a RemoteAppBundleError
    }
    #expect(try entries(in: root).isEmpty)
}

@Test func signingIsInvokedWithTheStagedBundleExactlyOnce() throws {
    let tmp = try makeTempDir("signcall")
    defer { cleanup(tmp) }
    let source = try makeFakeSourceBundle(in: tmp)
    let root = try makeTempDir("signcall-root")
    defer { cleanup(root) }

    final class Recorder: @unchecked Sendable {
        var paths: [String] = []
    }
    let recorder = Recorder()
    let recording = RemoteAppBundleManager { url in
        recorder.paths.append(url.path)
    }
    let installed = try recording.install(
        identity: finderIdentity, sourceBundleURL: source, destinationRoot: root
    )
    #expect(recorder.paths.count == 1)
    // Signing happens on the staging copy, which then becomes the installed
    // bundle: same leaf name, inside the destination root.
    let signedURL = try #require(recorder.paths.first.map { URL(fileURLWithPath: $0) })
    #expect(signedURL.lastPathComponent == installed.lastPathComponent)
    #expect(signedURL.path.hasPrefix(root.path))
}

// MARK: - Uninstall

@Test func uninstallRemovesOnlyTheMatchingManagedClone() throws {
    let tmp = try makeTempDir("uninstall")
    defer { cleanup(tmp) }
    let source = try makeFakeSourceBundle(in: tmp)
    let root = try makeTempDir("uninstall-root")
    defer { cleanup(root) }
    let manager = makeManager()

    #expect(try manager.uninstall(identity: finderIdentity, destinationRoot: root) == false)

    let installed = try manager.install(
        identity: finderIdentity, sourceBundleURL: source, destinationRoot: root
    )
    #expect(try manager.uninstall(identity: finderIdentity, destinationRoot: root) == true)
    #expect(!FileManager.default.fileExists(atPath: installed.path))
    #expect(try manager.uninstall(identity: finderIdentity, destinationRoot: root) == false)
    // Only the digest-keyed leaf ever existed; nothing else in root.
    #expect(try entries(in: root).isEmpty)
}

// MARK: - Icon handling

@Test func callerSuppliedIconReplacesBundleIcon() throws {
    let tmp = try makeTempDir("icon")
    defer { cleanup(tmp) }
    let source = try makeFakeSourceBundle(in: tmp)
    let icon = try makeIconFile(in: tmp)
    let root = try makeTempDir("icon-root")
    defer { cleanup(root) }

    let installed = try makeManager().install(
        identity: finderIdentity, sourceBundleURL: source, destinationRoot: root, iconFileURL: icon
    )
    let plist = try readPlist(bundleURL: installed)
    #expect(plist["CFBundleIconFile"] as? String == "openuu-remoteapp.icns")
    // Asset-catalog icon names take precedence over CFBundleIconFile, so the
    // key must be gone for the custom .icns to win.
    #expect(plist["CFBundleIconName"] == nil)

    let installedIcon = installed
        .appendingPathComponent("Contents/Resources/openuu-remoteapp.icns")
    let written = try Data(contentsOf: installedIcon)
    let original = try Data(contentsOf: icon)
    #expect(written == original)
}

@Test func absentCallerIconRetainsSourceIcon() throws {
    let tmp = try makeTempDir("noicon")
    defer { cleanup(tmp) }
    let source = try makeFakeSourceBundle(in: tmp)
    let root = try makeTempDir("noicon-root")
    defer { cleanup(root) }

    let installed = try makeManager().install(
        identity: finderIdentity, sourceBundleURL: source, destinationRoot: root
    )
    let plist = try readPlist(bundleURL: installed)
    #expect(plist["CFBundleIconFile"] as? String == "AppIcon")
    #expect(plist["CFBundleIconName"] as? String == "AppIcon")
    let iconPath = installed.appendingPathComponent("Contents/Resources/AppIcon.icns")
    #expect(FileManager.default.fileExists(atPath: iconPath.path))
}

@Test func invalidIconFileIsRejectedBeforeAnyWrite() throws {
    let tmp = try makeTempDir("badicon")
    defer { cleanup(tmp) }
    let source = try makeFakeSourceBundle(in: tmp)
    let root = try makeTempDir("badicon-root")
    defer { cleanup(root) }

    // Not icns content.
    let fake = tmp.appendingPathComponent("fake.icns")
    try "definitely not an icns file".write(to: fake, atomically: true, encoding: .utf8)
    do {
        _ = try makeManager().install(
            identity: finderIdentity, sourceBundleURL: source, destinationRoot: root, iconFileURL: fake
        )
        Issue.record("expected invalidSourceBundle for fake icon")
    } catch let RemoteAppBundleError.invalidSourceBundle(detail) {
        #expect(detail.contains("icns"))
    }
    #expect(try entries(in: root).isEmpty)

    // Symlinked icon.
    let real = try makeIconFile(in: tmp)
    let link = tmp.appendingPathComponent("icon-link.icns")
    try FileManager.default.createSymbolicLink(at: link, withDestinationURL: real)
    do {
        _ = try makeManager().install(
            identity: finderIdentity, sourceBundleURL: source, destinationRoot: root, iconFileURL: link
        )
        Issue.record("expected invalidSourceBundle for symlink icon")
    } catch is RemoteAppBundleError {
        // expected
    }
    #expect(try entries(in: root).isEmpty)
}

// MARK: - Real codesign integration (uses only tools already on the system)

@Test func defaultAdHocCodesignSignsARealBundle() throws {
    let tmp = try makeTempDir("realsign")
    defer { cleanup(tmp) }
    // The fake bundle carries a real Mach-O (a copy of /bin/cat) so codesign
    // has something signable. Nothing is executed.
    let source = try makeFakeSourceBundle(in: tmp, useRealMachO: true)
    let root = try makeTempDir("realsign-root")
    defer { cleanup(root) }

    // Default manager: production signing path, no injection.
    let installed = try RemoteAppBundleManager().install(
        identity: finderIdentity, sourceBundleURL: source, destinationRoot: root
    )
    #expect(FileManager.default.fileExists(atPath: installed.path))

    // Prove the signature actually landed on the copied Mach-O.
    let verify = Process()
    verify.executableURL = URL(fileURLWithPath: "/usr/bin/codesign")
    verify.arguments = ["--verify", installed.path]
    verify.standardOutput = Pipe()
    verify.standardError = Pipe()
    try verify.run()
    verify.waitUntilExit()
    #expect(verify.terminationStatus == 0)
}

@Test func defaultAdHocCodesignFailureSurfacesAsSigningFailed() throws {
    let tmp = try makeTempDir("realsignfail")
    defer { cleanup(tmp) }
    // Executable with a Mach-O magic header but garbage load commands. Real
    // codesign behavior, probed on this machine against /usr/bin/codesign:
    // such a file is treated as a Mach-O that must be rewritten in place to
    // embed the signature. Once the copied file is read-only (copyItem
    // preserves permissions) the rewrite fails with "Permission denied",
    // exit 1 — a deterministic failure of the real signing path. A
    // shell-script or plain-data executable is NOT suitable here: modern
    // codesign signs those successfully.
    let source = try makeFakeSourceBundle(in: tmp, useRealMachO: false)
    let execURL = source
        .appendingPathComponent("Contents/MacOS", isDirectory: true)
        .appendingPathComponent("openuu")
    try Data([0xCF, 0xFA, 0xED, 0xFE, 0x47, 0x41, 0x52, 0x42]).write(to: execURL)
    try FileManager.default.setAttributes(
        [.posixPermissions: 0o555],
        ofItemAtPath: execURL.path
    )
    let root = try makeTempDir("realsignfail-root")
    defer { cleanup(root) }

    do {
        _ = try RemoteAppBundleManager().install(
            identity: finderIdentity, sourceBundleURL: source, destinationRoot: root
        )
        Issue.record("expected signingFailed from real codesign")
    } catch let RemoteAppBundleError.signingFailed(detail) {
        #expect(detail.contains("codesign"))
    }
    // Real failure cleans up exactly like injected failure: no bundle, no
    // staging debris — even though the staged tree contained read-only
    // files.
    #expect(try entries(in: root).isEmpty)
}

// MARK: - Entitlement preservation (real codesign)

/// Independent extraction helper for tests: runs the same documented
/// `codesign -d --entitlements - --xml` query, reads both pipes to EOF before
/// waiting on the process (never after), and returns the XML from stdout or
/// nil when the bundle carries no entitlements. Raw output is returned to the
/// caller for assertions.
private func extractedEntitlements(of bundleURL: URL) throws -> String? {
    let process = Process()
    process.executableURL = URL(fileURLWithPath: "/usr/bin/codesign")
    process.arguments = ["-d", "--entitlements", "-", "--xml", bundleURL.path]
    let outPipe = Pipe()
    let errPipe = Pipe()
    process.standardOutput = outPipe
    process.standardError = errPipe
    try process.run()
    let outData = outPipe.fileHandleForReading.readDataToEndOfFile()
    let errData = errPipe.fileHandleForReading.readDataToEndOfFile()
    process.waitUntilExit()
    #expect(process.terminationStatus == 0, "codesign -d failed: \(String(data: errData, encoding: .utf8) ?? "")")
    guard let stdout = String(data: outData, encoding: .utf8),
          let xmlStart = stdout.range(of: "<?xml") else {
        return nil
    }
    return String(stdout[xmlStart.lowerBound...])
}

private func adHocSign(_ bundleURL: URL, entitlementsFile: URL?) throws {
    let process = Process()
    process.executableURL = URL(fileURLWithPath: "/usr/bin/codesign")
    var args = ["--force", "--deep"]
    if let entitlementsFile {
        args += ["--entitlements", entitlementsFile.path]
    }
    args += ["--sign", "-", bundleURL.path]
    process.arguments = args
    let errPipe = Pipe()
    process.standardOutput = Pipe()
    process.standardError = errPipe
    try process.run()
    let errData = errPipe.fileHandleForReading.readDataToEndOfFile()
    process.waitUntilExit()
    if process.terminationStatus != 0 {
        throw FixtureError.setupFailed(
            "codesign failed: \(String(data: errData, encoding: .utf8) ?? "")"
        )
    }
}

@Test func realAdHocResignPreservesAssociatedDomainsEntitlements() throws {
    let tmp = try makeTempDir("entitlements")
    defer { cleanup(tmp) }
    // Real Mach-O executable: entitlements live inside the executable's
    // embedded signature, so a script file cannot carry them.
    let source = try makeFakeSourceBundle(in: tmp, useRealMachO: true)

    // Mirror package-macos.sh: sign the source with associated-domains when
    // a passkey domain is configured.
    let entitlementsFile = tmp.appendingPathComponent("probe.entitlements")
    try """
    <?xml version="1.0" encoding="UTF-8"?>
    <!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
    <plist version="1.0"><dict>
    <key>com.apple.developer.associated-domains</key>
    <array><string>webcredentials:example.invalid</string></array>
    </dict></plist>
    """.write(to: entitlementsFile, atomically: true, encoding: .utf8)
    try adHocSign(source, entitlementsFile: entitlementsFile)

    let sourceRaw = try extractedEntitlements(of: source)
    let sourceEntitlements = try #require(sourceRaw)
    #expect(sourceEntitlements.contains("webcredentials:example.invalid"))

    // Install with the default (non-injected) signer. This is exactly the
    // scenario that would previously drop the entitlements silently.
    let root = try makeTempDir("entitlements-root")
    defer { cleanup(root) }
    let installed = try RemoteAppBundleManager().install(
        identity: finderIdentity, sourceBundleURL: source, destinationRoot: root
    )

    // The clone must carry the identical entitlement set.
    let installedRaw = try extractedEntitlements(of: installed)
    let installedEntitlements = try #require(
        installedRaw,
        "installed clone lost its entitlements entirely"
    )
    let parse = { (xml: String) throws -> NSDictionary in
        let data = Data(xml.utf8)
        let object = try PropertyListSerialization.propertyList(from: data, options: [], format: nil)
        return try #require(object as? NSDictionary)
    }
    #expect(try parse(installedEntitlements) == parse(sourceEntitlements))

    // Identity contract is unaffected by entitlement handling.
    let metadata = try #require(OpenuuRemoteAppPlist.bootMetadata(bundleURL: installed))
    #expect(metadata.bundleIdentifier == "dev.openuu.remoteapp.b614eb9548adeb3f")
}

@Test func entitlementFreeSourceStaysEntitlementFree() throws {
    let tmp = try makeTempDir("noentitlements")
    defer { cleanup(tmp) }
    let source = try makeFakeSourceBundle(in: tmp, useRealMachO: true)
    try adHocSign(source, entitlementsFile: nil)
    #expect(try extractedEntitlements(of: source) == nil)

    let root = try makeTempDir("noentitlements-root")
    defer { cleanup(root) }
    let installed = try RemoteAppBundleManager().install(
        identity: finderIdentity, sourceBundleURL: source, destinationRoot: root
    )
    // No entitlements must spontaneously appear in the clone either.
    #expect(try extractedEntitlements(of: installed) == nil)
}

// MARK: - Cross-process operation lock

@Test func lockContentionFailsFastThenSucceedsAfterRelease() throws {
    let tmp = try makeTempDir("lockcontention")
    defer { cleanup(tmp) }
    let source = try makeFakeSourceBundle(in: tmp)
    let root = try makeTempDir("lockcontention-root")
    defer { cleanup(root) }

    // Simulate another process holding the destination-root operation lock
    // by taking the flock externally on the same lock file. flock semantics
    // were probed on this machine: separately opened descriptors conflict
    // identically in-process and across processes.
    let lockURL = root.appendingPathComponent(".openuu-remoteapp.lock")
    let fd = open(lockURL.path, O_CREAT | O_RDWR, 0o644)
    #expect(fd >= 0)
    guard fd >= 0 else { return }
    defer { close(fd) }
    #expect(flock(fd, LOCK_EX | LOCK_NB) == 0)

    let manager = RemoteAppBundleManager(lockTimeout: 0.3, sign: noopSign)
    do {
        _ = try manager.install(identity: finderIdentity, sourceBundleURL: source, destinationRoot: root)
        Issue.record("expected lockUnavailable while lock is held")
    } catch let RemoteAppBundleError.lockUnavailable(detail) {
        #expect(detail.contains("holding"))
    }
    // Nothing was written while contended.
    #expect(try entries(in: root).isEmpty)
    #expect(try manager.installedMetadata(identity: finderIdentity, destinationRoot: root) == nil)

    // Release the lock: the same operation now succeeds.
    #expect(flock(fd, LOCK_UN) == 0)
    let installed = try manager.install(identity: finderIdentity, sourceBundleURL: source, destinationRoot: root)
    #expect(FileManager.default.fileExists(atPath: installed.path))
}

@Test func concurrentOperationsOnSameRootSerializeWithoutLoss() throws {
    let tmp = try makeTempDir("concurrent")
    defer { cleanup(tmp) }
    let source = try makeFakeSourceBundle(in: tmp)
    let root = try makeTempDir("concurrent-root")
    defer { cleanup(root) }

    let identities = [
        finderIdentity,
        safariIdentity,
        OpenuuRemoteAppIdentity(hostId: "host-b7712d04", appId: "com.example.mail", appName: "Mail"),
        OpenuuRemoteAppIdentity(hostId: "host-b7712d04", appId: "com.example.notes", appName: "Notes"),
    ]
    // 16 concurrent installs across 4 identities (each hit 4 times, so the
    // same identity also races with itself) through separate manager
    // instances — as separate processes would. The flock serializes them.
    final class ErrorBox: @unchecked Sendable {
        private let lock = OSAllocatedUnfairLock(initialState: [Int: String]())
        func record(_ i: Int, _ message: String) {
            lock.withLock { $0[i] = message }
        }
        func snapshot() -> [Int: String] { lock.withLock { $0 } }
    }
    let errors = ErrorBox()
    let queue = DispatchQueue(label: "openuu.remoteapp.tests.concurrent")
    DispatchQueue.concurrentPerform(iterations: 16) { i in
        let identity = identities[i % identities.count]
        let manager = RemoteAppBundleManager(lockTimeout: 30, sign: noopSign)
        do {
            _ = try manager.install(identity: identity, sourceBundleURL: source, destinationRoot: root)
        } catch {
            queue.sync { errors.record(i, "\(error)") }
        }
    }
    #expect(errors.snapshot().isEmpty)

    // Every distinct identity has exactly one valid clone at its stable path.
    let manager = makeManager()
    var expectedLeaves: [String] = []
    for identity in identities {
        let maybeMetadata = try manager.installedMetadata(identity: identity, destinationRoot: root)
        let metadata = try #require(
            maybeMetadata,
            "clone missing or invalid after concurrent installs"
        )
        #expect(metadata.appName == identity.appName)
        expectedLeaves.append(manager.unmanagedBundlePath(identity: identity, destinationRoot: root).lastPathComponent)
    }
    #expect(try entries(in: root).sorted() == expectedLeaves.sorted())
}

// MARK: - Intermediate symlink escape prevention

/// Builds a "bundle" whose `Contents` is a symlink to a directory OUTSIDE
/// the bundle. Old leaf-only validation passed this fixture: the leaves
/// `Contents/Info.plist` and the executable are regular files when probed
/// through the link, yet every staged write would have followed the link out.
private func makeSourceWithSymlinkedContents(in dir: URL) throws -> (bundle: URL, outside: URL) {
    let outside = dir.appendingPathComponent("outside-contents", isDirectory: true)
    let macOS = outside.appendingPathComponent("MacOS", isDirectory: true)
    let resources = outside.appendingPathComponent("Resources", isDirectory: true)
    try FileManager.default.createDirectory(at: macOS, withIntermediateDirectories: true)
    try FileManager.default.createDirectory(at: resources, withIntermediateDirectories: true)
    try """
    <?xml version="1.0" encoding="UTF-8"?>
    <plist version="1.0"><dict>
    <key>CFBundleExecutable</key><string>openuu</string>
    <key>CFBundleIdentifier</key><string>dev.openuu.app</string>
    <key>CFBundleIconFile</key><string>AppIcon</string>
    </dict></plist>
    """.write(
        to: outside.appendingPathComponent("Info.plist"), atomically: true, encoding: .utf8
    )
    try "#!/bin/sh\n".write(
        to: macOS.appendingPathComponent("openuu"), atomically: true, encoding: .utf8
    )
    try FileManager.default.setAttributes(
        [.posixPermissions: 0o755], ofItemAtPath: macOS.appendingPathComponent("openuu").path
    )
    try Data([0x69, 0x63, 0x6E, 0x73, 0, 0, 0x10, 0x00]).write(
        to: resources.appendingPathComponent("AppIcon.icns")
    )

    let bundle = dir.appendingPathComponent("linked-contents.app", isDirectory: true)
    try FileManager.default.createDirectory(at: bundle, withIntermediateDirectories: true)
    try FileManager.default.createSymbolicLink(
        at: bundle.appendingPathComponent("Contents"),
        withDestinationURL: outside
    )
    return (bundle, outside)
}

@Test func symlinkedContentsIntermediateIsRejectedAndOutsideUntouched() throws {
    let tmp = try makeTempDir("symcontents")
    defer { cleanup(tmp) }
    let (bundle, outside) = try makeSourceWithSymlinkedContents(in: tmp)
    let before = try fingerprintTree(at: outside)
    let root = try makeTempDir("symcontents-root")
    defer { cleanup(root) }

    do {
        _ = try makeManager().install(
            identity: finderIdentity, sourceBundleURL: bundle, destinationRoot: root
        )
        Issue.record("expected invalidSourceBundle for symlinked Contents")
    } catch let RemoteAppBundleError.invalidSourceBundle(detail) {
        #expect(detail.contains("Contents must be a real directory"))
    }
    // The outside target is byte-for-byte untouched, and nothing was staged.
    #expect(try fingerprintTree(at: outside) == before)
    #expect(try entries(in: root).isEmpty)
}

@Test func symlinkedResourcesIntermediateIsRejectedAndOutsideUntouched() throws {
    let tmp = try makeTempDir("symresources")
    defer { cleanup(tmp) }
    let source = try makeFakeSourceBundle(in: tmp)
    let outside = tmp.appendingPathComponent("outside-resources", isDirectory: true)
    try FileManager.default.createDirectory(at: outside, withIntermediateDirectories: true)
    try Data([0x69, 0x63, 0x6E, 0x73, 0, 0, 0x10, 0x00]).write(
        to: outside.appendingPathComponent("AppIcon.icns")
    )
    try FileManager.default.removeItem(
        at: source.appendingPathComponent("Contents/Resources", isDirectory: true)
    )
    try FileManager.default.createSymbolicLink(
        at: source.appendingPathComponent("Contents/Resources", isDirectory: true),
        withDestinationURL: outside
    )
    let before = try fingerprintTree(at: outside)
    let root = try makeTempDir("symresources-root")
    defer { cleanup(root) }

    // Without an icon: the icon write path would have been inactive, but the
    // write-through component is still rejected up front.
    do {
        _ = try makeManager().install(
            identity: finderIdentity, sourceBundleURL: source, destinationRoot: root
        )
        Issue.record("expected invalidSourceBundle for symlinked Resources")
    } catch let RemoteAppBundleError.invalidSourceBundle(detail) {
        #expect(detail.contains("Contents/Resources must be a real directory"))
    }
    #expect(try fingerprintTree(at: outside) == before)
    #expect(try entries(in: root).isEmpty)

    // With a caller icon: this is the exact scenario where replacing
    // openuu-remoteapp.icns would have written through the link into the
    // outside directory.
    let icon = try makeIconFile(in: tmp)
    do {
        _ = try makeManager().install(
            identity: finderIdentity, sourceBundleURL: source, destinationRoot: root, iconFileURL: icon
        )
        Issue.record("expected invalidSourceBundle for symlinked Resources with icon")
    } catch is RemoteAppBundleError {
        // expected
    }
    #expect(try fingerprintTree(at: outside) == before)
    #expect(try entries(in: root).isEmpty)
}

@Test func absoluteInternalSymlinkIsRejected() throws {
    let tmp = try makeTempDir("abslink")
    defer { cleanup(tmp) }
    let source = try makeFakeSourceBundle(in: tmp)
    // Absolute target that stays inside the source bundle — legal-looking,
    // but the staged clone would keep referencing the ORIGINAL app's tree
    // instead of its own copy.
    let versions = source
        .appendingPathComponent("Contents/Resources/MyKit.framework/Versions", isDirectory: true)
    try FileManager.default.createDirectory(
        at: versions.appendingPathComponent("A", isDirectory: true), withIntermediateDirectories: true
    )
    try "binary".write(to: versions.appendingPathComponent("A/MyKit"), atomically: true, encoding: .utf8)
    try FileManager.default.createSymbolicLink(
        at: versions.appendingPathComponent("Current"),
        withDestinationURL: versions.appendingPathComponent("A")
    )
    let root = try makeTempDir("abslink-root")
    defer { cleanup(root) }

    do {
        _ = try makeManager().install(
            identity: finderIdentity, sourceBundleURL: source, destinationRoot: root
        )
        Issue.record("expected invalidSourceBundle for absolute internal symlink")
    } catch let RemoteAppBundleError.invalidSourceBundle(detail) {
        #expect(detail.contains("relative target"))
    }
    #expect(try entries(in: root).isEmpty)
}

@Test func symlinkCannotLeaveAndReenterSourceBundle() throws {
    let tmp = try makeTempDir("reenter")
    defer { cleanup(tmp) }
    let source = try makeFakeSourceBundle(in: tmp)
    let link = source.appendingPathComponent("Contents/Resources/reenter")
    try FileManager.default.createSymbolicLink(
        atPath: link.path,
        withDestinationPath: "../../../openuu.app/Contents/Info.plist"
    )
    let before = try fingerprintTree(at: source)
    let root = try makeTempDir("reenter-root")
    defer { cleanup(root) }
    do {
        _ = try makeManager().install(
            identity: finderIdentity, sourceBundleURL: source, destinationRoot: root
        )
        Issue.record("expected invalidSourceBundle for a link that exits and re-enters")
    } catch let RemoteAppBundleError.invalidSourceBundle(detail) {
        #expect(detail.contains("traverses outside"))
    }
    #expect(try fingerprintTree(at: source) == before)
    #expect(try entries(in: root).isEmpty)
}

@Test func legitimateRelativeInternalSymlinksArePreservedInClone() throws {
    let tmp = try makeTempDir("internallink")
    defer { cleanup(tmp) }
    let source = try makeFakeSourceBundle(in: tmp)
    // Classic framework layout: relative internal version links.
    let framework = source
        .appendingPathComponent("Contents/Resources/MyKit.framework", isDirectory: true)
    let versions = framework.appendingPathComponent("Versions", isDirectory: true)
    try FileManager.default.createDirectory(
        at: versions.appendingPathComponent("A/Resources", isDirectory: true),
        withIntermediateDirectories: true
    )
    try "binary".write(
        to: versions.appendingPathComponent("A/MyKit"), atomically: true, encoding: .utf8
    )
    try FileManager.default.createSymbolicLink(
        atPath: versions.appendingPathComponent("Current").path, withDestinationPath: "A"
    )
    try FileManager.default.createSymbolicLink(
        atPath: framework.appendingPathComponent("MyKit").path,
        withDestinationPath: "Versions/Current/MyKit"
    )
    let sourceSymlinks = try symlinkMap(at: source)
    #expect(sourceSymlinks.count == 2)

    let root = try makeTempDir("internallink-root")
    defer { cleanup(root) }
    let installed = try makeManager().install(
        identity: finderIdentity, sourceBundleURL: source, destinationRoot: root
    )

    // The clone carries the same relative links, still resolving inside the
    // clone itself.
    let cloneSymlinks = try symlinkMap(at: installed)
    #expect(cloneSymlinks == sourceSymlinks)
    let cloneVersions = installed.appendingPathComponent(
        "Contents/Resources/MyKit.framework/Versions", isDirectory: true
    )
    let currentTarget = try FileManager.default.destinationOfSymbolicLink(
        atPath: cloneVersions.appendingPathComponent("Current").path
    )
    #expect(currentTarget == "A")
    let metadata = try #require(OpenuuRemoteAppPlist.bootMetadata(bundleURL: installed))
    #expect(metadata.appId == "com.example.finder")
}

/// Relative symlink targets keyed by path relative to `root`.
private func symlinkMap(at root: URL) throws -> [String: String] {
    var result: [String: String] = [:]
    guard let enumerator = FileManager.default.enumerator(
        at: root, includingPropertiesForKeys: [.isSymbolicLinkKey]
    ) else {
        throw FixtureError.setupFailed("cannot enumerate \(root.path)")
    }
    for case let url as URL in enumerator {
        let values = try url.resourceValues(forKeys: [.isSymbolicLinkKey])
        guard values.isSymbolicLink == true else { continue }
        result[String(url.path.dropFirst(root.path.count + 1))] =
            try FileManager.default.destinationOfSymbolicLink(atPath: url.path)
    }
    return result
}

// MARK: - Commit-phase rollback reporting

@Test func finalMoveFailureRestoresPreviousBundleExactly() throws {
    let tmp = try makeTempDir("rollbackrestore")
    defer { cleanup(tmp) }
    let source = try makeFakeSourceBundle(in: tmp)
    let root = try makeTempDir("rollbackrestore-root")
    defer { cleanup(root) }

    try makeManager().install(identity: finderIdentity, sourceBundleURL: source, destinationRoot: root)
    let installed = root.appendingPathComponent(
        OpenuuRemoteAppDigest.directoryName(
            hostId: finderIdentity.hostId, appId: finderIdentity.appId
        ),
        isDirectory: true
    )
    let before = try fingerprintTree(at: installed)

    // Injected signer that succeeds but freezes the STAGING directory.
    // Commit phase then: backup move (within writable root) succeeds, the
    // final move (rename out of the read-only staging dir) fails, and the
    // restore rename (within the still-writable root) must bring the old
    // bundle back byte-for-byte.
    @Sendable func freezeStaging(_ stagedBundle: URL) throws {
        let stagingDir = stagedBundle.deletingLastPathComponent()
        try FileManager.default.setAttributes(
            [.posixPermissions: 0o555], ofItemAtPath: stagingDir.path
        )
    }
    let freezing = RemoteAppBundleManager { url in
        try freezeStaging(url)
    }
    do {
        _ = try freezing.install(identity: finderIdentity, sourceBundleURL: source, destinationRoot: root)
        Issue.record("expected operationFailed when final move fails")
    } catch let RemoteAppBundleError.operationFailed(detail) {
        // Restore succeeded, so the message must NOT point at a preserved
        // backup — the real bundle is back in place.
        #expect(detail.contains("cannot move new bundle into place"))
        #expect(!detail.contains("preserved at"))
    }

    // The previous valid bundle is exactly what it was.
    #expect(try fingerprintTree(at: installed) == before)
    // Staging debris is cleaned up (permissions restored by the cleaner).
    #expect(try entries(in: root) == [installed.lastPathComponent])
}
