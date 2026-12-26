//! Linux VM engines (OrbStack, Colima): what their settings files say, and what is worth telling the owner
//! (`docs/parts/vm.md`, "Linux VM engines"). Pure: the reads are in `crates/boldos-cli/src/vm_engines.rs`.
//!
//! An engine may give its VM every core of the Mac. The VM's process then runs at the same priority as the owner's
//! terminal, and one burst in a container slows everything. So BoldOS reads the limits and says when one is too wide.
//! It never changes them: a change stops every container.

use crate::json;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    OrbStack,
    Colima,
}

/// The limits in one settings file. None: the file does not set it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Limits {
    pub cpus: Option<u32>,
    pub mem_mb: Option<u64>,
    /// Colima's `vmType`: `vz`, `qemu` or `krunkit`.
    pub vm_type: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Engine {
    pub kind: Kind,
    /// The Colima profile (`default` for the first one).
    pub profile: Option<String>,
    pub running: bool,
    /// What the settings file asks for: the next start uses it. None: the file is there and cannot be read.
    pub set: Option<Limits>,
    /// What the running VM was started with. None: not running, or the engine does not record it (OrbStack).
    pub active: Option<Limits>,
    /// The settings file is newer than the running VM.
    pub newer_file: bool,
    /// Its VM runs now as a guest of Virtualization.framework, so it is one of the processes `vm run` counts.
    pub vz_guest: bool,
}

/// The Mac the VM runs on.
#[derive(Clone, Copy, Debug)]
pub struct Host {
    pub cpus: u32,
    pub mem_mb: u64,
}

/// One fact about an engine. `warn` marks one the owner may want to act on.
#[derive(Clone, Debug, PartialEq)]
pub struct Fact {
    pub check: String,
    pub got: String,
    pub warn: bool,
    pub detail: String,
}

/// OrbStack's `vmconfig.json`. It holds only what the owner changed from the default.
pub fn parse_orbstack(text: &str) -> Result<Limits, String> {
    let v = json::parse(text).map_err(|e| format!("vmconfig.json: {e}"))?;
    let num = |k: &str| v.num_of(k).filter(|x| x.fract() == 0.0 && *x >= 1.0);
    Ok(Limits {
        cpus: num("cpu")
            .filter(|x| *x <= f64::from(MAX_CPUS))
            .map(|x| x as u32),
        mem_mb: num("memory_mib").map(|x| x as u64),
        vm_type: None,
    })
}

/// More cores than any Mac has: a larger number in a file is a mistake, and reads as "not set".
const MAX_CPUS: u32 = 4096;

/// The value of a top-level `key: value` line. Not a YAML parser: Colima and Lima write the keys read here as plain
/// lines with no indent. Any other form reads as "not set".
fn yaml_key(text: &str, key: &str) -> Option<String> {
    text.lines().find_map(|l| {
        let v = l.strip_prefix(key)?.strip_prefix(':')?;
        let v = v.split(" #").next()?.trim().trim_matches(['"', '\'']);
        (!v.is_empty() && v != "null").then(|| v.to_string())
    })
}

/// `cpus` is `cpu` in Colima's file and `cpus` in Lima's; `gib` turns the memory text into GiB.
fn yaml_limits(text: &str, cpus: &str, gib: impl Fn(&str) -> Option<f64>) -> Limits {
    Limits {
        cpus: yaml_key(text, cpus)
            .and_then(|v| v.parse().ok())
            .filter(|c| (1..=MAX_CPUS).contains(c)),
        mem_mb: yaml_key(text, "memory")
            .and_then(|v| gib(&v))
            .filter(|g| g.is_finite() && *g > 0.0 && *g <= 1_048_576.0)
            .map(|g| (g * 1024.0) as u64),
        vm_type: yaml_key(text, "vmType")
            .filter(|v| ["vz", "qemu", "krunkit"].contains(&v.as_str())),
    }
}

/// Colima's `colima.yaml`, what the owner asks for: `cpu`, `memory` (GiB, may have a fraction) and `vmType`.
pub fn parse_colima(text: &str) -> Limits {
    yaml_limits(text, "cpu", |v| v.parse().ok())
}

