// SPDX-License-Identifier: AGPL-3.0-only
// The one socket `bold-prompt signin` takes its order from. A process of the owner can start bold-prompt (the
// Accessibility grant is bold-prompt's), so the order must prove that it is helperd's: the socket has a fixed path and
// its listener must be root. The order never comes from an argument, and the answer never goes to a file.

import CoreFoundation
import Foundation

/// `crates/bold-proto/src/paths.rs`, `SIGNIN_SOCKET` (a test there reads this file).
public let signinSocket = "/var/run/boldos/apple-signin.sock"

/// The bytes of a `sockaddr_un`: length, family, the path and its NUL. nil when the path does not fit.
func unixAddress(_ path: String) -> Data? {
    let p = Array(path.utf8)
    guard !p.isEmpty, p.count < 104, !p.contains(0) else { return nil }
    return Data([UInt8(p.count + 3), UInt8(AF_UNIX)] + p + [0])
}

/// Connect to `path`; nil unless the listener runs as `uid`.
public func connectTo(_ path: String, listenerUid: uid_t) -> FileHandle? {
    guard let addr = unixAddress(path), let sock = CFSocketCreate(nil, PF_UNIX, SOCK_STREAM, 0, 0, nil, nil) else { return nil }
    // CFSocket must not close the descriptor when it goes: the FileHandle owns it.
    CFSocketSetSocketFlags(sock, 0)
    let fd = CFSocketGetNative(sock)
    let handle = FileHandle(fileDescriptor: fd, closeOnDealloc: true)
    guard CFSocketConnectToAddress(sock, addr as CFData, 5) == .success else { return nil }
    var peer: uid_t = uid_t.max
    var group: gid_t = 0
    // sound: both are & of a local of the exact type the call writes.
    guard unsafe getpeereid(fd, &peer, &group) == 0, peer == listenerUid else { return nil } // sound: above
    return handle
}
