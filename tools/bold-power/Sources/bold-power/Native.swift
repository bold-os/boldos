// SPDX-License-Identifier: AGPL-3.0-only
// The native family of `bold-power charge` (docs/parts/battery.md, "The native family"): Apple's own Manual Charge Limit
// (MCL), for a Mac whose SMC charge keys are absent or gated (macOS 27 beta 4 and later).
//
// This file is BoldOS's own code. The interoperability facts it uses (the private class and selector names with their
// type encodings, the preference domain and keys, the notification names, the order of the calls) were learned from
// batt (GPL-2.0, charlie0129/batt and its contributors) and az-code-lab/ampere. No code or comment was copied.
//
// PowerUI is private and may change with any macOS update. Every selector is checked with `responds(to:)` first; a
// missing one means "not supported", never a crash. The reads need no root. The writes need root, run under one lock,
// and each is read back.

import Foundation
import PowerReading
import notify

// ── the facts ────────────────────────────────────────────────────────────────────────────────────

private enum Fact {
    static let framework = "/System/Library/PrivateFrameworks/PowerUI.framework/Versions/A/PowerUI"
    static let clientClass = "PowerUISmartChargeClient"
    static let domain = "com.apple.smartcharging.topoffprotection" as CFString
    static let stateKey = "MCLFeatureState" as CFString   // 0 off, 1 on, 2 one-time full charge by macOS
    static let limitKey = "mclLimitValue" as CFString
    static let changedNote = "com.apple.smartcharging.defaultschanged"
    static let overrideNote = "com.apple.system.powersources.chargingtofulloverride"
}

// Selector shapes (encodings as observed on macOS 27.0):
//   init: @24@0:8@16, bool getters: B16@0:8, limit getter: C24@0:8^@16, enabled getter: Q24@0:8^@16,
//   limit setter: B28@0:8C16^@20, enable/disable: B24@0:8^@16, steps: @24@0:8^@16
private typealias ErrOut = AutoreleasingUnsafeMutablePointer<NSError?>?  // sound: the NSError out-parameter of the selector shapes above
private typealias InitFn = @convention(c) (AnyObject, Selector, NSString) -> AnyObject?
private typealias QueryFn = @convention(c) (AnyObject, Selector) -> ObjCBool
private typealias ByteFn = @convention(c) (AnyObject, Selector, ErrOut) -> UInt8
private typealias WordFn = @convention(c) (AnyObject, Selector, ErrOut) -> UInt64
private typealias SetFn = @convention(c) (AnyObject, Selector, UInt8, ErrOut) -> ObjCBool
private typealias ActFn = @convention(c) (AnyObject, Selector, ErrOut) -> ObjCBool
private typealias ListFn = @convention(c) (AnyObject, Selector, ErrOut) -> AnyObject?

/// The PowerUI client. One per process, never released: the process is short-lived and a +0 or leaked client is harmless.
final class Agent {
    private let obj: AnyObject
    private init(_ o: AnyObject) { obj = o }

    static let shared: Agent? = {
        guard dlopen(Fact.framework, RTLD_NOW) != nil, let cls = NSClassFromString(Fact.clientClass) else { return nil }
        let initSel = NSSelectorFromString("initWithClientName:")
        var made: Agent? = nil
        autoreleasepool {
            guard let fresh = (cls as AnyObject).perform(NSSelectorFromString("alloc"))?.takeUnretainedValue(),
                  fresh.responds(to: initSel), let m = fresh.method(for: initSel),
                  let o = unsafeBitCast(m, to: InitFn.self)(fresh, initSel, "bold-power") else { return }  // sound: the object answers the selector, and InitFn is its shape above
            let needed = ["isMCLSupported", "getMCLLimitWithError:", "setMCLLimit:error:", "isMCLCurrentlyEnabled:",
                          "availableChargeLimitsWithError:", "disableMCL:"]
            if needed.allSatisfy({ o.responds(to: NSSelectorFromString($0)) }) { made = Agent(o) }
        }
        return made
    }()

    /// Look the selector up, check it, and run `use` with the typed function inside an autorelease pool.
    private func send<F, R>(_ name: String, _ type: F.Type, _ use: (F, Selector) -> R) -> R? {
        let sel = NSSelectorFromString(name)
        guard obj.responds(to: sel), let m = obj.method(for: sel) else { return nil }
        return autoreleasepool { use(unsafeBitCast(m, to: type), sel) }  // sound: every F passed here is the typealias of its selector shape above
    }

