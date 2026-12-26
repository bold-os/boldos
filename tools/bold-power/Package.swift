// swift-tools-version: 5.9
// SPDX-License-Identifier: AGPL-3.0-only
// bold-power: BoldOS's own reader of how many watts this Mac draws (docs/parts/energy.md). No dependency: the build
// needs no network. The deployment target is macOS 11, the first macOS on Apple silicon.

import PackageDescription

let package = Package(
    name: "bold-power",
    platforms: [.macOS(.v11)],
    products: [
        .executable(name: "bold-power", targets: ["bold-power"])
    ],
    targets: [
        .target(name: "PowerReading"),
        .executableTarget(name: "bold-power", dependencies: ["PowerReading"]),
        .testTarget(name: "PowerReadingTests", dependencies: ["PowerReading"]),
    ]
)
