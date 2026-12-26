//! A module manifest, read from `module.json` (the release build compiles `module.toml` to it, so no
//! TOML parser runs as root: `docs/history/architecture-v0.1.md` section 6). Scripts are found only inside the
//! module's own directory, by a plain file name.

use bold_proto::json::{self, Value};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The chassis names a manifest may list.
pub const CHASSIS: [&str; 2] = ["desktop", "laptop"];
/// The `laptop_use` names a manifest may list (`bold_proto::verb::LAPTOP_USE`, the preference `laptop.use`).
pub const LAPTOP_USE: [&str; 2] = bold_proto::verb::LAPTOP_USE;
/// The install profiles a manifest's `profiles` may list (`docs/parts/profiles.md`). Only the appliance and the workstation run.
pub const INSTALL_PROFILES: [&str; 3] = ["appliance", "workstation", "embedded"];

#[derive(Clone, Debug)]
pub struct Manifest {
    pub name: String,
    pub summary: String,
    pub presets: Vec<String>,
    /// The presets under which the module runs only when the owner lets it (`allow.<name> on`,
    /// `prefs::PERSONAL_OPT_IN_MODULES`): `opt_in_presets = ["personal"]` on `power`, `boot` and `name`. Each must also
    /// be in `presets`. Empty (the key is absent): none.
    pub opt_in_presets: Vec<String>,
    /// The install profiles that offer this module (`profiles = ["appliance"]`, decision of 2026-12-19). Empty (the key is
    /// absent) means every profile. `load_enabled` leaves a module out of a profile it does not name: it is not offered,
    /// planned or applied there.
    pub install_profiles: Vec<String>,
    pub platforms: Vec<String>,
    /// `desktop`, `laptop` or both. Empty (the key is absent) means every chassis.
    pub chassis: Vec<String>,
    /// `stationary`, `portable` or both. Empty (the key is absent) means every use. It filters a LAPTOP only: a desktop
    /// passes (the `chassis` list is what keeps a module off a desktop). A laptop with `laptop.use` `auto` is `portable`.
    pub laptop_use: Vec<String>,
    /// The tier of applying it, from the manifest's `changes` (`changes_tier`): 1 for `none`, 2 for `setting`. A
    /// manifest that says neither is 2: fail toward a human factor.
    pub tier: u8,
    pub lockout_risk: bool,
    /// The module only reports and guides: it changes no OS setting, so a red check is for the person to
    /// fix, not for `setup.apply` or a plan to apply (`filevault`, `autologin`, `tailnet`).
    pub verify_only: bool,
    /// What a person does, for a module with nothing to run: `plan` shows these lines as its steps, and `module repair`
    /// answers with them. A module with no `apply` command must have them.
    pub guidance: Vec<String>,
    /// Not part of BoldOS unless the owner turns it on (the preference `module.<name>`, `prefs::OPT_IN_MODULES`):
    /// `load_enabled` leaves it out until then. `qs` and `home`, which came from the author's own hub.
    pub opt_in: bool,
    /// The module's `apply` writes a supervisor row fragment (`registry/registry.d/<name>.json`): after a committed
    /// apply, helperd rebuilds the registry and reloads the supervisor (`txn::run`). `energy`.
    pub registry_fragment: bool,
    /// Where that fragment goes: `false` (the default) the main registry, `true` the root supervisor tree's
    /// (`registry_tree = "root"`, `rootsup.rs`). Only a module that says so may add a root row, and it must also have
    /// `[grants] root = true`: `parse` refuses the key without both.
    pub root_tree: bool,
    /// The preference that turns the fragment's row off (`cpu.ledger`): while it reads `off`, a module that was never
    /// applied is not planned (`modrun::to_change`), because its row would only idle.
    pub row_switch: Option<String>,
    /// `[grants] root`: the module's scripts need root. False (or absent: fail closed) runs every script as the
    /// owner (`modrun::run_as`, 2026-12-14 privilege review P1: the grant was parsed by nobody and every script ran as
    /// root, including the tailnet verify that runs a Tailscale CLI from an owner-writable path).
    pub root: bool,
    pub footprint: Value,
    pub dir: PathBuf,
    /// `apply`, `repair` and `remove` are None only on a `verify_only` module: there is nothing to change or to undo.
    apply: Option<PathBuf>,
    verify: PathBuf,
    repair: Option<PathBuf>,
    remove: Option<PathBuf>,
    plan: Option<PathBuf>,
    restore: Option<PathBuf>,
    capture: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cmd {
    Apply,
    Verify,
    Repair,
    Remove,
    Plan,
    /// Optional. Puts the module back to a snapshot (`docs/parts/modules.md`, "Restore and capture").
    Restore,
    /// Optional. Writes the module's own state to a file before a change.
    Capture,
}

impl Manifest {
    /// The profile filter: a module that lists no profile fits every one; one that lists some fits only those.
    pub fn fits_profile(&self, profile: &str) -> bool {
        self.install_profiles.is_empty() || self.install_profiles.iter().any(|p| p == profile)
    }

