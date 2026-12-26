// SPDX-License-Identifier: AGPL-3.0-only
// Apple's sign-in pop-up on a made-up screen: which window counts, and the whole answer flow. The place and the codes
// are invented.

import Foundation
import XCTest
@testable import PromptCore

private func button(_ t: String, enabled: Bool = true) -> Button {
    Button(title: t, identifier: "", enabled: enabled, checkbox: false)
}

private func window(_ n: Int, title: String = "", texts: [String], buttons: [Button], owner: String = signinOwner) -> SigninWindow {
    SigninWindow(prompt: Prompt(pid: 877, owner: owner, kind: "signin", window: 0, title: title, frame: (x: 0, y: 0, w: 400, h: 300),
                                texts: texts, buttons: buttons, secureField: false), number: n)
}

private func ask(_ n: Int, place: String = "Exampleville, ZZ") -> SigninWindow {
    window(n, texts: ["Your Apple Account is being used to sign in to a new device",
                      "Your Apple Account is being used to sign in on the web near \(place)."],
           buttons: [button("Don\u{2019}t Allow"), button("Allow")])
}

private func code(_ n: Int, _ digits: String = "012 345") -> SigninWindow {
    window(n, texts: ["Your Apple Account is being used to sign in to a new device",
                      "Enter this verification code on the web to sign in.", digits], buttons: [button("Done")])
}

/// A screen that goes to its next picture at each press, and after `delay` pauses to `later`.
private final class FakeScreen: SigninScreen {
    var now: [SigninWindow]
    var after: [[SigninWindow]]
    var later: (pauses: Int, windows: [SigninWindow])?
    var result = SigninPress.done
    var pressed: [String] = []
    var t = 0.0
    init(_ now: [SigninWindow], after: [[SigninWindow]] = [], later: (Int, [SigninWindow])? = nil) {
        self.now = now
        self.after = after
        self.later = later
    }
    func windows() -> [SigninWindow] { now }
    func press(_ bind: String, button: Int) -> SigninPress {
        guard let w = now.first(where: { $0.bind == bind }) else { return .gone }
        if result != .done { return result }
        pressed.append(w.prompt.buttons[button].title)
        if !after.isEmpty { now = after.removeFirst() }
        return .done
    }
    func pause() {
        t += 0.25
        if let l = later, !pressed.isEmpty {
            if l.pauses == 0 { now = l.windows; later = nil } else { later = (l.pauses - 1, l.windows) }
        }
    }
    func clock() -> Double { t }
}

private func answer(_ s: FakeScreen, allow: Bool, _ bind: String) -> [[String: Any]] {
    var lines: [[String: Any]] = []
    signinAnswer(s, allow: allow, bind: bind) { lines.append($0) }
    return lines
}

final class SigninTests: XCTestCase {
    func testOnlyApplesOwnProgramCounts() {
        XCTAssertTrue(isSigninOwner("com.apple.FollowUpUI"))
        XCTAssertFalse(isSigninOwner(nil), "a program that fails the Apple check has no identifier")
        XCTAssertFalse(isSigninOwner("com.example.FollowUpUI"))
        XCTAssertNil(promptOwners[signinOwner], "tcc screen and tcc press must never reach this window")
        var fake = ask(1)
        fake.prompt.owner = "com.example.FollowUpUI"
        XCTAssertEqual(signinKind(fake.prompt), .other)
    }

    func testTheKnownLayouts() {
        XCTAssertEqual(signinKind(ask(1).prompt), .ask(allow: 1, deny: 0))
        var straight = ask(1).prompt
        straight.buttons[0].title = "Don't Allow"
        XCTAssertEqual(signinKind(straight), .ask(allow: 1, deny: 0))
        XCTAssertEqual(signinKind(code(1).prompt), .code("012345", done: 0), "a zero at the front stays")
        XCTAssertEqual(signinKind(code(1, "01234").prompt), .code(nil, done: 0))
        XCTAssertNil(codeIn("12a456"))
        XCTAssertNil(codeIn("١٢٣٤٥٦"), "ASCII digits only")
    }

    func testAnUnknownLayoutIsNotAnAsk() {
        let texts = ask(1).prompt.texts
        for buttons in [[button("Allow")], [button("Allow"), button("Allow")], [button("Don't Allow"), button("Allow", enabled: false)],
                        [button("Don't Allow"), button("Allow"), button("Always Allow")], [button("Refuser"), button("Autoriser")]] {
            XCTAssertEqual(signinKind(window(1, texts: texts, buttons: buttons).prompt), .other)
        }
        XCTAssertEqual(signinKind(window(1, texts: ["Change your password?"], buttons: ask(1).prompt.buttons).prompt), .other)
    }

