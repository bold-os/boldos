//! Plugins (`docs/parts/plugins.md`): helperd's part, and nothing more. A plugin is a third-party app that runs as
//! the owner; the CLI fetches, checks, hashes and runs it as the owner. helperd keeps the root-owned record:
//!
//! - a receipt per plugin, `<state>/receipts/plugin-<id>.json` (0644):
//!   `{v, kind:"plugin", id, version, sha256, source, touches_sha256, txn, at, by}`;
//! - the trusted sources, `<state>/plugins/sources.json` (0644): `{v, sources:[{source, at, by}]}`.
//!
//! helperd never reads a plugin's manifest or tree (root parses no third-party file): it sees ids and hashes only.
//! No receipt, no dispatch: the CLI runs a plugin only when its tree hashes to the receipt.
//!
//! Verify: `verify_lines` runs `<install>/bin/boldos plugin verify --json` as the owner (root runs only its own signed
//! binary) and turns every red line into a warning, so a plugin never fails BoldOS's own verify.

use crate::answer::{done, refuse};
use crate::modrun::{self, RunAs};
use crate::{policy, prefs, store, Config, Ctx};
use bold_proto::envelope::{AskUser, AskWhere};
use bold_proto::json::{self, arr, b, obj, s, Value};
use bold_proto::time::{fmt_ts, now_ms};
use bold_proto::{Envelope, ExitCode, VerifyLine};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The per-app lock the four changes take, so two records never race on one file.
pub const LOCK: &str = "plugins";
/// The ask category of `plugin.trust` (`policy::ASK_DEFAULT`).
pub const NEW_SOURCE: &str = "new-source";
/// The cleanup class of `plugin.forget --purge` (floor rule 4): `ask` by default.
pub const PURGE_PREF: &str = "cleanup.plugin-data";
/// At most this many lines of `plugin verify` are kept: the output is a third party's.
const VERIFY_LINES_MAX: usize = 200;

fn receipt_path(state: &Path, id: &str) -> PathBuf {
    state.join("receipts").join(format!("plugin-{id}.json"))
}

fn sources_path(state: &Path) -> PathBuf {
    state.join("plugins").join("sources.json")
}

/// The receipt of one plugin.
pub fn receipt(state: &Path, id: &str) -> Option<Value> {
    store::read_json(&receipt_path(state, id))
        .filter(|v| v.str_of("kind").as_deref() == Some("plugin"))
}

/// Every plugin receipt, by id.
pub fn receipts(state: &Path) -> Vec<Value> {
    let mut ids: Vec<String> = std::fs::read_dir(state.join("receipts"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            n.strip_prefix("plugin-")?
                .strip_suffix(".json")
                .map(String::from)
        })
        .filter(|id| bold_proto::ident::plugin_id_ok(id))
        .collect();
    ids.sort();
    ids.iter().filter_map(|id| receipt(state, id)).collect()
}

/// The trusted sources, in the order they were trusted.
pub fn sources(state: &Path) -> Vec<Value> {
    store::read_json(&sources_path(state))
        .and_then(|v| v.get("sources").and_then(Value::as_arr).cloned())
        .unwrap_or_default()
}

fn trusted(state: &Path, source: &str) -> bool {
    sources(state)
        .iter()
        .any(|x| x.str_of("source").as_deref() == Some(source))
}

/// Why `id` may not name a plugin: the fixed lists (`bold_proto::plugin::reserved`), then a catalogue app, a module
/// or a need of this Mac.
pub fn reserved(cfg: &Config, id: &str) -> Option<String> {
    if let Some(why) = bold_proto::plugin::reserved(id) {
        return Some(why);
    }
    let app = crate::applookup::load(cfg).is_ok_and(|c| c.app(id).is_some());
    let module = crate::manifest::load_all(&cfg.modules)
        .modules
        .iter()
        .any(|m| m.name == id);
    let need = crate::needs::find(id).is_some();
    match (app, module, need) {
        (true, _, _) => Some(format!("'{id}' is a catalogue app")),
        (_, true, _) => Some(format!("'{id}' is a BoldOS module")),
        (_, _, true) => Some(format!("'{id}' is a need")),
        _ => None,
    }
}

