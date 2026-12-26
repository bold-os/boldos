// SPDX-License-Identifier: AGPL-3.0-only
// The screen side of bold-prompt: which on-screen windows are prompts, and what each says and offers.
//
// 1. The window list (CGWindowListCopyWindowInfo, on-screen only) gives each window's process and frame. It needs no
//    grant; the window title needs Screen Recording and is often empty.
// 2. A window counts only when its process passes `anchor apple` (SecCodeCheckValidity) and its signing identifier is
//    in PromptCore's `promptOwners`. One check per process.
// 3. With the Accessibility grant (AXIsProcessTrusted), each such process's AX windows are walked (depth 10, 2,000
//    nodes, a 1 s messaging timeout per call): static texts, buttons, check boxes, and whether a password field is
//    there. The value of a text field is never read. Without the grant the prompt is still listed, with no texts.
//
// Every cast to a CoreFoundation type comes after a CFGetTypeID check (a Swift cast to a CF type is not checked).
// The package builds with -strict-memory-safety and warnings as errors (scripts/ci.sh). Each `unsafe` here is a C
// out-parameter, passed as `&` of a local of the exact type the call writes, and ends with `// sound:` and why.

import ApplicationServices
import Foundation
import PromptCore
import Security

let axTimeout: Float = 1.0
let maxDepth = 10
let maxNodes = 2000
let windowControls: Set<String> = ["AXCloseButton", "AXMinimizeButton", "AXZoomButton", "AXFullScreenButton"]

// MARK: AX reads (nil when absent, failed, or another type)

func attr(_ el: AXUIElement, _ name: String) -> CFTypeRef? {
    var v: CFTypeRef?
    // sound: &v is a local CFTypeRef?, the type the call writes.
    guard unsafe AXUIElementCopyAttributeValue(el, name as CFString, &v) == .success else { return nil } // sound: above
    return v
}

func str(_ el: AXUIElement, _ name: String) -> String? {
    guard let v = attr(el, name), CFGetTypeID(v) == CFStringGetTypeID() else { return nil }
    return v as? String
}

func flag(_ el: AXUIElement, _ name: String) -> Bool? {
    guard let v = attr(el, name), CFGetTypeID(v) == CFBooleanGetTypeID() else { return nil }
    return (v as? NSNumber)?.boolValue
}

func element(_ v: AnyObject) -> AXUIElement? {
    guard CFGetTypeID(v) == AXUIElementGetTypeID() else { return nil }
    return (v as! AXUIElement) // type id checked
}

func elements(_ el: AXUIElement, _ name: String) -> [AXUIElement] {
    guard let v = attr(el, name), CFGetTypeID(v) == CFArrayGetTypeID(), let arr = v as? [AnyObject] else { return [] }
    return arr.compactMap(element)
}

func axValue(_ el: AXUIElement, _ name: String) -> AXValue? {
    guard let v = attr(el, name), CFGetTypeID(v) == AXValueGetTypeID() else { return nil }
    return (v as! AXValue) // type id checked
}

func frameOf(_ el: AXUIElement) -> (x: Double, y: Double, w: Double, h: Double) {
    var p = CGPoint.zero
    var s = CGSize.zero
    // sound: AXValueGetValue writes the struct its type argument names; the value's own type is checked to be that
    // type first, and the pointer is & of a local of that struct (CGPoint, CGSize).
    if let v = axValue(el, kAXPositionAttribute), AXValueGetType(v) == .cgPoint {
        _ = unsafe AXValueGetValue(v, .cgPoint, &p) // sound: above
    }
    if let v = axValue(el, kAXSizeAttribute), AXValueGetType(v) == .cgSize {
        _ = unsafe AXValueGetValue(v, .cgSize, &s) // sound: above
    }
    return (Double(p.x), Double(p.y), Double(s.width), Double(s.height))
}

// MARK: The drawing process

/// The process's signing identifier when it passes `anchor apple`, else nil (fail closed).
func appleIdentifier(_ pid: Int32) -> String? {
    var code: SecCode?
    let attrs = [kSecGuestAttributePid as String: NSNumber(value: pid)] as CFDictionary
    // sound: each &x below is a local optional of the exact type the call writes.
    guard unsafe SecCodeCopyGuestWithAttributes(nil, attrs, [], &code) == errSecSuccess, let c = code else { return nil } // sound: above
    var req: SecRequirement?
    guard unsafe SecRequirementCreateWithString("anchor apple" as CFString, [], &req) == errSecSuccess, let r = req, // sound: above
          SecCodeCheckValidity(c, [], r) == errSecSuccess else { return nil }
    var stat: SecStaticCode?
    guard unsafe SecCodeCopyStaticCode(c, [], &stat) == errSecSuccess, let sc = stat else { return nil } // sound: above
    var info: CFDictionary?
    guard unsafe SecCodeCopySigningInformation(sc, SecCSFlags(rawValue: kSecCSSigningInformation), &info) == errSecSuccess, // sound: above
          let d = info as? [String: Any], let id = d[kSecCodeInfoIdentifier as String] as? String, !id.isEmpty
    else { return nil }
    return id
}

