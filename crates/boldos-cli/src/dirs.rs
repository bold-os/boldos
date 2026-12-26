//! Where a module of the CLI keeps its files.

use bold_proto::paths;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// `~/Library/Application Support/BoldOS`. None when HOME is not set.
pub fn under_home() -> Option<PathBuf> {
    pick_home(std::env::var_os("HOME"))
}

/// The folder of the module `name`: the one that `env` names (set and not empty), else `<appliance>/<name>` when that
/// folder exists, else `<name>` under [`under_home`]. None when it comes to HOME and HOME is not set.
pub fn module(env: &str, appliance: Option<&str>, name: &str) -> Option<PathBuf> {
    pick(
        std::env::var_os(env),
        appliance,
        std::env::var_os("HOME"),
        name,
    )
}

fn pick_home(home: Option<OsString>) -> Option<PathBuf> {
    home.filter(|h| !h.is_empty())
        .map(|h| PathBuf::from(h).join(paths::STATE_UNDER_HOME))
}

fn pick(
    set: Option<OsString>,
    appliance: Option<&str>,
    home: Option<OsString>,
    name: &str,
) -> Option<PathBuf> {
    if let Some(d) = set.filter(|d| !d.is_empty()) {
        return Some(PathBuf::from(d));
    }
    appliance
        .map(|a| Path::new(a).join(name))
        .filter(|d| d.is_dir())
        .or_else(|| pick_home(home).map(|h| h.join(name)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_module_folder_is_the_variable_then_the_appliance_then_the_home() {
        let os = |s: &str| Some(OsString::from(s));
        let home = Some(
            PathBuf::from("/h")
                .join(paths::STATE_UNDER_HOME)
                .join("src"),
        );
        let here = env!("CARGO_MANIFEST_DIR");
        let of = |set, appliance, h| pick(set, appliance, h, "src");
        assert_eq!(of(os("/set"), Some(here), os("/h")), Some("/set".into()));
        assert_eq!(
            of(os(""), Some(here), os("/h")),
            Some(Path::new(here).join("src"))
        );
        assert_eq!(of(None, Some("/no/such/folder"), os("/h")), home);
        assert_eq!(of(None, None, os("/h")), home);
        assert_eq!(of(None, None, os("")), None);
        assert_eq!(of(None, None, None), None);
    }
}
