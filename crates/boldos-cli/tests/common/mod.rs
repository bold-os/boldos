//! The one way a test starts `boldos`.

use std::process::Command;

/// The built binary, with a helper socket that does not exist: a test never reaches the helper of a BoldOS installed
/// on this Mac. A test with its own helperd sets `BOLD_SOCKET` again.
pub fn boldos_bin() -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_boldos"));
    c.env("BOLD_SOCKET", "/nonexistent/boldos-cli-test.sock");
    c
}
