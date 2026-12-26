// SPDX-License-Identifier: AGPL-3.0-only
// bold-power charge status | set on|off | set-window <lower> <upper> | set-limit <n> | release (docs/parts/battery.md).
// `status` reads only and needs no root. The writers need root and write only the SMC charge keys, or on the native
// family Apple's own Manual Charge Limit (Native.swift): never sleep, never an assertion, never pmset, never the adapter
// or discharge keys.

import Foundation
import IOKit
import PowerReading

func batteryProps() -> [String: Any]? {
    let svc = IOServiceGetMatchingService(0, IOServiceMatching("AppleSmartBattery"))
    guard svc != 0 else { return nil }
    defer { IOObjectRelease(svc) }
    var props: Unmanaged<CFMutableDictionary>?
    guard IORegistryEntryCreateCFProperties(svc, &props, kCFAllocatorDefault, 0) == KERN_SUCCESS else { return nil }
    return props?.takeRetainedValue() as? [String: Any]
}

func pmsetBattLimitText() -> String? {
    let p = Process()
    p.executableURL = URL(fileURLWithPath: "/usr/bin/pmset")
    p.arguments = ["-g", "battlimit"]
    let pipe = Pipe()
    p.standardOutput = pipe
    p.standardError = FileHandle.nullDevice
    guard (try? p.run()) != nil else { return nil }
    let data = pipe.fileHandleForReading.readDataToEndOfFile()
    p.waitUntilExit()
    return String(decoding: data, as: UTF8.self)
}

func pmsetBattLimit() -> Int? { pmsetBattLimitText().flatMap(parseBattLimit) }

func chargeStatus() -> ChargeStatus {
    var s = ChargeStatus()
    if let d = batteryProps() {
        func n(_ k: String) -> Double? { (d[k] as? NSNumber)?.doubleValue }
        func b(_ k: String) -> Bool? { (d[k] as? NSNumber)?.boolValue }
        if let cur = n("CurrentCapacity"), let max = n("MaxCapacity"), max > 0 { s.percent = (cur / max * 100).rounded() }
        s.charging = b("IsCharging")
        s.onAC = b("ExternalConnected")
        // `Temperature` is in 0.01 degrees C where the registry has it (not on every macOS).
        if let t = n("Temperature"), t > 0 { s.tempC = t / 100 }
    }
    _ = withSMC { conn in
        for k in chargeProbeKeys where smcInfo(conn, k) != nil { s.present.insert(k) }
        for k in chargeProbeKeys where !s.present.contains(k) && smcGated(conn, k) { s.gated.insert(k) }
        if s.present.contains("bfF0"), let f = smcBytes(conn, "bfF0")?.first, f != 0,
           let up = smcBytes(conn, "bfD0")?.first, let lo = smcBytes(conn, "bfE0")?.first {
            s.window = [Int(lo), Int(up)]
        }
        if s.tempC == nil {
            let temps = ["TB0T", "TB1T", "TB2T"].compactMap { readSMCFloat(conn, $0) }.filter { $0 > 0 && $0 < 100 }
            s.tempC = temps.max()
        }
    }
    s.nativeLimit = pmsetBattLimit()
    s.native = nativeStatus(charging: s.charging)
    return s
}

/// Does an SMC family exist that can be written? Then the native verbs do not apply.
func smcFamilyUsable() -> Bool {
    withSMC { conn in !familyOrder(Set(chargeProbeKeys.filter { smcInfo(conn, $0) != nil })).isEmpty } ?? false
}