    func testLook() {
        XCTAssertEqual(signinLook(FakeScreen([]))["state"] as? String, "none")
        let one = signinLook(FakeScreen([ask(1)]))
        XCTAssertEqual(one["state"] as? String, "one")
        XCTAssertEqual(one["bind"] as? String, ask(1).bind)
        XCTAssertEqual((one["texts"] as? [String])?.count, 2)
        XCTAssertEqual(signinLook(FakeScreen([ask(1), ask(2)]))["state"] as? String, "many")
        XCTAssertEqual(signinLook(FakeScreen([ask(0)]))["state"] as? String, "unknown", "a window with no number has no name")
        let open = signinLook(FakeScreen([code(1)]))
        XCTAssertEqual(open["state"] as? String, "code_open")
        XCTAssertFalse(render(open).contains("012"), "a look never gives a code")
    }

    func testAllowGivesTheCodeAndClosesItsWindow() {
        let s = FakeScreen([ask(1)], after: [[], []], later: (5, [code(2)]))
        let l = answer(s, allow: true, ask(1).bind)
        XCTAssertEqual(s.pressed, ["Allow", "Done"])
        XCTAssertEqual(l.count, 2)
        XCTAssertEqual(l[0]["digits"] as? String, "012345")
        XCTAssertEqual(l[1]["closed"] as? Bool, true)
    }

    func testDeny() {
        let s = FakeScreen([ask(1)], after: [[]])
        let l = answer(s, allow: false, ask(1).bind)
        XCTAssertEqual(s.pressed, ["Don\u{2019}t Allow"])
        XCTAssertEqual(l.map { $0["result"] as? String }, ["denied"])
    }

    func testAllowWithNoCodeEndsAndSaysSo() {
        let s = FakeScreen([ask(1)], after: [[]])
        let l = answer(s, allow: true, ask(1).bind)
        XCTAssertEqual(l.count, 1)
        XCTAssertEqual(l[0]["result"] as? String, "allowed")
        XCTAssertEqual(l[0]["code"] as? String, "none")
        XCTAssertLessThan(s.t, codeWait + 1, "it does not hang")
    }

    func testACodeWindowThatCannotBeReadStaysOpen() {
        let s = FakeScreen([ask(1)], after: [[code(2, "• • •")]])
        let l = answer(s, allow: true, ask(1).bind)
        XCTAssertEqual(l[0]["code"] as? String, "unreadable")
        XCTAssertEqual(s.pressed, ["Allow"], "Done is not pressed: the owner reads the code on the screen")
    }

    func testNothingIsPressedWhenThePopUpIsNotTheOneSeen() {
        let seen = ask(1).bind
        for (now, why) in [([], "none"), ([ask(1), ask(2)], "many"), ([ask(1, place: "Otherton, ZZ")], "changed"),
                           ([ask(2)], "changed"), ([ask(1), code(3)], "code_open"),
                           ([window(1, texts: ["?"], buttons: [button("Allow")])], "unknown")] as [([SigninWindow], String)] {
            let s = FakeScreen(now)
            let l = answer(s, allow: true, seen)
            XCTAssertEqual(l.map { $0["result"] as? String }, ["refused"], why)
            XCTAssertEqual(l[0]["state"] as? String, why)
            XCTAssertEqual(s.pressed, [], why)
        }
    }

    func testAChangeBetweenTheReadAndThePress() {
        let s = FakeScreen([ask(1)])
        s.result = .gone
        XCTAssertEqual(answer(s, allow: true, ask(1).bind)[0]["state"] as? String, "changed")
    }

    func testAPressThatDoesNotCloseThePopUpIsAFailure() {
        let stays = FakeScreen([ask(1)])
        XCTAssertEqual(answer(stays, allow: true, ask(1).bind).map { $0["result"] as? String }, ["failed"])
        let broken = FakeScreen([ask(1)])
        broken.result = .failed
        XCTAssertEqual(answer(broken, allow: true, ask(1).bind).map { $0["result"] as? String }, ["failed"])
    }

    /// A real socket: the order is taken only from a listener with the named uid. Production names root.
    func testTheOrderComesOnlyFromTheNamedUid() throws {
        let path = "/tmp/bps\(getpid()).sock"
        for (uid, ok) in [(getuid(), true), (getuid() + 1, false)] {
            let nc = Process()
            nc.executableURL = URL(fileURLWithPath: "/usr/bin/nc")
            nc.arguments = ["-lU", path]
            let (input, output) = (Pipe(), Pipe())
            nc.standardInput = input
            nc.standardOutput = output
            try nc.run()
            defer { nc.terminate(); try? FileManager.default.removeItem(atPath: path) }
            for _ in 0..<100 where !FileManager.default.fileExists(atPath: path) { Thread.sleep(forTimeInterval: 0.05) }
            Thread.sleep(forTimeInterval: 0.1)
            let link = connectTo(path, listenerUid: uid)
            XCTAssertEqual(link != nil, ok)
            if let link {
                try link.write(contentsOf: Data("hello\n".utf8))
                XCTAssertEqual(output.fileHandleForReading.availableData, Data("hello\n".utf8))
            }
        }
        XCTAssertNil(connectTo("/tmp/no-such-\(getpid()).sock", listenerUid: getuid()))
        XCTAssertNil(unixAddress(String(repeating: "x", count: 104)))
    }
}
