//! `boldos compute`: what each of the owner's Macs is, and which one fits a job (docs/parts/compute.md). Read only: it starts
//! nothing, books nothing and changes nothing on any Mac.
//!
//! A sheet is one file, `<name>.json`, in the owner's compute folder: `about` in the owner's words, and typed rules. The facts
//! are measured by `compute_facts.sh`, here or over the owner's own ssh, and the last ones are kept in `facts/<name>.json`.
//! A rule wins over a fact, and what cannot be read counts as "not available".

use crate::child::fail;
use crate::table::table;
use crate::{dirs, plain_text};
use bold_proto::envelope::Envelope;
use bold_proto::json::{self, arr, b, n, obj, opt_s, s, Value};
use bold_proto::{fsx, time, ExitCode};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const USAGE: &str = "usage: boldos compute [--json] | boldos compute facts [--json] | \
boldos compute where --kind KIND [--hours N] [--ram GB] [--disk GB] [--needs A,B] [--json]";
const FACTS: &str = include_str!("compute_facts.sh");
/// A Mac that does not answer in this time is not available.
const READ_LIMIT: Duration = Duration::from_secs(25);
const MAX_OUTPUT: u64 = 64 * 1024;
const GB: f64 = 1e9;
/// macOS runs two macOS VMs at most.
const VM_SLOTS: f64 = 2.0;
/// The `ssh` of the sheet of this Mac.
const LOCAL: &str = "local";
/// A sheet with no `order` comes after those with a low one.
const ORDER: f64 = 50.0;

/// A kind of job: how long it takes when the caller does not say, and if it may be lost and run again.
struct Kind {
    name: &'static str,
    hours: f64,
    again: bool,
}
const fn kind(name: &'static str, hours: f64, again: bool) -> Kind {
    Kind { name, hours, again }
}
const KINDS: [Kind; 8] = [
    kind("build", 1.0, true),
    kind("gate", 1.0, true),
    kind("test", 1.0, true),
    kind("vm-test", 2.0, true),
    kind("batch", 4.0, true),
    kind("release-test", 3.0, false),
    kind("rig", 8.0, false),
    kind("soak", 72.0, false),
];

/// Every key a sheet may have. An unknown one is an error: a misspelled rule must not read as "no rule".
const KEYS: [&str; 13] = [
    "about",
    "ssh",
    "available",
    "good_for",
    "never",
    "can_leave",
    "needs_power",
    "reserve_ram_gb",
    "reserve_disk_gb",
    "disks",
    "tags",
    "order",
    "draft",
];

struct Sheet {
    name: String,
    v: Value,
}

struct Job {
    kind: &'static Kind,
    hours: f64,
    ram: f64,
    disk: f64,
    needs: Vec<String>,
}

/// The facts of one Mac: when they were read (epoch ms), if that was now, and the values.
#[derive(Clone)]
struct Facts {
    at: i64,
    fresh: bool,
    v: Value,
}

/// `HH:MM` in minutes.
fn minutes(t: &str) -> Option<f64> {
    let (h, m) = t.split_once(':')?;
    let part = |x: &str, max: u32| {
        (x.len() == 2)
            .then(|| x.parse::<u32>().ok())
            .flatten()
            .filter(|v| *v < max)
    };
    Some(f64::from(part(h, 24)? * 60 + part(m, 60)?))
}

/// `always`, `never`, or `22:00-08:30` in that Mac's own time.
fn window(text: &str) -> Option<(f64, f64)> {
    let (from, to) = text.split_once('-')?;
    Some((minutes(from)?, minutes(to)?)).filter(|(a, z)| a != z)
}

/// Can `host` be given to ssh as a host: never an option, no shell sign.
fn host_ok(host: &str) -> bool {
    host.starts_with(|c: char| c.is_ascii_alphanumeric())
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-@".contains(c))
}

fn words(v: &Value, k: &str) -> Vec<String> {
    v.items(k)
        .filter_map(|x| x.as_str().map(str::to_string))
        .collect()
}

impl Sheet {
    fn parse(name: &str, text: &str) -> Result<Sheet, String> {
        let v = json::parse(text)?;
        let keys = v.as_obj().ok_or("not a JSON object")?;
        if let Some((k, _)) = keys.iter().find(|(k, _)| !KEYS.contains(&k.as_str())) {
            return Err(format!("unknown key '{k}' (known: {})", KEYS.join(", ")));
        }
        for (k, x) in keys {
            let list = || {
                x.as_arr()
                    .is_some_and(|a| a.iter().all(|i| i.as_str().is_some()))
            };
            let good = match k.as_str() {
                "about" => x.as_str().is_some(),
                "ssh" => x.as_str().is_some_and(host_ok),
                "available" => x
                    .as_str()
                    .is_some_and(|t| t == "always" || t == "never" || window(t).is_some()),
                "good_for" | "never" => {
                    list()
                        && words(&v, k)
                            .iter()
                            .all(|w| KINDS.iter().any(|d| d.name == w))
                }
                "disks" | "tags" => list(),
                "draft" => list() && words(&v, k).iter().all(|w| KEYS.contains(&w.as_str())),
                "can_leave" | "needs_power" => x.as_bool().is_some(),
                _ => x.as_f64().is_some_and(|d| d >= 0.0),
            };
            if !good {
                return Err(format!("'{k}' has a value that BoldOS does not know"));
            }
        }
        Ok(Sheet {
            name: name.to_string(),
            v,
        })
    }

    fn text(&self, k: &str) -> Option<String> {
        self.v.str_of(k)
    }

    /// The words of a rule that opens something, a tag or a disk. A draft of it opens nothing.
    fn confirmed(&self, k: &str) -> Vec<String> {
        if self.confirmed_no(k) {
            return vec![];
        }
        words(&self.v, k)
    }

    /// An ssh host that the owner has not confirmed: BoldOS does not log in there.
    fn ssh_draft(&self) -> bool {
        self.text("ssh").is_some() && self.confirmed_no("ssh")
    }

    /// The host to log in to; None is this Mac. `sheets` lets no lent sheet through that does not say which.
    fn host(&self) -> Option<String> {
        self.text("ssh").filter(|h| h != LOCAL)
    }