/// `charge [--state-dir <dir>] ...` after the word `charge`. Returns the exit code.
func chargeMain(_ argv: [String]) -> Int32 {
    var args = argv
    if args.first == "--state-dir", args.count >= 2 {
        stateDirPath = args[1]
        args.removeFirst(2)
    }
    let usage = "usage: bold-power charge [--state-dir <dir>] status | set on|off | set-window <lower> <upper> | set-limit <n> | release | forget <limit>\n"
    func fail(_ code: Int32, _ msg: String) -> Int32 {
        FileHandle.standardError.write(Data((msg + "\n").utf8))
        return code
    }
    func needRoot(_ what: String) -> Int32? {
        geteuid() == 0 ? nil : fail(ChargeExit.notRoot, "bold-power: charge \(what) needs root")
    }
    switch args.first {
    case "status" where args.count == 1:
        print(renderCharge(chargeStatus(), at: Date().timeIntervalSince1970))
        return ChargeExit.ok
    case "set" where args.count == 2 && (args[1] == "on" || args[1] == "off"):
        let on = args[1] == "on"
        if let c = needRoot("set") { return c }
        // "on" first puts back the owner's own native limit when BoldOS holds one (whatever the SMC says, and even when the
        // SMC cannot be opened): the fail-safe callers reach it through this verb.
        var nativeDone = false
        if on && nativeHeldHere() {
            let c = nativeRelease(charging: nil, fail: fail)
            if c != 0 { return c }
            nativeDone = true
        }
        let code = smcSet(on: on, fail: fail)
        if code == 0 { return 0 }
        if on && [ChargeExit.keysAbsent, ChargeExit.refused, ChargeExit.wrongFamily].contains(code) {
            if nativeDone { return 0 }
            if Agent.shared?.supported == true { return nativeRelease(charging: nil, fail: fail) }
        }
        return code
    case "release" where args.count == 1:
        if let c = needRoot("release") { return c }
        if smcFamilyUsable() { return fail(ChargeExit.wrongFamily, "bold-power: an SMC charge family is usable here; the native verbs do not apply") }
        return nativeRelease(charging: nil, fail: fail)
    case "set-limit" where args.count == 2:
        guard let n = Int(args[1]), (10...100).contains(n) else {
            return fail(ChargeExit.usage, "bold-power: set-limit takes one whole number, 10 to 100")
        }
        if let c = needRoot("set-limit") { return c }
        if smcFamilyUsable() { return fail(ChargeExit.wrongFamily, "bold-power: an SMC charge family is usable here; the native verbs do not apply") }
        return n == 100 ? nativeRelease(charging: nil, fail: fail) : nativeSetLimit(n, charging: chargeStatus().charging, fail: fail)
    case "forget" where args.count == 2:
        guard let n = Int(args[1]), (10...100).contains(n) else { return fail(ChargeExit.usage, "bold-power: forget takes the battery.limit, 10 to 100") }
        if let c = needRoot("forget") { return c }
        return nativeForget(limit: n, fail: fail)
    case "set-window" where args.count == 3:
        guard let lo = Int(args[1]), let up = Int(args[2]), validWindow(lower: lo, upper: up) else {
            return fail(ChargeExit.usage, "bold-power: set-window takes two whole numbers, 1 <= lower < upper <= 100")
        }
        if let c = needRoot("set-window") { return c }
        return withSMC { conn -> Int32 in
            let present = Set(chargeProbeKeys.filter { smcInfo(conn, $0) != nil })
            if present.isEmpty {
                if chargeProbeKeys.contains(where: { smcGated(conn, $0) }) { return fail(ChargeExit.refused, "bold-power: this macOS hides the SMC charge keys (not privileged)") }
                return fail(ChargeExit.keysAbsent, "bold-power: this Mac has no SMC charge keys")
            }
            guard familyOrder(present).contains(.window) else {
                return fail(ChargeExit.wrongFamily, "bold-power: this Mac has no firmware window keys (bfF0, bfD0, bfE0)")
            }
            // Upper and lower first, then activate: the firmware never sees a half-set window.
            for (k, v) in [("bfD0", up), ("bfE0", lo), ("bfF0", 1)] {
                if smcWrite(conn, k, [UInt8(v)]) != .ok {
                    return fail(ChargeExit.refused, "bold-power: the SMC refused \(k) (not privileged)")
                }
            }
            return ChargeExit.ok
        } ?? fail(ChargeExit.keysAbsent, "bold-power: the AppleSMC service could not be opened")
    default:
        return fail(ChargeExit.usage, usage.trimmingCharacters(in: .newlines))
    }
}

/// The SMC part of `charge set on|off`.
func smcSet(on: Bool, fail: (Int32, String) -> Int32) -> Int32 {
    withSMC { conn -> Int32 in
        let present = Set(chargeProbeKeys.filter { smcInfo(conn, $0) != nil })
        let order = familyOrder(present)
        if order.isEmpty {
            if chargeProbeKeys.contains(where: { smcGated(conn, $0) }) { return fail(ChargeExit.refused, "bold-power: this macOS hides the SMC charge keys (not privileged)") }
            return fail(ChargeExit.keysAbsent, "bold-power: this Mac has no SMC charge keys")
        }
        var refused = false
        for fam in order {
            switch fam {
            case .window:
                // The firmware enforces a window; "on" releases it. "off" has no meaning here: use set-window.
                if !on { continue }
                switch smcWrite(conn, "bfF0", [0]) {
                case .ok: return ChargeExit.ok
                default: refused = true
                }
            case .chte, .ch0:
                var all = true
                for k in fam.keys {
                    let size = Int(smcInfo(conn, k)?.size ?? 1)
                    if smcWrite(conn, k, legacyBytes(fam, on: on, size: size)) != .ok { all = false; break }
                }
                if all { return ChargeExit.ok }
                refused = true
            case .native, .none: break
            }
        }
        if refused { return fail(ChargeExit.refused, "bold-power: the SMC refused the charge write (not privileged)") }
        return fail(ChargeExit.wrongFamily, "bold-power: this Mac takes only set-window (the firmware window family)")
    } ?? fail(ChargeExit.keysAbsent, "bold-power: the AppleSMC service could not be opened")
}
