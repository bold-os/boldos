// SPDX-License-Identifier: AGPL-3.0-only
// The pure part of `bold-power charge` (docs/parts/battery.md): which SMC charge keys exist, which family to use, the
// bytes to write, the exit codes and the JSON line. No hardware here.

import Foundation

/// The exit codes of `bold-power charge`. Distinct, so the controller can tell the three refusals apart.
public enum ChargeExit {
    public static let ok: Int32 = 0
    public static let usage: Int32 = 64
    public static let notRoot: Int32 = 65
    public static let keysAbsent: Int32 = 66
    public static let refused: Int32 = 67  // the write was not accepted (macOS 27 beta 4+ and later: not privileged)
    public static let wrongFamily: Int32 = 68  // the command does not fit the family (set-window needs bf*)
}

/// A family of SMC charge keys. The choice is by which keys exist, never by the macOS version.
public enum ChargeFamily: String, Equatable {
    case window = "bf"       // bfF0 activate, bfD0 upper, bfE0 lower: the firmware enforces the window, even asleep
    case chte = "CHTE"       // one 4-byte key: 0 is charging on
    case ch0 = "CH0B+CH0C"   // two 1-byte keys: 0 is charging on
    case native = "native"   // no SMC family is usable: Apple's own Manual Charge Limit through PowerUI (docs/parts/battery.md)
    case none = "none"

    /// The keys the family writes.
    public var keys: [String] {
        switch self {
        case .window: return ["bfF0", "bfD0", "bfE0"]
        case .chte: return ["CHTE"]
        case .ch0: return ["CH0B", "CH0C"]
        case .native, .none: return []
        }
    }
}

/// Every key `charge` looks at. `CH0I`, `CH0J` and `CHIE` (adapter and discharge) are never in it: the battery must
/// never discharge while the Mac is plugged in.
public let chargeProbeKeys = ["bfF0", "bfD0", "bfE0", "CHTE", "CH0B", "CH0C"]

/// The families whose keys all exist, in the order to try them: bf*, CHTE, CH0B+CH0C.
public func familyOrder(_ present: Set<String>) -> [ChargeFamily] {
    [ChargeFamily.window, .chte, .ch0].filter { $0.keys.allSatisfy(present.contains) }
}

/// The first SMC family to use, or `.none`.
public func chooseFamily(_ present: Set<String>) -> ChargeFamily {
    familyOrder(present).first ?? .none
}

/// The family to use: an SMC family when one is usable, else `.native` when PowerUI supports the manual limit (the SMC
/// keys absent or gated). By capability, never by the macOS version alone.
public func chooseFamily(_ present: Set<String>, nativeSupported: Bool) -> ChargeFamily {
    let smc = chooseFamily(present)
    return smc == .none && nativeSupported ? .native : smc
}

/// The limit to write for a wanted limit `n` (10 to 100) on the native family, or nil when it cannot be met. With the
/// exact path (macOS 27, root) it is `n` itself for 1 to 99. Otherwise it is the smallest of Apple's `steps` at or above
/// `n`. 100 is "no limit": the caller releases, so it is never a target here.
public func nativeTarget(_ n: Int, exact: Bool, steps: [Int]) -> Int? {
    guard (10...99).contains(n) else { return nil }
    if exact { return n }
    return steps.filter { $0 >= n && $0 < 100 }.min()
}

/// The owner's own Manual Charge Limit, saved before BoldOS first writes one, and put back by `release`.
public struct OwnerLimit: Equatable {
    public var enabled: Bool
    public var limit: Int
    public init(enabled: Bool, limit: Int) { self.enabled = enabled; self.limit = limit }
    public func json() -> String { "{\"enabled\":\(enabled ? "true" : "false"),\"limit\":\(limit)}" }
    public init?(json text: String) {
        guard let d = text.data(using: .utf8), let o = try? JSONSerialization.jsonObject(with: d) as? [String: Any],
              let e = o["enabled"] as? Bool, let l = o["limit"] as? Int, (10...100).contains(l) else { return nil }
        self.init(enabled: e, limit: l)
    }
}

/// What `release` does with the owner's saved setting: put the owner's limit back, or switch the limit off (the owner had
/// none, or 100, or a limit this macOS cannot set: a non-step value without the exact path).
public enum RestoreAction: Equatable {
    case limit(Int)
    case disable
    case disableUnrestorable(Int)
}

public func restoreAction(_ saved: OwnerLimit, exact: Bool, steps: [Int]) -> RestoreAction {
    guard saved.enabled, saved.limit < 100 else { return .disable }
    if exact || steps.contains(saved.limit) { return .limit(saved.limit) }
    return .disableUnrestorable(saved.limit)
}

/// The owner's setting as the preferences and the client say it. `featureState` is `MCLFeatureState` (root, macOS 27;
/// nil when unreadable): 1 on, 0 or absent off, 2 is macOS's one-time full charge, when neither is the owner's setting
/// (the client then reports 100). Nil means "do not save now".
public func ownerSetting(featureState: Int?, limitValue: Int?, agent: (enabled: Bool, limit: Int)?) -> OwnerLimit? {
    if let f = featureState {
        switch f {
        case 1: return limitValue.flatMap { (10...100).contains($0) ? OwnerLimit(enabled: true, limit: $0) : nil }
        case 0: return OwnerLimit(enabled: false, limit: 100)
        default: return nil
        }
    }
    guard let a = agent else { return nil }
    return OwnerLimit(enabled: a.enabled, limit: a.enabled ? a.limit : 100)
}

