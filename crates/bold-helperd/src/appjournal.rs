//! The files of an open app change (install, upgrade, move) or a staged upgrade: where they are, and what an open one
//! refuses. `apprecover.rs` replays them.

use crate::{applookup, store, Config};
use bold_proto::json::{arr, s, Value};
use bold_proto::{Envelope, ExitCode};
use std::fs;
use std::path::PathBuf;

/// The file name ends of the open journals.
pub(crate) const UPGRADE_OPEN: &str = ".upgrade-open.json";
pub(crate) const INSTALL_OPEN: &str = ".install-open.json";

/// The open upgrade, sandbox refresh or move of an app: `<state>/apps/<id>.upgrade-open.json` (root, 0600).
pub fn journal_path(cfg: &Config, id: &str) -> PathBuf {
    cfg.state.join("apps").join(format!("{id}{UPGRADE_OPEN}"))
}

/// The open install of an app: `<state>/apps/<id>.install-open.json` (root, 0600). Its own name, because a release
/// from before it (after a rollback of BoldOS) would replay it over an install that a person made since.
pub fn install_journal_path(cfg: &Config, id: &str) -> PathBuf {
    cfg.state.join("apps").join(format!("{id}{INSTALL_OPEN}"))
}

/// The staged upgrade of an app that waits for a person: `<state>/apps/<id>.upgrade.json` (root, 0644).
pub fn staged_path(cfg: &Config, id: &str) -> PathBuf {
    cfg.state.join("apps").join(format!("{id}.upgrade.json"))
}

pub fn short_sha(sha: &str) -> &str {
    sha.get(..12).unwrap_or(sha)
}

/// What a person's approval of an upgrade names: the version, the exact artifact (the pin's SHA-256) and what it asks
/// beyond the install, read from the staged record of the current pin. Dispatch puts these beside the call's `app` in
/// the approval's canonical args, so the approval binds them (`args_sha256`), and the person sees them in `boldos
/// approval`. None when no staged upgrade of the current pin waits.
#[derive(Clone, Debug, PartialEq)]
pub struct Binding {
    pub to: String,
    pub sha256: String,
    pub asks_more: Vec<String>,
}

impl Binding {
    /// The fields dispatch adds to the approval's args.
    pub fn fields(&self) -> Vec<(&'static str, Value)> {
        vec![
            ("to", s(&self.to)),
            ("sha256", s(&self.sha256)),
            (
                "asks_more",
                arr(self.asks_more.iter().map(|x| s(x)).collect()),
            ),
        ]
    }
}

/// The open journals of `<state>/apps` (`journal_path`, `install_journal_path`).
pub fn open_journals(cfg: &Config) -> Vec<PathBuf> {
    let Ok(rd) = fs::read_dir(cfg.state.join("apps")) else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(UPGRADE_OPEN) || n.ends_with(INSTALL_OPEN))
        })
        .collect();
    out.sort();
    out
}

/// Delete the half-written files that a killed helperd left in `<state>/apps` (`fsx::tmp_beside`: `<stem>.tmp-<pid>-<n>`).
/// A write of this process has its own pid in the name and stays. Called at start, when no other helperd writes there.
pub(crate) fn drop_leftovers(cfg: &Config) {
    let own = std::process::id().to_string();
    let left = |name: &str| {
        let Some((_, tail)) = name.rsplit_once(".tmp-") else {
            return false;
        };
        let digits = |x: &str| !x.is_empty() && x.bytes().all(|b| b.is_ascii_digit());
        tail.split_once('-')
            .is_some_and(|(pid, n)| digits(pid) && digits(n) && pid != own)
    };
    for e in fs::read_dir(cfg.state.join("apps"))
        .into_iter()
        .flatten()
        .flatten()
    {
        // `file_type` does not follow a link.
        if left(&e.file_name().to_string_lossy()) && e.file_type().is_ok_and(|t| t.is_file()) {
            let _ = fs::remove_file(e.path());
        }
    }
}

/// The change an open journal is of, in words: "install", "upgrade", "sandbox refresh", or "move to its own user" (`appmove`).
pub(crate) fn change_of(doc: &Value) -> &'static str {
    match doc.str_of("kind").as_deref() {
        Some("move") => "move to its own user",
        Some("install") => "install",
        Some("refresh") => "sandbox refresh",
        _ => "upgrade",
    }
}

/// Is a move of `id` to its pool user open (`appmove`: it runs, or its rollback is not finished)? Read from the text,
/// so a move's journal that no longer parses still counts (its data may be the pool user's), and a broken journal of an
/// upgrade does not (`app.remove` ends that one).
pub fn open_move(cfg: &Config, id: &str) -> bool {
    match fs::read_to_string(journal_path(cfg, id)) {
        Ok(t) => t.contains("\"kind\":\"move\""),
        Err(_) => false,
    }
}

