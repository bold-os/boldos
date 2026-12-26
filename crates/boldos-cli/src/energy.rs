//! `boldos energy` (`docs/parts/energy.md`): how many watts this Mac draws, the kWh that adds up to, and an estimate
//! of the cost.
//!
//! - `energy` (a CLI-local verb, so `boldos mcp` has it as a read tool) shows the store and the price. It writes nothing.
//! - `energy run` is the sampler. A supervisor row runs it (`modules/energy`). Every 10 s it runs `bold-power read`
//!   (`tools/bold-power`), integrates the watts with the real time between two reads, and appends one line a minute
//!   to `minutes.jsonl`. It never integrates across a gap of more than 5 minutes, a sleep, or a read that failed.
//!
//! The store holds numbers only: a minute, Wh, the mean and the largest W, the source and the scope.

use crate::dirs;
use crate::helper::{self, Helper};
use crate::hogs::{hog_fields, hog_view};
use bold_proto::exec;
use bold_proto::json::{self, n, obj, opt_n, opt_s, s, Value};
use bold_proto::Envelope;
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

/// The price and model tables, compiled in (`catalog/energy-prices.json`): no network fetch.
pub const PRICES_JSON: &str = include_str!("../../../catalog/energy-prices.json");
/// Seconds between two reads.
pub const TICK_S: u64 = 10;
/// A longer gap between two reads is never integrated.
pub const GAP_S: f64 = 300.0;
/// Slack between the wall clock and the monotonic clock that is not a sleep.
const SLEEP_SLACK_S: f64 = 5.0;
/// Minutes older than this many days are folded into one line a day.
const KEEP_DAYS: i64 = 30;
/// The hours of a year (365.25 days).
const YEAR_H: f64 = 8766.0;
/// The IP lookup is kept this long.
const IP_CACHE_S: i64 = 30 * 86_400;
const IP_URL: &str = "https://get.geojs.io/v1/ip/geo.json";

// ── the integrator ────────────────────────────────────────────────────────────────────────────────

/// One minute of the store.
#[derive(Clone, Debug, PartialEq)]
pub struct Minute {
    /// The start of the minute, seconds since the epoch (UTC).
    pub t: i64,
    pub wh: f64,
    pub w_avg: f64,
    pub w_max: f64,
    pub source: String,
    pub scope: String,
    pub samples: u32,
}

impl Minute {
    /// The seconds that the samples cover: one sample a tick, at most the whole minute.
    pub fn sampled_s(&self) -> f64 {
        (f64::from(self.samples) * TICK_S as f64).min(60.0)
    }
    fn to_json(&self) -> Value {
        obj(vec![
            ("t", n(self.t as f64)),
            ("wh", n((self.wh * 1e6).round() / 1e6)),
            ("w_avg", n((self.w_avg * 1e3).round() / 1e3)),
            ("w_max", n((self.w_max * 1e3).round() / 1e3)),
            ("source", s(&self.source)),
            ("scope", s(&self.scope)),
            ("samples", n(self.samples as f64)),
        ])
    }
    fn from_json(v: &Value) -> Option<Minute> {
        Some(Minute {
            t: v.num_of("t")? as i64,
            wh: v.num_of("wh")?,
            w_avg: v.num_of("w_avg")?,
            w_max: v.num_of("w_max")?,
            source: v.str_of("source")?,
            scope: v.str_of("scope")?,
            samples: v.num_of("samples")? as u32,
        })
    }
}

/// Trapezoid integration of the watts into Wh, one minute at a time.
#[derive(Default)]
pub struct Integrator {
    last: Option<(f64, f64)>,
    cur: Option<Minute>,
    wsum: f64,
}

impl Integrator {
    /// There was no reading (or a sleep): the next sample starts a new run and adds nothing for the gap.
    pub fn gap(&mut self) {
        self.last = None;
    }

    /// A sample at wall time `t` (seconds) of `w` watts. `mono_dt` is the seconds since the last sample on the
    /// monotonic clock, which stops during a sleep: when the wall clock moved more than that, the Mac slept and
    /// the interval adds nothing. Returns the minute that this sample closed, if any.
    pub fn push(
        &mut self,
        t: f64,
        w: f64,
        source: &str,
        scope: &str,
        mono_dt: Option<f64>,
    ) -> Option<Minute> {
        let minute = (t / 60.0).floor() as i64 * 60;
        let mut closed = None;
        if self.cur.as_ref().is_some_and(|c| c.t != minute) {
            closed = self.flush();
        }
        let cur = self.cur.get_or_insert_with(|| Minute {
            t: minute,
            wh: 0.0,
            w_avg: 0.0,
            w_max: 0.0,
            source: source.to_string(),
            scope: scope.to_string(),
            samples: 0,
        });
        if let Some((lt, lw)) = self.last {
            let dt = t - lt;
            let slept = mono_dt.is_some_and(|m| dt - m > SLEEP_SLACK_S);
            if dt > 0.0 && dt <= GAP_S && !slept {
                cur.wh += (w + lw) / 2.0 * dt / 3600.0;
            }
        }
        cur.samples += 1;
        cur.w_max = cur.w_max.max(w);
        cur.source = source.to_string();
        cur.scope = scope.to_string();
        self.wsum += w;
        self.last = Some((t, w));
        closed
    }

    /// Close the open minute.
    pub fn flush(&mut self) -> Option<Minute> {
        let mut m = self.cur.take()?;
        if m.samples > 0 {
            m.w_avg = self.wsum / m.samples as f64;
        }
        self.wsum = 0.0;
        Some(m)
    }
}

// ── the reader ────────────────────────────────────────────────────────────────────────────────────

/// One reading: watts, the source name and the scope (`system`, or `chip` for the powermetrics fallback).
#[derive(Clone, Debug, PartialEq)]
pub struct Reading {
    pub t: f64,
    pub watts: f64,
    pub source: String,
    pub scope: String,
}