/// The `lima.yaml` that Colima writes before each start: `cpus`, `memory` (`2048MiB`, `2GiB` from older versions) and
/// the VM type really used. Colima's own copy of its settings beside it is written only after a start that succeeds.
pub fn parse_lima(text: &str) -> Limits {
    yaml_limits(text, "cpus", |v| {
        let (num, per_gib) = match (v.strip_suffix("MiB"), v.strip_suffix("GiB")) {
            (Some(m), _) => (m, 1024.0),
            (_, Some(g)) => (g, 1.0),
            _ => return None,
        };
        num.trim().parse::<f64>().ok().map(|x| x / per_gib)
    })
}

/// A profile name BoldOS prints and puts in a command: letters, digits, `.`, `_` and `-`, not first a `-` or `.`.
pub fn profile_ok(p: &str) -> bool {
    p.len() <= 64
        && p.starts_with(|c: char| c.is_ascii_alphanumeric())
        && p.chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
}

/// Cores that should stay outside the VM.
const SPARE_CPUS: u32 = 2;

impl Engine {
    pub fn id(&self) -> String {
        match (self.kind, self.profile.as_deref()) {
            (Kind::OrbStack, _) => "orbstack".into(),
            (Kind::Colima, p) => format!("colima.{}", p.unwrap_or("default")),
        }
    }

    fn title(&self) -> String {
        match (self.kind, self.profile.as_deref()) {
            (Kind::OrbStack, _) => "OrbStack".into(),
            (Kind::Colima, None | Some("default")) => "Colima".into(),
            (Kind::Colima, Some(p)) => format!("Colima profile {p}"),
        }
    }

    /// The limits in force now, else the ones the next start uses.
    pub fn limits(&self) -> Limits {
        self.active
            .clone()
            .or_else(|| self.set.clone())
            .unwrap_or_default()
    }

    /// The cores the VM may use. OrbStack 2.2.3 gives every core when its file sets none (seen, not in its docs).
    pub fn cpus(&self, host: Host) -> Option<u32> {
        let saved = self.set.as_ref()?;
        match self.kind {
            Kind::OrbStack => Some(saved.cpus.unwrap_or(host.cpus)),
            Kind::Colima => self.limits().cpus,
        }
    }

    /// Settings saved after the running VM started, that it does not have. A Colima start can take limits that are not
    /// saved (`--save-config=false`), so a difference alone is no proof: the file must also be newer.
    pub fn pending(&self) -> bool {
        self.running
            && self.newer_file
            && match (&self.active, &self.set) {
                (Some(a), Some(s)) => a.cpus != s.cpus || a.mem_mb != s.mem_mb,
                _ => true,
            }
    }

    /// The numbers are from the settings file, and the running VM may have others.
    pub fn only_saved(&self) -> bool {
        self.pending() && self.active.is_none()
    }

    fn restart(&self, cpus: Option<u32>) -> String {
        match self.kind {
            Kind::OrbStack => {
                let set = cpus.map_or(String::new(), |n| format!("orb config set cpu {n}, then "));
                format!("{set}orb stop, then orb start (this stops every container for a moment)")
            }
            Kind::Colima => {
                // The name is always there: with none, `COLIMA_PROFILE` would choose. `--cpu` works in every version;
                // `--cpus` came in 0.8.2, and a start that fails after the stop leaves the containers down.
                let p = self.profile.as_deref().unwrap_or("default");
                let set = cpus.map_or(String::new(), |n| format!(" --cpu {n}"));
                format!("colima stop {p}, then colima start {p}{set} (this stops every container for a moment)")
            }
        }
    }

