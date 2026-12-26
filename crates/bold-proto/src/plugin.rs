//! Plugins (`docs/parts/plugins.md`): the shared names and rules. A plugin is a third-party app that runs as the
//! owner. `boldos plugin <id> [args…]` runs one; helperd only records receipts and trusted sources, and never reads
//! a plugin's manifest (the CLI does, as the owner).
//!
//! Here: the reserved words and the environment a plugin gets. Its id, source and version rules are in `ident`.

use crate::verb::VERBS;

/// The plugin contract's major version (`bold_api` in `bold-plugin.json`). A higher one is refused at install.
pub const API: i64 = 1;
/// The manifest's file name at the root of a plugin's tree.
pub const MANIFEST: &str = "bold-plugin.json";

/// The words after `boldos plugin` that manage plugins. A plugin id may not be one of them.
pub const SUBWORDS: [&str; 8] = [
    "install", "link", "update", "remove", "trust", "untrust", "verify", "info",
];

/// The first words of the commands the CLI runs itself, outside the verb table. `run` in `boldos-cli` handles each
/// (a test there checks it). A plugin id may not be one of them.
pub const CLI_LOCAL: [&str; 13] = [
    "keep",
    "schema",
    "setup",
    "mcp",
    "uninstall",
    "secret",
    "room",
    "skill",
    "slot",
    "vm",
    "package",
    "sim",
    "plugin",
];

/// Ids that would read as BoldOS's own: these words, and any id that starts with a prefix below.
pub const RESERVED_WORDS: [&str; 4] = ["official", "core", "system", "help"];
pub const RESERVED_PREFIXES: [&str; 2] = ["bold", "co-bold"];

/// The environment a plugin gets (`docs/parts/plugins.md`, "The contract"). Every name follows `env.rs`.
pub const ENV_API: &str = "BOLD_API";
pub const ENV_BIN: &str = "BOLD_BIN";
pub const ENV_ID: &str = "BOLD_PLUGIN_ID";
pub const ENV_VERSION: &str = "BOLD_PLUGIN_VERSION";
pub const ENV_ROOT: &str = "BOLD_PLUGIN_ROOT";
pub const ENV_DATA: &str = "BOLD_PLUGIN_DATA";
pub const ENV_CALLER: &str = "BOLD_CALLER";
pub const ENV_JSON: &str = "BOLD_JSON";

/// Why `id` may not name a plugin, from the fixed lists: a management word, the first word of a verb or of a
/// CLI-local command, or a word that reads as BoldOS's own. helperd also refuses a catalogue app, a module and a
/// need (`bold-helperd` `plugins::reserved`), which live on the box.
pub fn reserved(id: &str) -> Option<String> {
    if SUBWORDS.contains(&id) {
        return Some(format!("'{id}' is a word of boldos plugin"));
    }
    if CLI_LOCAL.contains(&id) || VERBS.iter().any(|v| v.name.split('.').next() == Some(id)) {
        return Some(format!("'{id}' is a boldos command"));
    }
    if RESERVED_WORDS.contains(&id) || RESERVED_PREFIXES.iter().any(|p| id.starts_with(p)) {
        return Some(format!("'{id}' reads as part of BoldOS"));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The reserved list follows the verb table: a new verb's first word is reserved without a second edit.
    #[test]
    fn reserved_ids_follow_the_verb_table_and_the_fixed_lists() {
        for v in VERBS {
            let first = v.name.split('.').next().unwrap();
            assert!(reserved(first).is_some(), "{first}");
        }
        for w in SUBWORDS.iter().chain(&CLI_LOCAL).chain(&RESERVED_WORDS) {
            assert!(reserved(w).is_some(), "{w}");
        }
        for w in ["boldos-x", "bold", "co-boldos"] {
            assert!(reserved(w).is_some(), "{w}");
        }
        // Negative control: an ordinary id passes.
        assert_eq!(reserved("kopia-watch"), None);
        for name in [
            ENV_API,
            ENV_BIN,
            ENV_ID,
            ENV_VERSION,
            ENV_ROOT,
            ENV_DATA,
            ENV_CALLER,
            ENV_JSON,
        ] {
            assert!(
                name.starts_with("BOLD_") && !name.starts_with("BOLD_TEST_"),
                "{name}"
            );
        }
    }
}