/// Where `bold-power` is: `BOLD_POWER_BIN`, else the install's `bin/`, else beside this program.
pub fn reader_path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("BOLD_POWER_BIN").filter(|p| !p.is_empty()) {
        return Some(PathBuf::from(p));
    }
    let installed = Path::new(bold_proto::paths::INSTALL).join("bin/bold-power");
    let beside = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|d| d.join("bold-power")));
    [Some(installed), beside]
        .into_iter()
        .flatten()
        .find(|p| p.is_file())
}

/// The reading in one line of `bold-power read`. Err: why there is none.
pub fn parse_reading(line: &str) -> Result<Reading, String> {
    let v = json::parse(line.trim()).map_err(|e| format!("bold-power gave no JSON: {e}"))?;
    match v.num_of("watts") {
        Some(w) if w.is_finite() && w > 0.0 && w <= 1000.0 => Ok(Reading {
            t: v.num_of("t").unwrap_or(0.0),
            watts: w,
            source: v.str_of("source").unwrap_or_default(),
            scope: v.str_of("scope").unwrap_or_else(|| "system".into()),
        }),
        _ => Err(v
            .str_of("reason")
            .unwrap_or_else(|| "bold-power gave no sane reading".into())),
    }
}

fn read_power(bin: &Path) -> Result<Reading, String> {
    let mut c = Command::new(bin);
    c.arg("read");
    let o = exec::run(c, Duration::from_secs(5), exec::Opts::default());
    if !o.success() {
        return Err(format!("bold-power {}", o.why()));
    }
    let mut r = parse_reading(&o.stdout)?;
    if r.t <= 0.0 {
        r.t = bold_proto::time::now_ms() as f64 / 1000.0;
    }
    Ok(r)
}

/// `powermetrics` (root only) prints the chip's package power: `Combined Power (CPU + GPU + ANE): 1234 mW`.
/// It leaves out the rest of the Mac, so its scope is `chip`.
pub fn parse_powermetrics(text: &str) -> Option<f64> {
    let l = text.lines().find(|l| l.contains("Combined Power"))?;
    let mw: f64 = l
        .rsplit(':')
        .next()?
        .trim()
        .strip_suffix("mW")?
        .trim()
        .parse()
        .ok()?;
    (mw > 0.0 && mw <= 1_000_000.0).then_some(mw / 1000.0)
}

fn read_powermetrics() -> Option<Reading> {
    let mut c = Command::new("/usr/bin/powermetrics");
    c.args(["--samplers", "cpu_power", "-n", "1", "-i", "1000"]);
    let o = exec::run(c, Duration::from_secs(10), exec::Opts::default());
    let w = o
        .success()
        .then(|| parse_powermetrics(&o.stdout))
        .flatten()?;
    Some(Reading {
        t: bold_proto::time::now_ms() as f64 / 1000.0,
        watts: w,
        source: "powermetrics".into(),
        scope: "chip".into(),
    })
}

// ── the store ─────────────────────────────────────────────────────────────────────────────────────

/// The store: `BOLD_ENERGY_DIR`, else `/var/boldos/energy` when it exists (the appliance: the supervisor's rows run as
/// `_boldsvc`), else a folder under the home (a development tree).
pub fn store_dir() -> Result<PathBuf, String> {
    dirs::module("BOLD_ENERGY_DIR", Some(bold_proto::paths::DATA), "energy")
        .ok_or_else(|| "HOME is not set".to_string())
}

fn lines_of(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| json::parse(l).ok())
        .collect()
}

pub fn load_minutes(dir: &Path) -> Vec<Minute> {
    lines_of(&dir.join("minutes.jsonl"))
        .iter()
        .filter_map(Minute::from_json)
        .collect()
}

fn append_minute(dir: &Path, m: &Minute) -> std::io::Result<()> {
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("minutes.jsonl"))?;
    writeln!(f, "{}", json::to_string(&m.to_json()))
}

/// Fold the minutes older than `KEEP_DAYS` into one line a day (`days.jsonl`: `t`, `wh`, `w_max`, `minutes`).
/// The rewrite goes through a temporary file. Returns how many minutes were folded.
pub fn compact(dir: &Path, now: i64) -> std::io::Result<usize> {
    let all = load_minutes(dir);
    let cut = now - KEEP_DAYS * 86_400;
    let (old, keep): (Vec<&Minute>, Vec<&Minute>) = all.iter().partition(|m| m.t < cut);
    if old.is_empty() {
        return Ok(0);
    }
    let mut days: BTreeMap<i64, (f64, f64, u32)> = BTreeMap::new();
    for m in &old {
        let e = days.entry(m.t.div_euclid(86_400) * 86_400).or_default();
        e.0 += m.wh;
        e.1 = e.1.max(m.w_max);
        e.2 += 1;
    }
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("days.jsonl"))?;
    for (t, (wh, w_max, minutes)) in &days {
        let line = obj(vec![
            ("t", n(*t as f64)),
            ("wh", n((wh * 1e6).round() / 1e6)),
            ("w_max", n(*w_max)),
            ("minutes", n(*minutes as f64)),
        ]);
        writeln!(f, "{}", json::to_string(&line))?;
    }
    let text: String = keep
        .iter()
        .map(|m| json::to_string(&m.to_json()) + "\n")
        .collect();
    bold_proto::fsx::write_atomic(&dir.join("minutes.jsonl"), text.as_bytes(), 0o644, false)?;
    Ok(old.len())
}

/// Is `energy.measure` on? Read from `decisions.json` in the state folder (it is world readable): the owner's value,
/// else the preset's default (`off` under `personal`; the preset is the file's, else the seeded `<state>/preset`);
/// unreadable is on.
fn measuring() -> bool {
    let state = Path::new(bold_proto::paths::STATE);
    let decisions = std::fs::read_to_string(state.join("decisions.json"))
        .ok()
        .and_then(|t| json::parse(&t).ok());
    let seeded = || {
        std::fs::read_to_string(state.join("preset"))
            .ok()
            .map(|t| t.trim().to_string())
    };
    measuring_in(decisions.as_ref(), seeded)
}

