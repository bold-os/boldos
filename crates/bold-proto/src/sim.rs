//! Throwaway simulators for agent jobs (`boldos sim`, `docs/parts/sim.md`): the owner-side record and the guard. The CLI
//! (`boldos sim run|list|clean`) and helperd's disk worker (`disk.clean simulators`) both use it, as the owner.
//!
//! The guard: BoldOS slims, shuts down or deletes only a simulator that it created and recorded. A record is one file,
//! `<home>/Library/Application Support/BoldOS/sims/<UDID>.json`, written right after `simctl create`. An `Owned` is
//! the only way to name a simulator to act on, and only `Owned::check` makes one: a full upper-case UDID, a record
//! for exactly that UDID, and a recorded name with BoldOS's prefix. `delete` also reads `simctl list` and refuses
//! when the simulator with that UDID has another name. Never a name, never `all`, never `simctl delete unavailable`.
//!
//! A running `boldos sim run` holds an exclusive `flock(2)` on its record file (std's `File::try_lock`), so a reader
//! can tell a running job from an orphan: the kernel frees the lock when the process ends, also after `kill -9`.

use crate::json::{self, b, n, obj, s, Value};
use std::fs::{self, File, TryLockError};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, UNIX_EPOCH};

/// The record folder, under the owner's home folder.
pub const DIR_UNDER_HOME: &str = concat!(crate::paths::state_under_home!(), "/sims");
/// Every simulator BoldOS creates has a name with this prefix (`boldos-sim-<pid>-<unix s>`).
pub const NAME_PREFIX: &str = "boldos-sim-";
/// A pending record (before `simctl create` answered): `pending-<name>.json`.
pub const PENDING_PREFIX: &str = "pending-";
/// The time limit of one `simctl` call: a hung CoreSimulator must not hold a job forever.
pub const SIMCTL_LIMIT: Duration = Duration::from_secs(120);
/// `boldos sim clean` deletes orphans older than this many days unless the owner set `sim.clean-days`.
pub const DEFAULT_CLEAN_DAYS: u64 = 2;

pub fn records_dir(home: &Path) -> PathBuf {
    home.join(DIR_UNDER_HOME)
}

/// A full simulator UDID as simctl prints it: 8-4-4-4-12 upper-case hex digits.
pub fn valid_udid(u: &str) -> bool {
    let x = u.as_bytes();
    x.len() == 36
        && x.iter().enumerate().all(|(i, c)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                *c == b'-'
            } else {
                c.is_ascii_digit() || (b'A'..=b'F').contains(c)
            }
        })
}

pub use crate::time::now_s;

/// One record. `udid` is empty in a pending record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    pub udid: String,
    pub name: String,
    pub created: u64,
    pub runtime: String,
    pub device_type: String,
    pub slim: bool,
    /// The command name only (the last path part of argv[0]), never a path or an argument.
    pub command: String,
}

impl Record {
    pub fn to_json(&self) -> Value {
        obj(vec![
            ("v", n(1)),
            ("udid", s(&self.udid)),
            ("name", s(&self.name)),
            ("created", n(self.created as f64)),
            ("runtime", s(&self.runtime)),
            ("device_type", s(&self.device_type)),
            ("slim", b(self.slim)),
            ("command", s(&self.command)),
        ])
    }

    pub fn parse(text: &str) -> Result<Record, String> {
        let v = json::parse(text.trim())?;
        let st = |k: &str| v.str_of(k).ok_or(format!("the record has no {k}"));
        Ok(Record {
            udid: st("udid")?,
            name: st("name")?,
            created: v.num_of("created").ok_or("the record has no created")? as u64,
            runtime: st("runtime")?,
            device_type: st("device_type")?,
            slim: v.get("slim").and_then(Value::as_bool).unwrap_or(false),
            command: st("command")?,
        })
    }
}

/// Is a `boldos sim run` (or `browser run`) still holding this record file? None when the file cannot be opened or
/// locked.
pub fn running(file: &Path) -> Option<bool> {
    let f = File::open(file).ok()?;
    match f.try_lock_shared() {
        Ok(()) => Some(false),
        Err(TryLockError::WouldBlock) => Some(true),
        Err(TryLockError::Error(_)) => None,
    }
}