    fn confirmed_no(&self, k: &str) -> bool {
        words(&self.v, "draft").iter().any(|d| d == k)
    }

    fn never(&self) -> bool {
        self.text("available").as_deref() == Some("never")
    }

    /// The owner's word on when this Mac is free. A draft can only take a Mac away: a drafted `never` counts, a drafted
    /// `always` or window does not.
    fn available(&self) -> Result<String, String> {
        let draft = self.confirmed_no("available");
        match self.text("available") {
            Some(a) if a == "never" => Err("its owner does not lend it (available: never)".into()),
            Some(a) if !draft => Ok(a),
            Some(_) => {
                Err("the owner has not confirmed when it is free (available is a draft)".into())
            }
            None => Err("the sheet does not say when it is free (available)".into()),
        }
    }
}

/// `fit`: the volume the job would use, or the one rule or fact that excludes this Mac.
fn fit(sheet: &Sheet, facts: Option<&Facts>, job: &Job) -> Result<String, String> {
    // The rules first: they hold also when the Mac does not answer.
    let available = sheet.available()?;
    let kind = job.kind.name;
    if words(&sheet.v, "never").iter().any(|k| k == kind) {
        return Err(format!("never for {kind}"));
    }
    if sheet.v.get("good_for").is_some() && !words(&sheet.v, "good_for").iter().any(|k| k == kind) {
        return Err(format!("{kind} is not in good_for"));
    }
    if sheet.v.is("can_leave") && !job.kind.again {
        return Err(format!(
            "it can leave at any moment, and a {kind} cannot be run again"
        ));
    }
    if sheet.ssh_draft() {
        return Err("the owner has not confirmed its ssh host (ssh is a draft)".into());
    }
    let facts = facts
        .filter(|f| f.fresh)
        .ok_or("it does not answer now, so it is not available")?;
    let f = &facts.v;
    if let Some((from, to)) = window(&available) {
        let now = f
            .str_of("time")
            .and_then(|t| minutes(&t))
            .ok_or("its clock cannot be read")?;
        const DAY: f64 = 24.0 * 60.0;
        let left = (to - now).rem_euclid(DAY);
        if (now - from).rem_euclid(DAY) >= (to - from).rem_euclid(DAY) {
            return Err(format!(
                "free {available} only, and it is {} there",
                hhmm(now)
            ));
        }
        if job.hours * 60.0 > left {
            return Err(format!(
                "free {available} only: {} h are left, the job takes {} h",
                short(left / 60.0),
                short(job.hours)
            ));
        }
    }
    let power = f.str_of("power");
    if sheet.v.is("needs_power") && power.as_deref() != Some("ac") {
        return Err("it is not on mains power".into());
    }
    let tags = tags(sheet, f);
    if let Some(need) = job.needs.iter().find(|x| !tags.contains(x)) {
        return Err(format!("it does not have {need}"));
    }
    if kind == "vm-test" {
        if f.str_of("os").as_deref() != Some("macos") {
            return Err("it runs no macOS VM".into());
        }
        if f.str_of("arch").as_deref() != Some("arm64") {
            return Err("it runs no macOS VM: that needs Apple silicon".into());
        }
        let used = f.num_of("macos_vms").ok_or("its VMs cannot be counted")?;
        if used >= VM_SLOTS {
            return Err("two macOS VMs run there already".into());
        }
    }
    let ram = f.num_of("ram_bytes").ok_or("its memory cannot be read")? / GB
        - sheet.v.num_of("reserve_ram_gb").unwrap_or(0.0);
    if job.ram > ram {
        return Err(format!(
            "{} GB of memory at most, the job needs {}",
            short(ram),
            short(job.ram)
        ));
    }
    let keep = sheet.v.num_of("reserve_disk_gb").unwrap_or(0.0);
    let allowed = sheet.confirmed("disks");
    // A job may use the startup disk, and another volume only when the sheet names it.
    let best = f
        .items("volumes")
        .filter(|v| {
            let at = v.str_of("mount").unwrap_or_default();
            if allowed.is_empty() {
                startup(&at)
            } else {
                allowed.contains(&at)
            }
        })
        .filter_map(|v| Some((v.num_of("free_bytes")? / GB - keep, v)))
        .max_by(|a, z| a.0.total_cmp(&z.0))
        .ok_or("its disks cannot be read")?;
    if best.0 <= 0.0 {
        return Err(format!(
            "{} GB free, and its owner keeps {}",
            short(best.0 + keep),
            short(keep)
        ));
    }
    if job.disk > best.0 {
        let after = if keep > 0.0 { " after its reserve" } else { "" };
        return Err(format!(
            "{} GB free at most{after}, the job needs {}",
            short(best.0),
            short(job.disk)
        ));
    }
    Ok(volume_line(best.1))
}

fn startup(mount: &str) -> bool {
    mount == "/" || mount == "/System/Volumes/Data"
}

/// What a `--needs` word can name: from the facts, and the owner's own `tags`.
fn tags(sheet: &Sheet, f: &Value) -> Vec<String> {
    let mut t = sheet.confirmed("tags");
    let os = f.str_of("os");
    t.extend(os.clone());
    t.extend(f.str_of("arch"));
    for k in ["xcode", "rust", "node"] {
        t.extend(f.str_of(k).map(|_| k.to_string()));
    }
    if let Some(sip @ ("on" | "off")) = f.str_of("sip").as_deref() {
        t.push(format!("sip-{sip}"));
    }
    if let Some(v) = f.str_of("macos") {
        // 27.3.1 is macos-27, macos-27.3 and macos-27.3.1.
        t.extend(
            v.match_indices('.')
                .map(|(i, _)| format!("macos-{}", &v[..i])),
        );
        t.push(format!("macos-{v}"));
    }
    t
}

fn hhmm(m: f64) -> String {
    format!("{:02}:{:02}", (m / 60.0) as u32, (m % 60.0) as u32)
}

/// 12, 1.5 or 10.5: a whole number, or one decimal.
fn short(x: f64) -> String {
    if x >= 100.0 || x.fract() == 0.0 {
        format!("{x:.0}")
    } else {
        format!("{x:.1}")
    }
}

