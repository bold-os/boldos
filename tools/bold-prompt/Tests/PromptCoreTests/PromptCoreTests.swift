// SPDX-License-Identifier: AGPL-3.0-only
// The parts of bold-prompt that need no screen: the owner table, text cleaning, the digest, the button choice and
// the JSON line.

import Foundation
import XCTest
@testable import PromptCore

final class PromptCoreTests: XCTestCase {
    func sample() -> Prompt {
        Prompt(pid: 438, owner: "com.apple.UserNotificationCenter", kind: "consent", window: 0, title: "",
               frame: (x: 10, y: 20, w: 260, h: 300),
               texts: ["“sh” wants access to control “Mail”.", "Allowing control will provide access to documents."],
               buttons: [Button(title: "Don’t Allow", identifier: "action-button-2", enabled: true, checkbox: false),
                         Button(title: "Allow", identifier: "action-button-1", enabled: true, checkbox: false)],
               secureField: false)
    }

    func testOwnersAreAppleIdentifiersWithAKind() {
        XCTAssertEqual(promptOwners["com.apple.UserNotificationCenter"], "consent")
        XCTAssertEqual(promptOwners["com.apple.SecurityAgent"], "password")
        XCTAssertNil(promptOwners["UserNotificationCenter"], "names never count, only signing identifiers")
        for (id, kind) in promptOwners {
            XCTAssertTrue(id.hasPrefix("com.apple."), id)
            XCTAssertTrue(["consent", "password"].contains(kind), kind)
        }
    }

    func testCleanText() {
        XCTAssertEqual(cleanText("  a\n\tb  c\u{0007} "), "a b c")
        XCTAssertNil(cleanText(" \n "))
        let long = cleanText(String(repeating: "x", count: maxTextLength + 50)) ?? ""
        XCTAssertEqual(long.count, maxTextLength + 1)
        XCTAssertTrue(long.hasSuffix("…"))
    }

    func testDigestNamesWhatNotWhere() {
        let a = sample()
        var moved = a
        moved.pid = 999
        moved.frame = (x: 0, y: 0, w: 1, h: 1)
        moved.window = 3
        XCTAssertEqual(a.digest, moved.digest, "pid, frame and window index say where, not what")
        var reworded = a
        reworded.texts[0] = "“node” wants access to control “Mail”."
        XCTAssertNotEqual(a.digest, reworded.digest)
        var swapped = a
        swapped.buttons.reverse()
        XCTAssertNotEqual(a.digest, swapped.digest, "button order is part of what the owner saw")
        XCTAssertEqual(a.digest.count, 32)
        XCTAssertNotEqual(digestOf(["ab", "c"]), digestOf(["a", "bc"]), "parts are separated")
    }

    func testChooseNeedsExactlyOneEnabledButton() {
        let b = sample().buttons
        XCTAssertEqual(choose(b, name: "Don’t Allow", byIdentifier: false), .one(0))
        XCTAssertEqual(choose(b, name: "action-button-1", byIdentifier: true), .one(1))
        XCTAssertEqual(choose(b, name: "Don't Allow", byIdentifier: false), .none, "the title must match exactly")
        XCTAssertEqual(choose(b, name: "allow", byIdentifier: false), .none)
        let twice = b + [Button(title: "Allow", identifier: "x", enabled: true, checkbox: false)]
        XCTAssertEqual(choose(twice, name: "Allow", byIdentifier: false), .many)
        let off = [Button(title: "OK", identifier: "", enabled: false, checkbox: false)]
        XCTAssertEqual(choose(off, name: "OK", byIdentifier: false), .disabled)
        let box = [Button(title: "Remember", identifier: "", enabled: true, checkbox: true)]
        XCTAssertEqual(choose(box, name: "Remember", byIdentifier: false), .checkbox)
    }

    func testJSONLine() throws {
        let line = render(["v": 1, "prompts": [promptJSON(sample())]])
        XCTAssertFalse(line.contains("\n"))
        let o = try XCTUnwrap(try JSONSerialization.jsonObject(with: Data(line.utf8)) as? [String: Any])
        let p = try XCTUnwrap((o["prompts"] as? [[String: Any]])?.first)
        XCTAssertEqual(p["owner"] as? String, "com.apple.UserNotificationCenter")
        XCTAssertEqual(p["digest"] as? String, sample().digest)
        XCTAssertEqual((p["buttons"] as? [[String: Any]])?.first?["title"] as? String, "Don’t Allow")
        XCTAssertEqual(p["secure_field"] as? Bool, false)
        XCTAssertTrue(render(["bad": Date()]).contains("could not write"), "an invalid value gives the fixed line")
    }
}
