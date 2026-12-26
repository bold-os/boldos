// SPDX-License-Identifier: AGPL-3.0-only
// `bold-prompt signin`: Apple's sign-in pop-up on the real screen (docs/parts/signin.md). helperd starts it in the
// owner's session and gives the order over a root socket (RootLink.swift): {"op":"look"}, or {"op":"allow"|"deny",
// "bind":B}. The flow and its rules are PromptCore's `signinAnswer`.

import ApplicationServices
import Foundation
import PromptCore

/// The windows of FollowUpUI. Every read checks the process again (`anchor apple` and the identifier): a pid can be
/// reused, and a look-alike window of another program is never read.
final class RealScreen: SigninScreen {
    private var buttons: [String: [AXUIElement]] = [:]
    private var pids: [String: Int32] = [:]

    func windows() -> [SigninWindow] {
        buttons = [:]
        pids = [:]
        let listed = listedWindows()
        var out: [SigninWindow] = []
        for pid in Set(listed.map(\.pid)) where isSigninOwner(appleIdentifier(pid)) {
            let mine = listed.filter { $0.pid == pid }
            var named = Set<Int>()
            for (p, els) in promptsOf(pid: pid, owner: signinOwner) {
                // The window server's window at the same place: exactly one, else the window has no name (0).
                let same = mine.filter { near($0.frame, p.frame) }
                let w = SigninWindow(prompt: p, number: same.count == 1 ? same[0].number : 0)
                named.insert(w.number)
                buttons[w.bind] = els
                pids[w.bind] = pid
                out.append(w)
            }
            // On the screen but not read (it did not answer, or the screen is locked): counted, so nothing is pressed.
            for l in mine where !named.contains(l.number) {
                out.append(SigninWindow(prompt: listedPrompts([l], [(pid, signinOwner)])[0], number: 0))
            }
        }
        return out
    }

    func press(_ bind: String, button: Int) -> SigninPress {
        // Read once more right before the press: the window, its text and its process must still be the same.
        guard windows().contains(where: { $0.bind == bind }), let els = buttons[bind], els.indices.contains(button),
              let pid = pids[bind], isSigninOwner(appleIdentifier(pid)) else { return .gone }
        return AXUIElementPerformAction(els[button], kAXPressAction as CFString) == .success ? .done : .failed
    }

    func pause() { Thread.sleep(forTimeInterval: 0.25) }
    func clock() -> Double { ProcessInfo.processInfo.systemUptime }

    private func near(_ a: (x: Double, y: Double, w: Double, h: Double), _ b: (x: Double, y: Double, w: Double, h: Double)) -> Bool {
        abs(a.x - b.x) <= 2 && abs(a.y - b.y) <= 2 && abs(a.w - b.w) <= 2 && abs(a.h - b.h) <= 2
    }
}

/// Exit 0 when an order was answered (the answer says how), 77 with no root listener, 64 for a bad order.
func signin() -> Never {
    signal(SIGPIPE, SIG_IGN)
    alarm(60) // helperd gives up earlier; this process never stays behind
    guard let link = connectTo(signinSocket, listenerUid: 0) else {
        FileHandle.standardError.write(Data("bold-prompt signin takes its order only from helperd\n".utf8))
        exit(77)
    }
    let say: ([String: Any]) -> Void = { try? link.write(contentsOf: Data((render($0) + "\n").utf8)) }
    guard let data = try? link.readToEnd(), data.count <= 4096,
          let order = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any], let op = order["op"] as? String
    else { exit(64) }
    guard AXIsProcessTrusted() else {
        say(["v": 1, "state": "no_grant", "result": "refused"])
        exit(0)
    }
    switch (op, order["bind"] as? String) {
    case ("look", nil): say(signinLook(RealScreen()))
    case ("allow", let b?): signinAnswer(RealScreen(), allow: true, bind: b, say: say)
    case ("deny", let b?): signinAnswer(RealScreen(), allow: false, bind: b, say: say)
    default: exit(64)
    }
    exit(0)
}