    var supported: Bool { send("isMCLSupported", QueryFn.self) { $0(obj, $1).boolValue } ?? false }

    var steps: [Int] {
        let list: AnyObject?? = send("availableChargeLimitsWithError:", ListFn.self) { f, s in
            var e: NSError? = nil
            return f(obj, s, &e)
        }
        return ((list ?? nil) as? [NSNumber])?.map(\.intValue).sorted() ?? []
    }

    /// The limit and whether it is on. Nil when a read failed.
    var reading: (limit: Int, enabled: Bool)? {
        autoreleasepool {
            var e: NSError? = nil
            guard let lim = send("getMCLLimitWithError:", ByteFn.self, { f, s in f(obj, s, &e) }), e == nil,
                  let on = send("isMCLCurrentlyEnabled:", WordFn.self, { f, s in f(obj, s, &e) }), e == nil else { return nil }
            return (limit: Int(lim), enabled: on != 0)
        }
    }

    /// The exact-target path exists: macOS 27, and the client has `enableMCL:`.
    var exact: Bool {
        ProcessInfo.processInfo.operatingSystemVersion.majorVersion == 27 && obj.responds(to: NSSelectorFromString("enableMCL:"))
    }

    private func act(_ name: String) -> Bool {
        send(name, ActFn.self) { f, s in
            var e: NSError? = nil
            return f(obj, s, &e).boolValue && e == nil
        } ?? false
    }

    func enable() -> Bool { act("enableMCL:") }
    func disable() -> Bool { act("disableMCL:") }

    func setStep(_ n: Int) -> Bool {
        guard (1...100).contains(n) else { return false }
        return send("setMCLLimit:error:", SetFn.self) { f, s in
            var e: NSError? = nil
            return f(obj, s, UInt8(n), &e).boolValue && e == nil
        } ?? false
    }
}

// ── what the system says ─────────────────────────────────────────────────────────────────────────

private func prefInt(_ key: CFString) -> Int? {
    guard geteuid() == 0 else { return nil }   // the preferences that count are root's
    _ = CFPreferencesSynchronize(Fact.domain, kCFPreferencesCurrentUser, kCFPreferencesAnyHost)
    let v = CFPreferencesCopyValue(key, Fact.domain, kCFPreferencesCurrentUser, kCFPreferencesAnyHost)
    return (v as? NSNumber)?.intValue
}

private func overrideFlag() -> Bool {
    var token: Int32 = 0
    guard notify_register_check(Fact.overrideNote, &token) == UInt32(NOTIFY_STATUS_OK) else { return false }
    defer { notify_cancel(token) }
    var state: UInt64 = 0
    return notify_get_state(token, &state) == UInt32(NOTIFY_STATUS_OK) && state != 0
}

private func overrideNow(charging: Bool?) -> Bool {
    overrideActive(featureState: prefInt(Fact.stateKey), flagSet: overrideFlag(), charging: charging)
}

private func registeredLimits() -> [Int] { registeredManualLimits(pmsetBattLimitText() ?? "") }

// ── the state folder: the owner's copy, the target BoldOS wrote, the step-back marker, the lock ───

/// The folder of the owner's saved setting and the other small files. One rule for the controller and every fail-safe
/// caller: the default is the appliance folder, and `--state-dir` (before the verb) overrides it. The environment is not
/// read, because `sudo` strips it.
var stateDirPath = "/var/boldos-root/battery"

private func stateFile(_ name: String) -> String { stateDirPath + "/" + name }
private func readInt(_ name: String) -> Int? {
    (try? String(contentsOfFile: stateFile(name), encoding: .utf8)).flatMap { Int($0.trimmingCharacters(in: .whitespacesAndNewlines)) }
}
private func writeShared(_ name: String, _ text: String) -> Bool {
    let p = stateFile(name)
    guard (try? text.write(toFile: p, atomically: true, encoding: .utf8)) != nil else { return false }
    return chmod(p, 0o644) == 0
}
private func remove(_ name: String) { unlink(stateFile(name)) }
private func exists(_ name: String) -> Bool { access(stateFile(name), F_OK) == 0 }

/// Is anything of BoldOS's held here: the owner's copy or a target BoldOS wrote?
func nativeHeldHere() -> Bool { exists("owner-mcl.json") || exists("native-target") }