/// One file in the record folder.
#[derive(Debug)]
pub struct Entry {
    pub file: PathBuf,
    pub pending: bool,
    /// None: the file could not be read as a record (it may be half written).
    pub record: Option<Record>,
    /// None: the lock could not be tested.
    pub running: Option<bool>,
    /// Seconds since `created`, or since the file's mtime when it has no record.
    pub age_s: u64,
}

/// Every record and pending record, oldest first. A missing folder is no records.
pub fn entries(dir: &Path) -> Vec<Entry> {
    let now = now_s();
    let mut out: Vec<Entry> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let file = e.path();
            let name = e.file_name().to_string_lossy().into_owned();
            let stem = name.strip_suffix(".json")?;
            let pending = stem.starts_with(PENDING_PREFIX);
            if !pending && !valid_udid(stem) {
                return None;
            }
            let record = fs::read_to_string(&file)
                .ok()
                .and_then(|t| Record::parse(&t).ok())
                .filter(|r| pending || r.udid == stem);
            let mtime = e
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(now, |d| d.as_secs());
            let since = record.as_ref().map_or(mtime, |r| r.created);
            Some(Entry {
                running: running(&file),
                file,
                pending,
                record,
                age_s: now.saturating_sub(since),
            })
        })
        .collect();
    out.sort_by_key(|r| std::cmp::Reverse(r.age_s));
    out
}

/// A simulator that BoldOS created and recorded: the only thing `delete` and the CLI's slim and shutdown take.
#[derive(Debug, Clone)]
pub struct Owned {
    udid: String,
    name: String,
    file: PathBuf,
}

impl Owned {
    /// The guard. A full upper-case UDID, a record file for exactly it, and a recorded name with BoldOS's prefix.
    pub fn check(dir: &Path, udid: &str) -> Result<Owned, String> {
        if !valid_udid(udid) {
            return Err(format!(
                "'{udid}' is not a full simulator UDID (36 characters, upper case): refused"
            ));
        }
        let file = dir.join(format!("{udid}.json"));
        let text = fs::read_to_string(&file).map_err(|_| {
            format!("{udid} is not a simulator that BoldOS created and recorded: refused")
        })?;
        let r = Record::parse(&text)
            .map_err(|e| format!("{udid}: its record is bad ({e}): refused"))?;
        if r.udid != udid || !r.name.starts_with(NAME_PREFIX) {
            return Err(format!(
                "{udid}: its record names another simulator: refused"
            ));
        }
        Ok(Owned {
            udid: r.udid,
            name: r.name,
            file,
        })
    }

    pub fn udid(&self) -> &str {
        &self.udid
    }

    pub fn name(&self) -> &str {
        &self.name
    }
}

