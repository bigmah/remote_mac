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
        // What goes on the wire, written to files that the Rust crates (`crates/`) are held to byte for
        // byte, and theirs read back here: see `crates/remotemac-core/tests/fixtures.rs`.
        .testTarget(name: "FixtureTests", dependencies: ["RemoteMacKit"]),
    ]
)
