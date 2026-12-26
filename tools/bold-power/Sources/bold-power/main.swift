// SPDX-License-Identifier: AGPL-3.0-only
// bold-power read: one JSON line, the watts this Mac draws now (docs/parts/energy.md). Read only; it needs no root.
//
//   {"keys":{...},"scope":"system","source":"smc:PSTR","t":1766000000.000,"watts":12.4}
//   {"keys":{},"reason":"...","t":...,"watts":null}
//
// Sources: AppleSMC (IOServiceOpen, selector 2: get-key-info data8=9, then read-bytes data8=5; type `flt `) and, on a
// laptop, AppleSmartBattery PowerTelemetryData. A main port of 0 stands for kIOMainPortDefault, which is macOS 12+.
// Exit 0 with a reading or with `watts:null`; 64 for a wrong command. `bold-power charge ...` is in Charge.swift.

import Foundation
import IOKit
import PowerReading

func readBattery() -> (Double?, Double?) {
    let svc = IOServiceGetMatchingService(0, IOServiceMatching("AppleSmartBattery"))
    guard svc != 0 else { return (nil, nil) }
    defer { IOObjectRelease(svc) }
    var props: Unmanaged<CFMutableDictionary>?
    guard IORegistryEntryCreateCFProperties(svc, &props, kCFAllocatorDefault, 0) == KERN_SUCCESS,
          let dict = props?.takeRetainedValue() as? [String: Any],
          let tel = dict["PowerTelemetryData"] as? [String: Any] else { return (nil, nil) }
    func n(_ k: String) -> Double? { (tel[k] as? NSNumber)?.doubleValue }
    return (n("SystemPowerIn"), n("SystemLoad"))
}

let args = Array(CommandLine.arguments.dropFirst())
if args.first == "charge" { exit(chargeMain(Array(args.dropFirst()))) }
guard args.count == 1, args.first == "read" else {
    FileHandle.standardError.write(Data("usage: bold-power read | charge status|set|set-window|set-limit|release|forget\n".utf8))
    exit(64)
}

var raw = Raw()
var reason: String? = nil
let (pin, load) = readBattery()
raw.systemPowerInMW = pin
raw.systemLoadMW = load
let smc = IOServiceGetMatchingService(0, IOServiceMatching("AppleSMC"))
var conn: io_connect_t = 0
if smc != 0, IOServiceOpen(smc, mach_task_self_, 0, &conn) == KERN_SUCCESS {
    for k in ["PSTR", "PDTR", "PD0R", "PPBR"] {
        if let w = readSMCFloat(conn, k) { raw.smc[k] = w }
    }
    IOServiceClose(conn)
} else {
    reason = "the AppleSMC service could not be opened"
}
if smc != 0 { IOObjectRelease(smc) }
print(render(raw, at: Date().timeIntervalSince1970, reason: reason))