/// What a limited run gave.
#[derive(Debug)]
pub struct Ran {
    pub ok: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Run `cmd` with `crate::exec::run` (stdin closed, output read on threads so a full pipe cannot hang it; a
/// grandchild that holds a pipe gets a short grace). After `limit` the child is killed and the answer is Err.
pub fn run_limited(cmd: Command, limit: Duration) -> Result<Ran, String> {
    let o = crate::exec::run(
        cmd,
        limit,
        crate::exec::Opts {
            cap: 16 << 20,
            ..crate::exec::Opts::default()
        },
    );
    if let Some(e) = o.spawn_error {
        return Err(e);
    }
    if o.timed_out {
        return Err(format!("no answer in {}s: stopped", limit.as_secs()));
    }
    Ok(Ran {
        ok: o.code == Some(0),
        stdout: o.stdout,
        stderr: o.stderr,
    })
}

/// `xcrun simctl <args>`, limited. Err with simctl's last words when it fails.
pub fn simctl(xcrun: &dyn Fn() -> Command, args: &[&str]) -> Result<String, String> {
    let mut c = xcrun();
    c.arg("simctl").args(args);
    let r = run_limited(c, SIMCTL_LIMIT).map_err(|e| format!("simctl {}: {e}", args[0]))?;
    if r.ok {
        Ok(r.stdout)
    } else {
        let tail: String = r
            .stderr
            .trim()
            .lines()
            .last()
            .unwrap_or("")
            .chars()
            .take(200)
            .collect();
        Err(format!("simctl {} failed: {tail}", args[0]))
    }
}

/// The name and state (`Booted`, `Shutdown`, ...) of the device with this UDID in `simctl list -j devices`, or None.
pub fn find_device(list_json: &str, udid: &str) -> Result<Option<(String, String)>, String> {
    let v = json::parse(list_json.trim()).map_err(|e| format!("simctl list: {e}"))?;
    let Some(rts) = v.field("devices").and_then(Value::as_obj) else {
        return Err("simctl list: no devices".to_string());
    };
    for (_, devs) in rts {
        for d in devs.as_arr().into_iter().flatten() {
            if d.str_of("udid").as_deref() == Some(udid) {
                return Ok(Some((
                    d.str_of("name").unwrap_or_default(),
                    d.str_of("state").unwrap_or_default(),
                )));
            }
        }
    }
    Ok(None)
}

/// What `delete` did.
#[derive(Debug, PartialEq, Eq)]
pub enum Gone {
    Deleted,
    /// simctl has no device with that UDID: only the record was removed.
    AlreadyGone,
}

/// Shut down and delete one owned simulator by its full UDID, then remove its record. Refused when simctl's device
/// with that UDID has another name than the record. A failed `simctl list` deletes nothing.
pub fn delete(xcrun: &dyn Fn() -> Command, o: &Owned) -> Result<Gone, String> {
    let list = simctl(xcrun, &["list", "-j", "devices"])?;
    let gone = match find_device(&list, &o.udid)? {
        None => Gone::AlreadyGone,
        Some((name, _)) if name != o.name => {
            return Err(format!(
                "{}: simctl names it '{name}', not the recorded '{}': refused",
                o.udid, o.name
            ))
        }
        Some((_, state)) => {
            if state != "Shutdown" {
                // A failed shutdown is not final: delete says what is wrong.
                let _ = simctl(xcrun, &["shutdown", &o.udid]);
            }
            simctl(xcrun, &["delete", &o.udid])?;
            Gone::Deleted
        }
    };
    let _ = fs::remove_file(&o.file);
    Ok(gone)
}

#[cfg(test)]
mod tests {
    use super::*;

    const U: &str = "0A1B2C3D-4E5F-6071-8293-A4B5C6D7E8F9";

    fn rec(udid: &str, name: &str) -> Record {
        Record {
            udid: udid.into(),
            name: name.into(),
            created: 1,
            runtime: "r".into(),
            device_type: "d".into(),
            slim: false,
            command: "sh".into(),
        }
    }

    #[test]
    fn the_guard_refuses_an_unrecorded_or_partial_udid() {
        let dir = std::env::temp_dir().join(format!("bsim-guard-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        // No record: refused, also for a whole valid UDID.
        assert!(Owned::check(&dir, U)
            .unwrap_err()
            .contains("not a simulator that BoldOS created"));
        // Not a full UDID: a name, a prefix, lower case, `all`.
        for bad in ["all", "booted", "iPhone 17", &U[..8], &U.to_lowercase()] {
            assert!(
                Owned::check(&dir, bad).unwrap_err().contains("not a full"),
                "{bad}"
            );
        }
        // A record whose name lacks the prefix, or names another UDID: refused.
        let other = "11111111-2222-3333-4444-555555555555";
        fs::write(
            dir.join(format!("{U}.json")),
            json::to_string(&rec(U, "my phone").to_json()),
        )
        .unwrap();
        assert!(Owned::check(&dir, U).is_err());
        fs::write(
            dir.join(format!("{U}.json")),
            json::to_string(&rec(other, "boldos-sim-1-1").to_json()),
        )
        .unwrap();
        assert!(Owned::check(&dir, U).is_err());
        // Negative control: the right record passes.
        fs::write(
            dir.join(format!("{U}.json")),
            json::to_string(&rec(U, "boldos-sim-1-1").to_json()),
        )
        .unwrap();
        assert_eq!(Owned::check(&dir, U).unwrap().udid(), U);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn find_device_reads_simctl_list() {
        let j = format!(
            r#"{{"devices":{{"com.apple.CoreSimulator.SimRuntime.iOS-26-3":[{{"udid":"{U}","name":"boldos-sim-1-1","state":"Booted"}}]}}}}"#
        );
        assert_eq!(
            find_device(&j, U).unwrap(),
            Some(("boldos-sim-1-1".into(), "Booted".into()))
        );
        assert_eq!(
            find_device(&j, "11111111-2222-3333-4444-555555555555").unwrap(),
            None
        );
    }
}