/// Does this call rise to Tier 2?
/// - `plugin.record` that changes an installed plugin's `touches` or its source. helperd cannot tell a wider list
///   from a narrower one without the manifest, so any change is asked; the CLI shows the difference.
/// - `plugin.trust` of a source not trusted yet, when the ask level asks about `new-source` (`default` does).
/// - `plugin.forget` with `purge`, unless the owner set `cleanup.plugin-data` to `free` (floor rule 4). Also with no
///   receipt: the data outlives it.
pub fn rises(ctx: &Ctx, verb: &str, args: &Value) -> bool {
    let state = &ctx.cfg.state;
    let arg = |k: &str| args.str_of(k).unwrap_or_default();
    match verb {
        "plugin.record" => receipt(state, &arg("plugin")).is_some_and(|r| {
            r.str_of("touches_sha256") != args.str_of("touches_sha256")
                || r.str_of("source") != args.str_of("source")
        }),
        "plugin.trust" => {
            !trusted(state, &arg("source")) && policy::asks(&prefs::ask_level(state), NEW_SOURCE)
        }
        "plugin.forget" => {
            let purge = args.get("purge").and_then(Value::as_bool) == Some(true);
            let p = prefs::spec(PURGE_PREF).expect("a plain cleanup class");
            purge && prefs::value(&prefs::read(state), &p) != "free"
        }
        _ => false,
    }
}

/// `plugin [plugin]`: the receipts and the trusted sources, or one receipt.
pub fn show(ctx: &Ctx, only: Option<String>) -> (ExitCode, Envelope) {
    let state = &ctx.cfg.state;
    if let Some(id) = only {
        return match receipt(state, &id) {
            Some(r) => done("plugin", false, obj(vec![("plugin", r)])),
            None => refuse(
                "plugin",
                ExitCode::Usage,
                "no plugin is recorded by that id",
                Some("boldos plugin"),
            ),
        };
    }
    let mut e = Envelope::new("plugin", true);
    e.data = Some(obj(vec![
        ("plugins", arr(receipts(state))),
        ("sources", arr(sources(state))),
    ]));
    e.next = vec!["boldos plugin <id> [args...]".to_string()];
    (ExitCode::Ok, e)
}

/// `plugin.record` inside its job: the source must be trusted, the id free. The receipt names the tree the CLI
/// hashed; the CLI moves the tree into place only after this answers ok.
pub fn record(ctx: &Ctx, args: &Value, txn: &str, by: &str) -> (ExitCode, Envelope) {
    let verb = "plugin.record";
    let state = &ctx.cfg.state;
    let arg = |k: &str| args.str_of(k).unwrap_or_default();
    let (id, source) = (arg("plugin"), arg("source"));
    if let Some(why) = reserved(&ctx.cfg, &id) {
        return refuse(
            verb,
            ExitCode::RefusedByPolicy,
            &format!("{why}: a plugin may not use that id"),
            Some("give the plugin another id in its bold-plugin.json"),
        );
    }
    if source.strip_prefix("local:").is_some_and(|x| x != id) {
        return refuse(
            verb,
            ExitCode::Usage,
            "a local source names its own plugin: local:<id>",
            None,
        );
    }
    if !trusted(state, &source) {
        let mut e = Envelope::fail(verb, "the source is not trusted", None);
        e.ask_user = Some(AskUser::new(
            "BoldOS installs a plugin only from a source the owner trusts",
            &format!("boldos plugin trust {source}"),
            AskWhere::OwnTerminal,
        ));
        return (ExitCode::NeedsHuman, e);
    }
    let fields = ["version", "sha256", "source", "touches_sha256"];
    let before = receipt(state, &id);
    let same = before
        .as_ref()
        .is_some_and(|r| fields.iter().all(|k| r.str_of(k) == args.str_of(k)));
    let mut rec = obj(vec![
        ("v", bold_proto::json::n(1)),
        ("kind", s("plugin")),
        ("id", s(&id)),
    ]);
    for k in fields {
        rec.set(k, s(&arg(k)));
    }
    rec.set("txn", s(txn));
    rec.set("at", s(&fmt_ts(now_ms())));
    rec.set("by", s(by));
    if !same {
        let written = std::fs::create_dir_all(state.join("receipts"))
            .and_then(|()| store::write_json(&receipt_path(state, &id), &rec, 0o644));
        if let Err(e) = written {
            return refuse(
                verb,
                ExitCode::Internal,
                &format!("receipt not written: {e}"),
                None,
            );
        }
    }
    let was = before
        .as_ref()
        .and_then(|r| r.str_of("version"))
        .map_or(Value::Null, |v| s(&v));
    let shown = if same { before.unwrap_or(rec) } else { rec };
    done(verb, !same, obj(vec![("plugin", shown), ("was", was)]))
}

