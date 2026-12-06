// swift-tools-version: 6.0
import PackageDescription

let package = Package(
    name: "OpenuuIOSCore",
    platforms: [.iOS(.v15), .macOS(.v14)],
    products: [
        .library(name: "OpenuuIOSCore", targets: ["OpenuuIOSCore"]),
    ],
    targets: [
        .target(name: "OpenuuIOSCore"),
        .testTarget(name: "OpenuuIOSTests", dependencies: ["OpenuuIOSCore"]),
    ]
)
