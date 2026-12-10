import Foundation
import Testing
@testable import OpenuuSystem

@Test @MainActor func applicationCatalogListsVisibleAppsInNestedDirectories() throws {
    let root = try makeTemporaryDirectory()
    defer { try? FileManager.default.removeItem(at: root) }
    try makeApp(at: root.appendingPathComponent("Alpha.app"), bundleId: "org.example.alpha", name: "Alpha")
    try makeApp(at: root.appendingPathComponent("Group/Beta.app"), bundleId: "org.example.beta", name: "Beta")
    try makeApp(at: root.appendingPathComponent("Group/Deep/Gamma.app"), bundleId: "org.example.gamma", name: "Gamma")
    try makeApp(at: root.appendingPathComponent(".Hidden.app"), bundleId: "org.example.hidden", name: "Hidden")
    try makeApp(at: root.appendingPathComponent("Agent.app"), bundleId: "org.example.agent", name: "Agent", backgroundOnly: true)
    try makeApp(at: root.appendingPathComponent("Accessory.app"), bundleId: "org.example.accessory", name: "Accessory", uiElement: true)

    let catalog = ApplicationCatalog(searchRoots: [root])
    let apps = catalog.listApps(runningBundleIds: ["org.example.beta"])

    #expect(apps.map(\.appId) == ["org.example.alpha", "org.example.beta", "org.example.gamma"])
    #expect(apps.map(\.name) == ["Alpha", "Beta", "Gamma"])
    #expect(apps.map(\.running) == [false, true, false])
}

@Test @MainActor func applicationCatalogUsesFirstRootForDuplicateBundleIds() throws {
    let firstRoot = try makeTemporaryDirectory()
    let secondRoot = try makeTemporaryDirectory()
    defer {
        try? FileManager.default.removeItem(at: firstRoot)
        try? FileManager.default.removeItem(at: secondRoot)
    }
    try makeApp(at: firstRoot.appendingPathComponent("First.app"), bundleId: "org.example.shared", name: "First")
    try makeApp(at: secondRoot.appendingPathComponent("Second.app"), bundleId: "org.example.shared", name: "Second")

    let catalog = ApplicationCatalog(searchRoots: [firstRoot, secondRoot])
    let apps = catalog.listApps(runningBundleIds: [])

    #expect(apps.count == 1)
    #expect(apps.first?.name == "First")
}

@Test @MainActor func applicationCatalogIncludesFinderFromItsExplicitLocation() throws {
    let root = try makeTemporaryDirectory()
    let finder = try makeTemporaryDirectory().appendingPathComponent("Finder.app")
    defer {
        try? FileManager.default.removeItem(at: root)
        try? FileManager.default.removeItem(at: finder.deletingLastPathComponent())
    }
    try makeApp(at: finder, bundleId: "com.apple.finder", name: "Finder")

    let catalog = ApplicationCatalog(searchRoots: [root], finderURL: finder)

    #expect(catalog.listApps(runningBundleIds: []).contains { $0.appId == "com.apple.finder" })
}

@Test @MainActor func applicationCatalogRejectsEmptyUnknownAndDisappearedAppIds() async throws {
    let root = try makeTemporaryDirectory()
    defer { try? FileManager.default.removeItem(at: root) }
    let catalog = ApplicationCatalog(searchRoots: [root])

    do {
        _ = try await catalog.launch(appId: " \n")
        Issue.record("Expected an empty app ID error")
    } catch let error as ApplicationCatalogError {
        #expect(error == .missingAppId)
    }
    do {
        _ = try await catalog.launch(appId: "org.example.unknown")
        Issue.record("Expected an unknown app ID error")
    } catch let error as ApplicationCatalogError {
        #expect(error == .unknownAppId)
    }

    let disappearingApp = root.appendingPathComponent("Disappearing.app")
    try makeApp(at: disappearingApp, bundleId: "org.example.disappearing", name: "Disappearing")
    _ = catalog.listApps(runningBundleIds: [])
    try FileManager.default.removeItem(at: disappearingApp)
    do {
        _ = try await catalog.launch(appId: "org.example.disappearing")
        Issue.record("Expected an application disappeared error")
    } catch let error as ApplicationCatalogError {
        #expect(error == .applicationDisappeared)
    }
}

private func makeTemporaryDirectory() throws -> URL {
    let directory = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString, isDirectory: true)
    try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
    return directory
}

private func makeApp(
    at url: URL,
    bundleId: String,
    name: String,
    backgroundOnly: Bool = false,
    uiElement: Bool = false
) throws {
    let contents = url.appendingPathComponent("Contents", isDirectory: true)
    try FileManager.default.createDirectory(at: contents, withIntermediateDirectories: true)
    let info: [String: Any] = [
        "CFBundleIdentifier": bundleId,
        "CFBundleName": name,
        "CFBundleDisplayName": name,
        "LSBackgroundOnly": backgroundOnly,
        "LSUIElement": uiElement,
    ]
    let data = try PropertyListSerialization.data(fromPropertyList: info, format: .xml, options: 0)
    try data.write(to: contents.appendingPathComponent("Info.plist"))
}
