// SPDX-License-Identifier: AGPL-3.0-only
// Apple's sign-in pop-up ("Your Apple Account is being used to sign in to a new device"): which window is one, and the
// one flow that answers it (docs/parts/signin.md). No screen here: `SigninScreen` is the screen, so the tests run the
// whole flow on a made-up one.
//
// The rules: a window counts only when Apple's own FollowUpUI draws it; exactly one pop-up and nothing else of
// FollowUpUI may be up; the answer names the pop-up the owner saw, read again right before the press; a layout that is
// not known presses nothing. The code goes into the answer and nowhere else.

import Foundation

/// The signing identifier of the program that draws the pop-up and the code (macOS 26.6 and 27.0). It is not in
/// `promptOwners`, on purpose: `boldos tcc screen` never reads these windows and `boldos tcc press` never presses them.
public let signinOwner = "com.apple.FollowUpUI"

/// Is a process with this checked identifier (`appleIdentifier`: nil when it is not part of macOS) the drawing program?
public func isSigninOwner(_ checkedIdentifier: String?) -> Bool { checkedIdentifier == signinOwner }

let askPhrases = ["Your Apple Account is being used to sign in to", "Your Apple ID is being used to sign in to"]
let codePhrase = "verification code"

/// A window of FollowUpUI: what it says, and the window server's number for it (0: not found, so it cannot be named).
public struct SigninWindow {
    public var prompt: Prompt
    public var number: Int
    public init(prompt: Prompt, number: Int) {
        self.prompt = prompt
        self.number = number
    }

    /// What an answer names: this window of this process with this text and these buttons. Another sign-in with the same
    /// words is another window, so it has another name.
    public var bind: String { digestOf([String(prompt.pid), String(number), prompt.digest]) }
}

public enum SigninKind: Equatable {
    /// The question, with the places of its two buttons in `Prompt.buttons`.
    case ask(allow: Int, deny: Int)
    /// The code window: the code as six digits (nil: it could not be read), and the place of Done.
    case code(String?, done: Int)
    case other
}

func plain(_ s: String) -> String { s.replacingOccurrences(of: "\u{2019}", with: "'") }

/// The six digits of a text that is only a code: "123456" or "123 456".
public func codeIn(_ text: String) -> String? {
    let digits = text.filter { !$0.isWhitespace }
    guard digits.count == 6, digits.allSatisfy({ $0.isASCII && $0.isNumber }) else { return nil }
    return digits
}

public func signinKind(_ p: Prompt) -> SigninKind {
    guard p.owner == signinOwner, !p.secureField, p.buttons.allSatisfy({ $0.enabled && !$0.checkbox }) else { return .other }
    let titles = p.buttons.map { plain($0.title) }
    let says = ([p.title] + p.texts).map(plain)
    if titles.count == 2, let allow = titles.firstIndex(of: "Allow"), let deny = titles.firstIndex(of: "Don't Allow"),
       says.contains(where: { t in askPhrases.contains(where: t.hasPrefix) }) {
        return .ask(allow: allow, deny: deny)
    }
    if titles == ["Done"], says.contains(where: { $0.lowercased().contains(codePhrase) }) {
        let codes = p.texts.compactMap(codeIn)
        return .code(codes.count == 1 ? codes[0] : nil, done: 0)
    }
    return .other
}

public enum SigninPress { case done, failed, gone }

/// The screen as the flow needs it.
public protocol SigninScreen {
    /// Every window of FollowUpUI now, read again and its process checked again.
    func windows() -> [SigninWindow]
    /// Press one button of the window `windows` last gave with this bind.
    func press(_ bind: String, button: Int) -> SigninPress
    func pause()
    /// Seconds, only forward.
    func clock() -> Double
}

