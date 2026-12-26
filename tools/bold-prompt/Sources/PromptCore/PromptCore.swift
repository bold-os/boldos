// SPDX-License-Identifier: AGPL-3.0-only
// PromptCore: the parts of bold-prompt that need no screen, so the tests run anywhere: which processes draw prompts,
// how a prompt's text is cleaned, its digest, which button a press names, and the JSON line.
//
// The owner table and the idea of checking the drawing process's Apple signature (not its name) follow t3nokvm
// (vendor/t3nokvm, MIT); this code is BoldOS's own.

import CryptoKit
import Foundation

/// The processes that draw macOS consent, password and system alerts, by their code-signing identifier, with a kind.
/// A window counts only when its process passes an `anchor apple` check AND has one of these identifiers: a window of
/// another program with the same name or the same look is not a prompt.
public let promptOwners: [String: String] = [
    "com.apple.UserNotificationCenter": "consent",
    "com.apple.CoreServicesUIAgent": "consent",
    "com.apple.universalAccessAuthWarn": "consent",
    "com.apple.SecurityAgent": "password",
    "com.apple.CoreAuthUI": "password",
    "com.apple.LocalAuthenticationUIAgent": "password",
    "com.apple.AuthenticationServicesAgent": "password",
]

/// The most texts and buttons kept for one window, and the longest text: a prompt has a few of each.
public let maxTexts = 24
public let maxButtons = 12
public let maxTextLength = 600

/// One button (or check box) of a prompt window.
public struct Button: Equatable {
    public var title: String
    public var identifier: String
    public var enabled: Bool
    public var checkbox: Bool
    public init(title: String, identifier: String, enabled: Bool, checkbox: Bool) {
        self.title = title
        self.identifier = identifier
        self.enabled = enabled
        self.checkbox = checkbox
    }
}

/// One prompt window as the scan found it.
public struct Prompt {
    public var pid: Int32
    public var owner: String
    public var kind: String
    public var window: Int
    public var title: String
    public var frame: (x: Double, y: Double, w: Double, h: Double)
    public var texts: [String]
    public var buttons: [Button]
    /// A password field is in the window. Its value is never read.
    public var secureField: Bool
    public init(pid: Int32, owner: String, kind: String, window: Int, title: String,
                frame: (x: Double, y: Double, w: Double, h: Double), texts: [String], buttons: [Button],
                secureField: Bool) {
        self.pid = pid
        self.owner = owner
        self.kind = kind
        self.window = window
        self.title = title
        self.frame = frame
        self.texts = texts
        self.buttons = buttons
        self.secureField = secureField
    }

    /// What the owner saw, as 16 hex bytes of SHA-256: the owner, the title, the texts and the buttons, in order. A press
    /// names it, so a prompt that changed between the scan and the press (or another prompt in its place) is not
    /// pressed. The pid and the frame are not in it: they say where, not what.
    public var digest: String {
        var parts = [owner, title]
        parts += texts
        parts += buttons.map { "\($0.checkbox ? "c" : "b"):\($0.identifier):\($0.title)" }
        return digestOf(parts)
    }
}

/// SHA-256 of the parts, each ended by a 0x1f, as the first 16 bytes in hex.
public func digestOf(_ parts: [String]) -> String {
    var data = Data()
    for p in parts {
        data.append(contentsOf: Array(p.utf8))
        data.append(0x1f)
    }
    let hex = Array("0123456789abcdef")
    return String(SHA256.hash(data: data).prefix(16).flatMap { [hex[Int($0 >> 4)], hex[Int($0 & 0x0f)]] })
}

/// A text as it goes out: control characters become spaces, runs of white space become one, the ends are trimmed, and
/// it is cut at `maxTextLength` characters. Empty: nil.
public func cleanText(_ s: String) -> String? {
    var out = ""
    var space = false
    for ch in s.unicodeScalars {
        if CharacterSet.whitespacesAndNewlines.contains(ch) || CharacterSet.controlCharacters.contains(ch) {
            space = !out.isEmpty
            continue
        }
        if space { out.append(" ") }
        space = false
        out.unicodeScalars.append(ch)
    }
    if out.isEmpty { return nil }
    if out.count > maxTextLength { out = String(out.prefix(maxTextLength)) + "…" }
    return out
}

/// Why a press found no single button to press.
public enum Choice: Equatable {
    case one(Int)
    case none
    case many
    case disabled
    case checkbox
}

/// The button a press names: by its exact title, or by its identifier when `byIdentifier`. Exactly one must match, and
/// it must be an enabled button (a check box is never pressed: it changes what the next button does).
public func choose(_ buttons: [Button], name: String, byIdentifier: Bool) -> Choice {
    let hits = buttons.indices.filter { byIdentifier ? buttons[$0].identifier == name : buttons[$0].title == name }
    guard let first = hits.first else { return .none }
    if hits.count > 1 { return .many }
    if buttons[first].checkbox { return .checkbox }
    if !buttons[first].enabled { return .disabled }
    return .one(first)
}

func buttonJSON(_ b: Button) -> [String: Any] {
    ["title": b.title, "id": b.identifier, "enabled": b.enabled, "checkbox": b.checkbox]
}

/// One prompt as JSON.
public func promptJSON(_ p: Prompt) -> [String: Any] {
    [
        "pid": Int(p.pid), "owner": p.owner, "kind": p.kind, "window": p.window, "title": p.title,
        "frame": ["x": p.frame.x, "y": p.frame.y, "w": p.frame.w, "h": p.frame.h],
        "texts": p.texts, "buttons": p.buttons.map(buttonJSON), "secure_field": p.secureField, "digest": p.digest,
    ]
}

/// One JSON line, keys sorted. A value JSONSerialization cannot write gives a fixed error line, never a crash.
public func render(_ obj: [String: Any]) -> String {
    guard JSONSerialization.isValidJSONObject(obj),
          let data = try? JSONSerialization.data(withJSONObject: obj, options: [.sortedKeys]),
          let s = String(data: data, encoding: .utf8)
    else { return "{\"v\":1,\"reason\":\"bold-prompt could not write its JSON\"}" }
    return s
}
