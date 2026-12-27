// swift-tools-version: 6.0
// SPDX-License-Identifier: AGPL-3.0-only
// BoldOS's package for bold-mdexclude (VENDOR.md). The library and its tests are mattt/mdexclude's (MIT); the
// command line, Sources/bold-mdexclude/main.swift, is BoldOS's. No dependency: the build needs no network.

import PackageDescription

let package = Package(
    name: "bold-mdexclude",
    platforms: [.macOS(.v12)],
    products: [
        .executable(name: "bold-mdexclude", targets: ["bold-mdexclude"])
    ],
    targets: [
        .target(name: "SpotlightPrivacy"),
        .executableTarget(name: "bold-mdexclude", dependencies: ["SpotlightPrivacy"]),
        .testTarget(name: "SpotlightPrivacyTests", dependencies: ["SpotlightPrivacy"]),
    ]
)