    /// The module applies to this preset, this platform, this Mac's chassis and, on a laptop, the owner's
    /// `laptop.use` (read from the decisions in `state`).
    pub fn applies(&self, state: &Path, preset: &str, platform: &str) -> bool {
        self.applies_as(state, preset, platform, None)
    }

    /// `applies`, as it would be if `laptop.use` were `use_override` (`plan` with the answer the owner is about to
    /// give in setup; `None`: the preference as it is).
    pub fn applies_as(
        &self,
        state: &Path,
        preset: &str,
        platform: &str,
        use_override: Option<&'static str>,
    ) -> bool {
        self.presets.iter().any(|p| p == preset)
            && (!self.opt_in_presets.iter().any(|p| p == preset)
                || crate::prefs::allowed(&crate::prefs::read(state), &self.name))
            && self.platforms.iter().any(|p| p == platform)
            && self.fits_chassis(host_chassis)
            && self.fits_laptop_use(host_chassis, || {
                use_override.unwrap_or_else(|| crate::prefs::laptop_use(&crate::prefs::read(state)))
            })
    }

    /// The `laptop_use` filter. Neither closure runs for a module that lists none or both uses. On a desktop the
    /// filter passes: the use of a MacBook is not a question there.
    pub fn fits_laptop_use(
        &self,
        chassis: impl FnOnce() -> &'static str,
        use_: impl FnOnce() -> &'static str,
    ) -> bool {
        if self.laptop_use.is_empty()
            || LAPTOP_USE
                .iter()
                .all(|u| self.laptop_use.iter().any(|m| m == u))
        {
            return true;
        }
        if chassis() != "laptop" {
            return true;
        }
        let here = use_();
        self.laptop_use.iter().any(|u| u == here)
    }

    /// The `chassis` filter. `host` is asked only when the manifest names one chassis, so a module that lists
    /// both (every module today) or none never runs the probe.
    pub fn fits_chassis(&self, host: impl FnOnce() -> &'static str) -> bool {
        if self.chassis.is_empty() || CHASSIS.iter().all(|c| self.chassis.iter().any(|m| m == c)) {
            return true;
        }
        let here = host();
        self.chassis.iter().any(|c| c == here)
    }