/// Run `body` while holding the folder's exclusive lock (waits up to 8 s). Nil when the lock was not got.
private func locked<T>(_ body: () -> T) -> T? {
    mkdir(stateDirPath, 0o755)
    let fd = open(stateFile("native.lock"), O_CREAT | O_RDWR, 0o600)
    guard fd >= 0 else { return nil }
    defer { close(fd) }
    for _ in 0..<16 {
        if flock(fd, LOCK_EX | LOCK_NB) == 0 { return body() }
        usleep(500_000)
    }
    return nil
}

/// What `charge status` shows for the native family. Reads only.
func nativeStatus(charging: Bool?) -> NativeStatus {
    var n = NativeStatus()
    guard let a = Agent.shared else { return n }
    n.supported = a.supported
    guard n.supported else { return n }
    n.exact = a.exact
    n.steps = a.steps
    if let r = a.reading { n.limit = r.limit; n.enabled = r.enabled }
    n.override = overrideNow(charging: charging)
    n.target = readInt("native-target")
    n.steppedBack = readInt("stepped-back")
    return n
}

// ── the writes (root, under the lock) ────────────────────────────────────────────────────────────

private func poll(_ tries: Int, _ ok: () -> Bool) -> Bool {
    for _ in 0..<tries {
        if ok() { return true }
        usleep(100_000)
    }
    return ok()
}

/// Save the owner's setting before the first write. An existing copy must parse. Created exclusively, 0600.
private func saveOwner(_ a: Agent, fail: (Int32, String) -> Int32) -> Int32? {
    let path = stateFile("owner-mcl.json")
    if exists("owner-mcl.json") {
        let ok = (try? String(contentsOfFile: path, encoding: .utf8)).flatMap(OwnerLimit.init(json:)) != nil
        return ok ? nil : fail(ChargeExit.refused, "bold-power: the saved owner limit is unreadable: \(path); nothing was written")
    }
    let agent = a.reading.map { (enabled: $0.enabled, limit: $0.limit) }
    guard let owner = ownerSetting(featureState: a.exact ? prefInt(Fact.stateKey) : nil,
                                   limitValue: a.exact ? prefInt(Fact.limitKey) : nil, agent: agent) else {
        return fail(ChargeExit.refused, "bold-power: macOS is charging to 100% once (or the setting is unreadable); the owner's limit was not saved and nothing was written")
    }
    let fd = open(path, O_WRONLY | O_CREAT | O_EXCL, 0o600)
    guard fd >= 0 else { return fail(ChargeExit.refused, "bold-power: cannot create \(path); nothing was written") }
    let wrote = (try? FileHandle(fileDescriptor: fd, closeOnDealloc: true).write(contentsOf: Data(owner.json().utf8))) != nil
    let back = (try? String(contentsOfFile: path, encoding: .utf8)).flatMap(OwnerLimit.init(json:))
    if !wrote || back != owner {
        unlink(path)
        return fail(ChargeExit.refused, "bold-power: the owner's limit could not be saved and read back; nothing was written")
    }
    return nil
}

/// Make `n` (10 to 99) the limit and confirm it: the client and, on the exact path, the saved preferences.
private func apply(_ a: Agent, _ n: Int) -> Bool {
    if a.exact {
        guard geteuid() == 0 else { return false }
        // MCL must be on before the target is written, or the agent ignores the new value.
        if let r = a.reading, !r.enabled, !a.enable() { return false }
        CFPreferencesSetValue(Fact.stateKey, 1 as CFNumber, Fact.domain, kCFPreferencesCurrentUser, kCFPreferencesAnyHost)
        CFPreferencesSetValue(Fact.limitKey, n as CFNumber, Fact.domain, kCFPreferencesCurrentUser, kCFPreferencesAnyHost)
        guard CFPreferencesSynchronize(Fact.domain, kCFPreferencesCurrentUser, kCFPreferencesAnyHost),
              prefInt(Fact.stateKey) == 1, prefInt(Fact.limitKey) == n else { return false }
        guard notify_post(Fact.changedNote) == UInt32(NOTIFY_STATUS_OK) else { return false }
    } else if !a.setStep(n) {
        return false
    }
    return poll(30) { a.reading.map { $0.enabled && $0.limit == n } ?? false }
}

private func note(_ s: String) { FileHandle.standardError.write(Data((s + "\n").utf8)) }

