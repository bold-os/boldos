//! The automatic cleanup's pass (`docs/parts/disk.md`, "The pass"), with scripted readings and real files in the test
//! owner's home: a quiet pass deletes only `auto` items; a busy Mac skips with the reason; contention that rises after
//! the first delete stops the pass; a cargo lock taken before the delete keeps the dir and is recorded; the caps; an
//! over-cap place is proposed; max-wait; an unwritable intent line deletes nothing; the gain rule in both band groups.

use bold_helperd::autoclean::{self, Env};
use bold_helperd::cargo_target;
use bold_helperd::contention::Readings;
use bold_helperd::disk;
use bold_helperd::{Config, Ctx};
use bold_proto::json::{self, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const GB: u64 = 1_000_000_000;

struct Rig {
    ctx: Ctx,
    root: PathBuf,
    home: PathBuf,
}

fn rig(tag: &str) -> Rig {
    let root = std::env::temp_dir().join(format!("bh-autoclean-{}-{tag}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("state/approvals")).unwrap();
    let root = fs::canonicalize(&root).unwrap();
    let mut cfg = Config::under(&root, Path::new("/nonexistent"));
    cfg.test_mode = true;
    cfg.owner_uid = Some(4242);
    let ctx = Ctx::open(cfg).unwrap();
    let home = root.join("state/test-owner-home");
    fs::create_dir_all(&home).unwrap();
    // The cleanup is off by default: these tests are of a Mac whose owner turned it on.
    fs::write(
        root.join("state/decisions.json"),
        "{\"prefs\":{\"autoclean.mode\":\"clear-wins\"}}",
    )
    .unwrap();
    Rig { ctx, root, home }
}

/// A cargo target dir by proof, with a lock file and some bytes, last used `ago` seconds ago.
fn target(dir: &Path, ago: u64) {
    fs::create_dir_all(dir.join("debug/deps")).unwrap();
    fs::write(
        dir.join("CACHEDIR.TAG"),
        "Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag created by cargo.\n",
    )
    .unwrap();
    fs::write(dir.join(".rustc_info.json"), "{}").unwrap();
    fs::write(dir.join("debug/.cargo-lock"), "").unwrap();
    fs::write(dir.join("debug/deps/libdemo.rlib"), vec![7u8; 64 * 1024]).unwrap();
    age(dir, ago);
}

fn age(p: &Path, ago: u64) {
    let when = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        - ago;
    let stamp = Command::new("/bin/date")
        .args(["-r", &when.to_string(), "+%Y%m%d%H%M.%S"])
        .output()
        .unwrap();
    let stamp = String::from_utf8(stamp.stdout).unwrap();
    let st = Command::new("/usr/bin/find")
        .arg(p)
        .args(["-exec", "touch", "-h", "-t", stamp.trim(), "{}", "+"])
        .status()
        .unwrap();
    assert!(st.success());
}

fn calm(free: u64) -> Readings {
    Readings {
        disk: Some((free, 1000 * GB)),
        load1: Some(1.0),
        cores: Some(10),
        pressure: Some(1),
        ac: Some(true),
        thermal: Some(0),
        low_power: Some(false),
        input_idle_s: Some(3600),
        io_mbs: Some(1.0),
        builders: Some(vec![]),
    }
}

fn tick(r: &Rig, read: &dyn Fn(bool) -> Readings) -> Option<Value> {
    let env = Env {
        cooldown: Duration::ZERO,
        measure_min_kb: 0,
        read,
    };
    autoclean::tick(&r.ctx, &env)
}

fn records(r: &Rig) -> Vec<Value> {
    fs::read_to_string(r.root.join("state/disk/deletes.jsonl"))
        .unwrap_or_default()
        .lines()
        .map(|l| json::parse(l).unwrap())
        .collect()
}

fn auto_state(r: &Rig) -> Value {
    json::parse(&fs::read_to_string(r.root.join("state/disk/auto.json")).unwrap()).unwrap()
}

fn set_state(r: &Rig, text: &str) {
    fs::create_dir_all(r.root.join("state/disk")).unwrap();
    fs::write(r.root.join("state/disk/auto.json"), text).unwrap();
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

const DAY: u64 = 86_400;

#[test]
fn a_quiet_pass_deletes_only_auto_items_and_records_each() {
    let r = rig("quiet");
    let old = r.home.join("git/old/target");
    let fresh = r.home.join("git/fresh/target");
    let leftover = r.home.join("git/old/target2.bold-reap-1-0");
    target(&old, 20 * DAY);
    target(&leftover, 0);
    target(&fresh, 0);
    let sm = tick(&r, &|_| calm(500 * GB)).expect("a pass ran");
    assert_eq!(sm.num_of("deleted"), Some(2.0), "{sm:?} {:?}", records(&r));
    assert!(!old.exists() && !leftover.exists());
    assert!(fresh.is_dir(), "a candidate with no clear win stays");
    let recs = records(&r);
    let rules: Vec<(String, String)> = recs
        .iter()
        .map(|l| (l.str_of("state").unwrap(), l.str_of("rule").unwrap()))
        .collect();
    for (st, rule) in [
        ("intent", "CW1"),
        ("deleted", "CW1"),
        ("intent", "CW4"),
        ("deleted", "CW4"),
    ] {
        assert!(
            rules.contains(&(st.to_string(), rule.to_string())),
            "{rules:?}"
        );
    }
    assert!(recs
        .iter()
        .all(|l| l.str_of("rubric").as_deref() == Some("builtin#1")));
    assert!(r.root.join("state/disk/proposals.json").is_file());
    // The next tick is not due (plenty: 6 hours), and says so without a pass.
    assert!(tick(&r, &|_| calm(500 * GB)).is_none());
    let _ = fs::remove_dir_all(&r.root);
}

/// Off by default (the owner's decision, 2026-12-23): on a Mac where nobody turned the cleanup on, a nearly full disk
/// with clear wins loses nothing. The rig's own files, with the mode on, are deleted in the tests around this one.
#[test]
fn a_mac_that_nobody_asked_deletes_nothing_even_on_a_full_disk() {
    let r = rig("default-off");
    fs::remove_file(r.root.join("state/decisions.json")).unwrap();
    let old = r.home.join("git/old/target");
    let leftover = r.home.join("git/old/target2.bold-reap-1-0");
    target(&old, 20 * DAY);
    target(&leftover, 0);
    assert!(tick(&r, &|_| calm(2 * GB)).is_none(), "no pass runs");
    assert!(old.is_dir() && leftover.is_dir(), "nothing deleted");
    assert!(records(&r).is_empty(), "no intent line either");
    let _ = fs::remove_dir_all(&r.root);
}

/// Proposals only (own-Mac B4b): under the personal preset `autoclean.mode` is `propose` by default, so a pass with
/// clear wins, even on a nearly full disk, deletes nothing and lists them in the proposals view. With
/// `clear-wins` the same files are deleted (negative control).
#[test]
fn the_personal_preset_only_proposes_even_on_a_full_disk() {
    let r = rig("personal");
    fs::remove_file(r.root.join("state/decisions.json")).unwrap();
    fs::write(r.root.join("state/preset"), "personal\n").unwrap();
    let old = r.home.join("git/old/target");
    let leftover = r.home.join("git/old/target2.bold-reap-1-0");
    target(&old, 20 * DAY);
    target(&leftover, 0);
    let sm = tick(&r, &|_| calm(2 * GB)).expect("a pass ran");
    assert_eq!(sm.num_of("deleted"), Some(0.0), "{sm:?}");
    assert!(old.is_dir() && leftover.is_dir(), "nothing deleted");
    assert!(records(&r).is_empty(), "no intent line either");
    let view = fs::read_to_string(r.root.join("state/disk/proposals.json")).unwrap();
    assert!(view.contains("git/old/target"), "{view}");
    assert!(
        json::to_string(&auto_state(&r)).contains("proposals only")
            || json::to_string(&sm).contains("proposals only"),
        "{sm:?}"
    );
    let _ = fs::remove_dir_all(&r.root);
    // Negative control: the same Mac with clear-wins deletes (one here: the scripted free space
    // does not rise, so the gain rule stops the pass after the first).
    let r = rig("personal-control");
    let old = r.home.join("git/old/target");
    let leftover = r.home.join("git/old/target2.bold-reap-1-0");
    target(&old, 20 * DAY);
    target(&leftover, 0);
    let sm = tick(&r, &|_| calm(2 * GB)).expect("a pass ran");
    assert_eq!(sm.num_of("deleted"), Some(1.0), "{sm:?}");
    assert!(!old.exists() || !leftover.exists());
    let _ = fs::remove_dir_all(&r.root);
}

#[test]
fn a_busy_mac_skips_and_max_wait_runs_it_starved() {
    let r = rig("busy");
    let old = r.home.join("git/old/target");
    target(&old, 20 * DAY);
    let busy = |_: bool| Readings {
        builders: Some(vec!["rustc".into()]),
        ..calm(500 * GB)
    };
    assert!(tick(&r, &busy).is_none());
    assert!(old.is_dir());
    let st = auto_state(&r);
    assert_eq!(
        st.str_of("skip").as_deref(),
        Some("rustc is running"),
        "{st:?}"
    );
    assert!(
        st.num_of("wait_since_ms").unwrap() > 0.0,
        "the wait is counted"
    );
    // On battery a busy Mac never runs, however long it waited.
    let waited = now_ms() - 25 * 3600 * 1000;
    set_state(&r, &format!("{{\"wait_since_ms\":{waited}}}"));
    let batt = |_: bool| Readings {
        ac: Some(false),
        ..busy(false)
    };
    assert!(tick(&r, &batt).is_none());
    assert!(old.is_dir());
    // After 24 hours of waiting, on AC: it runs, and the record says starved.
    set_state(&r, &format!("{{\"wait_since_ms\":{waited}}}"));
    let sm = tick(&r, &busy).expect("a starved pass");
    assert_eq!(
        sm.field("starved").and_then(Value::as_bool),
        Some(true),
        "{sm:?}"
    );
    assert!(!old.exists());
    assert!(records(&r)
        .iter()
        .any(|l| l.field("starved").and_then(Value::as_bool) == Some(true)));
    // The Mac goes to battery after the first delete of a starved pass: the pass stops.
    let (b, c) = (r.home.join("git/b/target"), r.home.join("git/c/target"));
    target(&b, 20 * DAY);
    target(&c, 21 * DAY);
    set_state(&r, &format!("{{\"wait_since_ms\":{waited}}}"));
    let sm = tick(&r, &|_| Readings {
        ac: Some(b.exists() && c.exists()),
        ..busy(false)
    })
    .expect("a starved pass");
    assert_eq!(
        sm.str_of("stopped").as_deref(),
        Some("contention rose: on battery"),
        "{sm:?}"
    );
    assert!(b.exists() ^ c.exists(), "exactly one went");
    let _ = fs::remove_dir_all(&r.root);
}

#[test]
fn contention_that_rises_after_the_first_delete_stops_the_pass() {
    let r = rig("rise");
    let a = r.home.join("git/a/target");
    let b = r.home.join("git/b/target");
    target(&a, 20 * DAY);
    target(&b, 21 * DAY);
    let deletes = r.root.join("state/disk/deletes.jsonl");
    // Busy as soon as one delete is recorded.
    let read = |_: bool| {
        let done = fs::read_to_string(&deletes).unwrap_or_default();
        if done.contains("\"state\":\"deleted\"") {
            Readings {
                input_idle_s: Some(3),
                ..calm(500 * GB)
            }
        } else {
            calm(500 * GB)
        }
    };
    let sm = tick(&r, &read).unwrap();
    assert_eq!(sm.num_of("deleted"), Some(1.0), "{sm:?}");
    assert!(
        sm.str_of("stopped").unwrap().starts_with("contention rose"),
        "{sm:?}"
    );
    assert!(a.exists() ^ b.exists(), "exactly one went");
    let _ = fs::remove_dir_all(&r.root);
}

/// Sizing the candidates takes time: the gate is judged again before the first delete too. A pass that it stops there did
/// not use its turn, and the next tick runs it.
#[test]
fn power_lost_before_the_first_delete_stops_the_pass_and_keeps_its_turn() {
    let r = rig("first");
    let old = r.home.join("git/old/target");
    target(&old, 20 * DAY);
    let n = std::cell::Cell::new(0);
    // On AC for the readings that open the pass (the volume, the gate, the gate with the disk IO), then on battery.
    let read = |_: bool| {
        n.set(n.get() + 1);
        Readings {
            ac: Some(n.get() <= 3),
            ..calm(500 * GB)
        }
    };
    let sm = tick(&r, &read);
    assert!(old.is_dir(), "{sm:?}");
    assert!(sm.is_none(), "{sm:?}");
    assert!(n.get() > 3, "the pass read again");
    let st = auto_state(&r);
    assert_eq!(st.str_of("skip").as_deref(), Some("on battery"), "{st:?}");
    let sm = tick(&r, &|_| calm(500 * GB)).expect("the next tick runs it");
    assert_eq!(sm.num_of("deleted"), Some(1.0), "{sm:?}");
    let _ = fs::remove_dir_all(&r.root);
}

/// The free space cannot be read before the first delete: the pass did nothing, so it keeps its turn and its wait.
#[test]
fn free_space_unknown_before_the_first_delete_keeps_the_turn() {
    let r = rig("unknown");
    let old = r.home.join("git/old/target");
    target(&old, 20 * DAY);
    let waited = now_ms() - 3 * 3600 * 1000;
    set_state(&r, &format!("{{\"wait_since_ms\":{waited}}}"));
    let n = std::cell::Cell::new(0);
    let read = |_: bool| {
        n.set(n.get() + 1);
        let c = calm(500 * GB);
        Readings {
            disk: c.disk.filter(|_| n.get() <= 3),
            ..c
        }
    };
    assert!(tick(&r, &read).is_none(), "no pass ran");
    assert!(old.is_dir() && n.get() > 3);
    let st = auto_state(&r);
    assert_eq!(st.num_of("wait_since_ms"), Some(waited as f64), "{st:?}");
    let sm = tick(&r, &|_| calm(500 * GB)).expect("the next tick runs it");
    assert_eq!(sm.num_of("deleted"), Some(1.0), "{sm:?}");
    let _ = fs::remove_dir_all(&r.root);
}

/// How many `disk.auto` events have this decision.
fn decisions(r: &Rig, what: &str) -> usize {
    let mark = format!("\"decision\":\"{what}\"");
    fs::read_dir(r.root.join("state/events/helperd"))
        .unwrap()
        .flatten()
        .map(|e| fs::read_to_string(e.path()).unwrap())
        .map(|t| t.lines().filter(|l| l.contains(&mark)).count())
        .sum()
}

/// A Mac that gets busy while each pass sizes its candidates: one `skip` event for the reason and no `run`, and the
/// wait for a quiet Mac counts. The pass that deletes says `run` once.
#[test]
fn a_pass_that_never_starts_says_so_once_and_its_wait_counts() {
    let r = rig("run-event");
    let old = r.home.join("git/old/target");
    target(&old, 20 * DAY);
    for _ in 0..3 {
        let n = std::cell::Cell::new(0);
        let read = |_: bool| {
            n.set(n.get() + 1);
            Readings {
                builders: Some(if n.get() > 3 {
                    vec!["rustc".into()]
                } else {
                    vec![]
                }),
                ..calm(500 * GB)
            }
        };
        assert!(tick(&r, &read).is_none(), "no pass ran");
    }
    assert_eq!((decisions(&r, "run"), decisions(&r, "skip")), (0, 1));
    let since = auto_state(&r).num_of("wait_since_ms");
    assert!(since.is_some_and(|x| x > 0.0), "{since:?}");
    tick(&r, &|_| calm(500 * GB)).expect("a pass ran");
    assert_eq!((decisions(&r, "run"), decisions(&r, "done")), (1, 1));
    // A pass with nothing to delete says both too.
    set_state(&r, "{}");
    tick(&r, &|_| calm(500 * GB)).expect("a pass ran");
    assert_eq!((decisions(&r, "run"), decisions(&r, "done")), (2, 2));
    let _ = fs::remove_dir_all(&r.root);
}

/// A pass that finds a person's cleanup running keeps its turn and the time it has waited: the next tick runs it.
#[test]
fn a_pass_that_could_not_start_keeps_its_turn_and_its_wait() {
    let r = rig("turn");
    let old = r.home.join("git/old/target");
    target(&old, 20 * DAY);
    let busy = |_: bool| Readings {
        builders: Some(vec!["rustc".into()]),
        ..calm(500 * GB)
    };
    let waited = now_ms() - 25 * 3600 * 1000;
    set_state(&r, &format!("{{\"wait_since_ms\":{waited}}}"));
    let lock = r.ctx.try_app_lock("disk", "t_1", "disk.clean").unwrap();
    assert!(tick(&r, &busy).is_none(), "no pass ran");
    let st = auto_state(&r);
    assert_eq!(
        st.str_of("skip").as_deref(),
        Some("a disk cleanup is running"),
        "{st:?}"
    );
    assert_eq!(st.num_of("wait_since_ms"), Some(waited as f64), "{st:?}");
    drop(lock);
    let sm = tick(&r, &busy).expect("the next tick runs it");
    assert_eq!(sm.num_of("deleted"), Some(1.0), "{sm:?}");
    // This one did run: the turn is used and the wait starts again.
    assert_eq!(auto_state(&r).num_of("wait_since_ms"), Some(0.0));
    assert!(tick(&r, &busy).is_none());
    let _ = fs::remove_dir_all(&r.root);
}

/// Past its mark a pass that started low goes on under the ordinary rules: on a calm Mac, with the disk IO read for
/// them, to its last candidate.
#[test]
fn a_low_pass_that_reaches_its_mark_goes_on_while_the_mac_is_calm() {
    let r = rig("mark");
    let a = r.home.join("git/a/target");
    let b = r.home.join("git/b/target");
    target(&a, 20 * DAY);
    target(&b, 21 * DAY);
    let sm = tick(&r, &|io| {
        let one_went = !(a.exists() && b.exists());
        Readings {
            io_mbs: io.then_some(1.0),
            ..calm(if one_went { 500 * GB } else { 30 * GB })
        }
    })
    .unwrap();
    assert_eq!(sm.str_of("band").as_deref(), Some("low"), "{sm:?}");
    assert_eq!(
        sm.str_of("stopped").as_deref(),
        Some("nothing more to delete"),
        "{sm:?}"
    );
    assert!(!a.exists() && !b.exists());
    let _ = fs::remove_dir_all(&r.root);
}

#[test]
fn a_cargo_lock_taken_before_the_delete_keeps_the_dir() {
    let r = rig("lock");
    let old = r.home.join("git/old/target");
    target(&old, 20 * DAY);
    let held = cargo_target::hold(&old).unwrap();
    let sm = tick(&r, &|_| calm(500 * GB)).unwrap();
    assert_eq!(sm.num_of("deleted"), Some(0.0), "{sm:?}");
    assert!(old.is_dir());
    let kept = records(&r)
        .into_iter()
        .find(|l| l.str_of("state").as_deref() == Some("kept"))
        .unwrap_or_else(|| panic!("{:?}", records(&r)));
    assert!(
        kept.str_of("kept").unwrap().contains("is locked"),
        "{kept:?}"
    );
    drop(held);
    let _ = fs::remove_dir_all(&r.root);
}

#[test]
fn the_caps_bound_a_pass_and_an_over_cap_place_is_proposed() {
    let r = rig("caps");
    let old = r.home.join("git/old/target");
    target(&old, 20 * DAY);
    let day_kb = 300 * GB / 1024;
    // The day cap leaves 1 KiB: the place (about 64 KiB) is proposed, not deleted.
    set_state(
        &r,
        &format!("{{\"recent\":[[{},{}]]}}", now_ms(), day_kb - 1),
    );
    let sm = tick(&r, &|_| calm(500 * GB)).unwrap();
    assert_eq!(sm.num_of("deleted"), Some(0.0));
    let p = sm.field("proposed").and_then(Value::as_arr).unwrap();
    assert_eq!(p.len(), 1, "{sm:?}");
    assert!(records(&r)
        .iter()
        .any(|l| l.str_of("state").as_deref() == Some("proposed")));
    assert!(old.is_dir());
    // The cap spent: the pass stops before any delete.
    set_state(&r, &format!("{{\"recent\":[[{},{}]]}}", now_ms(), day_kb));
    let sm = tick(&r, &|_| calm(500 * GB)).unwrap();
    assert_eq!(
        sm.str_of("stopped").as_deref(),
        Some("the run or day cap is spent"),
        "{sm:?}"
    );
    assert!(old.is_dir());
    let _ = fs::remove_dir_all(&r.root);
}

#[test]
fn an_unwritable_intent_line_deletes_nothing() {
    let r = rig("intent");
    let old = r.home.join("git/old/target");
    target(&old, 20 * DAY);
    fs::create_dir_all(r.root.join("state/disk/deletes.jsonl")).unwrap();
    let sm = tick(&r, &|_| calm(500 * GB)).unwrap();
    assert!(
        sm.str_of("stopped")
            .unwrap()
            .starts_with("cannot record the delete"),
        "{sm:?}"
    );
    assert!(old.is_dir());
    let _ = fs::remove_dir_all(&r.root);
}

#[test]
fn a_held_gain_goes_on_when_space_is_plenty_and_stops_when_low() {
    // The volume never gains (a snapshot holds every block).
    for (free, left) in [(500 * GB, 0usize), (30 * GB, 1usize)] {
        let r = rig(&format!("gain{left}"));
        let a = r.home.join("git/a/target");
        let b = r.home.join("git/b/target");
        target(&a, 20 * DAY);
        target(&b, 21 * DAY);
        let sm = tick(&r, &|_| calm(free)).unwrap();
        let stays = [&a, &b].iter().filter(|p| p.exists()).count();
        assert_eq!(stays, left, "free {free}: {sm:?}");
        let held: Vec<bool> = records(&r)
            .iter()
            .filter(|l| l.str_of("state").as_deref() == Some("deleted"))
            .map(|l| l.field("held").and_then(Value::as_bool) == Some(true))
            .collect();
        assert!(!held.is_empty() && held.iter().all(|h| *h), "{held:?}");
        if left == 1 {
            assert!(sm.str_of("stopped").unwrap().contains("snapshot"), "{sm:?}");
            // The wait holds at critical too, when the next urgent pass is due.
            let until = auto_state(&r).num_of("held_until_ms").unwrap();
            set_state(&r, &format!("{{\"held_until_ms\":{until}}}"));
            assert!(tick(&r, &|_| calm(2 * GB)).is_none(), "no pass runs");
            assert_eq!([&a, &b].iter().filter(|p| p.exists()).count(), 1);
        }
        let _ = fs::remove_dir_all(&r.root);
    }
}

/// A damaged file of the owner's choices is not an empty one: no pass and no clean deletes, a change of it is refused,
/// and the file stays as it is for a repair.
#[test]
fn a_damaged_file_of_choices_stops_every_delete_and_its_own_write() {
    use bold_helperd::policy::Proof;
    let set_pref = |r: &Rig| {
        let p = bold_helperd::prefs::spec("disk.daily-report").unwrap();
        let done = bold_helperd::prefs::set(&r.ctx.cfg.state, &p, "off", "t");
        done.err().map(|e| e.to_string())
    };
    let set_mark = |r: &Rig| {
        let path = r.home.join("git/old/target");
        let place = bold_helperd::diskbase::place_id("target", "old", &path);
        let args = json::obj(vec![
            ("place", json::s(&place)),
            ("mark", json::s("expendable")),
        ]);
        let (_, e) = bold_helperd::marks::set(&r.ctx, &args, Proof::None, false);
        e.error
    };
    let set_rubric = |r: &Rig| {
        let v = json::parse("{\"v\":1}").unwrap();
        bold_helperd::rubric::set(&r.ctx.cfg.state, None, &v, "person", 1).err()
    };
    type Write<'a> = &'a dyn Fn(&Rig) -> Option<String>;
    let rows: [(&str, &str, Write); 4] = [
        ("decisions.json", "{\"prefs\":", &set_pref),
        ("marks.json", "{\"marks\":", &set_mark),
        // One row that nobody can read: it could be a `keep`.
        ("marks.json", "{\"marks\":[{\"mark\":\"keep\"}]}", &set_mark),
        ("rubric.json", "{\"rules\":", &set_rubric),
    ];
    for (file, text, write) in rows {
        let r = rig("damaged");
        let old = r.home.join("git/old/target");
        target(&old, 20 * DAY);
        fs::create_dir_all(r.root.join("state/disk")).unwrap();
        let dir = if file == "decisions.json" {
            "state"
        } else {
            "state/disk"
        };
        let path = r.root.join(dir).join(file);
        fs::write(&path, text).unwrap();
        tick(&r, &|_| calm(2 * GB));
        assert!(old.is_dir(), "{file}: a pass deleted it");
        // A person's clean does not go by the rubric.
        if file != "rubric.json" {
            let (_, e) = disk::clean(&r.ctx, "build-output", None, None, false, Proof::None, "t");
            assert!(e.error.is_some_and(|e| e.contains(file)), "{file}");
            assert!(old.is_dir(), "{file}: a clean deleted it");
        }
        let why = write(&r).unwrap_or_else(|| panic!("{file}: written over"));
        assert!(why.contains(file) && why.contains("repair"), "{why}");
        assert_eq!(fs::read_to_string(&path).unwrap(), text, "{file}");
        let _ = fs::remove_dir_all(&r.root);
    }
}

/// An Xcode DerivedData project with its `info.plist` naming `ws`, the two parts that go and one that stays.
fn derived(dir: &Path, ws: &Path, ago: u64) {
    for part in [
        "Build/Products",
        "Index.noindex/DataStore",
        "SourcePackages/checkouts",
        "Logs/Build",
    ] {
        fs::create_dir_all(dir.join(part)).unwrap();
    }
    fs::write(dir.join("Build/Products/app.o"), vec![1u8; 32 * 1024]).unwrap();
    fs::write(
        dir.join("info.plist"),
        format!(
            "<?xml version=\"1.0\"?>\n<plist version=\"1.0\"><dict>\n<key>WorkspacePath</key>\n<string>{}</string>\n</dict></plist>\n",
            ws.display()
        ),
    )
    .unwrap();
    age(dir, ago);
}

#[test]
fn derived_data_goes_per_project_and_only_its_build_and_index() {
    let r = rig("derived");
    let dd = r.home.join("Library/Developer/Xcode/DerivedData");
    let ws = r.home.join("git/app/App.xcodeproj");
    fs::create_dir_all(&ws).unwrap();
    let old = dd.join("App-abc");
    let gone = dd.join("Gone-def");
    let fresh = dd.join("Fresh-ghi");
    derived(&old, &ws, 20 * DAY);
    derived(&gone, &r.home.join("git/gone/Gone.xcodeproj"), 2 * DAY);
    derived(&fresh, &ws, 0);
    fs::create_dir_all(dd.join("ModuleCache.noindex/x")).unwrap();
    // The report keeps one DerivedData place: the projects are listed only for the automatic cleanup.
    let rep = bold_helperd::disk::work(&bold_helperd::disk::Work::new(
        bold_helperd::disk::Op::Report,
        r.home.clone(),
    ));
    let text = json::to_string(&rep);
    assert!(!text.contains("\"derived-"), "{text}");
    let sm = tick(&r, &|_| calm(500 * GB)).unwrap();
    assert_eq!(sm.num_of("deleted"), Some(2.0), "{sm:?} {:?}", records(&r));
    for p in [&old, &gone] {
        assert!(
            !p.join("Build").exists() && !p.join("Index.noindex").exists(),
            "{}",
            p.display()
        );
        assert!(p.join("SourcePackages/checkouts").is_dir() && p.join("info.plist").is_file());
    }
    assert!(
        fresh.join("Build/Products/app.o").is_file(),
        "a project used now stays"
    );
    assert!(dd.join("ModuleCache.noindex/x").is_dir());
    let rules: Vec<String> = records(&r)
        .iter()
        .filter(|l| l.str_of("state").as_deref() == Some("deleted"))
        .map(|l| {
            format!(
                "{} {}",
                l.str_of("kind").unwrap(),
                l.str_of("rule").unwrap()
            )
        })
        .collect();
    assert!(
        rules.contains(&"derived CW4".to_string()) && rules.contains(&"derived CW2".to_string()),
        "{rules:?}"
    );
    let _ = fs::remove_dir_all(&r.root);
}

/// A `node_modules` beside its `package.json`, with npm's record, last installed `ago` seconds ago.
fn node(proj: &Path, ago: u64) {
    fs::create_dir_all(proj.join("node_modules/left-pad")).unwrap();
    fs::write(proj.join("package.json"), "{\"name\":\"demo\"}").unwrap();
    fs::write(proj.join("node_modules/.package-lock.json"), "{}").unwrap();
    fs::write(
        proj.join("node_modules/left-pad/index.js"),
        vec![b'x'; 16 * 1024],
    )
    .unwrap();
    age(proj, ago);
}

#[test]
fn node_modules_goes_only_by_an_orphan_or_a_lane_and_never_by_age_or_low_space() {
    let r = rig("node");
    // Its worktree's git dir is gone (CW2), idle 4 days.
    let gone = r.home.join("git/lane-gone");
    fs::create_dir_all(&gone).unwrap();
    fs::write(
        gone.join(".git"),
        format!("gitdir: {}\n", r.home.join("no-such-gitdir").display()),
    )
    .unwrap();
    node(&gone, 4 * DAY);
    // Idle 30 days with no git: CW4 would take a cargo dir, never node_modules.
    let old = r.home.join("git/oldproj");
    node(&old, 30 * DAY);
    // Even with free space low (the urgent rules), only the orphan goes.
    let sm = tick(&r, &|_| calm(30 * GB)).unwrap();
    assert_eq!(sm.num_of("deleted"), Some(1.0), "{sm:?} {:?}", records(&r));
    assert!(!gone.join("node_modules").exists());
    assert!(gone.join("package.json").is_file());
    assert!(
        old.join("node_modules/left-pad/index.js").is_file(),
        "node_modules is never taken by age"
    );
    let rec = records(&r)
        .into_iter()
        .find(|l| l.str_of("state").as_deref() == Some("deleted"))
        .unwrap();
    assert_eq!(rec.str_of("kind").as_deref(), Some("node"));
    assert_eq!(rec.str_of("rule").as_deref(), Some("CW2"));
    let _ = fs::remove_dir_all(&r.root);
}

/// Only a person starts a tool's own prune: no automatic pass runs one, not in any mode, not in any band, not with an
/// `expendable` mark on it, and not by an auto rule of the owner's rubric. Each is a proposal that says what goes. The
/// control in each pass is a dead cargo target, which goes.
#[test]
fn no_automatic_pass_reaches_a_native_prune() {
    use std::os::unix::fs::PermissionsExt;
    for mode in ["clear-wins", "idle", "propose", "off"] {
        for free in [500, 60, 30, 3] {
            for pushed in [false, true] {
                let r = rig(&format!("native-{mode}-{free}-{pushed}"));
                let ran = r.root.join("ran");
                let mut marks = Vec::new();
                for n in disk::NATIVE {
                    let exe = match n.exes[0].strip_prefix("~/") {
                        Some(x) => r.home.join(x),
                        None => r.root.join("state/test-tool-root").join(&n.exes[0][1..]),
                    };
                    fs::create_dir_all(exe.parent().unwrap()).unwrap();
                    let text = format!("#!/bin/sh\necho \"$0 $*\" >> '{}'\n", ran.display());
                    fs::write(&exe, text).unwrap();
                    fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
                    let cache = r.home.join(n.rel);
                    fs::create_dir_all(cache.join("x")).unwrap();
                    age(&cache, 40 * DAY);
                    marks.push(format!(
                        "{{\"place\":\"{}\",\"path\":\"{}\",\"class\":\"caches\",\"mark\":\"expendable\",\
                         \"by\":\"person\",\"proof\":\"tty\",\"at_ms\":1}}",
                        n.id,
                        cache.display()
                    ));
                }
                let dead = r.home.join("git/old/target");
                target(&dead, 30 * DAY);
                fs::write(
                    r.root.join("state/decisions.json"),
                    format!("{{\"prefs\":{{\"autoclean.mode\":\"{mode}\",\"autoclean.urgent\":\"rank\"}}}}"),
                )
                .unwrap();
                set_state(&r, "{}");
                if pushed {
                    let marks = format!("{{\"marks\":[{}]}}", marks.join(","));
                    fs::write(r.root.join("state/disk/marks.json"), marks).unwrap();
                    fs::write(
                        r.root.join("state/disk/rubric.json"),
                        r#"{"v":1,"rev":1,"rules":[{"when":{"kind":"native"},"then":"auto","why":"all prunes"}]}"#,
                    )
                    .unwrap();
                }
                tick(&r, &|_| calm(free * GB));
                let deletes = mode == "clear-wins" || mode == "idle";
                // The real `ps` and `lsof` see the whole Mac: a process that opens the control target at that moment
                // (seen once on a busy Mac) rightly keeps it. Then the next pass takes it.
                for _ in 0..3 {
                    let busy = |l: &Value| l.str_of("kept").is_some_and(|k| k.contains("in use"));
                    if !deletes || !dead.exists() || !records(&r).iter().any(busy) {
                        break;
                    }
                    set_state(&r, "{}");
                    tick(&r, &|_| calm(free * GB));
                }
                let at = format!("{mode}, {free} GB, pushed {pushed}: {:?}", records(&r));
                assert!(!ran.exists(), "{at}");
                assert_eq!(dead.exists(), !deletes, "{at}");
                assert!(
                    records(&r)
                        .iter()
                        .all(|l| l.str_of("kind").as_deref() == Some("cargo")),
                    "{at}"
                );
                if mode != "off" {
                    let t = fs::read_to_string(r.root.join("state/disk/proposals.json")).unwrap();
                    let v = json::parse(&t).unwrap();
                    let all = v.field("candidates").and_then(Value::as_arr).unwrap();
                    for n in disk::NATIVE {
                        let c = all
                            .iter()
                            .find(|c| c.str_of("place").as_deref() == Some(n.id))
                            .unwrap_or_else(|| panic!("{}: {at}", n.id));
                        assert_eq!(c.str_of("verdict").as_deref(), Some("propose"));
                        assert_eq!(c.str_of("why"), Some(n.text()));
                    }
                }
                let _ = fs::remove_dir_all(&r.root);
            }
        }
    }
}