    pub fn facts(&self, host: Host) -> Vec<Fact> {
        let (id, title) = (self.id(), self.title());
        let Some(saved) = &self.set else {
            return vec![Fact {
                check: format!("{id}.settings"),
                got: "unknown".into(),
                warn: false,
                detail: format!(
                    "{title}: its settings file cannot be read, so its limits are not known"
                ),
            }];
        };
        let state = if self.running { "running" } else { "stopped" };
        let unsure = if self.only_saved() {
            " in its settings file, but the running VM may still have the old limit"
        } else {
            ""
        };
        // A Mac with few cores has none to spare, so there the limit is only reported.
        let wide = |n: u32| host.cpus > SPARE_CPUS * 2 && n.saturating_add(SPARE_CPUS) > host.cpus;
        let mut out = Vec::new();
        out.push(match self.cpus(host) {
            None => Fact {
                check: format!("{id}.cpu"),
                got: "unknown".into(),
                warn: false,
                detail: format!("{title} ({state}): its settings name no core limit"),
            },
            Some(n) => {
                let warn = wide(n);
                let mut detail = format!(
                    "{title} ({state}) may use {n} of {} cores{unsure}",
                    host.cpus
                );
                if warn {
                    // A narrower limit is saved already: say so, and do not name another number.
                    let how = match saved.cpus.filter(|s| self.pending() && !wide(*s)) {
                        Some(s) => format!("Its saved limit of {s} needs a restart"),
                        None => format!("To limit it: {}", self.restart(Some(host.cpus / 2))),
                    };
                    detail =
                        format!("warn: {detail}, so one busy container can slow this Mac. {how}");
                }
                Fact {
                    check: format!("{id}.cpu"),
                    got: n.to_string(),
                    warn,
                    detail,
                }
            }
        });
        out.push(match self.limits().mem_mb {
            None => Fact {
                check: format!("{id}.memory"),
                got: "default".into(),
                warn: false,
                detail: format!("{title} ({state}): its settings name no memory limit, so its own default applies"),
            },
            Some(m) => {
                let warn = m > host.mem_mb / 2;
                let (pre, post) = if warn {
                    ("warn: ", ", more than half of this Mac's memory")
                } else {
                    ("", "")
                };
                Fact {
                    check: format!("{id}.memory"),
                    got: format!("{m} MB"),
                    warn,
                    detail: format!(
                        "{pre}{title} ({state}) may use {m} of {} MB{unsure}{post}",
                        host.mem_mb
                    ),
                }
            }
        });
        if self.pending() {
            out.push(Fact {
                check: format!("{id}.pending"),
                got: "restart needed".into(),
                warn: true,
                detail: format!(
                    "warn: {title}'s settings changed after its VM started, and may not be in force. To apply them: {}",
                    self.restart(None)
                ),
            });
        }
        out
    }
}