    /// The script for a command. `Plan` is None when the manifest has no plan script: the runner then
    /// asks `apply --dry-run`.
    pub fn script(&self, c: Cmd) -> Option<&Path> {
        match c {
            Cmd::Apply => self.apply.as_deref(),
            Cmd::Verify => Some(&self.verify),
            Cmd::Repair => self.repair.as_deref(),
            Cmd::Remove => self.remove.as_deref(),
            Cmd::Plan => self.plan.as_deref(),
            Cmd::Restore => self.restore.as_deref(),
            Cmd::Capture => self.capture.as_deref(),
        }
    }
}

/// What applying a module changes, in plain words (`changes` in `module.toml`), and the tier of the apply:
/// `none` (it changes no OS setting: it reports, records a choice or guides) is Tier 1, the transaction itself;
/// `setting` (it changes an OS setting) is Tier 2, a person approves. The values and the verb tiers are one scale
/// (`bold_proto::verb::Tier`). Without the key the module is `setting`: fail toward a person.
pub fn changes_tier(v: &Value) -> Result<u8, String> {
    match v.field("changes").map(Value::as_str) {
        Some(Some("none")) => Ok(1),
        None | Some(Some("setting")) => Ok(2),
        Some(_) => Err("changes must be \"none\" or \"setting\"".to_string()),
    }
}

fn strings(v: &Value, key: &str) -> Result<Vec<String>, String> {
    match v.field(key) {
        None => Ok(vec![]),
        Some(a) => a
            .as_arr()
            .ok_or_else(|| format!("'{key}' must be a list"))?
            .iter()
            .map(|x| {
                x.as_str()
                    .map(String::from)
                    .ok_or_else(|| format!("'{key}' must hold strings"))
            })
            .collect(),
    }
}

/// What `laptop.use` says on this Mac, for `status` and `verify`: `None` on a desktop (not applicable), else
/// `("stationary"|"portable", is_default)`. `auto` is portable and is the default.
pub fn laptop_use_of(state: &Path, chassis: &str) -> Option<(&'static str, bool)> {
    if chassis != "laptop" {
        return None;
    }
    let d = crate::prefs::read(state);
    let set = crate::prefs::spec("laptop.use")
        .map(|p| crate::prefs::value(&d, &p))
        .is_some_and(|v| v != "auto");
    Some((crate::prefs::laptop_use(&d), !set))
}

/// The one info line of `verify` for a MacBook: how it is treated, and the way to change it. A desktop: none.
pub fn laptop_use_line(state: &Path, chassis: &str) -> Option<bold_proto::verify::VerifyLine> {
    let (use_, default) = laptop_use_of(state, chassis)?;
    Some(bold_proto::verify::VerifyLine {
        module: "power".into(),
        check: "laptop.use".into(),
        want: "stationary or portable".into(),
        got: if default {
            format!("{use_} (default)")
        } else {
            use_.to_string()
        },
        ok: true,
        detail: format!(
            "this MacBook: {use_}{}; if it stays plugged in, `boldos prefs set laptop.use stationary`",
            if default { " (default)" } else { "" }
        ),
        ..Default::default()
    })
}

/// How long a chassis with no answer from `pmset` behind it is kept: a plan asks once per module, and each ask can take
/// the whole timeout.
const CHASSIS_RETRY: Duration = Duration::from_secs(60);

/// A chassis, and until when it holds (`None`: for good).
type Chassis = Option<(&'static str, Option<Instant>)>;

/// The kept chassis, or a new look. `ask` gives `pmset -g batt`'s output; an empty one is no answer: `desktop`, and only
/// for `CHASSIS_RETRY`. Before 2026-12-22 one timeout made a MacBook a desktop until helperd restarted.
fn chassis_kept(kept: &mut Chassis, now: Instant, ask: impl FnOnce() -> String) -> &'static str {
    if let Some((c, until)) = kept {
        if until.is_none_or(|t| now < t) {
            return c;
        }
    }
    let out = ask();
    let c = chassis_of(&out);
    let until = out.trim().is_empty().then(|| now + CHASSIS_RETRY);
    *kept = Some((c, until));
    c
}

/// This Mac's chassis, read once per process when `pmset` answers: `laptop` when `pmset -g batt` shows an internal battery, else
/// `desktop`. It is the same signal as `chassis` in `modules/lib/common.sh`, so the filter and the scripts agree
/// (a `pmset` that does not answer is `desktop` in both).
pub fn host_chassis() -> &'static str {
    static HOST: Mutex<Chassis> = Mutex::new(None);
    chassis_kept(&mut crate::lock(&HOST), Instant::now(), || {
        let mut c = std::process::Command::new("/usr/bin/pmset");
        c.args(["-g", "batt"])
            .env_clear()
            .env("PATH", crate::exec::PATH);
        let o = crate::exec::run_command(c, Duration::from_secs(5));
        // A part may lack the battery's line: as no answer, asked again.
        if o.cut() {
            String::new()
        } else {
            o.stdout
        }
    })
}

/// `laptop` when `pmset -g batt` output names an internal battery, else `desktop` (pure).
pub fn chassis_of(pmset_batt: &str) -> &'static str {
    if pmset_batt.contains("InternalBattery") {
        "laptop"
    } else {
        "desktop"
    }
}

