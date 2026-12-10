import AppKit
import Foundation

public struct LocalApplication: Codable, Equatable, Sendable {
    public let appId: String
    public let name: String
    public let running: Bool
}

public enum ApplicationCatalogError: LocalizedError, Equatable {
    case missingAppId
    case unknownAppId
    case applicationDisappeared
    case launchFailed

    public var errorDescription: String? {
        switch self {
        case .missingAppId: "missing appId"
        case .unknownAppId: "unknown appId"
        case .applicationDisappeared: "application disappeared"
        case .launchFailed: "application launch failed"
        }
    }
}

@MainActor
public final class ApplicationCatalog {
    private struct Candidate {
        let bundleId: String
        let name: String
        let url: URL
    }

    private let searchRoots: [URL]
    private let finderURL: URL?
    private let fileManager = FileManager.default
    private var previouslyListedBundleIds = Set<String>()

    public init() {
        searchRoots = [
            URL(fileURLWithPath: "/Applications", isDirectory: true),
            URL(fileURLWithPath: "/System/Applications", isDirectory: true),
            FileManager.default.homeDirectoryForCurrentUser.appendingPathComponent("Applications", isDirectory: true),
        ]
        finderURL = NSWorkspace.shared.urlForApplication(withBundleIdentifier: "com.apple.finder")
            ?? URL(fileURLWithPath: "/System/Library/CoreServices/Finder.app", isDirectory: true)
    }

    init(searchRoots: [URL], finderURL: URL? = nil) {
        self.searchRoots = searchRoots
        self.finderURL = finderURL
    }

    public func listApps() -> [LocalApplication] {
        listApps(runningBundleIds: Set(NSWorkspace.shared.runningApplications.compactMap(\.bundleIdentifier)))
    }

    func listApps(runningBundleIds: Set<String>) -> [LocalApplication] {
        let apps = candidates()
        previouslyListedBundleIds.formUnion(apps.map(\.bundleId))
        return apps.map { app in
            LocalApplication(appId: app.bundleId, name: app.name, running: runningBundleIds.contains(app.bundleId))
        }
    }

    public func launch(appId: String) async throws -> Int32 {
        guard !appId.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            throw ApplicationCatalogError.missingAppId
        }
        let apps = candidates()
        guard let app = apps.first(where: { $0.bundleId == appId }) else {
            if previouslyListedBundleIds.contains(appId) {
                throw ApplicationCatalogError.applicationDisappeared
            }
            throw ApplicationCatalogError.unknownAppId
        }
        guard fileManager.fileExists(atPath: app.url.path) else {
            throw ApplicationCatalogError.applicationDisappeared
        }

        let configuration = NSWorkspace.OpenConfiguration()
        configuration.activates = true
        do {
            let runningApp = try await NSWorkspace.shared.openApplication(at: app.url, configuration: configuration)
            return runningApp.processIdentifier
        } catch {
            guard fileManager.fileExists(atPath: app.url.path) else {
                throw ApplicationCatalogError.applicationDisappeared
            }
            throw ApplicationCatalogError.launchFailed
        }
    }

    private func candidates() -> [Candidate] {
        var appsByBundleId: [String: Candidate] = [:]
        for root in searchRoots {
            for url in applicationURLs(in: root) {
                guard let app = candidate(at: url), appsByBundleId[app.bundleId] == nil else { continue }
                appsByBundleId[app.bundleId] = app
            }
        }
        if let finderURL,
           let finder = candidate(at: finderURL),
           finder.bundleId == "com.apple.finder",
           appsByBundleId[finder.bundleId] == nil {
            appsByBundleId[finder.bundleId] = finder
        }
        return appsByBundleId.values.sorted { $0.bundleId < $1.bundleId }
    }

    private func applicationURLs(in directory: URL) -> [URL] {
        let keys: Set<URLResourceKey> = [.isDirectoryKey, .isHiddenKey, .isSymbolicLinkKey]
        guard let enumerator = fileManager.enumerator(
            at: directory,
            includingPropertiesForKeys: Array(keys),
            options: [.skipsHiddenFiles]
        ) else { return [] }

        var apps: [URL] = []
        for case let url as URL in enumerator {
            guard let values = try? url.resourceValues(forKeys: keys) else {
                enumerator.skipDescendants()
                continue
            }
            if values.isSymbolicLink == true || values.isHidden == true {
                enumerator.skipDescendants()
                continue
            }
            guard values.isDirectory == true else { continue }
            if url.pathExtension.lowercased() == "app" {
                apps.append(url)
                enumerator.skipDescendants()
            }
        }
        return apps.sorted { $0.path < $1.path }
    }

    private func candidate(at url: URL) -> Candidate? {
        guard let bundle = Bundle(url: url),
              let bundleId = bundle.bundleIdentifier,
              !bundleId.isEmpty
        else { return nil }
        let info = bundle.infoDictionary ?? [:]
        guard (info["LSBackgroundOnly"] as? NSNumber)?.boolValue != true,
              (info["LSUIElement"] as? NSNumber)?.boolValue != true
        else { return nil }

        let localizedInfo = bundle.localizedInfoDictionary ?? [:]
        let name = [
            localizedInfo["CFBundleDisplayName"],
            info["CFBundleDisplayName"],
            localizedInfo["CFBundleName"],
            info["CFBundleName"],
        ].compactMap { $0 as? String }
            .first { !$0.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty }
            ?? url.deletingPathExtension().lastPathComponent
        return Candidate(bundleId: bundleId, name: name, url: url)
    }
}