/// `measuring` on a parsed decisions file (None: absent or unreadable) and the seeded preset. Pure but for `seeded`.
fn measuring_in(decisions: Option<&json::Value>, seeded: impl FnOnce() -> Option<String>) -> bool {
    const ID: &str = "energy.measure";
    if let Some(v) = decisions
        .and_then(|d| d.get("prefs"))
        .and_then(|m| m.str_of(ID))
    {
        return v != "off";
    }
    let preset = decisions.and_then(|d| d.str_of("preset")).or_else(seeded);
    let default = (preset.as_deref() == Some(bold_proto::verb::PERSONAL))
        .then(|| bold_proto::verb::personal_default(ID))
        .flatten();
    default != Some("off")
}

/// `energy run [--once]`: the sampler loop. `--once` takes one read and prints it (to see that the reader works).
pub fn run(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let once = args.iter().any(|a| a == "--once");
    let Some(bin) = reader_path() else {
        let _ = writeln!(err, "boldos: bold-power was not found (BOLD_POWER_BIN)");
        return 69;
    };
    let dir = match store_dir() {
        Ok(d) => d,
        Err(m) => {
            let _ = writeln!(err, "boldos: {m}");
            return 70;
        }
    };
    if once {
        return match read_power(&bin) {
            Ok(r) => {
                let _ = writeln!(out, "{:.2} W from {} ({})", r.watts, r.source, r.scope);
                0
            }
            Err(m) => {
                let _ = writeln!(out, "no reading: {m}");
                0
            }
        };
    }
    if let Err(e) = std::fs::create_dir_all(&dir) {
        let _ = writeln!(err, "boldos: cannot make {}: {e}", dir.display());
        return 70;
    }
    let root = nix::unistd::getuid().is_root();
    let mut integ = Integrator::default();
    let mut last_mono: Option<Instant> = None;
    let mut last_compact = 0i64;
    loop {
        let started = Instant::now();
        let now = bold_proto::time::now_s() as i64;
        if now - last_compact > 86_400 {
            let _ = compact(&dir, now);
            last_compact = now;
        }
        let reading = if measuring() {
            read_power(&bin)
                .ok()
                .or_else(|| root.then(read_powermetrics).flatten())
        } else {
            None
        };
        match reading {
            Some(r) => {
                let mono = last_mono.map(|m| m.elapsed().as_secs_f64());
                if let Some(m) = integ.push(r.t, r.watts, &r.source, &r.scope, mono) {
                    let _ = append_minute(&dir, &m);
                }
                last_mono = Some(Instant::now());
            }
            None => {
                integ.gap();
                last_mono = None;
                if let Some(m) = integ.flush() {
                    let _ = append_minute(&dir, &m);
                }
            }
        }
        std::thread::sleep(Duration::from_secs(TICK_S).saturating_sub(started.elapsed()));
    }
}

// ── the price ─────────────────────────────────────────────────────────────────────────────────────

/// The owner's preferences that the price reads.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Prefs {
    /// `energy.cost` is on: the owner asked for a cost estimate.
    pub cost: bool,
    pub price: Option<f64>,
    pub currency: Option<String>,
    pub region: Option<String>,
    pub locate_ip: bool,
}

/// The price in force, and where it came from.
#[derive(Clone, Debug, PartialEq)]
pub struct Price {
    pub per_kwh: f64,
    /// Empty when the owner gave a price and no currency, and no table says which.
    pub currency: String,
    /// `your price`, `your region`, `public address lookup`, `time zone guess` or `locale guess`.
    pub basis: String,
    /// What the number is: the table's source and period, or "set by you".
    pub source: String,
    pub region: Option<String>,
    pub date: String,
}

/// `US-TX`, `US`, `EU`, `DE` to a price from the table. Err: no price for it.
pub fn region_price(
    table: &Value,
    region: &str,
) -> Result<(f64, String, String, String, String), String> {
    let no = || {
        format!(
            "no price for {region}; set one with: boldos prefs set energy.price <amount per kWh>"
        )
    };
    let us = table.field("us").ok_or_else(no)?;
    let eu = table.field("eu").ok_or_else(no)?;
    let label =
        |t: &Value, what: &str| format!("{} ({what})", t.str_of("source").unwrap_or_default());
    let (code, state) = match region.split_once('-') {
        Some((c, st)) => (c, Some(st)),
        None => (region, None),
    };
    if code == "US" {
        let cents = match state {
            Some(st) => us
                .get("states")
                .and_then(|m| m.get(st))
                .and_then(|r| r.num_of("cents"))
                .ok_or_else(no)?,
            None => us.num_of("avg_cents").ok_or_else(no)?,
        };
        let what = if state.is_some() {
            "state"
        } else {
            "U.S. average"
        };
        return Ok((
            cents / 100.0,
            "USD".into(),
            label(us, what),
            us.str_of("period").unwrap_or_default(),
            region.to_string(),
        ));
    }
    let per = if code == "EU" && state.is_none() {
        eu.num_of("avg")
    } else if state.is_none() {
        eu.get("countries").and_then(|m| m.num_of(code))
    } else {
        None
    };
    let per = per.ok_or_else(no)?;
    let what = if code == "EU" {
        "EU average"
    } else {
        "country"
    };
    Ok((
        per,
        "EUR".into(),
        label(eu, what),
        eu.str_of("period").unwrap_or_default(),
        region.to_string(),
    ))
}