/// A command is a plain file name: no slash, no leading dot.
fn plain_name(n: &str) -> bool {
    !n.is_empty()
        && !n.starts_with('.')
        && n.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn script(dir: &Path, v: &Value, key: &str) -> Result<PathBuf, String> {
    let name = v
        .get("commands")
        .and_then(|c| c.str_of(key))
        .ok_or_else(|| format!("commands.{key} is missing"))?;
    if !plain_name(&name) {
        return Err(format!("commands.{key} '{name}' is not a plain file name"));
    }
    let path = dir.join(&name);
    let real = path
        .canonicalize()
        .map_err(|e| format!("commands.{key} '{name}': {e}"))?;
    let home = dir.canonicalize().map_err(|e| e.to_string())?;
    if !real.starts_with(&home) {
        return Err(format!(
            "commands.{key} '{name}' leaves the module directory"
        ));
    }
    let meta = std::fs::metadata(&real).map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.permissions().mode() & 0o111 == 0 {
        return Err(format!("commands.{key} '{name}' is not an executable file"));
    }
    Ok(real)
}

/// Does the manifest's `presets` list name `p`?
fn v_presets_has(v: &Value, p: &str) -> bool {
    strings(v, "presets").is_ok_and(|l| l.iter().any(|x| x == p))
}

/// Parse one `module.json`. `dir` is the module's directory and must be named like the module.
pub fn parse(dir: &Path, v: &Value) -> Result<Manifest, String> {
    let name = v.str_of("name").ok_or("name is missing")?;
    if dir.file_name().and_then(|n| n.to_str()) != Some(name.as_str()) {
        return Err(format!("name '{name}' is not the directory name"));
    }
    let tier = changes_tier(v)?;
    let optional = |key: &str| match v.get("commands").and_then(|c| c.field(key)) {
        Some(_) => script(dir, v, key).map(Some),
        None => Ok(None),
    };
    let (plan, restore, capture) = (
        optional("plan")?,
        optional("restore")?,
        optional("capture")?,
    );
    let root_tree = match v.str_of("registry_tree").as_deref() {
        None | Some("bold") => false,
        Some("root") => true,
        Some(other) => return Err(format!("registry_tree '{other}' is not bold or root")),
    };
    let granted_root = v
        .get("grants")
        .and_then(|g| g.field("root"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let fragment = v
        .field("registry_fragment")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if root_tree && !(granted_root && fragment) {
        return Err(
            "registry_tree = \"root\" needs registry_fragment = true and [grants] root = true"
                .into(),
        );
    }
    let row_switch = v.str_of("row_switch");
    if let Some(id) = &row_switch {
        if !fragment || crate::prefs::spec(id).is_none() {
            return Err(format!(
                "row_switch '{id}' needs registry_fragment = true and a preference with that id"
            ));
        }
    }
    let lockout_risk = v
        .field("lockout_risk")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let verify_only = v
        .field("verify_only")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if verify_only && (lockout_risk || fragment || tier != 1) {
        return Err(
            "verify_only changes nothing: no lockout_risk, no registry_fragment, and changes = \"none\""
                .into(),
        );
    }
    // A `verify_only` module may have nothing to change and so nothing to undo. `repair` is optional: applying again is
    // the repair.
    let changing = |key: &str| {
        if verify_only {
            optional(key)
        } else {
            script(dir, v, key).map(Some)
        }
    };
    let apply = changing("apply")?;
    let repair = optional("repair")?.or_else(|| apply.clone());
    let guidance = strings(v, "guidance")?;
    if apply.is_none() && guidance.is_empty() {
        return Err("a module with no apply command needs guidance".to_string());
    }
    Ok(Manifest {
        summary: v.str_of("summary").unwrap_or_default(),
        presets: strings(v, "presets")?,
        opt_in_presets: match v.field("opt_in_presets") {
            None => vec![],
            Some(_) => {
                let p = strings(v, "opt_in_presets")?;
                if let Some(bad) = p.iter().find(|x| !v_presets_has(v, x)) {
                    return Err(format!(
                        "opt_in_presets names '{bad}', which is not in presets"
                    ));
                }
                p
            }
        },
        install_profiles: {
            let p = strings(v, "profiles")?;
            if let Some(bad) = p.iter().find(|x| !INSTALL_PROFILES.contains(&x.as_str())) {
                return Err(format!(
                    "profiles '{bad}' is not appliance, workstation or embedded"
                ));
            }
            p
        },
        platforms: strings(v, "platforms")?,
        chassis: {
            let c = strings(v, "chassis")?;
            if let Some(bad) = c.iter().find(|x| !CHASSIS.contains(&x.as_str())) {
                return Err(format!("chassis '{bad}' is not desktop or laptop"));
            }
            c
        },
        laptop_use: {
            let u = strings(v, "laptop_use")?;
            if let Some(bad) = u.iter().find(|x| !LAPTOP_USE.contains(&x.as_str())) {
                return Err(format!("laptop_use '{bad}' is not stationary or portable"));
            }
            u
        },
        tier,
        lockout_risk,
        verify_only,
        guidance,
        opt_in: v.field("opt_in").and_then(Value::as_bool).unwrap_or(false),
        registry_fragment: fragment,
        root_tree,
        row_switch,
        root: granted_root,
        footprint: v.field("footprint").cloned().unwrap_or(json::obj(vec![])),
        apply,
        verify: script(dir, v, "verify")?,
        repair,
        remove: changing("remove")?,
        plan,
        restore,
        capture,
        dir: dir.to_path_buf(),
        name,
    })
}

pub struct Loaded {
    pub modules: Vec<Manifest>,
    /// One line per module directory that has a `module.json` and could not be used.
    pub problems: Vec<String>,
}

/// Every module under `modules`, in name order. A directory without `module.json` (such as `lib`) is skipped.
/// The modules this Mac runs: `load_all` without an opt-in module the owner has not turned on (`module.<name>` is
/// `on` in `decisions.json`). An opt-in module that `prefs` does not know stays out. A module whose `profiles` list does not
/// name this install `profile` stays out too: the plan, the verify and the apply never see it. (`load_all` keeps it, for the
/// recovery of a journal that names one.)
pub fn load_enabled(modules: &Path, state: &Path, profile: bold_helper_core::Profile) -> Loaded {
    let mut loaded = load_all(modules);
    let d = crate::prefs::read(state);
    loaded.modules.retain(|m| {
        (!m.opt_in || crate::prefs::module_on(&d, &m.name)) && m.fits_profile(profile.name())
    });
    loaded
}

pub fn load_all(modules: &Path) -> Loaded {
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(modules)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.join("module.json").is_file())
        .collect();
    dirs.sort();
    let mut out = Loaded {
        modules: vec![],
        problems: vec![],
    };
    for d in dirs {
        let who = d
            .file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        let parsed = std::fs::read_to_string(d.join("module.json"))
            .map_err(|e| e.to_string())
            .and_then(|t| json::parse(&t))
            .and_then(|v| parse(&d, &v));
        match parsed {
            Ok(m) => out.modules.push(m),
            Err(e) => out.problems.push(format!("{who}: {e}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `changes` in plain words sets the apply's tier; without the key it is Tier 2.
    #[test]
    fn changes_says_the_tier() {
        let tier = |j: &str| changes_tier(&json::parse(j).unwrap());
        assert_eq!(tier(r#"{"changes":"none"}"#), Ok(1));
        assert_eq!(tier(r#"{"changes":"setting"}"#), Ok(2));
        assert_eq!(tier(r#"{}"#), Ok(2));
        assert!(tier(r#"{"changes":"some"}"#).is_err());
    }

    /// The personal preset: every shipped module lists it; the modules it leaves out by default are those whose
    /// `opt_in_presets` names it (`prefs::PERSONAL_OPT_IN_MODULES`), and each applies there only with `allow.<name> on`.
    /// Under `server` the same module applies whatever `allow` says.
    #[test]
    fn the_personal_preset_leaves_out_power_boot_and_name_until_the_owner_allows_them() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let tmp = std::env::temp_dir().join(format!("bhm-personal-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let shipped = tmp.join("modules");
        let st = std::process::Command::new("/bin/sh")
            .arg(repo.join("scripts/modules-json.sh"))
            .arg(repo.join("modules"))
            .arg(&shipped)
            .status()
            .unwrap();
        assert!(st.success());
        let all = load_all(&shipped);
        assert!(all.problems.is_empty(), "{:?}", all.problems);
        for m in &all.modules {
            assert!(
                m.presets.iter().any(|p| p == "personal"),
                "{} lists personal",
                m.name
            );
        }
        let held: Vec<String> = all
            .modules
            .iter()
            .filter(|m| m.opt_in_presets.iter().any(|p| p == "personal"))
            .map(|m| m.name.clone())
            .collect();
        assert_eq!(held, crate::prefs::PERSONAL_OPT_IN_MODULES);
        let state = tmp.join("state");
        std::fs::create_dir_all(&state).unwrap();
        let power = all.modules.iter().find(|m| m.name == "power").unwrap();
        assert!(
            !power.applies(&state, "personal", "macos"),
            "left out by default"
        );
        assert!(power.applies(&state, "server", "macos"));
        assert!(power.applies(&state, "shared", "macos"));
        std::fs::write(
            state.join("decisions.json"),
            r#"{"v":1,"preset":"personal","prefs":{"allow.power":"on"}}"#,
        )
        .unwrap();
        assert!(
            power.applies(&state, "personal", "macos"),
            "the owner allowed it"
        );
        let boot = all.modules.iter().find(|m| m.name == "boot").unwrap();
        assert!(
            !boot.applies(&state, "personal", "macos"),
            "one allow per module"
        );
        let security = all.modules.iter().find(|m| m.name == "security").unwrap();
        assert!(
            security.applies(&state, "personal", "macos"),
            "a report-only module runs"
        );
        // A manifest whose opt_in_presets names a preset it does not list is refused.
        let bad = parse(&power.dir, &{
            let mut v =
                json::parse(&std::fs::read_to_string(power.dir.join("module.json")).unwrap())
                    .unwrap();
            v.set("opt_in_presets", json::arr(vec![json::s("desktop")]));
            v
        });
        assert!(bad.is_err_and(|e| e.contains("not in presets")));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// The shipped opt-in modules are `prefs::OPT_IN_MODULES`, and each is loaded only once its preference is `on`.
    #[test]
    fn an_opt_in_module_runs_only_when_the_owner_turns_it_on() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let tmp = std::env::temp_dir().join(format!("bhm-optin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let shipped = tmp.join("modules");
        let st = std::process::Command::new("/bin/sh")
            .arg(repo.join("scripts/modules-json.sh"))
            .arg(repo.join("modules"))
            .arg(&shipped)
            .status()
            .unwrap();
        assert!(st.success());
        let names = |l: &Loaded| l.modules.iter().map(|m| m.name.clone()).collect::<Vec<_>>();
        let all = load_all(&shipped);
        assert!(all.problems.is_empty(), "{:?}", all.problems);
        let opt_in: Vec<String> = all
            .modules
            .iter()
            .filter(|m| m.opt_in)
            .map(|m| m.name.clone())
            .collect();
        assert_eq!(opt_in, crate::prefs::OPT_IN_MODULES);
        let state = tmp.join("state");
        std::fs::create_dir_all(&state).unwrap();
        // No decisions: neither runs; every other module does.
        let none = names(&load_enabled(
            &shipped,
            &state,
            bold_helper_core::Profile::Appliance,
        ));
        assert!(!none.contains(&"qs".to_string()) && !none.contains(&"home".to_string()));
        assert!(!none.contains(&"tokens".to_string()));
        assert_eq!(none.len(), all.modules.len() - opt_in.len());
        // The four root-tree modules name the appliance: the workstation is not offered them, the appliance is. Every other
        // shipped module is still offered in both (the filter is the `profiles` key, nothing else).
        let ws = names(&load_enabled(
            &shipped,
            &state,
            bold_helper_core::Profile::Workstation,
        ));
        for m in ["battery", "cpu", "net", "tcc"] {
            assert!(
                none.contains(&m.to_string()) && !ws.contains(&m.to_string()),
                "{m}"
            );
        }
        let named: Vec<&str> = all
            .modules
            .iter()
            .filter(|m| !m.install_profiles.is_empty())
            .map(|m| m.name.as_str())
            .collect();
        assert_eq!(named, ["battery", "cpu", "net", "tcc"]);
        assert_eq!(ws.len(), none.len() - named.len());
        // `module.qs on`: qs runs, home still does not.
        std::fs::write(
            crate::prefs::path(&state),
            r#"{"v":1,"prefs":{"module.qs":"on","module.home":"off"}}"#,
        )
        .unwrap();
        let some = names(&load_enabled(
            &shipped,
            &state,
            bold_helper_core::Profile::Appliance,
        ));
        assert!(some.contains(&"qs".to_string()) && !some.contains(&"home".to_string()));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// `profiles` is the install-profile list.
    #[test]
    fn a_profiles_list_filters_the_install_profile() {
        let dir = std::env::temp_dir().join(format!("bhm-profiles-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let m = dir.join("ledger");
        std::fs::create_dir_all(&m).unwrap();
        for f in ["apply.sh", "verify.sh", "repair.sh", "remove.sh"] {
            std::fs::write(m.join(f), "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(m.join(f), std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let doc = |extra: &str| {
            json::parse(&format!(
                r#"{{"name":"ledger",{extra}"platforms":["macos"],
                "commands":{{"apply":"apply.sh","verify":"verify.sh","repair":"repair.sh","remove":"remove.sh"}}}}"#
            ))
            .unwrap()
        };
        // No `profiles`: every install profile offers it.
        let any = parse(&m, &doc(r#""presets":["server"],"#)).unwrap();
        assert!(any.fits_profile("appliance") && any.fits_profile("workstation"));
        assert!(any.install_profiles.is_empty());
        // No `repair` command: applying again is the repair.
        let mut bare = doc(r#""presets":["server"],"#);
        let commands = r#"{"apply":"apply.sh","verify":"verify.sh","remove":"remove.sh"}"#;
        bare.set("commands", json::parse(commands).unwrap());
        assert_eq!(parse(&m, &bare).unwrap().repair, any.apply);
        // `profiles = ["appliance"]` with `presets`: the appliance only. The presets are untouched.
        let only = parse(
            &m,
            &doc(r#""presets":["server"],"profiles":["appliance"],"#),
        )
        .unwrap();
        assert!(only.fits_profile("appliance") && !only.fits_profile("workstation"));
        assert_eq!(only.presets, ["server"]);
        // A name that is no install profile is refused, not ignored (a typo would otherwise offer the module everywhere).
        assert!(parse(
            &m,
            &doc(r#""presets":["server"],"profiles":["applaince"],"#)
        )
        .is_err());
        // `load_enabled` leaves the module out of a profile it does not name, and `load_all` keeps it (recovery).
        std::fs::write(
            m.join("module.json"),
            json::to_string(&doc(r#""presets":["server"],"profiles":["appliance"],"#)),
        )
        .unwrap();
        let state = dir.join("state");
        std::fs::create_dir_all(&state).unwrap();
        let names = |l: &Loaded| l.modules.iter().map(|m| m.name.clone()).collect::<Vec<_>>();
        use bold_helper_core::Profile;
        assert_eq!(
            names(&load_enabled(&dir, &state, Profile::Appliance)),
            ["ledger"]
        );
        assert!(names(&load_enabled(&dir, &state, Profile::Workstation)).is_empty());
        assert_eq!(names(&load_all(&dir)), ["ledger"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A `verify_only` module changes nothing, so it takes no dead-man, row or setting tier. `tailnet` said `lockout_risk`,
    /// and `module repair tailnet` armed a dead-man over a script that does nothing and waited for `confirm`.
    #[test]
    fn a_verify_only_module_takes_no_lockout_risk_row_or_setting() {
        let dir = std::env::temp_dir().join(format!("bhm-only-{}", std::process::id()));
        let m = dir.join("look");
        std::fs::create_dir_all(&m).unwrap();
        for f in ["apply.sh", "verify.sh", "remove.sh"] {
            std::fs::write(m.join(f), "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(m.join(f), std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let doc = |extra: &str| {
            json::parse(&format!(
                r#"{{"name":"look","presets":["server"],"platforms":["macos"],"verify_only":true,{extra}
                "commands":{{"apply":"apply.sh","verify":"verify.sh","remove":"remove.sh"}}}}"#
            ))
            .unwrap()
        };
        assert!(parse(&m, &doc(r#""changes":"none","#)).is_ok());
        for bad in [
            r#""changes":"none","lockout_risk":true,"#,
            r#""changes":"none","registry_fragment":true,"#,
            r#""changes":"setting","#,
            "",
        ] {
            assert!(parse(&m, &doc(bad)).is_err(), "{bad}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A rollback puts the old release's manifests back while this helperd may still run. The shapes are those of 0.1.93:
    /// keys that are gone since are ignored and its scripts are used. Only its `tailnet` is refused (`verify_only` with
    /// `lockout_risk`), and that does not touch the others.
    #[test]
    fn the_manifests_of_the_release_before_load_but_tailnet() {
        let dir = std::env::temp_dir().join(format!("bhm-before-{}", std::process::id()));
        let old = |name: &str, flags: &str| {
            let m = dir.join(name);
            std::fs::create_dir_all(&m).unwrap();
            for f in [
                "apply.sh",
                "verify.sh",
                "remove.sh",
                "plan.sh",
                "restore.sh",
            ] {
                std::fs::write(m.join(f), "#!/bin/sh\n").unwrap();
                std::fs::set_permissions(m.join(f), std::fs::Permissions::from_mode(0o755))
                    .unwrap();
            }
            let doc = format!(
                r#"{{"name":"{name}","category":"x","presets":["server"],"platforms":["macos"],{flags},
                "grants":{{"root":true,"tcc":[],"fda":false}},"footprint":{{"files":[],"plists":[]}},
                "commands":{{"apply":"apply.sh","verify":"verify.sh","repair":"apply.sh","remove":"remove.sh",
                "plan":"plan.sh","restore":"restore.sh"}}}}"#
            );
            std::fs::write(m.join("module.json"), doc).unwrap();
        };
        old("power", r#""changes":"setting","lockout_risk":false"#);
        old(
            "security",
            r#""changes":"none","verify_only":true,"lockout_risk":false"#,
        );
        old(
            "tailnet",
            r#""changes":"none","verify_only":true,"lockout_risk":true"#,
        );
        let got = load_all(&dir);
        let names: Vec<&str> = got.modules.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, ["power", "security"]);
        assert!(got.modules.iter().all(|m| m.script(Cmd::Repair).is_some()));
        assert_eq!(got.problems.len(), 1, "{:?}", got.problems);
        assert!(got.problems[0].starts_with("tailnet: verify_only"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A laptop-only manifest applies on a laptop and not on a desktop; one with both never asks the host.
    #[test]
    fn a_laptop_only_module_is_filtered_by_chassis() {
        let dir = std::env::temp_dir().join(format!("bhm-chassis-{}", std::process::id()));
        let m = dir.join("lid");
        std::fs::create_dir_all(&m).unwrap();
        for f in ["apply.sh", "verify.sh", "repair.sh", "remove.sh"] {
            std::fs::write(m.join(f), "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(m.join(f), std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let doc = |chassis: &str| {
            json::parse(&format!(
                r#"{{"name":"lid","presets":["server"],"platforms":["macos"],"chassis":{chassis},
                "commands":{{"apply":"apply.sh","verify":"verify.sh","repair":"repair.sh","remove":"remove.sh"}}}}"#
            ))
            .unwrap()
        };
        let laptop = parse(&m, &doc(r#"["laptop"]"#)).unwrap();
        assert!(laptop.fits_chassis(|| "laptop"));
        assert!(!laptop.fits_chassis(|| "desktop"));
        let both = parse(&m, &doc(r#"["desktop","laptop"]"#)).unwrap();
        assert!(both.fits_chassis(|| panic!("a module for both never probes")));
        assert!(parse(&m, &doc(r#"["labtop"]"#)).is_err());
        // `laptop_use`: a filter on a laptop only. A desktop passes; absent or both uses never probe.
        let with = |u: &str| {
            let mut d = doc(r#"["laptop"]"#);
            d.set("laptop_use", json::parse(u).unwrap());
            parse(&m, &d)
        };
        let st = with(r#"["stationary"]"#).unwrap();
        assert!(st.fits_laptop_use(|| "laptop", || "stationary"));
        assert!(!st.fits_laptop_use(|| "laptop", || "portable"));
        assert!(st.fits_laptop_use(|| "desktop", || panic!("a desktop never reads the use")));
        assert!(laptop.fits_laptop_use(|| panic!("no key, no probe"), || panic!("no key, no read")));
        let both_uses = with(r#"["stationary","portable"]"#).unwrap();
        assert!(both_uses.fits_laptop_use(|| panic!("both uses never probe"), || "portable"));
        assert!(with(r#"["always"]"#).is_err());
        // The info line: a laptop says its use and the way to change it; a desktop says nothing.
        let none = std::env::temp_dir().join(format!("bhm-lu-{}", std::process::id()));
        let line = laptop_use_line(&none, "laptop").unwrap();
        assert!(
            line.ok
                && line
                    .detail
                    .starts_with("this MacBook: portable (default); if it stays plugged in")
        );
        assert!(laptop_use_line(&none, "desktop").is_none());
        assert_eq!(
            chassis_of("Now drawing from 'AC Power'\n -InternalBattery-0 (id=1)"),
            "laptop"
        );
        assert_eq!(chassis_of("Now drawing from 'AC Power'\n"), "desktop");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_pmset_that_did_not_answer_is_asked_again_and_an_answer_is_kept() {
        let (t, mut kept) = (Instant::now(), None);
        let never = || -> String { panic!("asked again") };
        assert_eq!(chassis_kept(&mut kept, t, String::new), "desktop");
        // Within the minute it is not asked again; after it, the MacBook is a laptop, and that is kept.
        assert_eq!(chassis_kept(&mut kept, t, never), "desktop");
        let later = t + CHASSIS_RETRY;
        let laptop = || " -InternalBattery-0 (id=1)".to_string();
        assert_eq!(chassis_kept(&mut kept, later, laptop), "laptop");
        assert_eq!(
            chassis_kept(&mut kept, later + CHASSIS_RETRY, never),
            "laptop"
        );
        // A desktop's answer is kept too.
        let mut kept = None;
        let desktop = || "Now drawing from 'AC Power'".to_string();
        assert_eq!(chassis_kept(&mut kept, t, desktop), "desktop");
        assert_eq!(chassis_kept(&mut kept, later, never), "desktop");
    }
}