fn volume_line(v: &Value) -> String {
    let mount = v.str_of("mount").unwrap_or_default();
    let mut line = if startup(&mount) {
        "startup disk".to_string()
    } else {
        mount
    };
    line.push_str(&format!(
        ", {} GB free",
        short(v.num_of("free_bytes").unwrap_or(0.0) / GB)
    ));
    match v.str_of("encrypted").as_deref() {
        Some("yes") => {}
        Some("no") => line.push_str(", not encrypted: no keys or private data"),
        _ => line.push_str(", encryption not known: no keys or private data"),
    }
    if v.str_of("owners").as_deref() == Some("off") {
        line.push_str(", file owners off: no test about owners or root files");
    }
    line
}

/// The lines of `compute_facts.sh`. Another Mac's answer is data: only known keys are kept, and the last line must be there.
fn parse_facts(text: &str) -> Result<Value, String> {
    const TEXT: [&str; 12] = [
        "time",
        "os",
        "arch",
        "macos",
        "build",
        "chip",
        "sip",
        "power",
        "xcode",
        "rust",
        "node",
        "low_power",
    ];
    const NUMBER: [&str; 5] = ["cores", "ram_bytes", "load1", "battery", "macos_vms"];
    let mut v = obj(vec![]);
    let mut volumes = vec![];
    let mut whole = false;
    for line in text.lines() {
        let Some((k, x)) = line.split_once('=') else {
            continue;
        };
        let x = plain_text(x);
        if TEXT.contains(&k) && x.len() <= 100 {
            v.set(k, s(&x));
        } else if NUMBER.contains(&k) {
            if let Some(d) = x.parse::<f64>().ok().filter(|d| d.is_finite() && *d >= 0.0) {
                v.set(k, n(d));
            }
        } else if k == "volume" {
            let p: Vec<&str> = x.splitn(5, '|').collect();
            if let [free, encrypted, owners, media, mount] = p[..] {
                if let Some(free) = free.parse::<f64>().ok().filter(|d| d.is_finite()) {
                    volumes.push(obj(vec![
                        ("mount", s(mount)),
                        ("free_bytes", n(free)),
                        ("encrypted", s(encrypted)),
                        ("owners", s(owners)),
                        ("media", s(media)),
                    ]));
                }
            }
        }
        whole |= line == "end=1";
    }
    if !whole {
        return Err("the answer is not whole".into());
    }
    v.set("volumes", arr(volumes));
    Ok(v)
}

/// No question, no agent, no forwarding, whatever the owner's ssh settings say; and only a host whose key is known.
const SSH: [&str; 11] = [
    "-T",
    "-a",
    "-x",
    "-o",
    "BatchMode=yes",
    "-o",
    "ConnectTimeout=8",
    "-o",
    "ClearAllForwardings=yes",
    "-o",
    "StrictHostKeyChecking=yes",
];

/// Read the facts here (`host` None) or over ssh. It never asks for a password and never waits longer than `READ_LIMIT`.
fn measure(host: Option<&str>) -> Result<Value, String> {
    let mut c = match host {
        None => Command::new("/bin/sh"),
        Some(h) => {
            let mut c = Command::new("/usr/bin/ssh");
            c.args(SSH).args(["--", h, "sh"]);
            c
        }
    };
    let mut child = c
        .arg("-s")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    let (tx, rx) = std::sync::mpsc::channel();
    if let (Some(mut i), Some(o)) = (child.stdin.take(), child.stdout.take()) {
        std::thread::spawn(move || {
            let _ = i.write_all(FACTS.as_bytes());
            drop(i);
            let mut text = vec![];
            let _ = o.take(MAX_OUTPUT).read_to_end(&mut text);
            let _ = tx.send(String::from_utf8_lossy(&text).into_owned());
        });
    }
    let text = rx.recv_timeout(READ_LIMIT);
    let _ = child.kill();
    let _ = child.wait();
    parse_facts(&text.map_err(|_| "no answer in time")?)
}

/// Each lent sheet says where its Mac is, and one at most says "here". A sheet that forgot its `ssh`, or says `local` for
/// another Mac, would be judged by the facts of this one.
fn places(sheets: &[Sheet]) -> Result<(), String> {
    if let Some(x) = sheets
        .iter()
        .find(|x| x.text("ssh").is_none() && !x.never())
    {
        return Err(format!(
            "{}.json does not say where it is: \"ssh\": \"local\" for this Mac, or the ssh host of another one",
            x.name
        ));
    }
    let here: Vec<&str> = sheets
        .iter()
        .filter(|x| x.text("ssh").as_deref() == Some(LOCAL))
        .map(|x| x.name.as_str())
        .collect();
    if here.len() > 1 {
        return Err(format!(
            "{} say \"ssh\": \"local\", and only one Mac can be this one",
            here.join(" and ")
        ));
    }
    Ok(())
}

struct Store {
    dir: PathBuf,
}

impl Store {
    fn here() -> Option<Store> {
        dirs::module("BOLD_COMPUTE_DIR", None, "compute").map(|dir| Store { dir })
    }

    /// Every sheet, by name. A sheet that does not read is an error for all: a rule may be in it.
    fn sheets(&self) -> Result<Vec<Sheet>, String> {
        let mut out = BTreeMap::new();
        let list = match std::fs::read_dir(&self.dir) {
            Ok(l) => l,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(e) => return Err(format!("{}: {e}", self.dir.display())),
        };
        for f in list.flatten() {
            let p = f.path();
            let Some(name) = p.file_name().and_then(|x| x.to_str()) else {
                continue;
            };
            let Some(name) = name.strip_suffix(".json").filter(|x| !x.starts_with('.')) else {
                continue;
            };
            let text = std::fs::read_to_string(&p).map_err(|e| format!("{}: {e}", p.display()))?;
            let sheet = Sheet::parse(name, &text).map_err(|e| format!("{}: {e}", p.display()))?;
            out.insert(name.to_string(), sheet);
        }
        let out: Vec<Sheet> = out.into_values().collect();
        places(&out)?;
        Ok(out)
    }

    fn facts_file(&self, name: &str) -> PathBuf {
        self.dir.join("facts").join(format!("{name}.json"))
    }

