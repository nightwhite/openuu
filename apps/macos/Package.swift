// swift-tools-version: 6.0
import PackageDescription

let package = Package(
    name: "OpenuuMac",
    platforms: [.macOS(.v14)],
    products: [
        .library(name: "OpenuuMacCore", targets: ["OpenuuMacCore"]),
        .library(name: "OpenuuMacKit", targets: ["OpenuuMacKit"]),
        .library(name: "OpenuuMacBridge", type: .static, targets: ["OpenuuMacKit"]),
    ],
    dependencies: [.package(path: "../../bridges/macos-host")],
    targets: [
        .target(name: "OpenuuMacCore"),
        .target(
            name: "OpenuuMacKit",
            dependencies: ["OpenuuMacCore", .product(name: "OpenuuPasteboard", package: "macos-host")]
        ),
        .testTarget(name: "OpenuuMacTests", dependencies: ["OpenuuMacCore", "OpenuuMacKit"]),
    ]
)
