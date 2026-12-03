// swift-tools-version: 5.9
import PackageDescription

let package = Package(
    name: "RemoteMacKit",
    platforms: [.macOS(.v14)],
    products: [
        .library(name: "RemoteMacKit", targets: ["RemoteMacKit"]),
        .executable(name: "rmbench", targets: ["rmbench"]),
    ],
    targets: [
        .target(name: "RemoteMacKit"),
        .executableTarget(name: "rmbench", dependencies: ["RemoteMacKit"]),
        .testTarget(name: "RemoteMacKitTests", dependencies: ["RemoteMacKit"]),
    ]
)
