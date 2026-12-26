// SPDX-License-Identifier: AGPL-3.0-only
// AppleSMC through IOKit: selector 2 of the AppleSMC user client, with the 80-byte SMCKeyData struct. Key info is
// data8 9, read is 5, write is 6. A main port of 0 stands for kIOMainPortDefault, which is macOS 12+.
// Offsets: key 0, keyInfo.dataSize 28, keyInfo.dataType 32, result 40, data8 42, bytes 48.

import Foundation
import IOKit
import PowerReading

let smcStructSize = 80
func fourCC(_ s: String) -> UInt32 { s.utf8.reduce(0) { $0 << 8 | UInt32($1) } }

/// One call. `kr` is IOKit's answer (kIOReturnNotPrivileged for a gated key); `out` is the struct when the call and the
/// SMC's own result byte were both 0.
struct SMCAnswer {
    var kr: kern_return_t
    var out: [UInt8]?
}

func smcRaw(_ conn: io_connect_t, key: String, data8: UInt8, size: UInt32, type: UInt32 = 0, bytes: [UInt8] = []) -> SMCAnswer {
    var input = [UInt8](repeating: 0, count: smcStructSize)
    var output = [UInt8](repeating: 0, count: smcStructSize)
    input.withUnsafeMutableBytes {  // sound: 80 bytes, every offset below is inside them
        $0.storeBytes(of: fourCC(key), toByteOffset: 0, as: UInt32.self)
        $0.storeBytes(of: size, toByteOffset: 28, as: UInt32.self)
        $0.storeBytes(of: type, toByteOffset: 32, as: UInt32.self)
        $0.storeBytes(of: data8, toByteOffset: 42, as: UInt8.self)
    }
    for (i, b) in bytes.prefix(32).enumerated() { input[48 + i] = b }
    var outSize = smcStructSize
    let r = IOConnectCallStructMethod(conn, 2, input, smcStructSize, &output, &outSize)
    return SMCAnswer(kr: r, out: (r == kIOReturnSuccess && output[40] == 0) ? output : nil)
}

func smcCall(_ conn: io_connect_t, key: String, data8: UInt8, size: UInt32) -> [UInt8]? {
    smcRaw(conn, key: key, data8: data8, size: size).out
}

/// A key's size and type, or nil when the key does not exist.
func smcInfo(_ conn: io_connect_t, _ key: String) -> (size: UInt32, type: UInt32)? {
    guard let info = smcCall(conn, key: key, data8: 9, size: 0) else { return nil }
    let size = info.withUnsafeBytes { $0.load(fromByteOffset: 28, as: UInt32.self) }  // sound: `info` is the 80-byte answer
    let type = info.withUnsafeBytes { $0.load(fromByteOffset: 32, as: UInt32.self) }  // sound: `info` is the 80-byte answer
    return (size, type)
}

func smcBytes(_ conn: io_connect_t, _ key: String) -> [UInt8]? {
    guard let i = smcInfo(conn, key), i.size > 0, i.size <= 32,
          let data = smcCall(conn, key: key, data8: 5, size: i.size) else { return nil }
    return Array(data[48..<(48 + Int(i.size))])
}

func readSMCFloat(_ conn: io_connect_t, _ key: String) -> Double? {
    guard let i = smcInfo(conn, key), i.type == fourCC("flt "), i.size == 4,
          let data = smcCall(conn, key: key, data8: 5, size: i.size) else { return nil }
    return decodeFloat(Array(data[48..<52]))
}

/// IOKit's kIOReturnNotPrivileged (a macro Swift does not import).
let smcNotPrivileged = kern_return_t(bitPattern: 0xe000_02c1)

/// A key the SMC lists but will not describe to this process: key info answers kIOReturnNotPrivileged, even to root
/// (the bf* keys on macOS 27 beta 4 and later). Not the same as absent: a write would be refused, not missing.
func smcGated(_ conn: io_connect_t, _ key: String) -> Bool {
    smcRaw(conn, key: key, data8: 9, size: 0).kr == smcNotPrivileged
}

enum SMCWrite { case ok, refused, absent }

/// Write the bytes (as long as the key's own size, padded with zeros) and read them back.
func smcWrite(_ conn: io_connect_t, _ key: String, _ value: [UInt8]) -> SMCWrite {
    guard let i = smcInfo(conn, key), i.size > 0, i.size <= 32 else { return .absent }
    var b = value
    while b.count < Int(i.size) { b.append(0) }
    let a = smcRaw(conn, key: key, data8: 6, size: i.size, type: i.type, bytes: Array(b.prefix(Int(i.size))))
    guard a.out != nil else { return .refused }
    return smcBytes(conn, key) == Array(b.prefix(Int(i.size))) ? .ok : .refused
}

func withSMC<T>(_ body: (io_connect_t) -> T) -> T? {
    let smc = IOServiceGetMatchingService(0, IOServiceMatching("AppleSMC"))
    guard smc != 0 else { return nil }
    defer { IOObjectRelease(smc) }
    var conn: io_connect_t = 0
    guard IOServiceOpen(smc, mach_task_self_, 0, &conn) == KERN_SUCCESS else { return nil }
    defer { IOServiceClose(conn) }
    return body(conn)
}
