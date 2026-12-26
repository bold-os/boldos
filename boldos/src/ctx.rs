//! Where everything lives, and the flags every subcommand shares.
//!
//! Root: the directory holding `boldos.toml` (found upward from the binary, then from the cwd), or
//! `--root` / `BOLD_ROOT`. Relative `run` paths in a registry row resolve against it.
//! Namespace: `--namespace` / `BOLD_NAMESPACE`, default `DEFAULT_NAMESPACE`. A launchd label is
//! `{namespace}.{id}`; the daemon's own label is `{namespace}.supd` (the pkg's `co.boldos.supd`).
//! State root: `--state` > `BOLD_SUP_STATE` > `$HOME/Library/Application Support/BoldOS`. (`BOLD_STATE` is helperd's
//! state root, which it gives module scripts.)
//!
//!   <state>/sup/                 (bold tree; the mes tree uses <state>/mes-sup/)
//!     sock                       control socket, 0600
//!     registry.json              the registry document (format 1): the input, see docs/parts/supervisor.md
//!     state.json                 {stopped, lastRuns}
//!     status.json                the status verb's document, refreshed every tick
//!     scan/<id>/                 one s6 service dir per sup row (+ <id>/log/ for its s6-log)
//!     svc/<id>.{pid,bo,intent,last-used}   per-service state written by `bold run`/`bold finish`
//!   <state>/logs/<id>/current    s6-log output (one archived generation, capped at log.capMb)
//!   <state>/box-resources/       tests only: faked readings (the swap, the lifeboat's folder)

use std::path::{Path, PathBuf};

/// The launchd namespace default (`bold_proto::paths::NAMESPACE`).
pub const DEFAULT_NAMESPACE: &str = bold_proto::paths::NAMESPACE;

/// The file that marks a `BoldOS` root.
pub const ROOT_MARKER: &str = "boldos.toml";

#[derive(Clone, Debug)]
pub struct Ctx {
    pub namespace: String,
    pub tree: String,
    pub state: PathBuf,
    pub root: PathBuf,
    pub s6bin: PathBuf,
    pub exe: PathBuf,
    pub registry_json: Option<PathBuf>,
    /// `--svc-uid <uid>`: the uid every row of this tree runs as, when that uid must not change state (the
    /// appliance's `_boldsvc`, docs/parts/profiles.md). Only `daemon` reads it (`verdict::Control::detect`).
    pub svc_uid: Option<u32>,
}

fn find_root(start: &Path) -> Option<PathBuf> {
    let mut p = start.to_path_buf();
    loop {
        if p.join(ROOT_MARKER).exists() {
            return Some(p);
        }
        if !p.pop() {
            return None;
        }
    }
}

impl Ctx {
    /// Build from argv flags; returns the ctx and the remaining positional args.
    pub fn from_args(args: &[String]) -> Result<(Ctx, Vec<String>), String> {
        let mut flags: Vec<(String, String)> = Vec::new();
        let mut pos = Vec::new();
        let valued = ["--tree", "--state", "--root", "--s6-bin", "--registry-json", "--namespace", "--svc-uid"];
        let mut i = 0;
        while i < args.len() {
            let a = &args[i];
            if valued.contains(&a.as_str()) {
                let v = args.get(i + 1).ok_or(format!("{a} needs a value"))?;
                flags.push((a.clone(), v.clone()));
                i += 2;
            } else if a.starts_with("--") && a.len() > 2 && a != "--help" {
                return Err(format!("unknown flag {a}"));
            } else {
                pos.push(a.clone());
                i += 1;
            }
        }
        let get = |k: &str| flags.iter().rev().find(|(f, _)| f == k).map(|(_, v)| v.clone());
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let root = match get("--root").or_else(|| std::env::var("BOLD_ROOT").ok()) {
            Some(r) => PathBuf::from(r),
            None => find_root(exe.parent().unwrap_or(Path::new("/")))
                .or_else(|| std::env::current_dir().ok().and_then(|c| find_root(&c)))
                .ok_or("cannot find the BoldOS root (a directory with boldos.toml); pass --root or set BOLD_ROOT")?,
        };
        let tree = get("--tree").unwrap_or_else(|| "bold".into());
        if !valid_tree(&tree) {
            return Err(format!("--tree {tree:?}: a tree name is a lower-case letter, then up to 15 of a-z, 0-9 or -"));
        }
        let state = get("--state")
            .or_else(|| std::env::var("BOLD_SUP_STATE").ok().filter(|v| !v.is_empty()))
            .map_or_else(|| default_state(&home()), PathBuf::from);
        let namespace = get("--namespace")
            .or_else(|| std::env::var("BOLD_NAMESPACE").ok().filter(|v| !v.is_empty()))
            .unwrap_or_else(|| DEFAULT_NAMESPACE.into());
        let svc_uid = match get("--svc-uid") {
            Some(v) => Some(v.parse::<u32>().map_err(|_| format!("--svc-uid {v:?}: a uid is a decimal number"))?),
            None => None,
        };
        let s6bin = get("--s6-bin").or_else(|| std::env::var("BOLD_S6_BIN").ok())
            .map_or_else(|| root.join("vendor/s6/out/bin"), PathBuf::from);
        Ok((
            Ctx { namespace, tree, state, root, s6bin, exe, registry_json: get("--registry-json").map(PathBuf::from), svc_uid },
            pos,
        ))
    }

