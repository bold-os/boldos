// SPDX-License-Identifier: AGPL-3.0-only
// The pure part of bold-power: decode, the sanity rule, the choice of a source, the JSON line. No hardware.

import Foundation

/// The raw numbers one read found. Watts, except the two battery values, which are milliwatts as the registry has them.
public struct Raw: Equatable {
    public var smc: [String: Double] = [:]   // "PSTR", "PDTR", "PD0R", "PPBR": watts
    public var systemPowerInMW: Double? = nil // AppleSmartBattery PowerTelemetryData.SystemPowerIn
    public var systemLoadMW: Double? = nil    // AppleSmartBattery PowerTelemetryData.SystemLoad
    public init() {}
}

public struct Reading: Equatable {
    public let watts: Double
    public let source: String
}

/// A 4-byte little-endian float, the SMC type `flt `. Nil for fewer than 4 bytes.
public func decodeFloat(_ bytes: [UInt8]) -> Double? {
    guard bytes.count >= 4 else { return nil }
    let bits = UInt32(bytes[0]) | UInt32(bytes[1]) << 8 | UInt32(bytes[2]) << 16 | UInt32(bytes[3]) << 24
    return Double(Float(bitPattern: bits))
}

/// A usable wattage: finite, above 0, at most 1000. Zero (a Mac Studio's PSTR), NaN, a negative and a huge value
/// are "no reading".
public func isSane(_ w: Double?) -> Bool {
    guard let w = w, w.isFinite else { return false }
    return w > 0 && w <= 1000
}

/// The choice. A laptop has the battery registry: `SystemPowerIn` (from the adapter) and `SystemLoad` (what the
/// machine uses). Both are whole-machine. On the test MacBook Pro `SystemPowerIn` read 0.56 W at a load of 40 W,
/// so neither is trusted alone: the larger sane one wins (on AC while charging, `SystemPowerIn` is the larger; on
/// battery it is 0 and `SystemLoad` wins). With neither, the SMC keys: PSTR, PDTR, PD0R, the first sane one. A
/// desktop has no battery values, so it goes straight to the keys.
public func choose(_ raw: Raw) -> Reading? {
    var best: Reading? = nil
    for (name, mw) in [("SystemPowerIn", raw.systemPowerInMW), ("SystemLoad", raw.systemLoadMW)] {
        if let mw = mw, isSane(mw / 1000), mw / 1000 > (best?.watts ?? 0) {
            best = Reading(watts: mw / 1000, source: "battery:\(name)")
        }
    }
    if let b = best { return b }
    for k in ["PSTR", "PDTR", "PD0R"] {
        if let w = raw.smc[k], isSane(w) { return Reading(watts: w, source: "smc:\(k)") }
    }
    return nil
}

private func num(_ x: Double) -> String {
    String(format: "%.3f", x)
}

/// The one-line JSON of a read. Keys are sorted; `keys` holds every raw value found (watts), sane or not.
public func render(_ raw: Raw, at t: Double, reason: String? = nil) -> String {
    var keys: [String: Double] = raw.smc
    if let v = raw.systemPowerInMW { keys["SystemPowerIn"] = v / 1000 }
    if let v = raw.systemLoadMW { keys["SystemLoad"] = v / 1000 }
    let ks = keys.keys.sorted().map { k -> String in
        let v = keys[k]!
        return "\"\(k)\":" + (v.isFinite ? num(v) : "null")
    }.joined(separator: ",")
    if let r = choose(raw) {
        return "{\"keys\":{\(ks)},\"scope\":\"system\",\"source\":\"\(r.source)\",\"t\":\(num(t)),\"watts\":\(num(r.watts))}"
    }
    let why = reason ?? "no sane power value (SMC keys PSTR, PDTR and PD0R and the battery registry gave none)"
    return "{\"keys\":{\(ks)},\"reason\":\"\(why.replacingOccurrences(of: "\"", with: "'"))\",\"t\":\(num(t)),\"watts\":null}"
}
