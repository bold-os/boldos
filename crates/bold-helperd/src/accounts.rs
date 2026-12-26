//! BoldOS's hidden accounts against the local directory (`docs/parts/pkg.md`, "The account ids").
//!
//! The pkg writes a receipt for each account it makes (`receipts/user-<name>.json`, `receipts/group-<name>.json`) and
//! records the id it gave (`uid`, `gid`), the account's `GeneratedUID` (`guid`), and how the id was known
//! (`id_baseline`: `created`, the id the account was made with, or `found`, the id an upgrade found and recorded);
//! helperd does the same for the app user pool (`pool.rs`). Apple adds hidden system accounts in a macOS update, and
//! once (macOS 15, ids 301-304) took ids that another installer's users held. `boldos verify` reads every such receipt
//! and says, per account, whether the account still exists with its recorded name, id and GeneratedUID, and no other
//! account holds that id. A receipt that cannot be read or is not JSON is a red line of its own. It changes nothing.
//!
//! The directory is read with `dscl . -list` (users and groups, their ids and their GeneratedUIDs), as root; an answer
//! that failed, was cut at the output cap, or is empty is an error, never a short directory. In test mode with no
//! `dscl` configured it is text files in the state root (`test-dscl-users`, `test-dscl-groups`: `name id` lines;
//! `test-dscl-user-guids`, `test-dscl-group-guids`: `name guid` lines), so a test can make the cases a macOS update
//! makes.

use crate::{exec, store, Config};
use bold_proto::json::Value;
use bold_proto::VerifyLine;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

/// The local directory's users and groups: (name, id), and their GeneratedUIDs: (name, guid).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Directory {
    pub users: Vec<(String, u32)>,
    pub groups: Vec<(String, u32)>,
    pub user_guids: Vec<(String, String)>,
    pub group_guids: Vec<(String, String)>,
}

impl Directory {
    pub fn list(&self, kind: Kind) -> &[(String, u32)] {
        match kind {
            Kind::User => &self.users,
            Kind::Group => &self.groups,
        }
    }
    /// The id of `name`, or None.
    pub fn id_of(&self, kind: Kind, name: &str) -> Option<u32> {
        self.list(kind)
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, i)| *i)
    }
    /// Every name that holds `id`.
    pub fn names_of(&self, kind: Kind, id: u32) -> Vec<&str> {
        self.list(kind)
            .iter()
            .filter(|(_, i)| *i == id)
            .map(|(n, _)| n.as_str())
            .collect()
    }
    /// The GeneratedUID of `name`, or None.
    pub fn guid_of(&self, kind: Kind, name: &str) -> Option<&str> {
        let l = match kind {
            Kind::User => &self.user_guids,
            Kind::Group => &self.group_guids,
        };
        l.iter().find(|(n, _)| n == name).map(|(_, g)| g.as_str())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Kind {
    #[default]
    User,
    Group,
}

impl Kind {
    fn word(self) -> &'static str {
        match self {
            Kind::User => "user",
            Kind::Group => "group",
        }
    }
    fn id_key(self) -> &'static str {
        match self {
            Kind::User => "uid",
            Kind::Group => "gid",
        }
    }
    fn dscl_path(self) -> (&'static str, &'static str) {
        match self {
            Kind::User => ("/Users", "UniqueID"),
            Kind::Group => ("/Groups", "PrimaryGroupID"),
        }
    }
    fn test_file(self) -> &'static str {
        match self {
            Kind::User => "test-dscl-users",
            Kind::Group => "test-dscl-groups",
        }
    }
    fn test_guid_file(self) -> &'static str {
        match self {
            Kind::User => "test-dscl-user-guids",
            Kind::Group => "test-dscl-group-guids",
        }
    }
}

/// `name id` lines (dscl's `-list <path> <key>` output, or a test file). A line whose last word is not an id that
/// fits u32 (`nobody` is -2) is skipped.
pub fn parse_list(text: &str) -> Vec<(String, u32)> {
    parse_pairs(text)
        .into_iter()
        .filter_map(|(n, v)| Some((n, v.parse::<u32>().ok()?)))
        .collect()
}