/// `charge set-limit <n>`. 0 when the client (and the preferences) read back the target. A pending registration in
/// powerd (`pmset -g battlimit`) is normal while the battery charges: it is noted and not an error.
func nativeSetLimit(_ n: Int, charging: Bool?, fail: (Int32, String) -> Int32) -> Int32 {
    guard let a = Agent.shared, a.supported else { return fail(ChargeExit.keysAbsent, "bold-power: this Mac has no native charge limit") }
    guard let target = nativeTarget(n, exact: a.exact, steps: a.steps) else {
        return fail(ChargeExit.wrongFamily, "bold-power: no native step at or above \(n); use release for no limit")
    }
    let r = locked { () -> Int32 in
        if overrideNow(charging: charging) { return fail(ChargeExit.refused, "bold-power: macOS is charging to 100% once; nothing was written") }
        if let code = saveOwner(a, fail: fail) { return code }
        guard apply(a, target) else {
            return fail(ChargeExit.refused, "bold-power: macOS did not take the native limit \(target) (read-back differs)")
        }
        guard writeShared("native-target", String(target)) else {
            return fail(ChargeExit.refused, "bold-power: the limit is set but its record could not be written")
        }
        remove("stepped-back")
        if !poll(20, { registeredLimits().contains(target) }) {
            note("bold-power: macOS accepted \(target)% but powerd has not registered it yet (normal while the battery charges)")
        }
        return ChargeExit.ok
    }
    return r ?? fail(ChargeExit.refused, "bold-power: the state folder is locked by another run")
}

/// `charge release`, and `charge set on` where BoldOS holds a native limit: put the owner's own setting back, then
/// confirm with the client, the preferences and powerd's registrations agreeing. With nothing held, nothing is written.
func nativeRelease(charging: Bool?, fail: (Int32, String) -> Int32) -> Int32 {
    guard let a = Agent.shared, a.supported else { return fail(ChargeExit.keysAbsent, "bold-power: this Mac has no native charge limit") }
    let r = locked { () -> Int32 in
        let ownerPath = stateFile("owner-mcl.json")
        let hasOwner = exists("owner-mcl.json")
        let owner = hasOwner ? (try? String(contentsOfFile: ownerPath, encoding: .utf8)).flatMap(OwnerLimit.init(json:)) : nil
        if hasOwner && owner == nil {
            return fail(ChargeExit.refused, "bold-power: the saved owner limit is unreadable: \(ownerPath); the limit was left as it is")
        }
        guard hasOwner || exists("native-target") else {
            let regs = registeredLimits()
            note(regs.isEmpty ? "bold-power: BoldOS holds no native limit; nothing to release"
                              : "bold-power: BoldOS holds no native limit (a manual limit of \(regs.map(String.init).joined(separator: ", "))% is registered, set by someone else); nothing was changed")
            return ChargeExit.ok
        }
        var action = owner.map { restoreAction($0, exact: a.exact, steps: a.steps) } ?? .disable
        if case .disableUnrestorable(let v) = action {
            note("bold-power: the owner's limit \(v)% cannot be set on this macOS; the limit is switched off instead")
            action = .disable
        }
        let done: Bool
        switch action {
        case .limit(let v):
            done = apply(a, v)
        default:
            // The agent may say "off" while a saved preference or a powerd row still holds a limit: turn it on first, so
            // that disabling really clears all three.
            let stale = (prefInt(Fact.stateKey) == 1) || !registeredLimits().isEmpty
            if let r = a.reading, !r.enabled, stale { _ = a.enable() }
            let off = a.disable()
            done = off && poll(50) {
                (a.reading.map { !$0.enabled } ?? false) && prefInt(Fact.stateKey) != 1 && registeredLimits().isEmpty
            }
        }
        guard done else { return fail(ChargeExit.refused, "bold-power: macOS did not take the owner's charge limit back; the saved copy stays") }
        remove("owner-mcl.json")
        remove("native-target")
        return ChargeExit.ok
    }
    return r ?? fail(ChargeExit.refused, "bold-power: the state folder is locked by another run")
}

/// `charge forget <battery.limit>`: the owner changed the limit while BoldOS held it. The current limit is the owner's,
/// so BoldOS drops its copy and its target, writes nothing to macOS, and keeps a marker so it does not re-assert.
func nativeForget(limit: Int, fail: (Int32, String) -> Int32) -> Int32 {
    let r = locked { () -> Int32 in
        remove("owner-mcl.json")
        remove("native-target")
        return writeShared("stepped-back", String(limit)) ? ChargeExit.ok : fail(ChargeExit.refused, "bold-power: cannot write the step-back marker")
    }
    return r ?? fail(ChargeExit.refused, "bold-power: the state folder is locked by another run")
}