/// One on-screen window of the window list.
struct ListedWindow {
    var pid: Int32
    var title: String
    var frame: (x: Double, y: Double, w: Double, h: Double)
    /// The window server's number (`kCGWindowNumber`): one window for its whole life.
    var number: Int
}

/// The on-screen windows larger than 80 x 40 points, in the list's order (front first).
func listedWindows() -> [ListedWindow] {
    guard let list = CGWindowListCopyWindowInfo([.optionOnScreenOnly, .excludeDesktopElements], kCGNullWindowID)
            as? [[String: Any]] else { return [] }
    var out: [ListedWindow] = []
    for w in list {
        guard let pid = w[kCGWindowOwnerPID as String] as? Int, pid > 0,
              let b = w[kCGWindowBounds as String] as? NSDictionary,
              let r = CGRect(dictionaryRepresentation: b), r.width > 80, r.height > 40 else { continue }
        let title = w[kCGWindowName as String] as? String ?? ""
        out.append(ListedWindow(pid: Int32(pid), title: title,
                                frame: (Double(r.minX), Double(r.minY), Double(r.width), Double(r.height)),
                                number: w[kCGWindowNumber as String] as? Int ?? 0))
    }
    return out
}

/// The prompt-drawing processes with a window on screen: pid → signing identifier. One signature check per pid.
func promptProcesses(_ windows: [ListedWindow]) -> [(pid: Int32, owner: String)] {
    var seen = Set<Int32>()
    var out: [(pid: Int32, owner: String)] = []
    for w in windows where !seen.contains(w.pid) {
        seen.insert(w.pid)
        if let id = appleIdentifier(w.pid), promptOwners[id] != nil { out.append((w.pid, id)) }
    }
    return out
}

// MARK: The AX walk

/// What one AX window holds, with the button elements beside their descriptions (for a press).
struct Walked {
    var texts: [String] = []
    var buttons: [Button] = []
    var buttonElements: [AXUIElement] = []
    var secureField = false
    var nodes = 0
}

func walk(_ el: AXUIElement, depth: Int, into w: inout Walked) {
    w.nodes += 1
    if w.nodes > maxNodes { return }
    let role = str(el, kAXRoleAttribute) ?? ""
    let subrole = str(el, kAXSubroleAttribute) ?? ""
    switch role {
    case "AXStaticText":
        if w.texts.count < maxTexts, let v = str(el, kAXValueAttribute), let t = cleanText(v) { w.texts.append(t) }
    case "AXButton", "AXCheckBox":
        if windowControls.contains(subrole) || w.buttons.count >= maxButtons { break }
        let title = cleanText(str(el, kAXTitleAttribute) ?? "") ?? cleanText(str(el, kAXDescriptionAttribute) ?? "") ?? ""
        let id = str(el, kAXIdentifierAttribute) ?? ""
        if title.isEmpty && id.isEmpty { break }
        w.buttons.append(Button(title: title, identifier: id, enabled: flag(el, kAXEnabledAttribute) ?? false,
                                checkbox: role == "AXCheckBox"))
        w.buttonElements.append(el)
    case "AXTextField", "AXSecureTextField":
        if role == "AXSecureTextField" || subrole == "AXSecureTextField" { w.secureField = true }
    default:
        break
    }
    if depth >= maxDepth { return }
    for c in elements(el, kAXChildrenAttribute) {
        if w.nodes > maxNodes { return }
        walk(c, depth: depth + 1, into: &w)
    }
}

/// The prompts of one process: one per AX window, with the elements of its buttons.
func promptsOf(pid: Int32, owner: String) -> [(Prompt, [AXUIElement])] {
    let app = AXUIElementCreateApplication(pid)
    _ = AXUIElementSetMessagingTimeout(app, axTimeout)
    let kind = promptOwners[owner] ?? "consent"
    var out: [(Prompt, [AXUIElement])] = []
    for (i, win) in elements(app, kAXWindowsAttribute).enumerated() {
        var w = Walked()
        walk(win, depth: 0, into: &w)
        let p = Prompt(pid: pid, owner: owner, kind: kind, window: i, title: cleanText(str(win, kAXTitleAttribute) ?? "") ?? "",
                       frame: frameOf(win), texts: w.texts, buttons: w.buttons, secureField: w.secureField)
        out.append((p, w.buttonElements))
    }
    return out
}

/// The prompts the window list alone shows (no Accessibility grant): one per window, with no texts or buttons.
func listedPrompts(_ windows: [ListedWindow], _ procs: [(pid: Int32, owner: String)]) -> [Prompt] {
    var out: [Prompt] = []
    for w in windows {
        guard let p = procs.first(where: { $0.pid == w.pid }) else { continue }
        out.append(Prompt(pid: w.pid, owner: p.owner, kind: promptOwners[p.owner] ?? "consent", window: -1,
                          title: cleanText(w.title) ?? "", frame: w.frame, texts: [], buttons: [], secureField: false))
    }
    return out
}
