//! What the two exclusion lists share (`spotlight.rs`, `tm.rs`). An exclusion BoldOS made always has a receipt, so
//! `include` and uninstall can find it: the receipt is written first, and dropped when the list did not take the
//! change. Each list makes its change and reads it back itself.

use crate::store;
use bold_proto::json::{self, obj, s};
use bold_proto::time::{fmt_ts, now_ms};
use bold_proto::ExitCode;
use std::path::Path;

/// Why an exclusion was not made or removed: the exit code and the sentence for the caller.
pub(crate) type Failed = (ExitCode, String);

/// A change that did not come out as asked.
pub(crate) struct Unmade {
    pub failed: Failed,
    /// The list could not be read back, so the path may be in it, whatever the program said.
    pub unread: bool,
}

/// Add `path` under the receipt id `id`: the receipt first, then `change`.
pub(crate) fn add<T>(
    receipt: &Path,
    kind: &str,
    id: &str,
    path: &str,
    txn: &str,
    change: impl FnOnce() -> Result<T, Unmade>,
) -> Result<T, Failed> {
    let r = obj(vec![
        ("v", json::n(1)),
        ("kind", s(kind)),
        ("id", s(id)),
        ("path", s(path)),
        ("txn", s(txn)),
        ("ts", s(&fmt_ts(now_ms()))),
        ("by", s("bold-helperd")),
    ]);
    receipt
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| store::write_json(receipt, &r, 0o644))
        .map_err(|e| {
            let why = format!("cannot write the receipt, so nothing changed: {e}");
            (ExitCode::Internal, why)
        })?;
    change().map_err(|u| {
        if !u.unread {
            let _ = std::fs::remove_file(receipt);
        }
        u.failed
    })
}

/// The path BoldOS added under this receipt.
pub(crate) fn path_of(receipt: &Path) -> Option<String> {
    store::read_json(receipt).and_then(|r| r.str_of("path"))
}