    /// The facts of now, or else the last ones, marked as old.
    fn facts(&self, sheet: &Sheet) -> Option<Facts> {
        // A Mac that is never lent is left alone: no login there for each question. Nor to a host that is only a draft.
        if sheet.never() || sheet.ssh_draft() {
            return None;
        }
        let file = self.facts_file(&sheet.name);
        match measure(sheet.host().as_deref()) {
            Ok(v) => {
                let at = time::now_ms();
                keep(&file, at, &v);
                Some(Facts { at, fresh: true, v })
            }
            Err(_) => {
                let old = json::parse(&std::fs::read_to_string(file).ok()?).ok()?;
                Some(Facts {
                    at: old.get("at").and_then(Value::as_i64)?,
                    fresh: false,
                    v: old.get("facts")?.clone(),
                })
            }
        }
    }

    /// Each sheet with its facts; all Macs are asked at once.
    fn all(&self) -> Result<Vec<(Sheet, Option<Facts>)>, String> {
        let sheets = self.sheets()?;
        let facts: Vec<Option<Facts>> = std::thread::scope(|sc| {
            let asked: Vec<_> = sheets
                .iter()
                .map(|x| sc.spawn(move || self.facts(x)))
                .collect();
            asked
                .into_iter()
                .map(|h| h.join().unwrap_or(None))
                .collect()
        });
        Ok(sheets.into_iter().zip(facts).collect())
    }
}

/// Best effort: a folder that cannot be written loses only the "last seen" of a Mac that is away.
fn keep(file: &Path, at: i64, v: &Value) {
    if let Some(d) = file.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let text = json::to_string(&obj(vec![("at", n(at as f64)), ("facts", v.clone())]));
    let _ = fsx::write_atomic(file, text.as_bytes(), 0o600, false);
}

/// The share of the cores that is free now, by the 1-minute load.
fn idle(f: &Value) -> f64 {
    let cores = f.num_of("cores").unwrap_or(1.0).max(1.0);
    (1.0 - f.num_of("load1").unwrap_or(cores) / cores).max(0.0)
}

type Answer = (Sheet, Option<Facts>, Result<String, String>);

/// The Macs that fit, best first (the owner's `order`, then the most free cores), then the others by name.
fn rank(all: Vec<(Sheet, Option<Facts>)>, job: &Job) -> Vec<Answer> {
    let mut list: Vec<Answer> = all
        .into_iter()
        .map(|(x, f)| {
            let r = fit(&x, f.as_ref(), job);
            (x, f, r)
        })
        .collect();
    let key = |a: &Answer| {
        let free =
            a.1.as_ref()
                .map_or(0.0, |f| idle(&f.v) * f.v.num_of("cores").unwrap_or(0.0));
        (a.2.is_err(), a.0.v.num_of("order").unwrap_or(ORDER), -free)
    };
    list.sort_by(|a, z| {
        let (a, z) = (key(a), key(z));
        a.0.cmp(&z.0)
            .then(a.1.total_cmp(&z.1))
            .then(a.2.total_cmp(&z.2))
    });
    list
}

fn age(at: i64, now: i64) -> String {
    let m = (now - at).max(0) / 60_000;
    match m {
        0..=119 => format!("{m} min ago"),
        120..=2879 => format!("{} h ago", m / 60),
        _ => format!("{} days ago", m / 1440),
    }
}

fn facts_line(f: &Value) -> String {
    let t = |k: &str| f.str_of(k);
    let mut p = vec![];
    p.extend(t("chip"));
    p.extend(
        f.num_of("cores")
            .map(|c| format!("{c} cores, {:.0}% free", idle(f) * 100.0)),
    );
    p.extend(
        f.num_of("ram_bytes")
            .map(|r| format!("{:.0} GB memory", r / 1_073_741_824.0)),
    );
    p.extend(t("macos").map(|v| format!("macOS {v}")).or(t("os")));
    p.extend(t("sip").map(|v| format!("SIP {v}")));
    p.extend(match t("power").as_deref() {
        Some("battery") => Some("on battery".to_string()),
        _ => None,
    });
    p.join(", ")
}

fn show(all: &[(Sheet, Option<Facts>)], now: i64) -> String {
    let mut out = String::new();
    for (x, f) in all {
        let when = match x.available() {
            Ok(a) => format!("free: {a}"),
            Err(m) => format!("not available: {m}"),
        };
        out.push_str(&format!("{}  ({when})\n", x.name));
        if let Some(a) = x.text("about") {
            out.push_str(&format!("  {a}\n"));
        }
        match f {
            Some(f) => {
                if !f.fresh {
                    out.push_str(&format!(
                        "  does not answer; last seen {}:\n",
                        age(f.at, now)
                    ));
                }
                out.push_str(&format!("  {}\n", facts_line(&f.v)));
                for v in f.v.items("volumes") {
                    out.push_str(&format!("  {}\n", volume_line(v)));
                }
            }
            None if x.never() || x.ssh_draft() => out.push_str("  not asked\n"),
            None => out.push_str("  does not answer, and was never read\n"),
        }
        let draft = words(&x.v, "draft");
        if !draft.is_empty() {
            out.push_str(&format!(
                "  not confirmed by the owner: {}\n",
                draft.join(", ")
            ));
        }
    }
    out
}

fn show_where(list: &[Answer], job: &Job) -> String {
    let mut rows = vec![];
    for (x, _, r) in list {
        let (mark, why) = match r {
            Ok(v) => ("fits", v),
            Err(m) => ("no", m),
        };
        rows.push(vec![x.name.clone(), mark.to_string(), why.clone()]);
    }
    let mut out = table(&rows);
    if !list.iter().any(|a| a.2.is_ok()) {
        out.push_str(&format!("no Mac fits this {} now\n", job.kind.name));
    }
    for (x, ..) in list.iter().filter(|a| a.2.is_ok()) {
        if let Some(a) = x.text("about") {
            out.push_str(&format!("{}: {a}\n", x.name));
        }
    }
    out
}