/// The app with an open move that `row` belongs to (`svc.*` does not start its rows).
pub fn open_move_of_row(cfg: &Config, row: &str) -> Option<String> {
    open_journals(cfg).iter().find_map(|p| {
        let d = store::read_json(p)?;
        let id = d.str_of("app").filter(|id| open_move(cfg, id))?;
        let rows = d.field("rows")?.as_arr()?;
        rows.iter().any(|r| r.as_str() == Some(row)).then_some(id)
    })
}

/// The answer of a verb that must not run while an upgrade of `id` is open (its rollback did not finish): what is
/// left puts the app's files and rows back, over anything done meanwhile.
pub fn refuse_open(cfg: &Config, verb: &str, id: &str) -> Option<(ExitCode, Envelope)> {
    let path = [journal_path(cfg, id), install_journal_path(cfg, id)]
        .into_iter()
        .find(|p| p.exists())?;
    let doc = store::read_json(&path);
    let what = doc.as_ref().map_or("upgrade", change_of);
    let end = match what {
        _ if open_move(cfg, id) => String::new(),
        // Nothing is installed that a remove could end.
        "install" => format!("; boldos app install {id} begins again"),
        _ => format!("; boldos app remove --app {id} ends it"),
    };
    let why = doc
        .and_then(|d| d.str_of("waits"))
        .map(|w| format!(" ({w})"))
        .unwrap_or_default();
    Some(applookup::fail(
        verb,
        ExitCode::StateConflict,
        &format!(
            "the {what} of {id} is still open, its rollback is not finished{why}: helperd tries it again while it runs{end}"
        ),
        Some("boldos verify apps"),
    ))
}

/// `app.remove`, once the app's rows are stopped: its open journal goes.
pub fn drop_journal(cfg: &Config, id: &str) -> std::io::Result<()> {
    for p in [journal_path(cfg, id), install_journal_path(cfg, id)] {
        match fs::remove_file(p) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    Ok(())
}

/// A test's simulated crash or panic at a named point (`<state>/apps/<id>.test-die-at` holds `<point>` or
/// `<point> panic`), in test mode only. A crash is a panic with `TEST_CRASH` as its payload: `upgrade` passes it on
/// untouched, as if the process had died; a plain panic is caught there and its journal replayed.
pub(crate) fn test_die(cfg: &Config, id: &str, point: &str) {
    if !cfg.test_mode {
        return;
    }
    let Ok(t) = fs::read_to_string(cfg.state.join("apps").join(format!("{id}.test-die-at"))) else {
        return;
    };
    let mut w = t.split_whitespace();
    if w.next() != Some(point) {
        return;
    }
    if w.next() == Some("panic") {
        panic!("test: a panic at {point}");
    }
    std::panic::panic_any(TEST_CRASH);
}

/// The payload of a test's simulated crash (`test_die`).
pub const TEST_CRASH: &str = "boldos-test-crash";

#[cfg(test)]
mod tests {
    use super::*;

    /// A VM killed during an upgrade kept `ollama.upgrade-open.tmp-<pid>-<n>` for ever (2026-12-24).
    #[test]
    fn a_start_deletes_the_half_written_files_of_a_killed_helperd_and_nothing_else() {
        let root = std::env::temp_dir().join(format!("bhleft{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let cfg = Config::under(&root, std::path::Path::new("/nonexistent"));
        let apps = cfg.state.join("apps");
        fs::create_dir_all(apps.join("dir.tmp-1-0")).unwrap();
        // The names that the writer itself makes: one of a dead process, one of this one.
        let mine = bold_proto::fsx::tmp_beside(&journal_path(&cfg, "ollama"));
        let mine = mine.file_name().unwrap().to_str().unwrap().to_string();
        let dead = mine.replace(&format!("tmp-{}-", std::process::id()), "tmp-1-");
        assert_ne!(mine, dead);
        let keep = [
            mine.as_str(),
            "ollama.upgrade-open.json",
            "ollama.bad-versions",
            "x.tmp-1",
            "x.tmp-1-a",
        ];
        for f in keep.iter().chain([&dead.as_str()]) {
            fs::write(apps.join(f), "x").unwrap();
        }
        drop_leftovers(&cfg);
        assert!(!apps.join(&dead).exists(), "{dead}");
        for f in keep.iter().chain([&"dir.tmp-1-0"]) {
            assert!(apps.join(f).exists(), "{f}");
        }
        let _ = fs::remove_dir_all(&root);
    }
}