/// `plugin.forget` inside its job: drop the receipt. The CLI deletes the files as the owner afterwards (the data
/// too with `purge`, which `rises` asked about). With no receipt it changes nothing and answers ok: the files or the
/// data of an earlier remove may still be there, and only the CLI can see them.
pub fn forget(ctx: &Ctx, id: &str, purge: bool) -> (ExitCode, Envelope) {
    let verb = "plugin.forget";
    let changed = match std::fs::remove_file(receipt_path(&ctx.cfg.state, id)) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => {
            return refuse(
                verb,
                ExitCode::Internal,
                &format!("receipt not removed: {e}"),
                None,
            )
        }
    };
    done(
        verb,
        changed,
        obj(vec![("plugin", s(id)), ("purge", b(purge))]),
    )
}

/// `plugin.trust` and `plugin.untrust` inside their job.
pub fn trust(ctx: &Ctx, source: &str, add: bool, by: &str) -> (ExitCode, Envelope) {
    let verb = if add {
        "plugin.trust"
    } else {
        "plugin.untrust"
    };
    let state = &ctx.cfg.state;
    let mut list = sources(state);
    let had = list
        .iter()
        .any(|x| x.str_of("source").as_deref() == Some(source));
    if had == add {
        return done(verb, false, obj(vec![("source", s(source))]));
    }
    if add {
        list.push(obj(vec![
            ("source", s(source)),
            ("at", s(&fmt_ts(now_ms()))),
            ("by", s(by)),
        ]));
    } else {
        list.retain(|x| x.str_of("source").as_deref() != Some(source));
    }
    let doc = obj(vec![("v", bold_proto::json::n(1)), ("sources", arr(list))]);
    let written = std::fs::create_dir_all(state.join("plugins"))
        .and_then(|()| store::write_json(&sources_path(state), &doc, 0o644));
    match written {
        Ok(()) => done(verb, true, obj(vec![("source", s(source))])),
        Err(e) => refuse(
            verb,
            ExitCode::Internal,
            &format!("sources not written: {e}"),
            None,
        ),
    }
}

/// A plugin's line as a line of BoldOS's own verify: its module is `plugin:<id>` whatever the plugin said, and a red
/// line becomes a warning (ok, `got` starts `warn:`, `detail` starts `warning:`, the form `wear.rs` uses). So a
/// plugin cannot fail `verify`, `survive pre` or an `apply`, and cannot speak for a BoldOS module.
pub fn as_warning(mut l: VerifyLine) -> VerifyLine {
    if !l.module.starts_with("plugin:") {
        l.module = format!("plugin:{}", l.module);
    }
    if l.failed() {
        l.ok = true;
        l.got = format!("warn: {}", l.got);
        l.detail = format!("warning: {}", l.detail);
    }
    l
}