/// A guess of the region from the time zone name and the locale, with no network. The time zone wins (it is where
/// the Mac is); the locale's country is the fallback. A U.S. time zone gives `US` (the state is not known), except
/// the two that hold one state.
pub fn guess_region(tz: &str, locale: &str) -> Option<(String, &'static str)> {
    let city = tz.rsplit('/').next().unwrap_or("");
    let from_tz = if tz == "Pacific/Honolulu" {
        Some("US-HI")
    } else if tz == "America/Anchorage" {
        Some("US-AK")
    } else if tz.starts_with("US/")
        || tz.starts_with("America/")
            && matches!(
                city,
                "New_York"
                    | "Chicago"
                    | "Denver"
                    | "Los_Angeles"
                    | "Phoenix"
                    | "Detroit"
                    | "Boise"
                    | "Indianapolis"
                    | "Louisville"
                    | "Juneau"
                    | "Adak"
            )
    {
        Some("US")
    } else if tz.starts_with("Europe/") || tz == "Asia/Nicosia" {
        match city {
            "Berlin" => Some("DE"),
            "Paris" => Some("FR"),
            "Madrid" => Some("ES"),
            "Rome" => Some("IT"),
            "Amsterdam" => Some("NL"),
            "Brussels" => Some("BE"),
            "Vienna" => Some("AT"),
            "Warsaw" => Some("PL"),
            "Prague" => Some("CZ"),
            "Stockholm" => Some("SE"),
            "Copenhagen" => Some("DK"),
            "Helsinki" => Some("FI"),
            "Dublin" => Some("IE"),
            "Lisbon" => Some("PT"),
            "Athens" => Some("GR"),
            "Budapest" => Some("HU"),
            "Bucharest" => Some("RO"),
            "Sofia" => Some("BG"),
            "Zagreb" => Some("HR"),
            "Ljubljana" => Some("SI"),
            "Bratislava" => Some("SK"),
            "Tallinn" => Some("EE"),
            "Riga" => Some("LV"),
            "Vilnius" => Some("LT"),
            "Luxembourg" => Some("LU"),
            "Malta" => Some("MT"),
            "Nicosia" => Some("CY"),
            _ => None,
        }
    } else {
        None
    };
    if let Some(r) = from_tz {
        return Some((r.to_string(), "time zone guess"));
    }
    // `en_US`, `de_DE@calendar=gregorian`: the part after the `_`.
    let cc = locale
        .split('@')
        .next()
        .and_then(|l| l.split_once('_'))
        .map(|(_, c)| c.to_ascii_uppercase())?;
    const EU: [&str; 27] = [
        "BE", "BG", "CZ", "DK", "DE", "EE", "IE", "GR", "ES", "FR", "HR", "IT", "CY", "LV", "LT",
        "LU", "HU", "MT", "NL", "AT", "PL", "PT", "RO", "SI", "SK", "FI", "SE",
    ];
    (cc == "US" || EU.contains(&cc.as_str())).then_some((cc, "locale guess"))
}

/// The answer while `energy.cost` is off: kWh only, no price.
pub const COST_OFF: &str =
    "the cost estimate is off; turn it on with: boldos prefs set energy.cost on";

/// The price: the owner's own, then the owner's region, then (only when `energy.locate` is `ip`) the region from
/// the address lookup, then the offline guess. Err: why there is no price.
pub fn resolve_price(
    table: &Value,
    p: &Prefs,
    tz: &str,
    locale: &str,
    ip_region: Option<&str>,
) -> Result<Price, String> {
    if let Some(x) = p.price {
        let currency = p.currency.clone().unwrap_or_else(|| {
            p.region
                .as_deref()
                .and_then(|r| region_price(table, r).ok())
                .map(|t| t.1)
                .unwrap_or_default()
        });
        return Ok(Price {
            per_kwh: x,
            currency,
            basis: "your price".into(),
            source: "set by you (boldos prefs set energy.price)".into(),
            region: None,
            date: String::new(),
        });
    }
    let (region, basis) = if let Some(r) = &p.region {
        (r.clone(), "your region")
    } else if let Some(r) = ip_region.filter(|_| p.locate_ip) {
        (r.to_string(), "public address lookup")
    } else if let Some(guess) = guess_region(tz, locale) {
        guess
    } else {
        return Err(
            "no price: the region is not known; set boldos prefs set energy.region (for example US-TX or DE) or energy.price"
                .into(),
        );
    };
    let (per, cur, source, date, region) = region_price(table, &region)?;
    Ok(Price {
        per_kwh: per,
        currency: p.currency.clone().unwrap_or(cur),
        basis: basis.into(),
        source,
        region: Some(region),
        date,
    })
}

/// Where the answer of the address lookup is kept: a folder of the caller. The appliance's store belongs to the sampler's
/// user, and the owner who runs `boldos energy` cannot write there. Root keeps it in the store: its HOME can be the
/// owner's.
fn ip_dir(store: &Path) -> PathBuf {
    if nix::unistd::getuid().is_root() {
        return store.to_path_buf();
    }
    dirs::module("BOLD_ENERGY_DIR", None, "energy").unwrap_or_else(|| store.to_path_buf())
}

/// One request to the address lookup.
fn ip_lookup() -> Option<Value> {
    let mut c = Command::new("/usr/bin/curl");
    c.args([
        "--silent",
        "--show-error",
        "--max-time",
        "10",
        "--proto",
        "=https",
        "--tlsv1.2",
        IP_URL,
    ]);
    let o = exec::run(c, Duration::from_secs(15), exec::Opts::default());
    json::parse(&o.stdout).ok().filter(|_| o.success())
}

/// The region from the address lookup (`energy.locate ip`), cached 30 days in `dir` (`ip_dir`). The answer holds only the
/// country and the region name; the address is not kept.
fn ip_region(
    dir: &Path,
    table: &Value,
    now: i64,
    lookup: impl FnOnce() -> Option<Value>,
) -> Option<String> {
    let cache = dir.join("ipgeo.json");
    let cached = std::fs::read_to_string(&cache)
        .ok()
        .and_then(|t| json::parse(&t).ok())
        .filter(|v| now - v.num_of("t").unwrap_or(0.0) as i64 <= IP_CACHE_S);
    let v = match cached {
        Some(v) => v,
        None => {
            let r = lookup()?;
            let v = obj(vec![
                ("t", n(now as f64)),
                ("country", opt_s(&r.str_of("country_code"))),
                ("region", opt_s(&r.str_of("region"))),
            ]);
            let _ = std::fs::create_dir_all(dir);
            let _ =
                bold_proto::fsx::write_atomic(&cache, json::to_string(&v).as_bytes(), 0o644, false);
            v
        }
    };
    let country = v.str_of("country")?.to_ascii_uppercase();
    if country == "US" {
        let name = v.str_of("region")?;
        let states = table.get("us")?.get("states")?.as_obj()?;
        let code = states
            .iter()
            .find(|(_, r)| r.str_of("name").as_deref() == Some(name.as_str()))
            .map(|(c, _)| c.clone())?;
        return Some(format!("US-{code}"));
    }
    Some(country)
}