/// Is macOS charging to 100% once over the limit? `MCLFeatureState` 2 says so when root can read it. Else the notify flag
/// says so only while the battery charges (the flag stays set after the charge ends).
public func overrideActive(featureState: Int?, flagSet: Bool, charging: Bool?) -> Bool {
    if let f = featureState { return f == 2 }
    return flagSet && charging == true
}

/// What the PowerUI client says (and `notify` for the full-charge override). Nil `limit` when the read failed.
public struct NativeStatus: Equatable {
    public var supported = false
    public var enabled = false
    public var limit: Int? = nil
    public var steps: [Int] = []
    public var exact = false
    public var override = false   // macOS is charging to 100% once, over the limit (about every few days)
    public var target: Int? = nil       // the last limit BoldOS wrote and still holds (its state folder), else nil
    public var steppedBack: Int? = nil  // the owner changed the limit while BoldOS held it: BoldOS stepped back at this `battery.limit`
    public init() {}
}

/// The bytes of a legacy write, `size` long (the key's own size): charging on is all zero; off sets the first byte.
/// CHTE takes 1 in its first byte; CH0B and CH0C take 2.
public func legacyBytes(_ family: ChargeFamily, on: Bool, size: Int) -> [UInt8] {
    var b = [UInt8](repeating: 0, count: max(size, 1))
    if !on { b[0] = family == .chte ? 1 : 2 }
    return b
}

/// The percentage window the bf* family takes: both 1 to 100, the lower below the upper.
public func validWindow(lower: Int, upper: Int) -> Bool {
    (1...100).contains(lower) && (1...100).contains(upper) && lower < upper
}

/// Apple's own Charge Limit in `pmset -g battlimit` (macOS 26.4+): the lowest active manual row, or nil.
public func parseBattLimit(_ text: String) -> Int? { registeredManualLimits(text).min() }

/// The limits of the active `manualChargeLimit` rows of `pmset -g battlimit` (powerd's registrations): a row is active
/// unless it says `Terminated = 1`. These show whether macOS enforces a manual limit now. A row with another reason
/// (Optimized Charging) is not the owner's limit.
public func registeredManualLimits(_ text: String) -> [Int] {
    var out: [Int] = []
    var reason: String? = nil, soc: Int? = nil, ended = false
    func close() {
        if reason == "manualChargeLimit", let s = soc, !ended { out.append(s) }
        reason = nil; soc = nil; ended = false
    }
    for line in text.split(separator: "\n") {
        let t = line.trimmingCharacters(in: .whitespaces)
        if t.hasPrefix("{") { close() }
        else if t.hasPrefix("}") { close() }
        let kv = t.split(separator: "=", maxSplits: 1).map { $0.trimmingCharacters(in: CharacterSet(charactersIn: " ;")) }
        guard kv.count == 2 else { continue }
        switch kv[0] {
        case "chargeSocLimitReason": reason = kv[1]
        case "chargeSocLimitSoc": soc = Int(kv[1])
        case "Terminated": ended = kv[1] != "0"
        default: break
        }
    }
    close()
    return out
}

/// What `charge status` found.
public struct ChargeStatus: Equatable {
    public var percent: Double? = nil
    public var charging: Bool? = nil
    public var onAC: Bool? = nil
    public var tempC: Double? = nil
    public var present: Set<String> = []
    public var gated: Set<String> = []   // listed by the SMC but not described to us (not privileged): hidden, not absent
    public var nativeLimit: Int? = nil
    public var window: [Int]? = nil   // [lower, upper] while the firmware window (bf*) is active
    public var native = NativeStatus()
    public init() {}
}

/// The one-line JSON of `charge status`. Keys are sorted. `family` is `none` when no charge key exists; `gated` lists
/// the keys this macOS hides (they exist, and a write is refused); `native_limit`
/// is Apple's own limit or null; `temp_c` is null when this Mac shows no battery temperature.
public func renderCharge(_ s: ChargeStatus, at t: Double) -> String {
    func num(_ x: Double?) -> String { x.map { String(format: "%.1f", $0) } ?? "null" }
    func flag(_ x: Bool?) -> String { x.map { $0 ? "true" : "false" } ?? "null" }
    let keys = chargeProbeKeys.filter(s.present.contains).map { "\"\($0)\"" }.joined(separator: ",")
    let gated = chargeProbeKeys.filter(s.gated.contains).map { "\"\($0)\"" }.joined(separator: ",")
    let fam = chooseFamily(s.present, nativeSupported: s.native.supported)
    let nt = s.native
    let native = "{\"enabled\":\(nt.enabled),\"exact\":\(nt.exact),\"limit\":\(nt.limit.map(String.init) ?? "null"),"
        + "\"override\":\(nt.override),\"stepped_back\":\(nt.steppedBack.map(String.init) ?? "null"),"
        + "\"steps\":[\(nt.steps.map(String.init).joined(separator: ","))],\"supported\":\(nt.supported),\"target\":\(nt.target.map(String.init) ?? "null")}"
    return "{\"charging\":\(flag(s.charging)),\"family\":\"\(fam.rawValue)\",\"gated\":[\(gated)],\"keys\":[\(keys)],"
        + "\"native\":\(native),\"native_limit\":\(s.nativeLimit.map(String.init) ?? "null"),\"on_ac\":\(flag(s.onAC)),"
        + "\"percent\":\(num(s.percent)),\"t\":\(String(format: "%.3f", t)),\"temp_c\":\(num(s.tempC)),\"window\":\(s.window.map { "[\($0[0]),\($0[1])]" } ?? "null")}"
}
