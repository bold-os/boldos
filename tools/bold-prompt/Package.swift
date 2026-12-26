// swift-tools-version: 5.9
// SPDX-License-Identifier: AGPL-3.0-only
// bold-prompt: BoldOS's finder of macOS consent and password prompts on the screen, and the press of one named button
// (docs/parts/tcc.md, "The screen"). No dependency: the build needs no network. The deployment target is macOS 11.

import PackageDescription

let package = Package(
    name: "bold-prompt",
    platforms: [.macOS(.v11)],
    products: [
        .executable(name: "bold-prompt", targets: ["bold-prompt"])
    ],
    targets: [
        .target(name: "PromptCore"),
        .executableTarget(name: "bold-prompt", dependencies: ["PromptCore"]),
        .testTarget(name: "PromptCoreTests", dependencies: ["PromptCore"]),
    ]
)