/// The plugin lines of `verify`: none when no plugin is recorded. Otherwise the CLI's `plugin verify --json`, as the
/// owner, within `left`; every line goes through `as_warning`. The receipts go in through `env::PLUGIN_RECEIPTS`: the
/// child has no supplementary groups, so it cannot open the helper socket to ask for them.
pub fn verify_lines(cfg: &Config, left: Duration) -> Vec<VerifyLine> {
    let recs = receipts(&cfg.state);
    if recs.is_empty() {
        return Vec::new();
    }
    let who = match modrun::owner_ids(cfg) {
        Some((u, g)) => RunAs::Owner(u, g),
        None => RunAs::Refused("there is no owner uid to run the plugin checks as".to_string()),
    };
    let exe = cfg.boldos_root.join("bin/boldos");
    let o = modrun::run_as_who_env(
        cfg,
        &who,
        &exe,
        &["plugin", "verify", "--json"],
        vec![(
            bold_proto::env::PLUGIN_RECEIPTS,
            json::to_string(&arr(recs)).into(),
        )],
        cfg.script_timeout.min(left),
    );
    if let Some(why) = refused_run(&o.stdout) {
        return vec![as_warning(VerifyLine {
            module: "plugin:all".to_string(),
            check: "run".to_string(),
            want: "the plugin checks ran".to_string(),
            got: "not run".to_string(),
            ok: false,
            detail: format!("boldos plugin verify did not run: {why}")
                .chars()
                .take(160)
                .collect(),
            ..Default::default()
        })];
    }
    modrun::parse_verify("plugin:all", &o)
        .into_iter()
        .take(VERIFY_LINES_MAX)
        .map(as_warning)
        .collect()
}