fn to_json(x: &Sheet, f: Option<&Facts>) -> Value {
    obj(vec![
        ("name", s(&x.name)),
        ("sheet", x.v.clone()),
        ("answers", b(f.is_some_and(|f| f.fresh))),
        ("read_at", opt_s(&f.map(|f| time::fmt_ts(f.at)))),
        ("facts", f.map_or(Value::Null, |f| f.v.clone())),
    ])
}

fn parse_job(args: &[&str]) -> Result<Job, String> {
    let mut kind = None;
    let (mut hours, mut ram, mut disk) = (None, 0.0, 0.0);
    let mut needs = vec![];
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let v = it.next().ok_or(format!("{a} needs a value"))?;
        let number = || {
            v.parse::<f64>()
                .ok()
                .filter(|d| d.is_finite() && *d >= 0.0)
                .ok_or(format!("{a} takes a number, not '{v}'"))
        };
        match *a {
            "--kind" => {
                kind = Some(KINDS.iter().find(|k| k.name == *v).ok_or_else(|| {
                    let known: Vec<&str> = KINDS.iter().map(|k| k.name).collect();
                    format!("--kind is one of: {}", known.join(", "))
                })?);
            }
            "--hours" => hours = Some(number()?),
            "--ram" => ram = number()?,
            "--disk" => disk = number()?,
            // Twice adds up: a need that got lost would send a job to a Mac that cannot do it.
            "--needs" => needs.extend(v.split(',').map(str::to_string)),
            _ => return Err(format!("unknown option {a}")),
        }
    }
    let kind = kind.ok_or("--kind is needed")?;
    Ok(Job {
        kind,
        hours: hours.unwrap_or(kind.hours),
        ram,
        disk,
        needs,
    })
}

pub fn cmd(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    run(nix::unistd::getuid().is_root(), args, out, err)
}

