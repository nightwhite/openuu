// swift-tools-version: 6.0
import PackageDescription

let package = Package(
    name: "RSDeskMacBridge",
    platforms: [.macOS(.v14)],
    products: [
        .library(name: "RSDeskSystem", targets: ["RSDeskSystem"]),
        .executable(name: "rsdesk-helper", targets: ["RSDeskHelper"]),
        .executable(name: "rsdesk-bridge-host", targets: ["RSDeskBridgeHost"]),
    ],
    targets: [
        .target(name: "CGVirtualDisplayBridge"),
        .target(name: "RSDeskBridgeCore"),
        .target(
            name: "RSDeskSystem",
            dependencies: ["RSDeskBridgeCore", "CGVirtualDisplayBridge"]
        ),
        .executableTarget(
            name: "RSDeskHelper",
            dependencies: ["RSDeskBridgeCore", "RSDeskSystem"]
        ),
        .executableTarget(
            name: "RSDeskBridgeHost",
            dependencies: ["RSDeskBridgeCore", "RSDeskSystem"]
        ),
        .testTarget(
            name: "RSDeskBridgeTests",
            dependencies: ["RSDeskBridgeCore", "RSDeskSystem"]
        ),
    ]
)