// ── the report ────────────────────────────────────────────────────────────────────────────────────

/// What `report` needs besides the store.
pub struct Inputs<'a> {
    pub now: i64,
    /// Seconds from UTC of this Mac's time zone now, for "today".
    pub utc_offset_s: i64,
    pub live: Result<Reading, String>,
    pub price: Result<Price, String>,
    pub model: &'a str,
    pub prefs_note: Option<String>,
}

fn kwh_since(rows: &[Minute], since: i64) -> f64 {
    rows.iter()
        .filter(|m| m.t >= since)
        .map(|m| m.wh)
        .sum::<f64>()
        / 1000.0
}

fn cost_of(kwh: f64, p: &Result<Price, String>) -> Value {
    opt_n(p.as_ref().ok().map(|p| kwh * p.per_kwh))
}

/// The data of the `energy` answer.
pub fn report(rows: &[Minute], table: &Value, i: &Inputs) -> Value {
    let local_midnight = (i.now + i.utc_offset_s).div_euclid(86_400) * 86_400 - i.utc_offset_s;
    let win = |sec: i64| {
        let k = kwh_since(rows, i.now - sec);
        obj(vec![("kwh", n(k)), ("cost", cost_of(k, &i.price))])
    };
    let today = kwh_since(rows, local_midnight);
    let r30: Vec<&Minute> = rows.iter().filter(|m| m.t >= i.now - 30 * 86_400).collect();
    let hours30 = r30.iter().map(|m| m.sampled_s()).sum::<f64>() / 3600.0;
    // The mean of the samples, not Wh over hours: the first sample after a gap adds no Wh.
    let samples30: f64 = r30.iter().map(|m| f64::from(m.samples)).sum();
    let wsum30: f64 = r30.iter().map(|m| m.w_avg * f64::from(m.samples)).sum();
    let avg_w = (hours30 >= 1.0).then(|| wsum30 / samples30);
    let year_kwh = avg_w.map(|w| w * YEAR_H / 1000.0);
    let measured = obj(vec![
        ("hours_30d", n((hours30 * 100.0).round() / 100.0)),
        ("avg_w_30d", opt_n(avg_w)),
        ("minutes_total", n(rows.len() as f64)),
        ("first", opt_n(rows.first().map(|m| m.t as f64))),
        ("last", opt_n(rows.last().map(|m| m.t as f64))),
    ]);
    let now_v = match &i.live {
        Ok(r) => obj(vec![
            ("watts", n(r.watts)),
            ("source", s(&r.source)),
            ("scope", s(&r.scope)),
        ]),
        Err(m) => obj(vec![("watts", Value::Null), ("reason", s(m))]),
    };
    let price_v = match &i.price {
        Ok(p) => obj(vec![
            ("per_kwh", n((p.per_kwh * 1e6).round() / 1e6)),
            ("currency", s(&p.currency)),
            ("basis", s(&p.basis)),
            ("source", s(&p.source)),
            ("period", s(&p.date)),
            ("region", opt_s(&p.region)),
            ("estimate", Value::Bool(true)),
        ]),
        Err(m) => obj(vec![
            ("per_kwh", Value::Null),
            ("off", Value::Bool(m == COST_OFF)),
            ("error", s(m)),
        ]),
    };
    // With no measurement, the model table gives a range: the Mac's idle and its maximum, from the wall.
    let estimate = if rows.is_empty() {
        table
            .get("models")
            .and_then(|m| m.get("list"))
            .and_then(|l| l.get(i.model))
            .map(|m| {
                let idle = m.num_of("idle_w").unwrap_or(0.0);
                let max = m.num_of("max_w").unwrap_or(0.0);
                let k = idle * YEAR_H / 1000.0;
                obj(vec![
                    ("label", s("estimate (model table)")),
                    ("model", opt_s(&m.str_of("name"))),
                    ("idle_w", n(idle)),
                    ("max_w", n(max)),
                    ("year_kwh_at_idle", n(k)),
                    ("year_cost_at_idle", cost_of(k, &i.price)),
                    (
                        "source",
                        opt_s(&table.get("models").and_then(|m| m.str_of("source"))),
                    ),
                ])
            })
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    obj(vec![
        ("now", now_v),
        (
            "today",
            obj(vec![("kwh", n(today)), ("cost", cost_of(today, &i.price))]),
        ),
        ("days_7", win(7 * 86_400)),
        ("days_30", win(30 * 86_400)),
        (
            "year",
            obj(vec![
                ("kwh", opt_n(year_kwh)),
                (
                    "cost",
                    year_kwh.map_or(Value::Null, |k| cost_of(k, &i.price)),
                ),
                (
                    "basis",
                    s("the average draw of the last 30 days of measured time, over 8766 hours"),
                ),
            ]),
        ),
        ("measured", measured),
        ("price", price_v),
        ("estimate", estimate),
        ("note", opt_s(&i.prefs_note)),
    ])
}

fn out_of(program: &str, args: &[&str]) -> String {
    let mut c = Command::new(program);
    c.args(args);
    exec::run(c, Duration::from_secs(3), exec::Opts::default())
        .stdout
        .trim()
        .to_string()
}

fn time_zone() -> String {
    std::fs::read_link("/etc/localtime")
        .ok()
        .and_then(|p| {
            p.to_string_lossy()
                .split_once("zoneinfo/")
                .map(|(_, z)| z.to_string())
        })
        .unwrap_or_default()
}

/// `+0530` to seconds.
fn parse_offset(z: &str) -> i64 {
    let z = z.trim();
    let sign = if z.starts_with('-') { -1 } else { 1 };
    let d = z.trim_start_matches(['+', '-']);
    if d.len() != 4 || !d.bytes().all(|c| c.is_ascii_digit()) {
        return 0;
    }
    let (h, m) = (
        d[..2].parse::<i64>().unwrap_or(0),
        d[2..].parse::<i64>().unwrap_or(0),
    );
    sign * (h * 3600 + m * 60)
}

/// The owner's energy preferences, through the helper. A helper that does not answer gives the defaults.
fn owner_prefs(helper: &dyn Helper) -> (Prefs, Option<String>) {
    let Some(value) = helper::prefs(helper) else {
        return (
            Prefs::default(),
            Some("the preferences could not be read: the defaults are used".to_string()),
        );
    };
    let get = |id: &str| value(id).filter(|v| v != "auto");
    (
        Prefs {
            cost: get("energy.cost").as_deref() == Some("on"),
            price: get("energy.price").and_then(|v| v.parse().ok()),
            currency: get("energy.currency"),
            region: get("energy.region"),
            locate_ip: get("energy.locate").as_deref() == Some("ip"),
        },
        None,
    )
}

/// The answer of the `energy` verb (CLI and MCP). It writes nothing but the cache of an address lookup the owner asked for.
pub fn read(helper: &dyn Helper, now: i64) -> Result<Envelope, String> {
    let dir = store_dir()?;
    let table = json::parse(PRICES_JSON).map_err(|e| format!("energy-prices.json: {e}"))?;
    let (prefs, note) = owner_prefs(helper);
    let rows = load_minutes(&dir);
    let live = match reader_path() {
        Some(b) => read_power(&b),
        None => Err("bold-power was not found".to_string()),
    };
    // With the cost estimate off (the default), no price is resolved: no guess and no address lookup.
    let price = if prefs.cost {
        let ip = (prefs.locate_ip && prefs.price.is_none() && prefs.region.is_none())
            .then(|| ip_region(&ip_dir(&dir), &table, now, ip_lookup))
            .flatten();
        resolve_price(&table, &prefs, &time_zone(), &locale(), ip.as_deref())
    } else {
        Err(COST_OFF.to_string())
    };
    let model = out_of("/usr/sbin/sysctl", &["-n", "hw.model"]);
    let offset = parse_offset(&out_of("/bin/date", &["+%z"]));
    let data = report(
        &rows,
        &table,
        &Inputs {
            now,
            utc_offset_s: offset,
            live,
            price,
            model: &model,
            prefs_note: note,
        },
    );
    let mut e = Envelope::new("energy", true);
    if rows.is_empty() {
        e.next = vec!["boldos energy run --once".to_string()];
    }
    let mut data = data;
    // The power hogs the CPU ledger noted, open and past (`energy apps` says the same).
    if let Ok(cpu) = crate::cpu::state_dir() {
        for (k, v) in hog_fields(&cpu, (now.max(0) as u64) * 1000) {
            data.set(k, v);
        }
    }
    e.data = Some(data);
    Ok(e)
}

fn locale() -> String {
    out_of("/usr/bin/defaults", &["read", "-g", "AppleLocale"])
}

// ── the text view ─────────────────────────────────────────────────────────────────────────────────

fn money(c: &Value, cur: &str) -> String {
    match c.as_f64() {
        Some(x) => format!("{x:.2} {cur}").trim_end().to_string(),
        None => "no price".to_string(),
    }
}

/// The text view (`views::text`).
pub fn view(d: &Value) -> String {
    let cur = d
        .get("price")
        .and_then(|p| p.str_of("currency"))
        .unwrap_or_default();
    let off = d.get("price").is_some_and(|p| p.is("off"));
    let cost = |c: Option<&Value>| {
        if off {
            String::new()
        } else {
            format!(", {}", money(c.unwrap_or(&Value::Null), &cur))
        }
    };
    let mut t = String::new();
    let nowv = d.field("now");
    match nowv.and_then(|v| v.num_of("watts")) {
        Some(w) => t.push_str(&format!(
            "now      {w:.1} W ({}, scope {})\n",
            nowv.and_then(|v| v.str_of("source")).unwrap_or_default(),
            nowv.and_then(|v| v.str_of("scope")).unwrap_or_default()
        )),
        None => t.push_str(&format!(
            "now      no reading: {}\n",
            nowv.and_then(|v| v.str_of("reason")).unwrap_or_default()
        )),
    }
    for (k, label) in [
        ("today", "today   "),
        ("days_7", "7 days  "),
        ("days_30", "30 days "),
    ] {
        if let Some(w) = d.field(k) {
            t.push_str(&format!(
                "{label} {:.3} kWh{}\n",
                w.num_of("kwh").unwrap_or(0.0),
                cost(w.field("cost"))
            ));
        }
    }
    let m = d.field("measured");
    if let Some(y) = d.field("year") {
        match y.num_of("kwh") {
            Some(k) => t.push_str(&format!(
                "a year   {k:.0} kWh{} (the last 30 days' average, {:.0} W, over {:.1} measured hours; a projection)\n",
                cost(y.field("cost")),
                m.and_then(|m| m.num_of("avg_w_30d")).unwrap_or(0.0),
                m.and_then(|m| m.num_of("hours_30d")).unwrap_or(0.0),
            )),
            None => t.push_str("a year   not enough measured time yet (an hour is needed)\n"),
        }
    }
    if let Some(e) = d.field("estimate").filter(|e| e.as_obj().is_some()) {
        t.push_str(&format!(
            "{}: {} idles at {} W and peaks at {} W at the wall (Apple); at idle that is {:.0} kWh a year{}\n",
            e.str_of("label").unwrap_or_default(),
            e.str_of("model").unwrap_or_default(),
            e.num_of("idle_w").unwrap_or(0.0),
            e.num_of("max_w").unwrap_or(0.0),
            e.num_of("year_kwh_at_idle").unwrap_or(0.0),
            cost(e.field("year_cost_at_idle")),
        ));
    }
    match d.field("price") {
        Some(p) if p.num_of("per_kwh").is_some() => t.push_str(&format!(
            "price    {:.4} {cur} per kWh, estimate. Basis: {}. {}{}\n",
            p.num_of("per_kwh").unwrap_or(0.0),
            p.str_of("basis").unwrap_or_default(),
            p.str_of("source").unwrap_or_default(),
            match p.str_of("period").filter(|x| !x.is_empty()) {
                Some(x) => format!(", {x}"),
                None => String::new(),
            }
        )),
        Some(p) => t.push_str(&format!(
            "price    {}\n",
            p.str_of("error").unwrap_or_default()
        )),
        None => {}
    }
    t.push_str("The watts are read at the DC side of the power supply; not verified against a wall meter.\n");
    t.push_str(&hog_view(d));
    if let Some(n) = d.str_of("note") {
        t.push_str(&format!("note     {n}\n"));
    }
    t
}

// ── tests ─────────────────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// `energy.measure`: the owner's value wins; with none, the personal preset (the file's, else the seed) is off and
    /// any other preset, or nothing readable, is on.
    #[test]
    fn measuring_follows_the_owner_then_the_preset() {
        let p = |t: &str| json::parse(t).unwrap();
        let none = || None;
        let seeded = || Some("personal".to_string());
        assert!(measuring_in(None, none), "unreadable is on");
        assert!(!measuring_in(None, seeded), "seeded personal, before setup");
        assert!(!measuring_in(Some(&p(r#"{"preset":"personal"}"#)), none));
        assert!(
            measuring_in(Some(&p(r#"{"preset":"server"}"#)), seeded),
            "the file's preset wins"
        );
        assert!(measuring_in(
            Some(&p(
                r#"{"preset":"personal","prefs":{"energy.measure":"on"}}"#
            )),
            none
        ));
        assert!(!measuring_in(
            Some(&p(r#"{"prefs":{"energy.measure":"off"}}"#)),
            none
        ));
    }

    fn table() -> Value {
        json::parse(PRICES_JSON).unwrap()
    }

    fn feed(i: &mut Integrator, t: f64, w: f64) -> Option<Minute> {
        i.push(t, w, "smc:PSTR", "system", None)
    }

    #[test]
    fn the_integrator_uses_the_real_dt_and_drops_a_gap_or_a_sleep() {
        let mut i = Integrator::default();
        assert!(feed(&mut i, 600.0, 10.0).is_none());
        // 10 W then 20 W over 10 s: the trapezoid, 15 W for 10 s.
        feed(&mut i, 610.0, 20.0);
        // 301 s later: a gap, nothing is added across it, and the minute changes.
        let closed = feed(&mut i, 911.0, 30.0).expect("the first minute is closed");
        assert_eq!(closed.t, 600);
        assert!(
            (closed.wh - 15.0 * 10.0 / 3600.0).abs() < 1e-9,
            "{}",
            closed.wh
        );
        assert_eq!((closed.samples, closed.w_max), (2, 20.0));
        assert!((closed.w_avg - 15.0).abs() < 1e-9);
        // The wall clock moved 60 s and the monotonic clock 10 s: the Mac slept, nothing is added.
        i.push(971.0, 30.0, "smc:PSTR", "system", Some(10.0));
        let m = i.flush().unwrap();
        assert_eq!(m.wh, 0.0, "no energy across the gap or the sleep");
        // A read that failed breaks the run: the next sample adds nothing for the missing time.
        let mut j = Integrator::default();
        feed(&mut j, 0.0, 10.0);
        j.gap();
        feed(&mut j, 10.0, 10.0);
        assert_eq!(j.flush().unwrap().wh, 0.0);
    }

    #[test]
    fn the_reader_line_is_sane_or_a_reason() {
        let ok = parse_reading(
            r#"{"keys":{},"scope":"system","source":"smc:PSTR","t":5.0,"watts":12.4}"#,
        )
        .unwrap();
        assert_eq!((ok.watts, ok.source.as_str()), (12.4, "smc:PSTR"));
        let none = parse_reading(r#"{"keys":{},"reason":"no value","t":5.0,"watts":null}"#);
        assert_eq!(none, Err("no value".to_string()));
        assert!(parse_reading(r#"{"watts":5000}"#).is_err() && parse_reading("junk").is_err());
        assert_eq!(
            parse_powermetrics("x\nCombined Power (CPU + GPU + ANE): 1234 mW\n"),
            Some(1.234)
        );
    }

    #[test]
    fn the_price_order_is_yours_then_region_then_a_guess_and_never_invented() {
        let t = table();
        let tx = |p: &Prefs, tz: &str| resolve_price(&t, p, tz, "en_US", None);
        // Your price beats everything, and takes the region's currency when you name none.
        let mine = Prefs {
            price: Some(0.2),
            region: Some("DE".into()),
            ..Default::default()
        };
        let p = tx(&mine, "America/Chicago").unwrap();
        assert_eq!(
            (p.per_kwh, p.currency.as_str(), p.basis.as_str()),
            (0.2, "EUR", "your price")
        );
        // Your region beats the guess.
        let r = Prefs {
            region: Some("US-TX".into()),
            ..Default::default()
        };
        let p = tx(&r, "Europe/Berlin").unwrap();
        assert!(
            (p.per_kwh - 0.1591).abs() < 1e-9 && p.basis == "your region" && p.date == "2026-09"
        );
        // The guess: a U.S. zone is the U.S. average (the state is unknown); Berlin is Germany.
        let p = tx(&Prefs::default(), "America/Chicago").unwrap();
        assert!((p.per_kwh - 0.1817).abs() < 1e-9 && p.basis == "time zone guess");
        assert_eq!(
            tx(&Prefs::default(), "Europe/Berlin").unwrap().currency,
            "EUR"
        );
        // The address lookup counts only when the owner turned it on.
        let off =
            resolve_price(&t, &Prefs::default(), "America/Chicago", "", Some("US-ME")).unwrap();
        assert_eq!(off.basis, "time zone guess");
        let on = Prefs {
            locate_ip: true,
            ..Default::default()
        };
        let p = resolve_price(&t, &on, "America/Chicago", "", Some("US-ME")).unwrap();
        assert!((p.per_kwh - 0.3129).abs() < 1e-9 && p.basis == "public address lookup");
        // A region with no source has no price: an error, not a number.
        let nope = Prefs {
            region: Some("JP".into()),
            ..Default::default()
        };
        assert!(tx(&nope, "")
            .unwrap_err()
            .starts_with("no price for JP; set one with: boldos prefs set energy.price"));
        // A zone with no price falls back to the country of the locale, and the basis says so. With no country there
        // is no price.
        let p = tx(&Prefs::default(), "Asia/Tokyo").unwrap();
        assert_eq!(
            (p.region.as_deref(), p.basis.as_str()),
            (Some("US"), "locale guess")
        );
        assert!(resolve_price(&t, &Prefs::default(), "Asia/Tokyo", "", None).is_err());
    }

    #[test]
    fn an_address_lookup_is_kept_also_when_its_folder_was_not_there() {
        let root = std::env::temp_dir().join(format!("benergyip{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir = root.join("BoldOS/energy");
        let calls = std::cell::Cell::new(0);
        let at = |now: i64| {
            ip_region(&dir, &table(), now, || {
                calls.set(calls.get() + 1);
                json::parse(r#"{"country_code":"DE","region":"Berlin"}"#).ok()
            })
        };
        assert_eq!(at(1_000).as_deref(), Some("DE"));
        assert_eq!(at(2_000).as_deref(), Some("DE"));
        assert_eq!(calls.get(), 1, "the second read uses the kept answer");
        at(2_000 + IP_CACHE_S);
        assert_eq!(
            calls.get(),
            2,
            "an answer older than 30 days is asked again"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_short_minute_counts_for_the_time_it_was_sampled() {
        let now = 2_000_000_000;
        // Two hours at 60 W with every second read failing: three records of one sample in each minute, no Wh.
        let rows: Vec<Minute> = (0..720)
            .map(|k| Minute {
                t: now - 7200 + k / 6 * 60,
                wh: 0.0,
                w_avg: 60.0,
                w_max: 60.0,
                source: "smc:PSTR".into(),
                scope: "system".into(),
                samples: 1,
            })
            .collect();
        let d = report(
            &rows,
            &table(),
            &Inputs {
                now,
                utc_offset_s: 0,
                live: Err(String::new()),
                price: Err(COST_OFF.to_string()),
                model: "",
                prefs_note: None,
            },
        );
        let m = d.get("measured").unwrap();
        assert_eq!(m.num_of("hours_30d"), Some(2.0));
        assert_eq!(m.num_of("avg_w_30d"), Some(60.0));
    }

    #[test]
    fn the_report_has_the_shape_and_the_estimate_labels() {
        let t = table();
        let price = resolve_price(
            &t,
            &Prefs {
                region: Some("US-TX".into()),
                ..Default::default()
            },
            "",
            "",
            None,
        );
        let now = 2_000_000_000;
        // 120 minutes at 60 Wh a minute (3.6 kW): 7.2 kWh, over 2 measured hours.
        let rows: Vec<Minute> = (0..120)
            .map(|k| Minute {
                t: now - 7200 + k * 60,
                wh: 60.0,
                w_avg: 3600.0,
                w_max: 3700.0,
                source: "smc:PSTR".into(),
                scope: "system".into(),
                samples: 6,
            })
            .collect();
        let live = Err("bold-power was not found".to_string());
        let d = report(
            &rows,
            &t,
            &Inputs {
                now,
                utc_offset_s: 0,
                live: live.clone(),
                price: price.clone(),
                model: "Mac16,10",
                prefs_note: None,
            },
        );
        assert!((d.get("days_7").and_then(|w| w.num_of("kwh")).unwrap() - 7.2).abs() < 1e-9);
        let year = d.get("year").unwrap().num_of("kwh").unwrap();
        assert!((year - 3600.0 * 8766.0 / 1000.0).abs() < 1e-6, "{year}");
        assert!((d.get("year").unwrap().num_of("cost").unwrap() - year * 0.1591).abs() < 1e-6);
        assert_eq!(
            d.get("price")
                .unwrap()
                .get("estimate")
                .and_then(Value::as_bool),
            Some(true)
        );
        assert!(
            matches!(d.get("estimate"), Some(Value::Null)),
            "measured: no model estimate"
        );
        for k in [
            "now", "today", "days_7", "days_30", "year", "measured", "price",
        ] {
            assert!(d.field(k).is_some(), "{k}");
        }
        // energy.cost off (the default): kWh only, no cost and no "no price" in the view.
        let off = report(
            &rows,
            &t,
            &Inputs {
                now,
                utc_offset_s: 0,
                live: live.clone(),
                price: Err(COST_OFF.to_string()),
                model: "Mac16,10",
                prefs_note: None,
            },
        );
        let v = view(&off);
        assert!(v.contains("7.200 kWh\n") && !v.contains("no price"), "{v}");
        assert!(v.contains("energy.cost on"), "{v}");
        // No store: the model table, labelled, from Apple's idle figure.
        let e = report(
            &[],
            &t,
            &Inputs {
                now,
                utc_offset_s: 0,
                live,
                price,
                model: "Mac16,10",
                prefs_note: None,
            },
        );
        let est = e.get("estimate").unwrap();
        assert_eq!(
            est.str_of("label").as_deref(),
            Some("estimate (model table)")
        );
        assert_eq!(est.num_of("idle_w"), Some(4.0));
        assert!(
            view(&e).contains("estimate (model table)")
                && view(&d).contains("not verified against a wall meter")
        );
    }

    #[test]
    fn a_month_old_minute_folds_into_a_day_and_new_ones_stay() {
        let dir = std::env::temp_dir().join(format!("benergy{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let now = 2_000_000_000;
        let mk = |t: i64| Minute {
            t,
            wh: 1.0,
            w_avg: 60.0,
            w_max: 70.0,
            source: "smc:PSTR".into(),
            scope: "system".into(),
            samples: 6,
        };
        for t in [now - 40 * 86_400, now - 40 * 86_400 + 60, now - 60] {
            append_minute(&dir, &mk(t)).unwrap();
        }
        assert_eq!(compact(&dir, now).unwrap(), 2);
        assert_eq!(load_minutes(&dir).len(), 1);
        assert_eq!(
            lines_of(&dir.join("days.jsonl"))[0].num_of("minutes"),
            Some(2.0)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
