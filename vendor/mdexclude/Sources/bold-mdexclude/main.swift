// SPDX-License-Identifier: AGPL-3.0-only
// bold-mdexclude: BoldOS's command line for Spotlight's exclusion list (System Settings, Spotlight, "Search
// Privacy"). bold-helperd runs it as root for `spotlight.exclude` and `spotlight.include` (docs/parts/disk.md).
// The library is vendored from mattt/mdexclude (VENDOR.md); this file replaces its command line.
//
//   bold-mdexclude list
//   bold-mdexclude add <path>      the path: absolute, an existing folder, in canonical form (realpath gives it back)
//   bold-mdexclude remove <path>   the path: absolute; the folder may be gone. Only an exact list entry is removed.
//
// The answer is one JSON object on one line on stdout:
//   {"ok":true,"op":"list","paths":[...]}
//   {"ok":true,"op":"add"|"remove","path":"...","changed":true|false}
//   {"ok":false,"op":"...","error":"<kind>","message":"..."}
//
// Exit codes (the error kind in brackets):
//   0   done. `changed` false: the list already was as asked, and nothing was sent.
//   64  [usage] an unknown command, or the wrong number of arguments.
//   65  [bad_path] the path is refused. Nothing changed.
//   69  [unsupported] this macOS has no _MDCopyExclusionList or _MDSetExclusion. Nothing changed.
//   74  [read_failed] the list could not be read (no answer, or not a list of strings).
//   75  [not_applied] no read-back showed the change, after every wait and the resend.
//   70  [unrelated_removed] entries that the change did not name are gone from the list read back.
//       [set_failed] is also 70; the CoreServices store never gives it (it ignores _MDSetExclusion's answer).
//
// _MDSetExclusion's return value means nothing (false on every call on macOS 27.2.1, also on success), so a change
// is verified only by reading the list back: after 0, 0.5, 1 and 2 s, then once more after one resend.

import Foundation
import SpotlightPrivacy

let readBackDelays: [Double] = [0, 0.5, 1, 2]
let resends = 1

func emit(_ object: [String: Any], exit code: Int32) -> Never {
    let options: JSONSerialization.WritingOptions = [.sortedKeys, .withoutEscapingSlashes]
    if let data = try? JSONSerialization.data(withJSONObject: object, options: options) {
        FileHandle.standardOutput.write(data + Data("\n".utf8))
    }
    exit(code)
}

func fail(_ op: String, _ kind: String, _ message: String, exit code: Int32) -> Never {
    emit(["ok": false, "op": op, "error": kind, "message": message], exit: code)
}

func fail(_ op: String, _ error: SpotlightPrivacyError) -> Never {
    switch error {
    case .unavailable:
        fail(op, "unsupported", error.description, exit: 69)
    case .readFailed:
        fail(op, "read_failed", error.description, exit: 74)
    case .invalidPath:
        fail(op, "bad_path", error.description, exit: 65)
    case .notApplied:
        fail(op, "not_applied", error.description, exit: 75)
    case .unrelatedEntriesRemoved:
        fail(op, "unrelated_removed", error.description, exit: 70)
    case .setFailed:
        fail(op, "set_failed", error.description, exit: 70)
    }
}

/// An absolute path with no control character and no trailing slash (the list stores neither).
func plainAbsolute(_ path: String) -> String? {
    guard path.hasPrefix("/"), path.count > 1, !path.hasSuffix("/") else {
        return "not an absolute path without a trailing slash: \(path)"
    }
    if path.unicodeScalars.contains(where: { $0.properties.generalCategory == .control }) {
        return "the path has a control character"
    }
    return nil
}

let args = Array(CommandLine.arguments.dropFirst())
let op = args.first ?? ""

func searchPrivacy() -> SearchPrivacy {
    do throws(SpotlightPrivacyError) {
        let store = try CoreServicesExclusionStore()
        return SearchPrivacy(store: store, readBackDelays: readBackDelays, resends: resends)
    } catch {
        fail(op, error)
    }
}

switch (op, args.count) {
case ("list", 1):
    do throws(SpotlightPrivacyError) {
        emit(["ok": true, "op": op, "paths": try searchPrivacy().list()], exit: 0)
    } catch {
        fail(op, error)
    }
case ("add", 2), ("remove", 2):
    let path = args[1]
    if let why = plainAbsolute(path) {
        fail(op, "bad_path", why, exit: 65)
    }
    do throws(SpotlightPrivacyError) {
        let result: ChangeResult
        if op == "add" {
            // The list must hold the exact path that was asked for: a symbolic link on the way would make Spotlight
            // hide another folder, so a path that does not resolve to itself is refused.
            let resolved = try PathResolver(currentDirectory: "/", homeDirectory: "/var/empty").resolve(path)
            if resolved != path {
                fail(op, "bad_path", "not in canonical form: \(path) resolves to \(resolved)", exit: 65)
            }
            result = try searchPrivacy().add(path)
        } else {
            result = try searchPrivacy().remove(path)
        }
        emit(["ok": true, "op": op, "path": path, "changed": result == .changed], exit: 0)
    } catch {
        fail(op, error)
    }
default:
    fail(op, "usage", "usage: bold-mdexclude list | add <path> | remove <path>", exit: 64)
}