/// `name value` lines: the first and the last word. A line of one word (an account without the key) is skipped.
fn parse_pairs(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|l| {
            let w: Vec<&str> = l.split_whitespace().collect();
            if w.len() < 2 {
                return None;
            }
            Some((w[0].to_string(), w[w.len() - 1].to_string()))
        })
        .collect()
}

/// One `dscl . -list <path> <key>`: its text, or Err when it failed, was cut at the cap, or answered nothing.
fn dscl_list(cfg: &Config, path: &str, key: &str) -> Result<String, String> {
    let mut cmd = Command::new(&cfg.dscl);
    cmd.args([".", "-list", path, key]);
    let o = exec::run_command(cmd, Duration::from_secs(30));
    if !o.success() {
        return Err(format!(
            "dscl . -list {path} {key}: {} {}",
            o.why(),
            o.stderr_tail()
        ));
    }
    // A cut listing is a part of the directory, not all of it.
    if o.cut() {
        return Err(format!(
            "dscl . -list {path} {key}: the answer was cut: {}",
            o.why()
        ));
    }
    // A real directory always has root and wheel: an empty answer proves nothing.
    if parse_pairs(&o.stdout).is_empty() {
        return Err(format!("dscl . -list {path} {key} answered nothing"));
    }
    Ok(o.stdout)
}

fn no_dscl(cfg: &Config) -> Result<bool, String> {
    if cfg.dscl.as_os_str().is_empty() {
        if cfg.test_mode {
            return Ok(true);
        }
        return Err("no dscl is configured".to_string());
    }
    Ok(false)
}

fn read_kind(cfg: &Config, kind: Kind) -> Result<Vec<(String, u32)>, String> {
    if no_dscl(cfg)? {
        return Ok(parse_list(
            &std::fs::read_to_string(cfg.state.join(kind.test_file())).unwrap_or_default(),
        ));
    }
    let (path, key) = kind.dscl_path();
    Ok(parse_list(&dscl_list(cfg, path, key)?))
}

fn read_guids(cfg: &Config, kind: Kind) -> Result<Vec<(String, String)>, String> {
    if no_dscl(cfg)? {
        return Ok(parse_pairs(
            &std::fs::read_to_string(cfg.state.join(kind.test_guid_file())).unwrap_or_default(),
        ));
    }
    let (path, _) = kind.dscl_path();
    Ok(parse_pairs(&dscl_list(cfg, path, "GeneratedUID")?))
}

/// The local directory, users and groups.
pub fn read(cfg: &Config) -> Result<Directory, String> {
    Ok(Directory {
        users: read_kind(cfg, Kind::User)?,
        groups: read_kind(cfg, Kind::Group)?,
        user_guids: read_guids(cfg, Kind::User)?,
        group_guids: read_guids(cfg, Kind::Group)?,
    })
}

/// One account BoldOS made: its name, the id its receipt recorded (None: an install that did not record it), its
/// recorded GeneratedUID, how the id was known (`id_baseline`), and whether it is an app pool user.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Account {
    pub kind: Kind,
    pub name: String,
    pub id: Option<u32>,
    pub guid: Option<String>,
    pub baseline: Option<String>,
    pub pool: bool,
}