/// Why nothing may be pressed now, or the one pop-up. `state` words: none, one, many, code_open, unknown.
func only(_ ws: [SigninWindow]) -> (state: String, ask: (w: SigninWindow, allow: Int, deny: Int)?) {
    if ws.isEmpty { return ("none", nil) }
    let kinds = ws.map { signinKind($0.prompt) }
    if kinds.contains(where: { if case .code = $0 { return true } else { return false } }) { return ("code_open", nil) }
    if ws.count > 1 { return ("many", nil) }
    guard case .ask(let allow, let deny) = kinds[0], ws[0].number > 0 else { return ("unknown", nil) }
    return ("one", (ws[0], allow, deny))
}

/// `look`: the state, and for one pop-up its text and its bind. Never a code, and never the text of another window.
public func signinLook(_ screen: SigninScreen) -> [String: Any] {
    let (state, ask) = only(screen.windows())
    var out: [String: Any] = ["v": 1, "state": state]
    if let a = ask {
        out["bind"] = a.w.bind
        out["title"] = a.w.prompt.title
        out["texts"] = a.w.prompt.texts
    }
    return out
}

/// How long the code may take after Allow (it came within 3 s when it came), and how long a press may take to close
/// its window.
public let codeWait = 25.0
public let closeWait = 4.0

/// Wait until no window says this any more. By its words, not its bind: a window that moves while it closes is still there.
func closed(_ screen: SigninScreen, _ w: SigninWindow) -> Bool {
    let end = screen.clock() + closeWait
    while screen.windows().contains(where: { $0.prompt.digest == w.prompt.digest }) {
        if screen.clock() >= end { return false }
        screen.pause()
    }
    return true
}

/// Press Done of the code window that says this. A few tries: a window that still opens has another place each time.
func closeCode(_ screen: SigninScreen, _ digest: String) -> Bool {
    for _ in 0..<8 {
        guard let w = screen.windows().first(where: { $0.prompt.digest == digest }),
              case .code(_, let done) = signinKind(w.prompt) else { return true }
        switch screen.press(w.bind, button: done) {
        case .done: return closed(screen, w)
        case .failed: return false
        case .gone: screen.pause()
        }
    }
    return false
}

/// `allow` or `deny` the pop-up named `bind`. `say` sends one answer line. `result` words:
///   refused   nothing was pressed; `state` says why (changed: another pop-up than the owner saw)
///   failed    the press failed or the pop-up stayed: the owner must look at the screen
///   denied    the pop-up closed after Don't Allow
///   allowed   the pop-up closed after Allow; `code` says shown, none or unreadable. With shown, `digits` is the code
///             and a second line says whether the code window closed
public func signinAnswer(_ screen: SigninScreen, allow: Bool, bind: String, say: ([String: Any]) -> Void) {
    let (state, ask) = only(screen.windows())
    guard let a = ask else { return say(["v": 1, "result": "refused", "state": state]) }
    guard a.w.bind == bind else { return say(["v": 1, "result": "refused", "state": "changed"]) }
    switch screen.press(bind, button: allow ? a.allow : a.deny) {
    case .gone: return say(["v": 1, "result": "refused", "state": "changed"])
    case .failed: return say(["v": 1, "result": "failed"])
    case .done: break
    }
    guard closed(screen, a.w) else { return say(["v": 1, "result": "failed"]) }
    if !allow { return say(["v": 1, "result": "denied"]) }

    // No code window was up before the press (`only`), so a code window now belongs to this Allow.
    let end = screen.clock() + codeWait
    var unread = false
    while screen.clock() < end {
        let codes = screen.windows().compactMap { w -> (w: SigninWindow, code: String?, done: Int)? in
            if case .code(let c, let d) = signinKind(w.prompt) { return (w, c, d) }
            return nil
        }
        unread = !codes.isEmpty
        if codes.count == 1, let c = codes[0].code {
            // The code first: a window that does not close must not cost the owner the code.
            say(["v": 1, "result": "allowed", "code": "shown", "digits": c])
            return say(["v": 1, "closed": closeCode(screen, codes[0].w.prompt.digest)])
        }
        screen.pause()
    }
    say(["v": 1, "result": "allowed", "code": unread ? "unreadable" : "none"])
}
