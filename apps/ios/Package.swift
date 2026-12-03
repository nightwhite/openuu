// swift-tools-version: 6.0
import PackageDescription

let package = Package(
    name: "RSDeskIOSCore",
    platforms: [.iOS(.v15), .macOS(.v14)],
    products: [
        .library(name: "RSDeskIOSCore", targets: ["RSDeskIOSCore"]),
    ],
    targets: [
        .target(name: "RSDeskIOSCore"),
        .testTarget(name: "RSDeskIOSTests", dependencies: ["RSDeskIOSCore"]),
    ]
)