/// Every account receipt in `<state>/receipts`, sorted by kind and name, and each one that cannot be used: (file
/// name, why). A receipt that is unreadable, not JSON, or not an account receipt of its file's kind and name is
/// never dropped in silence.
pub fn recorded(state: &Path) -> (Vec<Account>, Vec<(String, String)>) {
    let mut out = Vec::new();
    let mut bad = Vec::new();
    let rd = match std::fs::read_dir(state.join("receipts")) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (out, bad),
        Err(e) => {
            bad.push(("receipts".to_string(), format!("cannot be listed: {e}")));
            return (out, bad);
        }
    };
    for e in rd {
        let e = match e {
            Ok(e) => e,
            Err(err) => {
                bad.push(("receipts".to_string(), format!("cannot be listed: {err}")));
                continue;
            }
        };
        let f = e.file_name().to_string_lossy().into_owned();
        let (kind, stem) = if let Some(n) = f.strip_prefix("user-") {
            (Kind::User, n)
        } else if let Some(n) = f.strip_prefix("group-") {
            (Kind::Group, n)
        } else {
            continue;
        };
        let Some(want) = stem.strip_suffix(".json").map(str::to_string) else {
            continue;
        };
        let r = match store::load_json(&e.path()) {
            Ok(Some(r)) => r,
            Ok(None) => continue,
            Err(why) => {
                bad.push((f, why));
                continue;
            }
        };
        if r.str_of("kind").as_deref() != Some(kind.word())
            || r.str_of("id").as_deref() != Some(want.as_str())
        {
            bad.push((f, format!("not the {} receipt of {want}", kind.word())));
            continue;
        }
        let id = match r.field(kind.id_key()) {
            None => None,
            Some(v) => match v.as_i64().and_then(|n| u32::try_from(n).ok()) {
                Some(i) => Some(i),
                None => {
                    bad.push((f, format!("its {} is not an id", kind.id_key())));
                    continue;
                }
            },
        };
        out.push(Account {
            kind,
            name: want,
            id,
            guid: r.str_of("guid"),
            baseline: r.str_of("id_baseline"),
            pool: r.field("pool").and_then(Value::as_bool) == Some(true),
        });
    }
    out.sort_by(|a, b| (a.kind.word(), &a.name).cmp(&(b.kind.word(), &b.name)));
    bad.sort();
    (out, bad)
}

const FIX: &str = "BoldOS changed nothing. To give BoldOS its accounts back, run `sudo boldos uninstall` in Terminal \
                   at the Mac's screen, then install BoldOS again: the data is kept, and the new accounts take ids \
                   from 900 to 999. The uninstall can leave this account in place; it then prints how to check it and \
                   delete it before the new install";
/// A pool user's fix: nothing needs a reinstall. A user that is not as BoldOS made it is only left out of the pool.
const FIX_POOL: &str = "BoldOS changed nothing, and it hands this user to no app while the account is not as BoldOS made \
                        it (an install takes or makes another). `sudo boldos uninstall` in Terminal at the Mac's screen \
                        deletes the app users";
pub(crate) const WHY: &str = "a macOS update can add its own hidden accounts; two accounts with one id share every file either owns";

/// The verify line of one account against the directory. Pure.
pub fn line(a: &Account, dir: &Directory) -> VerifyLine {
    let word = a.kind.word();
    let key = a.kind.id_key();
    let fix = if a.pool { FIX_POOL } else { FIX };
    let mut l = VerifyLine {
        module: "accounts".into(),
        check: format!("{word}.{}", a.name),
        want: a
            .id
            .map_or_else(|| "present".to_string(), |i| format!("{key} {i}")),
        ok: true,
        why: WHY.into(),
        ..Default::default()
    };
    let Some(now) = dir.id_of(a.kind, &a.name) else {
        l.got = "missing".into();
        l.ok = false;
        l.detail = if a.pool {
            format!(
                "macOS has no {word} named {} now. BoldOS made it for an app; a macOS update may have removed it. {fix}",
                a.name
            )
        } else {
            format!(
                "macOS has no {word} named {} now. BoldOS made it at install; a macOS update may have removed it. {fix}",
                a.name
            )
        };
        return l;
    };
    l.got = format!("{key} {now}");
    if let Some(rec) = a.id.filter(|r| *r != now) {
        l.ok = false;
        l.detail = format!(
            "{} has {key} {now} now, not the {key} {rec} it was given. A macOS update may have changed it. {fix}",
            a.name
        );
        return l;
    }
    let others: Vec<&str> = dir
        .names_of(a.kind, now)
        .into_iter()
        .filter(|n| *n != a.name)
        .collect();
    if !others.is_empty() {
        l.ok = false;
        l.got = format!("{key} {now}, shared");
        l.detail = format!(
            "{} has {key} {now}, and so does {}. A macOS update may have given that id out again. {fix}",
            a.name,
            others.join(", ")
        );
        return l;
    }
    if let Some(rec) = a.guid.as_deref() {
        let Some(live) = dir.guid_of(a.kind, &a.name) else {
            l.ok = false;
            l.got = format!("{key} {now}, no GeneratedUID");
            l.detail = format!(
                "{} has the {key} it was given, but the directory shows no GeneratedUID for it, so it cannot be \
                 checked against {rec}, the one recorded. {fix}",
                a.name
            );
            return l;
        };
        if !rec.eq_ignore_ascii_case(live) {
            l.ok = false;
            l.got = format!("{key} {now}, another account");
            l.detail = format!(
                "{} has the {key} it was given, but its GeneratedUID is {live}, not {rec}: the account was made again \
                 by something else. {fix}",
                a.name
            );
            return l;
        }
    }
    l.detail = match (a.id, a.baseline.as_deref()) {
        (None, _) => "the id was not recorded at install; the next BoldOS update records it".into(),
        (Some(_), Some("created")) => String::new(),
        (Some(_), _) => {
            "baseline recorded at upgrade: the id is the one the account had when an update first \
                         recorded it, not one checked against its creation"
                .into()
        }
    };
    l
}