    pub fn sup(&self) -> PathBuf {
        if self.tree == "bold" { self.state.join("sup") } else { self.state.join(format!("{}-sup", self.tree)) }
    }
    pub fn scan(&self) -> PathBuf {
        self.sup().join("scan")
    }
    pub fn svc_dir(&self, id: &str) -> PathBuf {
        self.scan().join(id)
    }
    pub fn files(&self) -> PathBuf {
        self.sup().join("svc")
    }
    pub fn file(&self, id: &str, ext: &str) -> PathBuf {
        self.files().join(format!("{id}.{ext}"))
    }
    pub fn logs(&self) -> PathBuf {
        self.state.join("logs")
    }
    pub fn sock(&self) -> PathBuf {
        self.sup().join("sock")
    }
    pub fn registry_path(&self) -> PathBuf {
        self.sup().join("registry.json")
    }
    pub fn bin(&self, name: &str) -> PathBuf {
        self.s6bin.join(name)
    }

    /// The same flags as an argv vector (for exec chains).
    pub fn script_flags_vec(&self) -> Vec<String> {
        let p = |x: &Path| x.to_string_lossy().to_string();
        vec!["--namespace".into(), self.namespace.clone(), "--tree".into(), self.tree.clone(), "--state".into(), p(&self.state), "--root".into(), p(&self.root), "--s6-bin".into(), p(&self.s6bin)]
    }

    /// The flags a generated run/finish script passes back to this binary (absolute, quoted).
    pub fn script_flags(&self) -> String {
        format!("--namespace {} --tree {} --state {} --root {} --s6-bin {}", q(Path::new(&self.namespace)), self.tree, q(&self.state), q(&self.root), q(&self.s6bin))
    }
}

/// Single-quote for /bin/sh.
pub fn q(p: &Path) -> String {
    format!("'{}'", p.to_string_lossy().replace('\'', "'\\''"))
}

/// Write a file atomically (tmp + rename, `bold_proto::fsx`), mode 0600, not synced (the supervisor writes its
/// state often). The temp name is `<stem>.tmp<pid>` (boldos/tests/integration.sh blocks it to fail a write).
pub fn write_atomic(p: &Path, data: &[u8]) -> std::io::Result<()> {
    replace(p, data, false)
}

/// `write_atomic`, on the disk before it takes the old file's place.
pub fn write_synced(p: &Path, data: &[u8]) -> std::io::Result<()> {
    replace(p, data, true)
}

fn replace(p: &Path, data: &[u8], sync: bool) -> std::io::Result<()> {
    let tmp = p.with_extension(format!("tmp{}", std::process::id()));
    bold_proto::fsx::replace_via(&tmp, p, data, 0o600, sync, |_| Ok(()))
}

