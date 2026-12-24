import Foundation
import Testing

@Test func infoPlistEnablesIndirectInputForMouseAndTrackpad() throws {
    let plistURL = URL(fileURLWithPath: #filePath)
        .deletingLastPathComponent()
        .deletingLastPathComponent()
        .deletingLastPathComponent()
        .appendingPathComponent("Resources/Info.plist")
    let data = try Data(contentsOf: plistURL)
    let root = try #require(try PropertyListSerialization.propertyList(from: data, options: [], format: nil) as? [String: Any])
    #expect(root["UIApplicationSupportsIndirectInputEvents"] as? Bool == true)
    let manifest = try #require(root["UIApplicationSceneManifest"] as? [String: Any])
    #expect(manifest["UIApplicationSupportsMultipleScenes"] as? Bool == true)
}