/// The running guests that count toward Apple's limit of two macOS guests: all of them less the known Linux ones.
/// `own` is how many of the guests run as the caller. The caller's engines never take out more than that, so they
/// cannot hide another user's macOS guest.
pub fn macos_guests(running: u32, own: u32, engines: &[Engine]) -> u32 {
    let linux = engines.iter().filter(|e| e.vz_guest).count();
    running.saturating_sub(u32::try_from(linux).unwrap_or(u32::MAX).min(own))
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOST: Host = Host {
        cpus: 10,
        mem_mb: 65536,
    };

    fn limits(cpus: Option<u32>, mem_mb: Option<u64>, t: Option<&str>) -> Limits {
        Limits {
            cpus,
            mem_mb,
            vm_type: t.map(Into::into),
        }
    }
    fn orb(set: Limits, newer_file: bool) -> Engine {
        Engine {
            kind: Kind::OrbStack,
            profile: None,
            running: true,
            set: Some(set),
            active: None,
            newer_file,
            vz_guest: false,
        }
    }
    fn colima(profile: &str, set: Limits, active: Option<Limits>) -> Engine {
        Engine {
            kind: Kind::Colima,
            profile: Some(profile.into()),
            running: active.is_some(),
            set: Some(set),
            active,
            newer_file: true,
            vz_guest: false,
        }
    }
    fn fact(e: &Engine, check: &str) -> Option<Fact> {
        e.facts(HOST).into_iter().find(|f| f.check == check)
    }

    #[test]
    fn orbstack_with_no_cpu_key_may_use_every_core() {
        let f = fact(&orb(parse_orbstack("{}").unwrap(), false), "orbstack.cpu").unwrap();
        assert!(f.warn && f.got == "10", "{f:?}");
        assert!(f.detail.contains("orb config set cpu 5"), "{f:?}");
        let set = parse_orbstack("{\n\t\"cpu\": 4\n}").unwrap();
        let f = fact(&orb(set, false), "orbstack.cpu").unwrap();
        assert!(!f.warn && f.got == "4", "{f:?}");
        assert!(parse_orbstack("{").is_err());
    }

    #[test]
    fn a_warning_starts_two_cores_below_the_mac_and_never_on_a_small_one() {
        let e = |n| orb(limits(Some(n), None, None), false);
        assert!(!fact(&e(8), "orbstack.cpu").unwrap().warn);
        assert!(fact(&e(9), "orbstack.cpu").unwrap().warn);
        let small = Host {
            cpus: 4,
            mem_mb: 8192,
        };
        assert!(!e(4).facts(small)[0].warn);
    }

    #[test]
    fn colima_reads_only_its_top_level_keys() {
        let text = "# cpu: 9\ncpu: 2\ndisk: 100\nmemory: 2.5 # GiB\nvmType: vz\nkubernetes:\n  cpu: 7\ncpuType: host\n";
        assert_eq!(parse_colima(text), limits(Some(2), Some(2560), Some("vz")));
        assert_eq!(
            parse_colima("  cpu: 7\nmemory: nan\nvmType: rm\n"),
            Limits::default()
        );
    }

    #[test]
    fn lima_s_file_has_its_own_names_and_units() {
        let text = "vmType: vz\ncpus: 2\nmemory: 2560MiB\n";
        assert_eq!(parse_lima(text), limits(Some(2), Some(2560), Some("vz")));
        assert_eq!(parse_lima("memory: 2GiB\n").mem_mb, Some(2048));
        assert_eq!(parse_lima("memory: 2\ncpu: 4\n"), Limits::default());
    }

    #[test]
    fn a_core_count_no_mac_has_is_not_set_and_never_overflows() {
        assert_eq!(parse_colima("cpu: 4294967295\n").cpus, None);
        assert_eq!(parse_orbstack(r#"{"cpu":4294967295}"#).unwrap().cpus, None);
        let e = orb(limits(Some(u32::MAX), None, None), false);
        assert!(fact(&e, "orbstack.cpu").unwrap().warn);
    }

    #[test]
    fn a_saved_setting_the_running_vm_lacks_is_pending() {
        let old = limits(Some(10), Some(2048), Some("vz"));
        let new = limits(Some(4), Some(2048), Some("vz"));
        let mut e = colima("work", new.clone(), Some(old));
        let f = fact(&e, "colima.work.cpu").unwrap();
        assert!(
            f.warn && f.got == "10",
            "the limit in force is judged: {f:?}"
        );
        assert!(
            f.detail.contains("saved limit of 4") && !f.detail.contains("--cpu"),
            "one piece of advice, the owner's own number: {f:?}"
        );
        let f = fact(&e, "colima.work.pending").unwrap();
        assert!(
            f.detail
                .contains("colima stop work, then colima start work "),
            "{f:?}"
        );
        e.newer_file = false;
        assert!(!e.pending(), "started with limits that were not saved");
        let f = fact(&e, "colima.work.cpu").unwrap();
        assert!(f.detail.contains("colima start work --cpu 5"), "{f:?}");
        assert!(!colima("work", new.clone(), Some(new.clone())).pending());
        assert!(!colima("work", new, None).pending(), "a stopped VM");
        assert!(!orb(Limits::default(), false).pending());
    }

    #[test]
    fn orbstack_s_saved_limit_is_not_called_the_running_one() {
        let e = orb(limits(Some(4), None, None), true);
        assert!(e.pending() && e.only_saved());
        let f = fact(&e, "orbstack.cpu").unwrap();
        assert!(f.detail.contains("may still have the old limit"), "{f:?}");
        assert!(!orb(limits(Some(4), None, None), false).only_saved());
    }

    #[test]
    fn a_settings_file_that_cannot_be_read_is_said() {
        let mut e = orb(Limits::default(), false);
        e.set = None;
        let f = e.facts(HOST);
        assert_eq!((f.len(), f[0].got.as_str()), (1, "unknown"));
        assert_eq!(e.cpus(HOST), None, "not every core");
    }

    #[test]
    fn linux_guests_leave_the_macos_count_but_never_more_than_the_caller_s() {
        let mut vz = colima("default", Limits::default(), Some(Limits::default()));
        vz.vz_guest = true;
        let plain = colima("q", Limits::default(), Some(Limits::default()));
        let e = [vz, plain];
        assert_eq!(macos_guests(2, 1, &e), 1);
        assert_eq!(macos_guests(2, 0, &e), 2, "both guests are another user's");
        assert_eq!(macos_guests(0, 0, &e), 0);
        assert_eq!(macos_guests(2, 2, &[]), 2);
    }

    #[test]
    fn a_profile_name_is_safe_to_print_and_to_paste() {
        assert!(profile_ok("default") && profile_ok("a_b-1.2"));
        for bad in ["", "-x", ".x", "_lima", "a b", "a;b", "a\nb"] {
            assert!(!profile_ok(bad), "{bad:?}");
        }
    }
}