/// The reason, when the CLI answered with a failed envelope (`{"ok":false,"error":...}`) instead of verify lines.
fn refused_run(stdout: &str) -> Option<String> {
    let first = stdout.lines().find(|l| !l.trim().is_empty())?;
    let v = json::parse(first).ok()?;
    if v.get("check").is_some() || v.get("ok").and_then(Value::as_bool) != Some(false) {
        return None;
    }
    Some(
        v.str_of("error")
            .unwrap_or_else(|| "no reason given".to_string()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dispatch;
    use crate::policy::{Class, Peer};
    use bold_proto::envelope::Caller;
    use bold_proto::{Request, Response};
    use std::time::Instant;

    struct Rig {
        ctx: Ctx,
        root: PathBuf,
    }

    impl Rig {
        fn new(tag: &str, setup: impl FnOnce(&mut Config, &Path)) -> Rig {
            let root = std::env::temp_dir().join(format!("bplugins{}-{tag}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(root.join("state/approvals")).unwrap();
            let mut cfg = Config::under(&root, Path::new("/nonexistent"));
            cfg.test_mode = true;
            setup(&mut cfg, &root);
            Rig {
                ctx: Ctx::open(cfg).unwrap(),
                root,
            }
        }

        fn call(&self, class: Class, tty: bool, verb: &str, args: Value) -> Response {
            let req = Request {
                id: "t".into(),
                verb: verb.into(),
                args,
                plan: None,
                caller: Caller::Cli,
                tty,
                passphrase: None,
                delegate: None,
            };
            let peer = Peer {
                uid: 501,
                class,
                accepted: Instant::now(),
            };
            dispatch::handle(&self.ctx, peer, &req)
        }

        fn owner(&self, verb: &str, args: Value) -> Response {
            self.call(Class::Owner, true, verb, args)
        }
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    const SRC: &str = "github:someone/bold-kopia";

    fn rec(id: &str, version: &str, touches: char, source: &str) -> Value {
        obj(vec![
            ("plugin", s(id)),
            ("version", s(version)),
            ("sha256", s(&"ab".repeat(32))),
            ("source", s(source)),
            ("touches_sha256", s(&touches.to_string().repeat(64))),
        ])
    }

    /// No receipt without a trusted source; trusting a new source is asked; an update that changes `touches` or the
    /// source is asked, one that keeps them is free; reserved ids are refused; a purge is asked.
    #[test]
    fn trust_widening_purge_ask_and_reserved_ids_are_refused() {
        let rig = Rig::new("record", |_, _| {});
        let r = rig.owner("plugin.record", rec("kopia-watch", "0.1.0", 'a', SRC));
        assert_eq!(r.exit, ExitCode::NeedsHuman);
        let ask = r.envelope.ask_user.as_ref().expect("an ask_user");
        assert_eq!(ask.run, format!("boldos plugin trust {SRC}"));
        assert!(receipt(&rig.ctx.cfg.state, "kopia-watch").is_none());

        let trust = obj(vec![("source", s(SRC))]);
        let r = rig.owner("plugin.trust", trust.clone());
        assert_eq!(
            r.exit,
            ExitCode::NeedsHuman,
            "a new source is asked under default"
        );
        assert!(sources(&rig.ctx.cfg.state).is_empty());
        // A person at the Mac (root on a terminal) passes Tier 2; trusting again is free and changes nothing.
        assert_eq!(
            rig.call(Class::Root, true, "plugin.trust", trust.clone())
                .exit,
            ExitCode::Ok
        );
        let again = rig.owner("plugin.trust", trust);
        assert_eq!((again.exit, again.envelope.changed), (ExitCode::Ok, false));

        assert_eq!(
            rig.owner("plugin.record", rec("kopia-watch", "0.1.0", 'a', SRC))
                .exit,
            ExitCode::Ok
        );
        let have = receipt(&rig.ctx.cfg.state, "kopia-watch").unwrap();
        assert_eq!(have.str_of("version").as_deref(), Some("0.1.0"));
        // An update with the same touches is free.
        let up = rig.owner("plugin.record", rec("kopia-watch", "0.2.0", 'a', SRC));
        assert_eq!(up.exit, ExitCode::Ok);
        assert_eq!(
            up.envelope.data.unwrap().str_of("was").as_deref(),
            Some("0.1.0")
        );
        // An update that changes touches, or the source, is asked; the receipt stays.
        let wider = rig.owner("plugin.record", rec("kopia-watch", "0.3.0", 'b', SRC));
        assert_eq!(wider.exit, ExitCode::NeedsHuman);
        rig.call(
            Class::Root,
            true,
            "plugin.trust",
            obj(vec![("source", s("github:other/bold-kopia"))]),
        );
        let moved = rig.owner(
            "plugin.record",
            rec("kopia-watch", "0.3.0", 'a', "github:other/bold-kopia"),
        );
        assert_eq!(moved.exit, ExitCode::NeedsHuman);
        let still = receipt(&rig.ctx.cfg.state, "kopia-watch").unwrap();
        assert_eq!(still.str_of("version").as_deref(), Some("0.2.0"));

        // Reserved: a verb's first word, a plugin word, a BoldOS-looking name, a need of this Mac.
        for id in ["status", "install", "boldos-x", "backup"] {
            let r = rig.owner("plugin.record", rec(id, "1.0.0", 'a', SRC));
            assert_eq!(r.exit, ExitCode::RefusedByPolicy, "{id}");
        }
        // A local source names its own plugin.
        rig.call(
            Class::Root,
            true,
            "plugin.trust",
            obj(vec![("source", s("local:other"))]),
        );
        let r = rig.owner(
            "plugin.record",
            rec("kopia-two", "1.0.0", 'a', "local:other"),
        );
        assert_eq!(r.exit, ExitCode::Usage);

        // A purge is asked (floor rule 4); a plain forget is free.
        let forget = |purge: bool| obj(vec![("plugin", s("kopia-watch")), ("purge", b(purge))]);
        assert_eq!(
            rig.owner("plugin.forget", forget(true)).exit,
            ExitCode::NeedsHuman
        );
        assert_eq!(rig.owner("plugin.forget", forget(false)).exit, ExitCode::Ok);
        assert!(receipt(&rig.ctx.cfg.state, "kopia-watch").is_none());
        // The purge that a plain remove advises comes when the receipt is gone: still asked, then ok.
        assert_eq!(
            rig.owner("plugin.forget", forget(true)).exit,
            ExitCode::NeedsHuman
        );
        let late = rig.call(Class::Root, true, "plugin.forget", forget(true));
        assert_eq!((late.exit, late.envelope.changed), (ExitCode::Ok, false));
        let one = rig.owner("plugin", obj(vec![("plugin", s("kopia-watch"))]));
        assert_eq!(one.exit, ExitCode::Usage);
    }

    /// A plugin's red line is a warning in BoldOS's verify, under `plugin:` whatever module it named.
    #[test]
    fn plugin_verify_lines_never_fail_verify() {
        let red = VerifyLine::parse(
            r#"{"module":"power","check":"x","want":"1","got":"0","ok":false,"detail":"d"}"#,
        )
        .unwrap();
        assert!(red.failed(), "the control line is red");
        let w = as_warning(red);
        assert!(!w.failed() && w.got.starts_with("warn:") && w.detail.starts_with("warning:"));
        assert_eq!(w.module, "plugin:power");

        let rig = Rig::new("verify", |cfg, root| {
            cfg.boldos_root = root.join("install");
            cfg.owner_uid = Some(nix::unistd::getuid().as_raw());
            let bin = root.join("install/bin");
            std::fs::create_dir_all(&bin).unwrap();
            // The fake CLI prints its plugin's line only when helperd passed the receipt in; otherwise it fails the
            // way the real one does when it cannot open the helper socket (the test Mac, 2026-12-17).
            let line = r#"{"module":"plugin:kopia-watch","check":"repo","want":"ok","got":"down","ok":false,"detail":"d"}"#;
            let script = format!(
                "#!/bin/sh\ncase \"$BOLD_PLUGIN_RECEIPTS\" in *kopia-watch*) echo '{line}'; exit 2 ;; esac\n{NO_SOCKET}"
            );
            std::fs::write(bin.join("boldos"), script).unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(bin.join("boldos"), std::fs::Permissions::from_mode(0o755))
                .unwrap();
        });
        let only = obj(vec![("module", s("plugins"))]);
        // No receipt: the CLI is not run and there is no line.
        let none = rig.owner("verify", only.clone());
        assert_eq!(none.exit, ExitCode::Ok);
        assert!(none.envelope.checks.is_empty());
        let state = &rig.ctx.cfg.state;
        std::fs::create_dir_all(state.join("receipts")).unwrap();
        let r = r#"{"v":1,"kind":"plugin","id":"kopia-watch","version":"1"}"#;
        std::fs::write(receipt_path(state, "kopia-watch"), r).unwrap();
        let v = rig.owner("verify", only);
        assert_eq!(v.exit, ExitCode::Ok, "{:?}", v.envelope.checks);
        assert_eq!(v.envelope.checks.len(), 1);
        let l = &v.envelope.checks[0];
        assert_eq!(l.module, "plugin:kopia-watch");
        assert!(l.ok && l.got.starts_with("warn: down"), "{l:?}");

        // A CLI that cannot do its job is one visible warning with its own reason, never a silent pass.
        let bin = rig.ctx.cfg.boldos_root.join("bin/boldos");
        std::fs::write(&bin, format!("#!/bin/sh\n{NO_SOCKET}")).unwrap();
        let v = rig.owner("verify", obj(vec![("module", s("plugins"))]));
        assert_eq!(v.exit, ExitCode::Ok, "{:?}", v.envelope.checks);
        assert_eq!(v.envelope.checks.len(), 1);
        let l = &v.envelope.checks[0];
        assert_eq!((l.module.as_str(), l.check.as_str()), ("plugin:all", "run"));
        assert!(l.ok && l.got == "warn: not run", "{l:?}");
        assert!(l.detail.contains("Permission denied"), "{l:?}");
    }

    /// What the CLI prints, and its exit, when it cannot reach the helper.
    const NO_SOCKET: &str = "echo '{\"action\":\"plugin.verify\",\"ok\":false,\"error\":\"the helper socket: Permission denied\"}'\nexit 1\n";
}
