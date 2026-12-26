//! Environment variable names: one rule.
//!
//! - Every name starts with `BOLD_`.
//! - A test hook starts with `BOLD_TEST_`: a name that product code reads only so a test can replace a real input (a
//!   file, a reading, a clock, a command, a directory, a fake helper). Tuning knobs (`BOLD_GUARD_MS`,
//!   `BOLD_BALLAST_MB`, ...) and harness switches (`BOLD_GOLDEN_WRITE`, `BOLD_FUZZ_*`) are not test hooks.

/// The pid root says the supervisor has (privilege finding P5, 2026-12-14). helperd reads it from
/// `launchctl print system/co.boldos.supd` and sets it for `bold-sup`; a person, a test or the owner profile leaves it
/// unset.
pub const SUP_PEER_PID: &str = "BOLD_SUP_PEER_PID";

/// A delegate's token (`docs/parts/helperd.md`, "Delegates"). The owner puts it in one agent's environment with
/// `BOLD_DELEGATE_TOKEN=bold://delegate-<name> boldos secret run --as agent:<name> -- <agent>`. The CLI and the MCP
/// server read it and send it only on a verb a delegate may call (`verb::Surfaces::delegate`); they never print it.
pub const DELEGATE_TOKEN: &str = "BOLD_DELEGATE_TOKEN";

/// The plugin receipts, a JSON array, that helperd gives `boldos plugin verify` when it runs it as the owner. The child
/// runs with no supplementary groups, so it cannot open the helper socket (`root:_boldctl 0660`) to ask for them. The
/// receipts are 0644 facts; the CLI still checks each plugin's tree against its receipt.
pub const PLUGIN_RECEIPTS: &str = "BOLD_PLUGIN_RECEIPTS";

/// The delegate token from the environment, or None when it is unset or empty.
pub fn delegate_token() -> Option<crate::Secret> {
    std::env::var(DELEGATE_TOKEN)
        .ok()
        .filter(|t| !t.is_empty())
        .map(crate::Secret::new)
}
