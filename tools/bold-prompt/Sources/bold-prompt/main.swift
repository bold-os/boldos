// SPDX-License-Identifier: AGPL-3.0-only
// bold-prompt: the macOS consent and password prompts on the screen now, and the press of one named button
// (docs/parts/tcc.md, "The screen"). It decides nothing: which button may be pressed is the caller's rule
// (`boldos tcc press`). It never types, never reads a text field's value, and presses only a button whose window
// still has the digest the caller saw.
//
//   bold-prompt scan                                     one JSON line: {"v":1,"ax":true,"prompts":[...],"t":...}
//   bold-prompt press --pid P --digest D --button TITLE  (or --button-id ID) one JSON line: {"pressed":true,...}
//   bold-prompt signin                                   Apple's sign-in pop-up: only for helperd, which gives the order
//                                                        over a root socket (Signin.swift, docs/parts/signin.md)
//   bold-prompt trusted                                  exit 0 with the Accessibility grant, else 1
//
// TCC judges the program launchd started, so `boldos tcc` runs this one as a launchd job of its own: the grant is
// bold-prompt's, never the caller's or a shell's. Exit: 0 done; 64 usage; 65 no such prompt or button; 69 no
// Accessibility grant; 70 the press failed.

import ApplicationServices
import Foundation
import PromptCore

let usage = "usage: bold-prompt scan | press --pid P --digest D (--button TITLE | --button-id ID) | trusted\n"

func now() -> Double { (Date().timeIntervalSince1970 * 1000).rounded() / 1000 }

func out(_ obj: [String: Any], _ code: Int32) -> Never {
    print(render(obj))
    exit(code)
}

func noGrant() -> String {
    "bold-prompt has no Accessibility grant (\(CommandLine.arguments.first ?? "bold-prompt")): Privacy & Security > Accessibility"
}

func scan() -> Never {
    let windows = listedWindows()
    let procs = promptProcesses(windows)
    guard AXIsProcessTrusted() else {
        out(["v": 1, "t": now(), "ax": false, "reason": noGrant(),
             "prompts": listedPrompts(windows, procs).map(promptJSON)], 0)
    }
    var prompts: [[String: Any]] = []
    for p in procs { prompts += promptsOf(pid: p.pid, owner: p.owner).map { promptJSON($0.0) } }
    // A process the window list shows with no AX window (it did not answer in time): listed, so it is not missed.
    let walked = Set(prompts.compactMap { $0["pid"] as? Int })
    let quiet = listedPrompts(windows, procs.filter { !walked.contains(Int($0.pid)) })
    out(["v": 1, "t": now(), "ax": true, "prompts": prompts + quiet.map(promptJSON)], 0)
}

func press(_ args: [String]) -> Never {
    var opts: [String: String] = [:]
    var i = 0
    while i < args.count {
        guard ["--pid", "--digest", "--button", "--button-id"].contains(args[i]), i + 1 < args.count,
              opts[args[i]] == nil else {
            FileHandle.standardError.write(Data(usage.utf8))
            exit(64)
        }
        opts[args[i]] = args[i + 1]
        i += 2
    }
    guard let pidText = opts["--pid"], let pid = Int32(pidText), pid > 0, let digest = opts["--digest"],
          (opts["--button"] == nil) != (opts["--button-id"] == nil) else {
        FileHandle.standardError.write(Data(usage.utf8))
        exit(64)
    }
    let byId = opts["--button-id"] != nil
    let name = opts["--button-id"] ?? opts["--button"] ?? ""
    var res: [String: Any] = ["v": 1, "t": now(), "pid": Int(pid), "digest": digest, "button": name, "pressed": false]
    guard AXIsProcessTrusted() else { res["reason"] = noGrant(); out(res, 69) }
    // The process is checked again: a pid can be reused by another program between the scan and the press.
    guard let owner = appleIdentifier(pid), promptOwners[owner] != nil else {
        res["reason"] = "pid \(pid) is not a prompt process now"
        out(res, 65)
    }
    guard let (prompt, els) = promptsOf(pid: pid, owner: owner).first(where: { $0.0.digest == digest }) else {
        res["reason"] = "no window of pid \(pid) has digest \(digest) now (it changed or closed)"
        out(res, 65)
    }
    switch choose(prompt.buttons, name: name, byIdentifier: byId) {
    case .none: res["reason"] = "the prompt has no button \"\(name)\""; out(res, 65)
    case .many: res["reason"] = "the prompt has more than one button \"\(name)\""; out(res, 65)
    case .disabled: res["reason"] = "the button \"\(name)\" is disabled"; out(res, 65)
    case .checkbox: res["reason"] = "\"\(name)\" is a check box; bold-prompt presses buttons only"; out(res, 65)
    case .one(let k):
        res["title"] = prompt.buttons[k].title
        let e = AXUIElementPerformAction(els[k], kAXPressAction as CFString)
        guard e == .success else { res["reason"] = "AXPress failed (AXError \(e.rawValue))"; out(res, 70) }
        res["pressed"] = true
        Thread.sleep(forTimeInterval: 0.4)
        res["gone"] = !promptsOf(pid: pid, owner: owner).contains(where: { $0.0.digest == digest })
        out(res, 0)
    }
}

let args = Array(CommandLine.arguments.dropFirst())
switch args.first {
case "scan" where args.count == 1: scan()
case "press": press(Array(args.dropFirst()))
case "signin" where args.count == 1: signin()
case "trusted" where args.count == 1: exit(AXIsProcessTrusted() ? 0 : 1)
default:
    FileHandle.standardError.write(Data(usage.utf8))
    exit(64)
}
