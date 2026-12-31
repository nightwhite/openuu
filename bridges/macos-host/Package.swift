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
        // The Rust screen codec, linked from what scripts/build-screen-codec.sh builds.
        .target(
            name: "COpenuuScreen",
            linkerSettings: [
                .unsafeFlags(["-L\(Context.packageDirectory)/.screen-codec"]),
                .linkedLibrary("openuu_screen"),
            ]
        ),
        .target(
            name: "OpenuuSystem",
            dependencies: ["OpenuuBridgeCore", "CGVirtualDisplayBridge", "COpenuuScreen"]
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