/// The red line of a receipt that cannot be used.
pub fn bad_receipt_line(file: &str, why: &str) -> VerifyLine {
    VerifyLine {
        module: "accounts".into(),
        check: format!("receipt.{file}"),
        want: "readable".into(),
        got: "unreadable".into(),
        ok: false,
        detail: format!(
            "receipts/{file}: {why}. BoldOS changed nothing; while it is so, no app user is taken or made"
        ),
        why: "a receipt BoldOS cannot read can hide an account it made, or an app user that is taken".into(),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(users: &[(&str, u32)]) -> Directory {
        Directory {
            users: users.iter().map(|(n, i)| (n.to_string(), *i)).collect(),
            groups: vec![("_boldctl".into(), 902)],
            ..Default::default()
        }
    }
    fn svc(id: Option<u32>) -> Account {
        Account {
            kind: Kind::User,
            name: "_boldsvc".into(),
            id,
            baseline: Some("created".into()),
            ..Default::default()
        }
    }

    #[test]
    fn dscl_list_output_parses_and_skips_negative_ids() {
        let l = parse_list(
            "_boldsvc                 900\nnobody                   -2\nroot 0\nnokey\n\n",
        );
        assert_eq!(l, vec![("_boldsvc".into(), 900), ("root".into(), 0)]);
    }

    #[test]
    fn each_case_a_macos_update_can_make_is_its_own_red_line() {
        // As installed: green.
        let ok = line(&svc(Some(900)), &dir(&[("_boldsvc", 900), ("root", 0)]));
        assert!(
            ok.ok && ok.got == "uid 900" && ok.want == "uid 900" && ok.detail.is_empty(),
            "{ok:?}"
        );
        // The account is gone (the Nix case: the records were replaced).
        let gone = line(&svc(Some(900)), &dir(&[("root", 0)]));
        assert!(!gone.ok && gone.got == "missing" && gone.detail.contains("changed nothing"));
        // The account is there with another id.
        let moved = line(&svc(Some(301)), &dir(&[("_boldsvc", 305)]));
        assert!(!moved.ok && moved.got == "uid 305" && moved.detail.contains("uid 301"));
        // Another account holds the same id.
        let shared = line(
            &svc(Some(301)),
            &dir(&[("_boldsvc", 301), ("_accessoryupdater", 301)]),
        );
        assert!(
            !shared.ok && shared.detail.contains("_accessoryupdater"),
            "{shared:?}"
        );
        // No recorded id (an install before the ids were recorded): green while nothing else is wrong.
        let old = line(&svc(None), &dir(&[("_boldsvc", 300)]));
        assert!(old.ok && old.want == "present" && old.got == "uid 300");
        let old_shared = line(&svc(None), &dir(&[("_boldsvc", 300), ("_other", 300)]));
        assert!(!old_shared.ok);
        // The same name and id, made again by something else: its GeneratedUID differs.
        let mut d = dir(&[("_boldsvc", 900)]);
        d.user_guids = vec![("_boldsvc".into(), "BBBB".into())];
        let mut a = svc(Some(900));
        a.guid = Some("AAAA".into());
        let replaced = line(&a, &d);
        assert!(
            !replaced.ok && replaced.detail.contains("BBBB"),
            "{replaced:?}"
        );
        a.guid = Some("bbbb".into());
        assert!(line(&a, &d).ok);
        // A recorded GeneratedUID and none in the directory: not proven the same account, so red.
        d.user_guids.clear();
        let unproven = line(&a, &d);
        assert!(
            !unproven.ok && unproven.got.contains("no GeneratedUID"),
            "{unproven:?}"
        );
        // An id an upgrade recorded as it found it: green, and the line says so.
        let mut up = svc(Some(900));
        up.baseline = Some("found".into());
        let l = line(&up, &dir(&[("_boldsvc", 900)]));
        assert!(
            l.ok && l.detail.contains("baseline recorded at upgrade"),
            "{l:?}"
        );
        // A pool user's red line has its own fix: no reinstall.
        let mut p = svc(Some(903));
        p.name = "_boldapp1".into();
        p.pool = true;
        let l = line(&p, &dir(&[("root", 0)]));
        assert!(
            !l.ok
                && l.detail.contains("hands this user to no app")
                && !l.detail.contains("install BoldOS again")
        );
    }

    #[test]
    fn the_receipts_name_the_accounts_and_their_ids_and_a_bad_one_is_named() {
        let root = std::env::temp_dir().join(format!("bh-accounts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let r = root.join("receipts");
        std::fs::create_dir_all(&r).unwrap();
        std::fs::write(
            r.join("user-_boldsvc.json"),
            r#"{"v":1,"kind":"user","id":"_boldsvc","home":"/var/boldos","uid":900,"guid":"G1","id_baseline":"created"}"#,
        )
        .unwrap();
        std::fs::write(
            r.join("group-_boldctl.json"),
            r#"{"v":1,"kind":"group","id":"_boldctl","gid":902}"#,
        )
        .unwrap();
        std::fs::write(
            r.join("user-_boldweb.json"),
            r#"{"v":1,"kind":"user","id":"_boldweb"}"#,
        )
        .unwrap();
        std::fs::write(r.join("dir-x.json"), r#"{"v":1,"kind":"dir","id":"x"}"#).unwrap();
        // Cut short by a full disk, and one whose name and file disagree.
        std::fs::write(
            r.join("user-_boldapp1.json"),
            r#"{"v":1,"kind":"user","id":"_bo"#,
        )
        .unwrap();
        std::fs::write(
            r.join("user-_boldapp2.json"),
            r#"{"v":1,"kind":"user","id":"_boldapp7","uid":907}"#,
        )
        .unwrap();
        let (a, bad) = recorded(&root);
        assert_eq!(
            a,
            vec![
                Account {
                    kind: Kind::Group,
                    name: "_boldctl".into(),
                    id: Some(902),
                    ..Default::default()
                },
                Account {
                    kind: Kind::User,
                    name: "_boldsvc".into(),
                    id: Some(900),
                    guid: Some("G1".into()),
                    baseline: Some("created".into()),
                    pool: false,
                },
                Account {
                    kind: Kind::User,
                    name: "_boldweb".into(),
                    id: None,
                    ..Default::default()
                },
            ]
        );
        let files: Vec<&str> = bad.iter().map(|(f, _)| f.as_str()).collect();
        assert_eq!(
            files,
            ["user-_boldapp1.json", "user-_boldapp2.json"],
            "{bad:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