/// Write only when the content differs (keeps mtimes quiet); sets the mode.
pub fn write_if_changed(p: &Path, data: &str, mode: u32) -> std::io::Result<bool> {
    use std::os::unix::fs::PermissionsExt;
    if std::fs::read_to_string(p).ok().as_deref() == Some(data) {
        return Ok(false);
    }
    write_atomic(p, data.as_bytes())?;
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode))?;
    Ok(true)
}

/// The state root of a user install.
pub fn default_state(home: &Path) -> PathBuf {
    home.join("Library/Application Support/BoldOS")
}

pub fn home() -> PathBuf {
    std::env::var("HOME").map_or_else(|_| PathBuf::from("/"), PathBuf::from)
}

/// `~/x` → $HOME/x; `/x` stays; `a/b` → <root>/a/b; a bare `sleep` stays (PATH lookup).
pub fn resolve_arg0(p: &str, root: &Path, home: &Path) -> String {
    if let Some(rest) = p.strip_prefix("~/") {
        return home.join(rest).to_string_lossy().into();
    }
    if p.starts_with('/') || !p.contains('/') {
        return p.into();
    }
    root.join(p).to_string_lossy().into()
}
pub fn tilde(v: &str, home: &Path) -> String {
    match v.strip_prefix("~/") {
        Some(rest) => home.join(rest).to_string_lossy().into(),
        None => v.into(),
    }
}

/// A tree name: a lower-case letter, then up to 15 of `a-z`, `0-9` or `-`. It names a state directory
/// (`<state>/<tree>-sup`) and the rows' `tree` field, so a profile can add a tree without a code change.
pub fn valid_tree(t: &str) -> bool {
    let b = t.as_bytes();
    !b.is_empty()
        && b.len() <= 16
        && b[0].is_ascii_lowercase()
        && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tree_is_a_short_safe_name_not_a_fixed_list() {
        for ok in ["bold", "mes", "box2", "work-a", "a"] {
            assert!(valid_tree(ok), "{ok}");
        }
        for bad in ["", "Bold", "2x", "-a", "a/b", "..", "a.b", "a_b", "abcdefghijklmnopq"] {
            assert!(!valid_tree(bad), "{bad:?}");
        }
    }

    #[test]
    fn an_unknown_double_dash_flag_is_a_usage_error() {
        let a = |v: &[&str]| v.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
        let e = Ctx::from_args(&a(&["--node", "node", "run", "x"])).unwrap_err();
        assert!(e.contains("--node"), "{e}");
        let e = Ctx::from_args(&a(&["--tree"])).unwrap_err();
        assert!(e.contains("needs a value"), "{e}");
    }

    #[test]
    fn svc_uid_is_a_number_or_a_usage_error() {
        let a = |v: &[&str]| v.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
        let (c, _) = Ctx::from_args(&a(&["--root", "/r", "--svc-uid", "321", "daemon"])).unwrap();
        assert_eq!(c.svc_uid, Some(321));
        let (c, _) = Ctx::from_args(&a(&["--root", "/r", "daemon"])).unwrap();
        assert_eq!(c.svc_uid, None);
        let e = Ctx::from_args(&a(&["--root", "/r", "--svc-uid", "_boldsvc"])).unwrap_err();
        assert!(e.contains("--svc-uid"), "{e}");
    }

    #[test]
    fn arg0_and_tilde_resolution_match_proto_mjs() {
        let (r, h) = (Path::new("/r"), Path::new("/h"));
        assert_eq!(resolve_arg0("bin/wx", r, h), "/r/bin/wx");
        assert_eq!(resolve_arg0("~/git/mk/index.js", r, h), "/h/git/mk/index.js");
        assert_eq!(resolve_arg0("/opt/homebrew/bin/node", r, h), "/opt/homebrew/bin/node");
        assert_eq!(resolve_arg0("sleep", r, h), "sleep");
        assert_eq!(tilde("~/q", h), "/h/q");
        assert_eq!(tilde("x/~/q", h), "x/~/q");
        assert_eq!(default_state(h), Path::new("/h/Library/Application Support/BoldOS"));
        assert_eq!(q(Path::new("/a b/it's")), "'/a b/it'\\''s'");
    }
}
