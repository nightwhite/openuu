// swift-tools-version: 6.0
import PackageDescription

let package = Package(
    name: "RSDeskMac",
    platforms: [.macOS(.v14)],
    products: [
        .library(name: "RSDeskMacCore", targets: ["RSDeskMacCore"]),
        .library(name: "RSDeskMacKit", targets: ["RSDeskMacKit"]),
        .library(name: "RSDeskMacBridge", type: .static, targets: ["RSDeskMacKit"]),
    ],
    targets: [
        .target(name: "RSDeskMacCore"),
        .target(name: "RSDeskMacKit", dependencies: ["RSDeskMacCore"]),
        .testTarget(name: "RSDeskMacTests", dependencies: ["RSDeskMacCore", "RSDeskMacKit"]),
    ]
)
