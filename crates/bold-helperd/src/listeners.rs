//! The TCP listeners of this Mac: for the exposure audit (`expose.rs`) and `ports` (`ports.rs`).

use crate::Config;
pub use bold_host::Listener;

pub fn is_loopback(host: &str) -> bool {
    host.starts_with("127.") || host == "[::1]" || host == "localhost"
}

/// Every TCP listener on this Mac. None: no `lsof` is configured (a test rig). Err: why the table could not be read whole.
pub(crate) fn listeners(cfg: &Config) -> Option<Result<Vec<Listener>, String>> {
    if cfg.lsof.as_os_str().is_empty() {
        return None;
    }
    Some(bold_host::files::listeners(&cfg.lsof))
}
