//! `bold-guestlink`: the guest side of the host link (`docs/parts/guestlink.md`).
//!
//! A root LaunchDaemon in a guest VM. The host sends one `HostHint` line over vsock port 7484; the daemon checks it,
//! writes the hint file the guest lifeboat reads (`docs/parts/lifeboat.md`, "Guest mode and the host hint"), and
//! answers one `GuestReport` line built from the lifeboat's own `status.json` and `lifeboat.jsonl`. It is not the
//! lifeboat: it kills nothing. The one thing it does for the host is `request: shutdown`, which runs
//! `/sbin/shutdown -h +0` (a VZ `requestStop()` is ignored by the guest).
//!
//! - `report`: the report from the lifeboat's files and a process sample. Pure but for the file reads.
//! - `sample`: the process sample (names, CPU, footprint) for `top`.
//! - `serve`: one exchange: check the hint, write the file, build the answer, decide on the shutdown.
//! - `link`: the sockets (vsock through `nix`'s safe API, or a Unix socket for tests) and the 2 s deadlines.
//!
//! No `unsafe`. Only a peer with the host's CID (2) is served over vsock.

pub mod link;
pub mod report;
pub mod sample;
pub mod serve;
