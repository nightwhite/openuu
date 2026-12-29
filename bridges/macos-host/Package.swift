// swift-tools-version: 6.0
import PackageDescription

let package = Package(
    name: "OpenuuMacBridge",
    platforms: [.macOS(.v14)],
    products: [
        .library(name: "OpenuuSystem", targets: ["OpenuuSystem"]),
        .library(name: "OpenuuPasteboard", targets: ["OpenuuPasteboard"]),
        .executable(name: "openuu-helper", targets: ["OpenuuHelper"]),
        .executable(name: "openuu-bridge-host", targets: ["OpenuuBridgeHost"]),
    ],
    targets: [
        .target(name: "CGVirtualDisplayBridge"),
        .target(name: "OpenuuBridgeCore"),
        .target(name: "OpenuuPasteboard"),
        .target(
            name: "OpenuuSystem",
            dependencies: ["OpenuuBridgeCore", "CGVirtualDisplayBridge"]
        ),
        .executableTarget(
            name: "OpenuuHelper",
            dependencies: ["OpenuuBridgeCore", "OpenuuSystem"]
        ),
        .executableTarget(
            name: "OpenuuBridgeHost",
            dependencies: ["OpenuuBridgeCore", "OpenuuSystem", "OpenuuPasteboard"]
        ),
        .testTarget(
            name: "OpenuuBridgeTests",
            dependencies: ["OpenuuBridgeCore", "OpenuuSystem", "OpenuuPasteboard"]
        ),
    ]
)