fn run(root: bool, args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    // sudo keeps HOME: root would run the owner's own rustc and node, and leave files of root in the owner's folder.
    if root {
        return fail(
            err,
            ExitCode::RefusedByPolicy,
            "boldos compute runs as the owner, never root",
        );
    }
    let json_mode = args.iter().any(|a| a == "--json");
    let words: Vec<&str> = args
        .iter()
        .map(String::as_str)
        .filter(|a| *a != "--json")
        .collect();
    let usage = |err: &mut dyn Write, m: &str| fail(err, ExitCode::Usage, &format!("{m}\n{USAGE}"));
    let job = match words[..] {
        [] | ["facts"] => None,
        ["where", ..] => match parse_job(&words[1..]) {
            Ok(j) => Some(j),
            Err(m) => return usage(err, &m),
        },
        _ => return usage(err, "unknown words"),
    };
    let mut say = |verb: &str, data: Value, text: String| {
        if json_mode {
            let mut e = Envelope::new(verb, true);
            e.data = Some(data);
            let _ = writeln!(out, "{}", json::to_string(&e.to_json()));
        } else {
            for l in text.lines() {
                let _ = writeln!(out, "{}", plain_text(l));
            }
        }
    };
    if words == ["facts"] {
        return match measure(None) {
            Ok(v) => {
                let mut text = facts_line(&v);
                for d in v.items("volumes") {
                    text.push_str(&format!("\n{}", volume_line(d)));
                }
                say("compute.facts", v, text);
                0
            }
            Err(m) => fail(
                err,
                ExitCode::Internal,
                &format!("the facts of this Mac: {m}"),
            ),
        };
    }
    let Some(store) = Store::here() else {
        return fail(err, ExitCode::Usage, "HOME is not set");
    };
    let started = Instant::now();
    let all = match store.all() {
        Ok(a) => a,
        Err(m) => return fail(err, ExitCode::StateConflict, &m),
    };
    if all.is_empty() {
        let m = format!(
            "there is no sheet yet. Write one file for each Mac, {}/<name>.json (docs/parts/compute.md)",
            store.dir.display()
        );
        return fail(err, ExitCode::StateConflict, &m);
    }
    let Some(job) = job else {
        let macs = arr(all.iter().map(|(x, f)| to_json(x, f.as_ref())).collect());
        say(
            "compute",
            obj(vec![("macs", macs)]),
            show(&all, time::now_ms()),
        );
        return 0;
    };
    let list = rank(all, &job);
    let fits = list.iter().any(|a| a.2.is_ok());
    let macs = list
        .iter()
        .map(|(x, f, r)| {
            let mut v = to_json(x, f.as_ref());
            v.set("fits", b(r.is_ok()));
            v.set(
                if r.is_ok() { "disk" } else { "why" },
                s(r.as_ref().map_or_else(|e| e, |d| d)),
            );
            v
        })
        .collect();
    let data = obj(vec![
        ("kind", s(job.kind.name)),
        ("hours", n(job.hours)),
        ("macs", arr(macs)),
        ("took_ms", n(started.elapsed().as_millis() as f64)),
    ]);
    say("compute.where", data, show_where(&list, &job));
    if fits {
        0
    } else {
        ExitCode::StateConflict.code()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sheet(name: &str, text: &str) -> Sheet {
        Sheet::parse(name, text).unwrap()
    }

    /// The lines the script prints, for a Mac at `time`.
    fn facts(time: &str, more: &str) -> Option<Facts> {
        let v = parse_facts(&format!("time={time}\n{more}\nend=1\n")).unwrap();
        Some(Facts {
            at: 0,
            fresh: true,
            v,
        })
    }

    /// Six machines with the roles of a real fleet, all at `time`, and the rules their owner gave them.
    fn fleet(time: &str) -> Vec<(Sheet, Option<Facts>)> {
        let data = |gb: u32| format!("volume={gb}000000000|yes|on|ssd|/System/Volumes/Data");
        let mac = |v: &str, cores: u32, ram: u64, sip: &str, more: &str| {
            format!("os=macos\narch=arm64\nmacos={v}\ncores={cores}\nram_bytes={ram}\nload1=1\nsip={sip}\npower=ac\nmacos_vms=0\n{more}")
        };
        vec![
            (
                sheet("home", r#"{"about":"Always on. Last choice for heavy work.","available":"always","good_for":["build","gate","vm-test","soak","rig"],"order":90,"reserve_disk_gb":100}"#),
                facts(time, &mac("27.0", 10, 68_719_476_736, "off", &format!("rust=1.100.1\n{}", data(114)))),
            ),
            (
                sheet("laptop", r#"{"about":"It travels. Overnight only.","available":"22:00-08:30","can_leave":true,"needs_power":true,"order":20}"#),
                facts(time, &mac("27.3", 18, 68_719_476_736, "off", &format!("rust=1.100.1\n{}", data(673)))),
            ),
            (
                sheet("clean", r#"{"available":"always","good_for":["soak","rig","release-test","vm-test"],"tags":["like-a-customer"],"order":10,"reserve_disk_gb":65}"#),
                facts(time, &mac("27.3", 12, 17_179_869_184, "on", &data(149))),
            ),
            (
                sheet("small", r#"{"available":"always","good_for":["test","batch","soak","rig"],"disks":["/Volumes/big"],"order":30}"#),
                facts(time, &mac("26.2", 10, 17_179_869_184, "on", &format!("node=24.15.0\n{}\nvolume=757000000000|no|off|ssd|/Volumes/big\nvolume=2100000000000|no|off|ssd|/Volumes/other-work", data(63)))),
            ),
            (
                sheet("linux", r#"{"available":"always","order":15}"#),
                facts(time, "os=linux\narch=x86_64\ncores=24\nram_bytes=16435523584\nload1=0\nrust=1.100.1\nnode=24.19.0\nvolume=939000000000|?|?|?|/"),
            ),
            (
                sheet("live", r#"{"about":"Carries real messages. Not compute.","available":"never"}"#),
                facts(time, &mac("27.3", 8, 8_589_934_592, "on", &data(100))),
            ),
        ]
    }

    fn job(words: &str) -> Job {
        parse_job(&words.split(' ').collect::<Vec<_>>()).unwrap()
    }

    fn fits(all: Vec<(Sheet, Option<Facts>)>, words: &str) -> Vec<String> {
        rank(all, &job(words))
            .into_iter()
            .filter(|a| a.2.is_ok())
            .map(|a| a.0.name)
            .collect()
    }

    fn why(all: Vec<(Sheet, Option<Facts>)>, words: &str, name: &str) -> String {
        let list = rank(all, &job(words));
        let a = list.into_iter().find(|a| a.0.name == name).unwrap();
        a.2.unwrap_or_else(|e| e)
    }

    /// The gate of step 1 in the plan: choices that agents really had to make on the author's Macs, with the right answer.
    #[test]
    fn past_choices_get_the_right_answer() {
        // A three-day soak was once started on the laptop that travels.
        assert_eq!(
            fits(fleet("23:00"), "--kind soak"),
            ["clean", "linux", "small", "home"]
        );
        // The gate of this repository: at night on the laptop, by day at home, and at 08:00 half an hour is too short.
        let gate = "--kind gate --needs macos,rust";
        assert_eq!(fits(fleet("23:00"), gate), ["laptop", "home"]);
        assert_eq!(fits(fleet("14:00"), gate), ["home"]);
        assert_eq!(fits(fleet("08:00"), gate), ["home"]);
        // It does not compile on Linux.
        assert_eq!(why(fleet("23:00"), gate, "linux"), "it does not have macos");
        // A release test needs a Mac like a customer's.
        assert_eq!(
            fits(
                fleet("12:00"),
                "--kind release-test --needs like-a-customer,sip-on"
            ),
            ["clean"]
        );
        // A proof with SIP on never runs on the home Mac.
        assert_eq!(
            why(fleet("12:00"), "--kind vm-test --needs sip-on", "home"),
            "it does not have sip-on"
        );
        // Server work goes to the Linux box first.
        assert_eq!(fits(fleet("12:00"), "--kind test --needs node")[0], "linux");
        // The smallest Mac has the most room, on the one outside disk its owner named, never on the other one.
        assert_eq!(
            fits(fleet("12:00"), "--kind test --needs macos --needs node"),
            fits(fleet("12:00"), "--kind test --needs macos,node")
        );
        let two = ["--kind", "test", "--needs", "rust", "--needs", "macos"];
        assert_eq!(parse_job(&two).unwrap().needs, ["rust", "macos"]);
        let big = "--kind batch --disk 500 --needs macos";
        assert_eq!(fits(fleet("12:00"), big), ["small"]);
        assert!(why(fleet("12:00"), big, "small")
            .starts_with("/Volumes/big, 757 GB free, not encrypted"));
        assert!(why(fleet("12:00"), "--kind batch --disk 800", "small")
            .starts_with("757 GB free at most"));
        // The home Mac runs full: its reserve counts.
        assert_eq!(
            why(fleet("12:00"), "--kind build --disk 40", "home"),
            "14 GB free at most after its reserve, the job needs 40"
        );
        // Below its reserve a Mac takes no job, also one that asks for no disk.
        let mut full = fleet("12:00");
        full[2].1 = facts("12:00", "os=macos\nmacos_vms=0\nram_bytes=17179869184\nvolume=53000000000|yes|on|ssd|/System/Volumes/Data");
        assert_eq!(
            why(full, "--kind soak", "clean"),
            "53 GB free, and its owner keeps 65"
        );
        // The Mac with the real messages is never compute.
        for k in KINDS {
            assert!(
                !fits(fleet("23:00"), &format!("--kind {}", k.name)).contains(&"live".to_string())
            );
        }
    }

    #[test]
    fn a_window_holds_the_whole_job() {
        let gate = |t: &str, more: &str| why(fleet(t), &format!("--kind gate{more}"), "laptop");
        assert_eq!(
            gate("21:59", ""),
            "free 22:00-08:30 only, and it is 21:59 there"
        );
        assert!(gate("22:00", " --hours 10.5").starts_with("startup disk"));
        assert_eq!(
            gate("22:00", " --hours 11"),
            "free 22:00-08:30 only: 10.5 h are left, the job takes 11 h"
        );
        assert!(gate("08:30", "").contains("it is 08:30 there"));
        assert!(
            gate("02:00", "").starts_with("startup disk"),
            "after midnight"
        );
    }

    #[test]
    fn what_is_not_known_is_not_available() {
        let mut all = fleet("23:00");
        for (_, f) in &mut all {
            f.as_mut().unwrap().fresh = false;
        }
        assert!(
            fits(all, "--kind test").is_empty(),
            "old facts give no place"
        );
        let one = |text: &str, f: &str| {
            fit(
                &sheet("m", text),
                facts("12:00", f).as_ref(),
                &job("--kind vm-test"),
            )
        };
        let ok = "os=macos\narch=arm64\nmacos_vms=1\nram_bytes=8000000000\nvolume=9000000000|yes|on|ssd|/System/Volumes/Data";
        let always = r#"{"available":"always"}"#;
        assert!(one(always, ok).is_ok(), "the control");
        assert_eq!(
            one(always, &ok.replace("vms=1", "vms=2")).unwrap_err(),
            "two macOS VMs run there already"
        );
        for not in ["arch=x86_64", ""] {
            assert_eq!(
                one(always, &ok.replace("arch=arm64", not)).unwrap_err(),
                "it runs no macOS VM: that needs Apple silicon"
            );
        }
        for gone in [
            "macos_vms=1",
            "ram_bytes=8000000000",
            "volume=9000000000|yes|on|ssd|/System/Volumes/Data",
        ] {
            assert!(
                one(always, &ok.replace(gone, ""))
                    .unwrap_err()
                    .contains("cannot be"),
                "{gone}"
            );
        }
        assert_eq!(
            one(r#"{"available":"always","needs_power":true}"#, ok).unwrap_err(),
            "it is not on mains power"
        );
        // A draft can take a Mac away, and never give one.
        for (text, ok_) in [
            (r#"{}"#, false),
            (r#"{"available":"always","draft":["available"]}"#, false),
            (r#"{"available":"never","draft":["available"]}"#, false),
            (
                r#"{"available":"always","never":["vm-test"],"draft":["never"]}"#,
                false,
            ),
            (
                r#"{"available":"always","about":"x","draft":["about"]}"#,
                true,
            ),
        ] {
            assert_eq!(one(text, ok).is_ok(), ok_, "{text}");
        }
        let need = |text: &str, f: &str, w: &str| {
            fit(&sheet("m", text), facts("12:00", f).as_ref(), &job(w))
        };
        let two = format!("{ok}\nvolume=900000000000|?|on|ssd|/Volumes/big");
        for (rule, w) in [
            (r#""tags":["clean"]"#, "--kind test --needs clean"),
            (r#""disks":["/Volumes/big"]"#, "--kind test --disk 500"),
        ] {
            let k = &rule[1..5];
            let set = format!(r#"{{"available":"always",{rule}}}"#);
            assert!(need(&set, &two, w).is_ok(), "{k}: the control");
            let draft = format!(
                r#"{{"available":"always",{rule},"draft":["{k}{}"]}}"#,
                if k == "tags" { "" } else { "s" }
            );
            assert!(need(&draft, &two, w).is_err(), "{k} as a draft");
        }
        let big = r#"{"available":"always","disks":["/Volumes/big"]}"#;
        assert!(need(big, &two, "--kind test")
            .unwrap()
            .contains("encryption not known"));
        assert!(parse_facts("cores=4\n").is_err(), "an answer that was cut");
    }

    #[test]
    fn a_sheet_with_a_mistake_is_refused() {
        for bad in [
            r#"[]"#,
            r#"{"avaliable":"never"}"#,
            r#"{"available":"nights"}"#,
            r#"{"available":"22:00-22:00"}"#,
            r#"{"available":"24:00-08:00"}"#,
            r#"{"never":["soaks"]}"#,
            r#"{"never":"soak"}"#,
            r#"{"ssh":"-oProxyCommand=x"}"#,
            r#"{"ssh":"a b"}"#,
            r#"{"can_leave":"yes"}"#,
            r#"{"reserve_ram_gb":-1}"#,
        ] {
            assert!(Sheet::parse("m", bad).is_err(), "{bad}");
        }
        assert!(Sheet::parse("m", r#"{"ssh":"me@mac-1.local","available":"22:00-08:30"}"#).is_ok());
    }

    #[test]
    fn another_macs_answer_is_data() {
        let v =
            parse_facts("chip=a\u{1b}[2J\nram_bytes=NaN\ncores=-1\nevil=1\nvolume=x|y\nend=1\n")
                .unwrap();
        assert_eq!(v.str_of("chip").unwrap(), "a?[2J");
        assert!(["ram_bytes", "cores", "evil"]
            .iter()
            .all(|k| v.get(k).is_none()));
        assert_eq!(v.items("volumes").count(), 0);
    }

    #[test]
    fn a_version_answers_to_each_of_its_parts() {
        let f = facts("12:00", "macos=27.3.1\nsip=unknown").unwrap();
        assert_eq!(
            tags(&sheet("m", "{}"), &f.v),
            ["macos-27", "macos-27.3", "macos-27.3.1"]
        );
    }

    /// A folder for sheets, with nothing in it.
    fn store(name: &str) -> Store {
        let dir =
            std::env::temp_dir().join(format!("boldos-compute-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Store { dir }
    }

    #[test]
    fn a_drafted_ssh_host_is_not_used() {
        let all = r#"{"available":"always","ssh":"no-host.invalid""#;
        let draft = sheet("m", &format!(r#"{all},"draft":["ssh"]}}"#));
        let f = facts(
            "12:00",
            "os=macos\nram_bytes=8000000000\nvolume=9000000000|yes|on|ssd|/System/Volumes/Data",
        );
        assert!(fit(
            &sheet("m", &format!("{all}}}")),
            f.as_ref(),
            &job("--kind test")
        )
        .is_ok());
        let why = fit(&draft, f.as_ref(), &job("--kind test")).unwrap_err();
        assert!(why.contains("ssh is a draft"), "{why}");
        // Facts from before are there. They come back only for a host that was asked and did not answer.
        let store = store("draft");
        keep(&store.facts_file("m"), 1, &f.unwrap().v);
        let asked = store.facts(&sheet("m", &format!("{all}}}")));
        let not = store.facts(&draft);
        let _ = std::fs::remove_dir_all(&store.dir);
        assert!(asked.is_some_and(|f| !f.fresh), "the control");
        assert!(not.is_none(), "it was not asked");
    }

    /// Through the files, as the command reads them.
    #[test]
    fn each_sheet_says_where_its_mac_is() {
        let here = r#"{"available":"always","ssh":"local"}"#;
        let away = r#"{"available":"always","ssh":"x"}"#;
        let lost = r#"{"available":"always"}"#;
        let never = r#"{"available":"never"}"#;
        let never_here = r#"{"available":"never","ssh":"local"}"#;
        let read = |name: &str, all: &[&str]| {
            let store = store(name);
            for (n, text) in ["a", "b", "c"].iter().zip(all) {
                std::fs::write(store.dir.join(format!("{n}.json")), text).unwrap();
            }
            let r = store.sheets().map(|l| l.len());
            let _ = std::fs::remove_dir_all(&store.dir);
            r
        };
        assert_eq!(read("good", &[here, away, never]), Ok(3));
        assert_eq!(read("none-here", &[away, never]), Ok(2));
        // This Mac is not lent, and the laptop's sheet forgot its host: it is not this Mac.
        for (name, all) in [("lost", [never, lost]), ("lost-here", [never_here, lost])] {
            let e = read(name, &all).unwrap_err();
            assert!(e.starts_with("b.json does not say where it is"), "{e}");
        }
        for (name, all) in [("two", [here, here]), ("two-never", [never_here, here])] {
            let e = read(name, &all).unwrap_err();
            assert!(e.starts_with("a and b say"), "{e}");
        }
        assert_eq!(sheet("a", here).host(), None);
        assert_eq!(sheet("b", away).host().as_deref(), Some("x"));
    }

    #[test]
    fn root_is_refused() {
        for (root, code) in [(true, ExitCode::RefusedByPolicy.code()), (false, 0)] {
            let (mut out, mut err) = (vec![], vec![]);
            assert_eq!(run(root, &["facts".into()], &mut out, &mut err), code);
            assert_eq!(out.is_empty(), root, "root reads nothing");
        }
    }

    /// The owner's settings can turn agent forwarding on for a host; the options win over them.
    #[test]
    fn ssh_forwards_nothing_and_wants_a_known_key() {
        let cfg = std::env::temp_dir().join(format!("boldos-ssh-{}", std::process::id()));
        std::fs::write(
            &cfg,
            "Host *\n ForwardAgent yes\n ForwardX11 yes\n StrictHostKeyChecking no\n",
        )
        .unwrap();
        let o = Command::new("/usr/bin/ssh")
            .arg("-G")
            .arg("-F")
            .arg(&cfg)
            .args(SSH)
            .args(["--", "h"])
            .output()
            .unwrap();
        let _ = std::fs::remove_file(&cfg);
        let o = String::from_utf8(o.stdout).unwrap();
        for l in [
            "forwardagent no",
            "forwardx11 no",
            "stricthostkeychecking true",
            "batchmode yes",
        ] {
            assert!(o.lines().any(|x| x == l), "{l}: {o}");
        }
    }

    /// A network folder can hang for ever, so only local ones are looked at. Fake tools; the real script.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_network_volume_is_never_touched() {
        use std::os::unix::fs::PermissionsExt;
        let d = std::env::temp_dir().join(format!("boldos-mounts-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let log = d.join("log");
        let tool = |name: &str, body: &str| {
            let p = d.join(name);
            std::fs::write(
                &p,
                format!(
                    "#!/bin/sh\necho \"{name} $*\" >> '{}'\n{body}\n",
                    log.display()
                ),
            )
            .unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        tool("mount", "echo '/dev/disk9s1 on /Volumes/Good (Disk) (apfs, local, journaled)'; echo '//u@nas/x on /Volumes/dead (smbfs, nodev)'; echo 'nas:/y on /Volumes/dead2 (nfs, nodev)'");
        tool(
            "diskutil",
            r#"shift; printf '   Mount Point:    %s\n   Volume Read-Only:   No\n   FileVault:   Yes\n' "$1""#,
        );
        tool("df", "echo h; echo 'x 9 1 5000 1% /'");
        let script = FACTS.replacen("export PATH=", &format!("export PATH={}:", d.display()), 1);
        let o = Command::new("/bin/sh")
            .arg("-c")
            .arg(script)
            .output()
            .unwrap();
        let (out, log) = (
            String::from_utf8(o.stdout).unwrap(),
            std::fs::read_to_string(&log).unwrap(),
        );
        let _ = std::fs::remove_dir_all(&d);
        assert!(
            out.contains("|/Volumes/Good (Disk)\n") && out.ends_with("end=1\n"),
            "{out}"
        );
        assert!(out.contains("|/System/Volumes/Data\n"), "{out}");
        assert!(!log.contains("dead"), "{log}");
    }

    /// Under Rosetta uname says x86_64, and the sysctl names the real chip. An Intel Mac has no such sysctl. The real script,
    /// with the answers of the two tools in their place.
    #[test]
    fn rosetta_does_not_hide_the_real_chip() {
        for (arm64, want) in [("echo 1", "arch=arm64\n"), ("false", "arch=x86_64\n")] {
            let script = format!(
                "uname() {{ [ \"$1\" = -m ] && echo x86_64 || command uname \"$@\"; }}\n\
                 sysctl() {{ if [ \"$2\" = hw.optional.arm64 ]; then {arm64}; else command sysctl \"$@\"; fi; }}\n{FACTS}"
            );
            let o = Command::new("/bin/sh")
                .arg("-c")
                .arg(script)
                .output()
                .unwrap();
            let out = String::from_utf8(o.stdout).unwrap();
            assert!(out.contains(want), "{out}");
        }
    }

    /// The script on this Mac: whole, and with the facts that the rules use.
    #[test]
    fn the_script_reads_this_mac() {
        let v = measure(None).unwrap();
        for k in [
            "time",
            "os",
            "arch",
            "cores",
            "ram_bytes",
            "load1",
            "macos_vms",
        ] {
            assert!(v.get(k).is_some(), "{k}: {}", json::to_string(&v));
        }
        assert!(v
            .items("volumes")
            .any(|d| startup(&d.str_of("mount").unwrap())));
    }
}
