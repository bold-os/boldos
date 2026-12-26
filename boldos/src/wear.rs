//! The disk wear monitor (`docs/parts/guard.md`, 2026-12-14): how much each physical disk, internal and external, has
//! written, and how much life its SSD has left.
//!
//! - **Counters.** One `ioreg -r -c IOBlockStorageDevice -l -d 3 -w0` (about 25 ms) gives, per device, its product
//!   name and serial (`Device Characteristics`), where it is attached (`Protocol Characteristics`), its driver's
//!   `Statistics` (bytes read and written since the driver attached) and its whole-disk media (`BSD Name`, `Size`).
//!   Disk images and empty card readers are left out. Sampled every 60 s on the guard's worker thread (`slow.rs`).
//!   **No filesystem is ever walked or stat'ed**, and no volume is touched: a wedged external volume (the APFS-on-USB
//!   journal wedge) must not hang the monitor.
//! - **Ledger.** `<sup>/disks.json`: per disk, the bytes written and read per UTC day (35 days kept) and the last
//!   counter seen. A counter that restarted (a reboot, or a disk that was unplugged and plugged in again) is
//!   counted from 0. At most 16 disks; written atomically at most every 5 min and at a day change; a write on a
//!   volume with less than 1 GiB free is skipped (counted), never retried in a loop and never fatal.
//! - **Wear.** At most once an hour per disk: `diskutil info -plist <disk>`. On Apple silicon with macOS 27 it holds
//!   the NVMe health log (`SMARTDeviceSpecificKeysMayVaryNotGuaranteed`: percentage used, data units written,
//!   available spare, media errors, power-on hours, temperature), with no root and no extra tool. When it does not,
//!   and an owner installed `smartctl` (smartmontools, GPL: BoldOS never ships or links it, it only runs it as a
//!   separate program when it is there), `smartctl -j -a /dev/<disk>`. With neither: "wear: unknown, no SMART",
//!   and the write volume is still reported.
//! - **View.** `<sup>/disks-status.json` (`view`), written after each sample; helperd shows it as `status.data.disks`
//!   and judges it in the `disk/wear.<bsd>` verify lines. Not in `status.json`, which is rewritten every tick.
//! - **Projection** (an estimate): the bytes one percent of rated life took so far (lifetime written over percentage
//!   used), times the percent left, over the 30-day write rate (the since-boot rate until the ledger has a day).
//!
//! Everything here is pure (text in, values out) except `load` and `save`; `daemon.rs` owns the clock and the
//! spawns.

use crate::json::{self, obj, s, Value};
use crate::sys::utc_day;
use Value::{Arr, Bool, Null};

/// The command that lists each block device with its driver (the counters) and its whole-disk media.
pub const IOREG_ARGS: [&str; 7] = ["-r", "-c", "IOBlockStorageDevice", "-l", "-d", "3", "-w0"];
/// How often the counters are sampled.
pub const SAMPLE_MS: f64 = 60_000.0;
/// How often each disk's health is read (diskutil, then smartctl).
pub const SMART_EVERY_MS: f64 = 3_600_000.0;
/// After a health read that timed out, the next try waits this long (a stuck tool is not asked again each hour).
pub const SMART_BACKOFF_MS: f64 = 6.0 * 3_600_000.0;
/// The view of the disks (`view`) that helperd reads, in the supervisor's state dir. Written after each sample.
pub const VIEW_FILE: &str = "disks-status.json";
/// The ledger is written at most this often (and at each UTC day change).
pub const SAVE_EVERY_MS: f64 = 300_000.0;
/// Days of history kept per disk.
pub const DAYS_KEEP: usize = 35;
/// Disks kept in the ledger; past it the one seen longest ago is dropped.
pub const DISKS_MAX: usize = 16;
/// Media-error readings kept per disk (only changes are kept).
pub const MEDIA_KEEP: usize = 8;
/// The ledger is not written on a volume with less free space than this.
pub const LEDGER_FLOOR: u64 = 1 << 30;
/// A ledger file larger than this is not read (it is not ours, or it is damaged).
pub const LEDGER_READ_MAX: u64 = 256 << 10;
/// One NVMe data unit: 1000 blocks of 512 bytes (NVMe base specification, SMART / Health log).
pub const NVME_UNIT: f64 = 512_000.0;
const DAY_MS: f64 = 86_400_000.0;

// ── the counters (ioreg) ─────────────────────────────────────────────────────────────────────────

/// One physical disk in one `ioreg` sample.
#[derive(Clone, Debug, PartialEq)]
pub struct Sample {
    /// The whole-disk BSD name (`disk0`). It can change between boots for an external disk; the id does not.
    pub bsd: String,
    pub name: String,
    pub serial: Option<String>,
    /// `Physical Interconnect`: `Apple Fabric`, `USB`, `PCI-Express`, `SATA`, `Thunderbolt`, ...
    pub bus: String,
    /// True for `Physical Interconnect Location` = `Internal`.
    pub internal: bool,
    pub size: u64,
    pub read: u64,
    pub written: u64,
    /// The driver's registry entry id: a new one means the disk was attached again and its counters restarted.
    pub inst: String,
}

/// The value of `"key"="v"` (inside a dictionary) or `"key" = "v"` (a property line) in `text`.
fn str_prop<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    for pat in [format!("\"{key}\"=\""), format!("\"{key}\" = \"")] {
        if let Some(i) = text.find(&pat) {
            let rest = &text[i + pat.len()..];
            return rest.find('"').map(|e| &rest[..e]);
        }
    }
    None
}

/// The number of `"key"=N` or `"key" = N` in `text`.
fn num_prop(text: &str, key: &str) -> Option<u64> {
    for pat in [format!("\"{key}\"="), format!("\"{key}\" = ")] {
        if let Some(i) = text.find(&pat) {
            let digits: String = text[i + pat.len()..].chars().take_while(char::is_ascii_digit).collect();
            if let Ok(v) = digits.parse() {
                return Some(v);
            }
        }
    }
    None
}

/// The `id 0x...` of a `+-o name  <class X, id 0x..., ...>` line.
fn entry_id(line: &str) -> Option<String> {
    let i = line.find(", id 0x")? + ", id ".len();
    Some(line[i..].chars().take_while(char::is_ascii_alphanumeric).collect())
}

/// A whole-disk BSD name: `disk` and digits only (it is passed to diskutil and smartctl as one argument).
pub fn bsd_ok(bsd: &str) -> bool {
    bsd.len() > 4 && bsd.len() <= 12 && bsd.starts_with("disk") && bsd[4..].chars().all(|c| c.is_ascii_digit())
}

/// The physical disks in `ioreg -r -c IOBlockStorageDevice -l -d 3 -w0`. Each top-level `+-o` line starts one device;
/// its subtree holds the driver (with `Statistics`) and the whole-disk media. Left out: a device whose location is not
/// `Internal` or `External` (a disk image is `File`, or has none), a `Virtual Interface`, and a device with no media
/// (an empty card reader).
pub fn parse_ioreg_disks(text: &str) -> Vec<Sample> {
    let mut blocks: Vec<&str> = Vec::new();
    let mut start: Option<usize> = None;
    let mut at = 0;
    for line in text.split_inclusive('\n') {
        if line.starts_with("+-o ") {
            if let Some(b) = start {
                blocks.push(&text[b..at]);
            }
            start = Some(at);
        }
        at += line.len();
    }
    if let Some(b) = start {
        blocks.push(&text[b..]);
    }
    let mut out = Vec::new();
    for block in blocks {
        let location = str_prop(block, "Physical Interconnect Location").unwrap_or("");
        let bus = str_prop(block, "Physical Interconnect").unwrap_or("");
        if !(location == "Internal" || location == "External") || bus == "Virtual Interface" {
            continue;
        }
        // The driver line, then its Statistics; the media line, then its BSD name and size.
        let Some(drv) = block.find("+-o IOBlockStorageDriver") else { continue };
        let drv_line = block[drv..].lines().next().unwrap_or("");
        let after = &block[drv..];
        let Some(media_at) = after.find("<class IOMedia") else { continue };
        let (driver_part, media_part) = after.split_at(media_at);
        let Some(bsd) = str_prop(media_part, "BSD Name").filter(|b| bsd_ok(b)) else { continue };
        let dev_part = &block[..drv];
        let serial = str_prop(dev_part, "Serial Number").map(str::trim).filter(|x| !x.is_empty()).map(String::from);
        let product = str_prop(dev_part, "Product Name").map(str::trim).unwrap_or("");
        let vendor = str_prop(dev_part, "Vendor Name").map(str::trim).unwrap_or("");
        let name = match (vendor.is_empty(), product.is_empty()) {
            (_, true) => vendor.to_string(),
            (true, false) => product.to_string(),
            (false, false) if product.starts_with(vendor) => product.to_string(),
            (false, false) => format!("{vendor} {product}"),
        };
        out.push(Sample {
            bsd: bsd.to_string(),
            name: if name.is_empty() { "unnamed disk".into() } else { name },
            serial,
            bus: bus.to_string(),
            internal: location == "Internal",
            size: num_prop(media_part, "Size").unwrap_or(0),
            read: num_prop(driver_part, "Bytes (Read)").unwrap_or(0),
            written: num_prop(driver_part, "Bytes (Write)").unwrap_or(0),
            inst: entry_id(drv_line).unwrap_or_default(),
        });
    }
    out
}

/// A stable id for a disk that never shows its serial: `d` and 12 hex digits of the SHA-256 of the serial (or, with no
/// serial, of the name and size). The status file is world-readable, so the serial itself is never written.
pub fn disk_id(serial: Option<&str>, name: &str, size: u64) -> String {
    let key = match serial {
        Some(x) => format!("serial:{x}"),
        None => format!("model:{name}:{size}"),
    };
    let h = bold_proto::sha256::hex(&bold_proto::sha256::sha256(key.as_bytes()));
    format!("d{}", &h[..12])
}

/// The id of a disk whose own id (`id`) another attached disk has.
fn twin_id(id: &str, x: &Sample) -> String {
    disk_id(Some(&format!("{id}:{}", x.bsd)), &x.name, x.size)
}

// ── health (diskutil, smartctl) ───────────────────────────────────────────────────────────────────

/// One reading of a disk's health log. Every field is optional: a tool gives what the disk gives.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Health {
    /// `diskutil` or `smartctl`.
    pub source: String,
    pub at_ms: f64,
    /// NVMe "Percentage Used": the vendor's estimate of rated life used. It can pass 100.
    pub percent_used: Option<f64>,
    pub written: Option<f64>,
    pub read: Option<f64>,
    pub spare: Option<f64>,
    pub spare_threshold: Option<f64>,
    pub media_errors: Option<f64>,
    pub power_on_hours: Option<f64>,
    pub temperature_c: Option<f64>,
    /// The SMART critical warning (smartctl: `critical_warning` not 0, or `smart_status.passed` false; diskutil:
    /// `SMARTStatus` "Failing"). None when the tool does not say.
    pub critical: Option<bool>,
    /// The tool's overall verdict text (`Verified`, `Failing`, `passed`, `failed`).
    pub status: Option<String>,
}

/// A plist value, as far as this reader needs it.
#[derive(Clone, Debug, PartialEq)]
enum PVal {
    Str(String),
    Int(f64),
}

/// The scalar values of an XML plist, keyed by their path (`Outer.Inner` for a dict in a dict). Arrays and data are
/// skipped. Not a general plist reader: it needs only well-formed `diskutil -plist` output, and returns what it can.
fn plist_flat(text: &str) -> Vec<(String, PVal)> {
    let mut out = Vec::new();
    let mut path: Vec<String> = Vec::new();
    let mut key: Option<String> = None;
    let mut skip = 0usize; // inside an <array>
    let mut rest = text;
    while let Some(i) = rest.find('<') {
        rest = &rest[i + 1..];
        let Some(e) = rest.find('>') else { break };
        let tag = &rest[..e];
        rest = &rest[e + 1..];
        let body = |r: &str, close: &str| r.find(close).map(|j| r[..j].to_string());
        match tag {
            "array" => skip += 1,
            "/array" => {
                skip = skip.saturating_sub(1);
                key = None;
            }
            _ if skip > 0 => {}
            "key" => key = body(rest, "</key>"),
            "dict" => {
                if let Some(k) = key.take() {
                    path.push(k);
                } else if !path.is_empty() || !out.is_empty() {
                    path.push(String::new());
                }
            }
            "/dict" => {
                path.pop();
            }
            "true/" | "false/" => key = None,
            "string" | "integer" | "real" => {
                let close = format!("</{tag}>");
                if let (Some(k), Some(v)) = (key.take(), body(rest, &close)) {
                    let v = unescape(&v);
                    let pv = if tag == "string" { PVal::Str(v) } else { v.trim().parse().map_or(PVal::Str(v), PVal::Int) };
                    out.push((join(&path, &k), pv));
                }
            }
            _ => {}
        }
    }
    out
}

fn join(path: &[String], k: &str) -> String {
    let mut p: Vec<&str> = path.iter().map(String::as_str).filter(|x| !x.is_empty()).collect();
    p.push(k);
    p.join(".")
}

fn unescape(v: &str) -> String {
    v.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'").replace("&amp;", "&")
}

/// Parse `diskutil info -plist <disk>`. The health log's 128-bit counters come as two 64-bit halves (`_0` low, `_1`
/// high); the temperature is in kelvin. None when the log is absent (an external disk behind a USB
/// bridge, an older macOS) even when `SMARTStatus` is set: the status alone has no wear figure.
pub fn parse_diskutil(text: &str, at_ms: f64) -> Option<Health> {
    let flat = plist_flat(text);
    let get = |k: &str| flat.iter().find(|(p, _)| p == k).map(|x| &x.1);
    let int = |k: &str| match get(k) {
        Some(PVal::Int(v)) => Some(*v),
        _ => None,
    };
    const LOG: &str = "SMARTDeviceSpecificKeysMayVaryNotGuaranteed.";
    let lg = |k: &str| int(&format!("{LOG}{k}"));
    // A 128-bit counter: low half + high half * 2^64. A missing high half is 0.
    let wide = |k: &str| lg(&format!("{k}_0")).map(|lo| lo + lg(&format!("{k}_1")).unwrap_or(0.0) * 18_446_744_073_709_551_616.0);
    // `Verified`, `Failing` or `Not Supported`.
    let smart_status = match get("SMARTStatus") {
        Some(PVal::Str(v)) => Some(v.clone()),
        _ => None,
    };
    let has_log = flat.iter().any(|(p, _)| p.starts_with(LOG));
    has_log.then(|| Health {
        source: "diskutil".into(),
        at_ms,
        percent_used: lg("PERCENTAGE_USED"),
        written: wide("DATA_UNITS_WRITTEN").map(|u| u * NVME_UNIT),
        read: wide("DATA_UNITS_READ").map(|u| u * NVME_UNIT),
        spare: lg("AVAILABLE_SPARE"),
        spare_threshold: lg("AVAILABLE_SPARE_THRESHOLD"),
        media_errors: wide("MEDIA_ERRORS"),
        power_on_hours: wide("POWER_ON_HOURS"),
        temperature_c: lg("TEMPERATURE").filter(|k| *k > 0.0).map(|k| k - 273.0),
        critical: smart_status.as_deref().map(|x| x == "Failing"),
        status: smart_status,
    })
}

/// Parse `smartctl -j -a <dev>` (smartmontools 7 JSON). NVMe: `nvme_smart_health_information_log`. ATA and SCSI give
/// only the verdict, the temperature and the power-on hours here (their wear attributes are vendor-specific). None
/// when the text is not smartctl JSON or smartctl could not open the device (no `smart_status` and no health log).
pub fn parse_smartctl(text: &str, at_ms: f64) -> Option<Health> {
    let v = json::parse(text).ok()?;
    let log = v.field("nvme_smart_health_information_log");
    let passed = v.field("smart_status").and_then(|x| x.field("passed")).and_then(Value::as_bool);
    if log.is_none() && passed.is_none() {
        return None;
    }
    let lf = |k: &str| log.and_then(|l| l.num_of(k));
    let crit_bits = lf("critical_warning");
    Some(Health {
        source: "smartctl".into(),
        at_ms,
        percent_used: lf("percentage_used"),
        written: lf("data_units_written").map(|u| u * NVME_UNIT),
        read: lf("data_units_read").map(|u| u * NVME_UNIT),
        spare: lf("available_spare"),
        spare_threshold: lf("available_spare_threshold"),
        media_errors: lf("media_errors"),
        power_on_hours: lf("power_on_hours").or_else(|| v.field("power_on_time").and_then(|p| p.num_of("hours"))),
        temperature_c: lf("temperature").or_else(|| v.field("temperature").and_then(|t| t.num_of("current"))),
        critical: match (crit_bits, passed) {
            (Some(b), _) if b != 0.0 => Some(true),
            (_, Some(false)) => Some(true),
            (Some(_), _) | (_, Some(true)) => Some(false),
            _ => None,
        },
        status: passed.map(|p| if p { "passed".into() } else { "failed".into() }),
    })
}

// ── the ledger ────────────────────────────────────────────────────────────────────────────────────

/// This boot: its identity (`kern.bootsessionuuid`) and its time (`kern.boottime`).
///
/// The identity decides "same boot", not the time: `kern.boottime` is the wall clock minus the uptime, so it moves
/// when the clock is stepped (NTP), and a moved time read as a reboot would count the whole since-boot counter again.
#[derive(Clone, Debug, PartialEq)]
pub struct Boot {
    pub id: String,
    pub at_ms: f64,
}

/// The last counter seen for a disk.
#[derive(Clone, Debug, PartialEq)]
pub struct Last {
    /// The boot's identity (`Boot::id`).
    pub boot: String,
    pub inst: String,
    pub written: u64,
    pub read: u64,
    pub at_ms: f64,
}

/// One disk's book.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Book {
    pub id: String,
    pub name: String,
    pub bsd: String,
    pub bus: String,
    pub internal: bool,
    pub size: u64,
    /// When the ledger first saw it.
    pub since_ms: f64,
    pub seen_ms: f64,
    pub last: Option<Last>,
    /// `(UTC day number, bytes written, bytes read)`, oldest first, at most `DAYS_KEEP`.
    pub days: Vec<(i64, u64, u64)>,
    pub health: Option<Health>,
    /// The last health read that was tried, and the earliest the next may start (a back-off after a timeout).
    pub smart_at: f64,
    pub smart_until: f64,
    /// Why there is no health reading (or "" when there is one).
    pub smart_note: String,
    /// `(at_ms, media errors)`: the first reading and each change after it, at most `MEDIA_KEEP`.
    pub media: Vec<(f64, f64)>,
}

/// Bytes written since the last sample. 0 at the first sight of a disk (the counter's bytes since boot happened
/// before the ledger knew it). After a reboot, a new driver instance (the disk was attached again) or a counter
/// that went down, the counter restarted at 0, so all of it is new.
pub fn delta(last: Option<&Last>, boot: &str, inst: &str, now: u64, then: impl Fn(&Last) -> u64) -> u64 {
    match last {
        None => 0,
        Some(l) => {
            let same = l.boot == boot && l.inst == inst && now >= then(l);
            if same {
                now - then(l)
            } else {
                now
            }
        }
    }
}

/// `YYYY-MM-DD` of a UTC day number.
pub fn day_text(day: i64) -> String {
    bold_proto::time::fmt_ts(day.saturating_mul(86_400_000))[..10].to_string()
}

impl Book {
    fn add(&mut self, day: i64, w: u64, r: u64) {
        match self.days.last_mut() {
            Some(d) if d.0 == day => {
                d.1 = d.1.saturating_add(w);
                d.2 = d.2.saturating_add(r);
            }
            _ => {
                self.days.push((day, w, r));
                if self.days.len() > DAYS_KEEP {
                    let cut = self.days.len() - DAYS_KEEP;
                    self.days.drain(..cut);
                }
            }
        }
    }

    /// Bytes written on `day`.
    pub fn written_on(&self, day: i64) -> u64 {
        self.days.iter().find(|d| d.0 == day).map_or(0, |d| d.1)
    }

    /// The write rate over the last `n` UTC days (today included), in bytes per day: the bytes in those days over the
    /// time the ledger covered in them. `(rate, partial)`; partial when the ledger started inside the window. None
    /// with less than an hour covered.
    pub fn rate(&self, now_ms: f64, n: i64) -> Option<(f64, bool)> {
        let today = utc_day(now_ms);
        let first = today - n + 1;
        let window_start = first as f64 * DAY_MS;
        let start = window_start.max(self.since_ms);
        let covered = now_ms - start;
        if covered < 3_600_000.0 {
            return None;
        }
        let sum: u64 = self.days.iter().filter(|d| d.0 >= first && d.0 <= today).map(|d| d.1).sum();
        Some((sum as f64 / (covered / DAY_MS), self.since_ms > window_start))
    }

    /// Bytes per day in `boot` (the counter over the uptime at the last sample): the rate before the ledger has a day of
    /// its own. None with no sample in this boot, in its first 10 minutes, or with no writes.
    pub fn boot_rate(&self, boot: &Boot) -> Option<f64> {
        let l = self.last.as_ref().filter(|l| l.boot == boot.id && l.written > 0)?;
        let up = l.at_ms - boot.at_ms;
        (boot.at_ms > 0.0 && up > 600_000.0).then(|| l.written as f64 / (up / DAY_MS))
    }

    /// True when the media-error count went up in the 7 days before `now_ms`.
    pub fn media_rising(&self, now_ms: f64) -> bool {
        self.media.windows(2).any(|w| w[1].1 > w[0].1 && w[1].0 >= now_ms - 7.0 * DAY_MS)
    }

    /// Keep a health reading, and its media-error count when it changed.
    pub fn set_health(&mut self, h: Health) {
        if let Some(m) = h.media_errors {
            if self.media.last().is_none_or(|x| x.1 != m) {
                self.media.push((h.at_ms, m));
                if self.media.len() > MEDIA_KEEP {
                    self.media.remove(0);
                }
            }
        }
        self.smart_note.clear();
        self.health = Some(h);
    }
}

/// The ledger of every disk seen, and its own write state.
#[derive(Clone, Debug, Default)]
pub struct Ledger {
    pub disks: Vec<Book>,
    pub dirty: bool,
    pub saved_ms: f64,
    pub saved_day: i64,
    /// Writes skipped (a full disk, or an error) since the supervisor started, and the last reason.
    pub skipped: u64,
    pub skip_why: Option<String>,
    pub sampled_ms: f64,
}

impl Ledger {
    /// The book that this disk has in this boot: the same driver instance, under the disk's id or its twin id.
    fn held(&self, boot: &Boot, x: &Sample) -> Option<String> {
        let id = disk_id(x.serial.as_deref(), &x.name, x.size);
        let twin = twin_id(&id, x);
        self.disks.iter().find(|b| (b.id == id || b.id == twin) && b.last.as_ref().is_some_and(|l| l.boot == boot.id && l.inst == x.inst)).map(|b| b.id.clone())
    }

    /// Feed one sample of every disk, taken in `boot`.
    pub fn sample(&mut self, now_ms: f64, boot: &Boot, samples: &[Sample]) {
        let day = utc_day(now_ms);
        let mut seen: Vec<String> = Vec::new();
        // Two disks behind bridges that show one serial: a book each, or each sample counts both whole counters. A disk
        // keeps the book it has in this boot, whatever the order of the sample and also when its twin is unplugged.
        let held: Vec<Option<String>> = samples.iter().map(|x| self.held(boot, x)).collect();
        for (x, mine) in samples.iter().zip(&held) {
            let mut id = disk_id(x.serial.as_deref(), &x.name, x.size);
            if let Some(mine) = mine {
                id.clone_from(mine);
            } else if seen.contains(&id) || held.iter().flatten().any(|h| *h == id) {
                id = twin_id(&id, x);
            }
            seen.push(id.clone());
            let i = match self.disks.iter().position(|b| b.id == id) {
                Some(i) => i,
                None => {
                    self.disks.push(Book { id: id.clone(), since_ms: now_ms, ..Book::default() });
                    self.disks.len() - 1
                }
            };
            let b = &mut self.disks[i];
            let w = delta(b.last.as_ref(), &boot.id, &x.inst, x.written, |l| l.written);
            let r = delta(b.last.as_ref(), &boot.id, &x.inst, x.read, |l| l.read);
            b.add(day, w, r);
            b.name.clone_from(&x.name);
            b.bsd.clone_from(&x.bsd);
            b.bus.clone_from(&x.bus);
            b.internal = x.internal;
            b.size = x.size;
            b.seen_ms = now_ms;
            b.last = Some(Last { boot: boot.id.clone(), inst: x.inst.clone(), written: x.written, read: x.read, at_ms: now_ms });
        }
        if self.disks.len() > DISKS_MAX {
            self.disks.sort_by(|a, b| b.seen_ms.total_cmp(&a.seen_ms));
            self.disks.truncate(DISKS_MAX);
        }
        self.sampled_ms = now_ms;
        self.dirty = true;
    }

    /// Write now? Dirty, and 5 min since the last write or a new UTC day.
    pub fn save_due(&self, now_ms: f64) -> bool {
        self.dirty && (now_ms - self.saved_ms >= SAVE_EVERY_MS || utc_day(now_ms) != self.saved_day)
    }

    pub fn to_json(&self) -> Value {
        let disks = self.disks.iter().map(|b| {
            obj(vec![
                ("id", s(&b.id)),
                ("name", s(&b.name)),
                ("bsd", s(&b.bsd)),
                ("bus", s(&b.bus)),
                ("internal", Bool(b.internal)),
                ("size", json::n(b.size as f64)),
                ("since", json::n(b.since_ms)),
                ("seen", json::n(b.seen_ms)),
                (
                    "last",
                    b.last.as_ref().map_or(Null, |l| {
                        obj(vec![("boot", s(&l.boot)), ("inst", s(&l.inst)), ("w", json::n(l.written as f64)), ("r", json::n(l.read as f64)), ("at", json::n(l.at_ms))])
                    }),
                ),
                ("days", Arr(b.days.iter().map(|d| Arr(vec![json::n(d.0 as f64), json::n(d.1 as f64), json::n(d.2 as f64)])).collect())),
                ("health", b.health.as_ref().map_or(Null, health_json)),
                ("smartAt", json::n(b.smart_at)),
                ("smartUntil", json::n(b.smart_until)),
                ("smartNote", s(&b.smart_note)),
                ("media", Arr(b.media.iter().map(|m| Arr(vec![json::n(m.0), json::n(m.1)])).collect())),
            ])
        });
        obj(vec![("v", json::n(1)), ("disks", Arr(disks.collect()))])
    }

    /// Read a ledger written by `to_json`. Anything it cannot read is left out (a damaged file starts a new ledger).
    pub fn from_json(v: &Value) -> Ledger {
        let mut l = Ledger::default();
        for d in v.field("disks").and_then(Value::as_arr).into_iter().flatten().take(DISKS_MAX) {
            let Some(id) = d.str_of("id") else { continue };
            let num = |k: &str| d.num_of(k).unwrap_or(0.0);
            let last = d.field("last").filter(|x| !matches!(x, Null)).and_then(|x| {
                Some(Last { boot: x.str_of("boot")?, inst: x.str_of("inst")?, written: x.num_of("w")? as u64, read: x.num_of("r")? as u64, at_ms: x.num_of("at")? })
            });
            let pair = |x: &Value| -> Option<Vec<f64>> { x.as_arr().map(|a| a.iter().filter_map(Value::as_f64).collect()) };
            let days = d.field("days").and_then(Value::as_arr).into_iter().flatten().filter_map(pair).filter(|t| t.len() == 3).map(|t| (t[0] as i64, t[1] as u64, t[2] as u64));
            let media = d.field("media").and_then(Value::as_arr).into_iter().flatten().filter_map(pair).filter(|t| t.len() == 2).map(|t| (t[0], t[1]));
            let mut days: Vec<(i64, u64, u64)> = days.collect();
            days.sort_by_key(|x| x.0);
            days.dedup_by_key(|x| x.0);
            let cut = days.len().saturating_sub(DAYS_KEEP);
            days.drain(..cut);
            let mut media: Vec<(f64, f64)> = media.collect();
            let cut = media.len().saturating_sub(MEDIA_KEEP);
            media.drain(..cut);
            l.disks.push(Book {
                id,
                name: d.str_of("name").unwrap_or_default(),
                bsd: d.str_of("bsd").unwrap_or_default(),
                bus: d.str_of("bus").unwrap_or_default(),
                internal: d.field("internal").and_then(Value::as_bool).unwrap_or(false),
                size: num("size") as u64,
                since_ms: num("since"),
                seen_ms: num("seen"),
                last,
                days,
                health: d.field("health").and_then(health_from_json),
                smart_at: num("smartAt"),
                smart_until: num("smartUntil"),
                smart_note: d.str_of("smartNote").unwrap_or_default(),
                media,
            });
        }
        l
    }
}

fn health_json(h: &Health) -> Value {
    let o = |x: Option<f64>| x.map_or(Null, json::n);
    obj(vec![
        ("source", s(&h.source)),
        ("atMs", json::n(h.at_ms)),
        ("percentUsed", o(h.percent_used)),
        ("lifetimeWrittenBytes", o(h.written)),
        ("lifetimeReadBytes", o(h.read)),
        ("availableSpare", o(h.spare)),
        ("availableSpareThreshold", o(h.spare_threshold)),
        ("mediaErrors", o(h.media_errors)),
        ("powerOnHours", o(h.power_on_hours)),
        ("temperatureC", o(h.temperature_c)),
        ("critical", h.critical.map_or(Null, Bool)),
        ("smartStatus", h.status.as_deref().map_or(Null, s)),
    ])
}

fn health_from_json(v: &Value) -> Option<Health> {
    let source = v.str_of("source")?;
    Some(Health {
        source,
        at_ms: v.num_of("atMs").unwrap_or(0.0),
        percent_used: v.num_of("percentUsed"),
        written: v.num_of("lifetimeWrittenBytes"),
        read: v.num_of("lifetimeReadBytes"),
        spare: v.num_of("availableSpare"),
        spare_threshold: v.num_of("availableSpareThreshold"),
        media_errors: v.num_of("mediaErrors"),
        power_on_hours: v.num_of("powerOnHours"),
        temperature_c: v.num_of("temperatureC"),
        critical: v.field("critical").and_then(Value::as_bool),
        status: v.str_of("smartStatus"),
    })
}

/// Why a ledger write was skipped.
#[derive(Clone, Debug, PartialEq)]
pub enum Saved {
    Written,
    /// Below `LEDGER_FLOOR` free: not tried.
    SkippedFull(u64),
    /// Tried and failed (ENOSPC, a read-only volume, a missing directory).
    Failed(String),
}

/// Read the ledger at `path`; a missing, oversized or damaged file is an empty ledger.
pub fn load(path: &std::path::Path) -> Ledger {
    let ok = std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && m.len() <= LEDGER_READ_MAX);
    let text = if ok { std::fs::read_to_string(path).ok() } else { None };
    text.and_then(|t| json::parse(&t).ok()).map(|v| Ledger::from_json(&v)).unwrap_or_default()
}

/// Write the ledger atomically (temp file + rename, `ctx::write_atomic`). `free` is the free space of the ledger's
/// volume (None: unknown, then the write is tried). Never panics and never retries: a skipped write keeps the
/// ledger dirty for the next due time, and the counters it holds lose nothing (the next sample carries the delta).
pub fn save(l: &mut Ledger, path: &std::path::Path, free: Option<u64>, now_ms: f64) -> Saved {
    let out = match free {
        Some(f) if f < LEDGER_FLOOR => Saved::SkippedFull(f),
        _ => match crate::ctx::write_atomic(path, json::to_string(&l.to_json()).as_bytes()) {
            Ok(()) => Saved::Written,
            Err(e) => Saved::Failed(e.to_string()),
        },
    };
    // The next try waits for the next due time either way (no loop on a full disk).
    l.saved_ms = now_ms;
    l.saved_day = utc_day(now_ms);
    match &out {
        Saved::Written => {
            l.dirty = false;
            l.skip_why = None;
        }
        Saved::SkippedFull(f) => {
            l.skipped += 1;
            l.skip_why = Some(format!("{:.2} GB free, below the {} MiB floor", *f as f64 / 1e9, LEDGER_FLOOR >> 20));
        }
        Saved::Failed(e) => {
            l.skipped += 1;
            l.skip_why = Some(e.clone());
        }
    }
    out
}

// ── the projection ────────────────────────────────────────────────────────────────────────────────

/// An estimate of the years left before "Percentage Used" reaches 100.
#[derive(Clone, Debug, PartialEq)]
pub struct Projection {
    pub years: f64,
    /// The range from the rounding of the percentage (it is a whole number): P + 0.5 and P - 0.5.
    pub low: f64,
    pub high: f64,
}

/// Years left: the bytes one percent took so far (`written / used`) times the percent left (`100 - used`), over the
/// write rate (bytes per day, times 365.25). None below 1 % used (too little to scale), with no lifetime bytes, or
/// with no writes. 0 at or past 100 %: the rated life is used up (the disk may go on working).
pub fn project(used: f64, written: f64, per_day: f64) -> Option<Projection> {
    if used >= 100.0 {
        return Some(Projection { years: 0.0, low: 0.0, high: 0.0 });
    }
    if used < 1.0 || written <= 0.0 || per_day <= 0.0 {
        return None;
    }
    let years = |p: f64| (100.0 - p) * (written / p) / (per_day * 365.25);
    Some(Projection { years: years(used), low: years(used + 0.5), high: years((used - 0.5).max(0.5)) })
}

// ── the view (status.json `disks`) ───────────────────────────────────────────────────────────────

/// `<sup>/disks-status.json`, shown by helperd as `status.data.disks`: `{sampledAtMs, smartctl, ledger: {savedAtMs,
/// skipped, error}, disks: [...]}` (docs/parts/guard.md). `boot`: this boot.
pub fn view(l: &Ledger, now_ms: f64, boot: &Boot, smartctl: Option<&std::path::Path>) -> Value {
    let o = |x: Option<f64>| x.map_or(Null, json::n);
    let today = utc_day(now_ms);
    let rate = |r: Option<(f64, bool)>| r.map_or(Null, |(v, p)| obj(vec![("bytesPerDay", json::n(v)), ("partial", Bool(p))]));
    let disks = l.disks.iter().map(|b| {
        let r30 = b.rate(now_ms, 30);
        // The 30-day rate once the ledger covers a day; before that the since-boot rate.
        let boot_rate = b.boot_rate(boot);
        let (per_day, rate_from) = match (r30, boot_rate) {
            (Some((v, _)), _) if now_ms - b.since_ms >= DAY_MS => (Some(v), "the 30-day write rate"),
            (_, Some(v)) => (Some(v), "the write rate since boot (the ledger has less than a day)"),
            (Some((v, _)), None) => (Some(v), "the write rate of the ledger's first hours"),
            (None, None) => (None, ""),
        };
        let h = b.health.as_ref();
        let wear_note = match h {
            None if b.smart_note.is_empty() => "wear: not read yet".to_string(),
            None => format!("wear: unknown, {}", b.smart_note),
            Some(h) if h.percent_used.is_none() => format!("wear: unknown, {} gives no percentage used", h.source),
            Some(_) => String::new(),
        };
        let proj = h.and_then(|h| Some((h.percent_used?, h.written?))).and_then(|(u, w)| Some((u, w, project(u, w, per_day?)?)));
        let projection = proj.map_or(Null, |(u, w, p)| {
            obj(vec![
                ("estimate", Bool(true)),
                ("years", json::n(p.years)),
                ("low", json::n(p.low)),
                ("high", json::n(p.high)),
                (
                    "method",
                    s(&format!(
                        "estimate: {:.1} TB written at {u:.0} % used = {:.2} TB per percent; {:.0} % left at {} ({:.1} GB/day) = {:.1} years (range {:.1}-{:.1} from the whole-number percentage)",
                        w / 1e12,
                        w / u / 1e12,
                        (100.0 - u).max(0.0),
                        rate_from,
                        per_day.unwrap_or(0.0) / 1e9,
                        p.years,
                        p.low,
                        p.high
                    )),
                ),
            ])
        });
        let last7: Vec<Value> = b.days.iter().filter(|d| d.0 > today - 7).map(|d| obj(vec![("day", s(&day_text(d.0))), ("writtenBytes", json::n(d.1 as f64)), ("readBytes", json::n(d.2 as f64))])).collect();
        obj(vec![
            ("id", s(&b.id)),
            ("name", s(&b.name)),
            ("bsd", s(&b.bsd)),
            ("bus", s(&b.bus)),
            ("location", s(if b.internal { "internal" } else { "external" })),
            ("sizeBytes", json::n(b.size as f64)),
            ("sinceMs", json::n(b.since_ms)),
            ("seenMs", json::n(b.seen_ms)),
            ("attached", Bool(now_ms - b.seen_ms < 3.0 * SAMPLE_MS)),
            ("writtenTodayBytes", json::n(b.written_on(today) as f64)),
            ("readTodayBytes", json::n(b.days.iter().find(|d| d.0 == today).map_or(0.0, |d| d.2 as f64))),
            ("sinceBootWrittenBytes", b.last.as_ref().map_or(Null, |x| json::n(x.written as f64))),
            // The read half of the same statistics read (the resource ledger's `io` block closes its reads against it).
            ("sinceBootReadBytes", b.last.as_ref().map_or(Null, |x| json::n(x.read as f64))),
            ("rate7", rate(b.rate(now_ms, 7))),
            ("rate30", rate(r30)),
            ("rateSinceBoot", o(boot_rate)),
            ("days", Arr(last7)),
            ("wear", h.map_or(Null, health_json)),
            ("mediaErrorsRising", Bool(b.media_rising(now_ms))),
            ("wearNote", s(&wear_note)),
            ("projection", projection),
        ])
    });
    obj(vec![
        ("sampledAtMs", if l.sampled_ms > 0.0 { json::n(l.sampled_ms) } else { Null }),
        ("smartctl", smartctl.map_or(Null, |p| s(&p.to_string_lossy()))),
        ("ledger", obj(vec![("savedAtMs", if l.saved_ms > 0.0 { json::n(l.saved_ms) } else { Null }), ("skipped", json::n(l.skipped as f64)), ("error", l.skip_why.as_deref().map_or(Null, s))])),
        ("disks", Arr(disks.collect())),
    ])
}

/// The smartctl to run, if an owner installed one: `BOLD_SMARTCTL` (a path, or `off`), else Homebrew's paths.
/// BoldOS does not ship smartctl (smartmontools is GPL-2); it only runs one that is there, as a separate program.
pub fn find_smartctl() -> Option<std::path::PathBuf> {
    if let Some(v) = std::env::var_os("BOLD_SMARTCTL") {
        return (v != "off").then(|| std::path::PathBuf::from(v)).filter(|p| p.is_file());
    }
    ["/opt/homebrew/sbin/smartctl", "/usr/local/sbin/smartctl"].iter().map(std::path::PathBuf::from).find(|p| p.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEV: &str = include_str!("fixtures/ioreg-blockdevices-captured.txt");
    const DU: &str = include_str!("fixtures/diskutil-info-internal.plist");
    const SMARTCTL_NVME: &str = include_str!("fixtures/smartctl-nvme-synthetic.json");
    const H: f64 = 3_600_000.0;
    /// 2026-12-14T12:00:00Z.
    const NOON: f64 = 1_797_249_600_000.0;

    /// A synthetic external USB SSD, in the shape of the captured card reader block (IOBlockStorageServices) plus a
    /// media child: no external disk was attached on the Mac the fixture comes from.
    fn usb(serial: &str, inst: &str, w: u64) -> String {
        format!(
            "+-o IOBlockStorageServices  <class IOBlockStorageServices, id 0x100c5c600, registered, matched, active, busy 0 (3 ms), retain 6>\n  | {{\n  |   \"Protocol Characteristics\" = {{\"Physical Interconnect\"=\"USB\",\"Physical Interconnect Location\"=\"External\"}}\n  |   \"Device Characteristics\" = {{\"Vendor Name\"=\"Samsung\",\"Product Name\"=\"PSSD T7\",\"Serial Number\"=\"{serial}\"}}\n  | }}\n  +-o IOBlockStorageDriver  <class IOBlockStorageDriver, id {inst}, registered, matched, active, busy 0 (1 ms), retain 6>\n    |   \"Statistics\" = {{\"Bytes (Read)\"=7,\"Bytes (Write)\"={w},\"Operations (Write)\"=1}}\n    +-o Samsung PSSD T7 Media  <class IOMedia, id 0x100c5c602, registered, matched, active, busy 0 (1 ms), retain 6>\n          \"Whole\" = Yes\n          \"BSD Name\" = \"disk12\"\n          \"Size\" = 1000204886016\n"
        )
    }

    #[test]
    fn the_captured_ioreg_gives_the_internal_ssd_only() {
        let got = parse_ioreg_disks(DEV);
        assert_eq!(got.len(), 1, "disk images and empty card readers are left out: {got:?}");
        let d = &got[0];
        assert_eq!((d.bsd.as_str(), d.name.as_str(), d.bus.as_str(), d.internal), ("disk0", "APPLE SSD AP2048R", "Apple Fabric", true));
        assert_eq!((d.size, d.read, d.written), (2_001_111_162_880, 45_089_976_242_176, 17_641_007_583_232));
        assert_eq!(d.serial.as_deref(), Some("FAKE-SERIAL-0001"));
        assert_eq!(d.inst, "0x100000b01");
    }

    #[test]
    fn an_external_usb_disk_is_kept_and_marked_external() {
        let text = format!("{DEV}{}", usb("FAKE-USB-1", "0x100c5c601", 4096));
        let got = parse_ioreg_disks(&text);
        assert_eq!(got.len(), 2);
        let e = got.iter().find(|d| d.bsd == "disk12").unwrap();
        assert!(!e.internal && e.bus == "USB" && e.written == 4096 && e.name == "Samsung PSSD T7", "{e:?}");
        // Negative control: the same block with location File (a disk image) is left out.
        let img = usb("x", "0x1", 1).replace("\"External\"", "\"File\"");
        assert!(parse_ioreg_disks(&img).is_empty());
        assert!(parse_ioreg_disks("nothing").is_empty());
    }

    #[test]
    fn a_bsd_name_that_is_not_a_whole_disk_is_refused() {
        assert!(bsd_ok("disk0") && bsd_ok("disk12"));
        for bad in ["disk", "disk0s1", "../disk0", "disk0 -x", "", "rdisk0"] {
            assert!(!bsd_ok(bad), "{bad}");
        }
    }

    #[test]
    fn the_id_hides_the_serial_and_is_stable() {
        let a = disk_id(Some("FAKE-SERIAL-0001"), "APPLE SSD", 1);
        assert_eq!(a, disk_id(Some("FAKE-SERIAL-0001"), "renamed", 2), "the serial alone decides");
        assert!(a.starts_with('d') && a.len() == 13 && !a.contains("FAKE"));
        assert_ne!(a, disk_id(Some("FAKE-SERIAL-0002"), "APPLE SSD", 1));
        assert_ne!(disk_id(None, "x", 1), disk_id(None, "x", 2));
    }

    #[test]
    fn the_captured_diskutil_plist_gives_the_nvme_health_log() {
        let h = parse_diskutil(DU, 5.0).expect("macOS 27 puts the health log in the plist");
        assert_eq!(h.source, "diskutil");
        assert_eq!(h.percent_used, Some(5.0));
        assert_eq!(h.written, Some(376_071_286.0 * 512_000.0));
        assert_eq!((h.spare, h.spare_threshold, h.media_errors), (Some(100.0), Some(99.0), Some(0.0)));
        assert_eq!((h.power_on_hours, h.temperature_c), (Some(4566.0), Some(35.0)));
        assert_eq!((h.critical, h.status.as_deref()), (Some(false), Some("Verified")));
    }

    #[test]
    fn a_plist_without_the_health_log_has_no_wear() {
        let start = DU.find("<key>SMARTDeviceSpecificKeysMayVaryNotGuaranteed</key>").unwrap();
        let end = DU[start..].find("</dict>").unwrap() + start + "</dict>".len();
        let cut = format!("{}{}", &DU[..start], &DU[end..]);
        assert!(parse_diskutil(&cut, 0.0).is_none());
        // "Failing" is the critical warning.
        let failing = DU.replace("<string>Verified</string>", "<string>Failing</string>");
        assert_eq!(parse_diskutil(&failing, 0.0).unwrap().critical, Some(true));
    }

    #[test]
    fn the_high_half_of_a_128_bit_counter_counts() {
        let t = DU.replace("<key>DATA_UNITS_WRITTEN_1</key>\n\t\t<integer>0</integer>", "<key>DATA_UNITS_WRITTEN_1</key>\n\t\t<integer>1</integer>");
        assert_ne!(t, DU, "the fixture has the high half");
        let w = parse_diskutil(&t, 0.0).unwrap().written.unwrap();
        assert_eq!(w, (376_071_286.0 + 18_446_744_073_709_551_616.0) * 512_000.0);
    }

    #[test]
    fn smartctl_json_gives_the_nvme_log_and_the_critical_warning() {
        let h = parse_smartctl(SMARTCTL_NVME, 1.0).unwrap();
        assert_eq!(h.source, "smartctl");
        assert_eq!((h.percent_used, h.spare, h.spare_threshold, h.media_errors), (Some(3.0), Some(100.0), Some(10.0), Some(0.0)));
        assert_eq!(h.written, Some(12_345_678.0 * 512_000.0));
        assert_eq!((h.power_on_hours, h.temperature_c, h.critical), (Some(1234.0), Some(41.0), Some(false)));
        let crit = SMARTCTL_NVME.replace("\"critical_warning\": 0", "\"critical_warning\": 4");
        assert_ne!(crit, SMARTCTL_NVME);
        assert_eq!(parse_smartctl(&crit, 1.0).unwrap().critical, Some(true));
        // A bridge that smartctl cannot open: no verdict and no log.
        assert!(parse_smartctl(r#"{"smartctl":{"exit_status":2},"device":{"name":"/dev/disk12"}}"#, 1.0).is_none());
        assert!(parse_smartctl("not json", 1.0).is_none());
        // An ATA disk: the verdict only.
        let ata = parse_smartctl(r#"{"smart_status":{"passed":false},"temperature":{"current":30}}"#, 1.0).unwrap();
        assert_eq!((ata.critical, ata.percent_used, ata.temperature_c), (Some(true), None, Some(30.0)));
    }

    fn boot(at_ms: f64) -> Boot {
        Boot { id: format!("boot-{at_ms}"), at_ms }
    }

    fn sample(written: u64, inst: &str) -> Sample {
        Sample { bsd: "disk0".into(), name: "SSD".into(), serial: Some("FAKE-1".into()), bus: "Apple Fabric".into(), internal: true, size: 1, read: written / 2, written, inst: inst.into() }
    }

    #[test]
    fn writes_are_counted_from_the_second_sample_and_across_a_reboot() {
        let boot1 = NOON - 30.0 * DAY_MS;
        let mut l = Ledger::default();
        l.sample(NOON, &boot(boot1), &[sample(1_000_000, "0xa")]);
        assert_eq!(l.disks[0].written_on(utc_day(NOON)), 0, "the first sight is the baseline");
        l.sample(NOON + 60_000.0, &boot(boot1), &[sample(1_500_000, "0xa")]);
        assert_eq!(l.disks[0].written_on(utc_day(NOON)), 500_000);
        // A reboot: the counter starts again from 0 and its new bytes all count.
        let boot2 = NOON + H;
        l.sample(NOON + 2.0 * H, &boot(boot2), &[sample(200_000, "0xa")]);
        assert_eq!(l.disks[0].written_on(utc_day(NOON)), 700_000);
        // Negative control: without the boot change, a counter that went down is still a restart, not a negative.
        l.sample(NOON + 2.0 * H + 60_000.0, &boot(boot2), &[sample(50_000, "0xa")]);
        assert_eq!(l.disks[0].written_on(utc_day(NOON)), 750_000);
        // The same boot and a new driver instance (unplugged, plugged again): counted from 0.
        l.sample(NOON + 3.0 * H, &boot(boot2), &[sample(80_000, "0xb")]);
        assert_eq!(l.disks[0].written_on(utc_day(NOON)), 830_000);
        // And the same instance again: only the difference.
        l.sample(NOON + 3.0 * H + 60_000.0, &boot(boot2), &[sample(90_000, "0xb")]);
        assert_eq!(l.disks[0].written_on(utc_day(NOON)), 840_000);
        // A second disk that shows the same serial has a book of its own.
        let twin = Sample { bsd: "disk9".into(), ..sample(7_000_000, "0xc") };
        for min in [2.0, 3.0] {
            l.sample(NOON + 3.0 * H + min * 60_000.0, &boot(boot2), &[sample(90_000, "0xb"), twin.clone()]);
        }
        assert_eq!(l.disks.iter().map(|b| b.written_on(utc_day(NOON))).collect::<Vec<_>>(), [840_000, 0]);
    }

    #[test]
    fn a_disk_keeps_its_book_when_its_twin_goes_or_the_order_changes() {
        let b = boot(NOON - DAY_MS);
        let one = |w: u64| sample(w, "0xa");
        let two = |w: u64| Sample { bsd: "disk9".into(), ..sample(w, "0xc") };
        let written = |l: &Ledger| l.disks.iter().map(|b| b.written_on(utc_day(NOON))).collect::<Vec<_>>();
        let mut l = Ledger::default();
        l.sample(NOON, &b, &[one(1_000), two(7_000_000)]);
        l.sample(NOON + 60_000.0, &b, &[two(7_000_010), one(1_001)]);
        assert_eq!(written(&l), [1, 10], "the other order");
        l.sample(NOON + 120_000.0, &b, &[two(7_000_030)]);
        assert_eq!(written(&l), [1, 30], "the first one is unplugged");
        // Plugged in again it is a new driver instance: its counter starts at 0, in its own book.
        l.sample(NOON + 180_000.0, &b, &[two(7_000_030), sample(5, "0xd")]);
        assert_eq!(written(&l), [6, 30]);
        // A third one that comes first in the sample takes no book that another disk has.
        let three = Sample { bsd: "disk12".into(), ..sample(9_000_000, "0xe") };
        l.sample(NOON + 240_000.0, &b, &[three, two(7_000_030), sample(5, "0xd")]);
        assert_eq!(written(&l), [6, 30, 0]);
    }

    /// A clock step moves kern.boottime but not the boot's identity: not a reboot, so nothing is counted twice.
    /// (Negative control: the first version compared boot times within 2 s and counted the whole counter again.)
    #[test]
    fn a_clock_step_is_not_a_reboot() {
        let mut l = Ledger::default();
        let b = boot(NOON - 10.0 * DAY_MS);
        l.sample(NOON, &b, &[sample(5_000_000, "0xa")]);
        let stepped = Boot { id: b.id.clone(), at_ms: b.at_ms + H };
        l.sample(NOON + 60_000.0, &stepped, &[sample(5_000_100, "0xa")]);
        assert_eq!(l.disks[0].written_on(utc_day(NOON)), 100);
        // A new identity with the same time is a reboot.
        let again = Boot { id: "other".into(), at_ms: b.at_ms };
        l.sample(NOON + 120_000.0, &again, &[sample(700, "0xa")]);
        assert_eq!(l.disks[0].written_on(utc_day(NOON)), 800);
    }

    #[test]
    fn the_ledger_survives_a_save_and_a_reload_across_a_reboot() {
        let d = std::env::temp_dir().join(format!("bold-wear-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("disks.json");
        let boot1 = NOON - DAY_MS;
        let mut l = Ledger::default();
        l.sample(NOON, &boot(boot1), &[sample(1_000, "0xa")]);
        l.sample(NOON + 60_000.0, &boot(boot1), &[sample(5_000, "0xa")]);
        assert_eq!(save(&mut l, &p, Some(10 << 30), NOON), Saved::Written);
        // The supervisor and the Mac restart: a new process reads the ledger, and the new boot's counter is small.
        let mut l2 = load(&p);
        assert_eq!(l2.disks.len(), 1);
        l2.sample(NOON + H, &boot(NOON + 0.5 * H), &[sample(3_000, "0xa")]);
        assert_eq!(l2.disks[0].written_on(utc_day(NOON)), 4_000 + 3_000);
        assert_eq!(l2.disks[0].since_ms, NOON, "the first sight is kept");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_new_utc_day_starts_a_new_bucket_and_old_days_roll_off() {
        let b0 = NOON - DAY_MS;
        let mut l = Ledger::default();
        l.sample(NOON, &boot(b0), &[sample(0, "0xa")]);
        // 23:59 and 00:01 UTC: two days.
        let before = (utc_day(NOON) + 1) as f64 * DAY_MS - 60_000.0;
        l.sample(before, &boot(b0), &[sample(100, "0xa")]);
        l.sample(before + 120_000.0, &boot(b0), &[sample(250, "0xa")]);
        let b = &l.disks[0];
        assert_eq!(b.written_on(utc_day(NOON)), 100);
        assert_eq!(b.written_on(utc_day(NOON) + 1), 150);
        assert!(l.save_due(before + 120_000.0), "a day change makes a write due");
        // 40 more days: only DAYS_KEEP stay, the newest.
        let mut w = 250;
        for i in 2..42 {
            w += 10;
            l.sample(NOON + i as f64 * DAY_MS, &boot(b0), &[sample(w, "0xa")]);
        }
        let b = &l.disks[0];
        assert_eq!(b.days.len(), DAYS_KEEP);
        assert_eq!(b.days.last().unwrap().0, utc_day(NOON) + 41);
    }

    #[test]
    fn the_rates_divide_by_the_time_covered() {
        let mut b = Book { since_ms: NOON - 40.0 * DAY_MS, ..Book::default() };
        let today = utc_day(NOON);
        for d in 0..40 {
            b.days.push((today - 39 + d, 10_000_000_000, 0));
        }
        // 30 buckets of 10 GB over 29.5 days (today is half over at noon).
        let (r30, partial) = b.rate(NOON, 30).unwrap();
        assert!(!partial);
        assert!((r30 - 300e9 / 29.5).abs() < 1.0, "{r30}");
        let (r7, _) = b.rate(NOON, 7).unwrap();
        assert!((r7 - 70e9 / 6.5).abs() < 1.0, "{r7}");
        // A ledger two days old: partial, and divided by two days, not thirty.
        let young = Book { since_ms: NOON - 2.0 * DAY_MS, days: vec![(today - 2, 5, 0), (today - 1, 10, 0), (today, 5, 0)], ..Book::default() };
        let (r, partial) = young.rate(NOON, 30).unwrap();
        assert!(partial && (r - 10.0).abs() < 1e-9, "{r}");
        assert!(Book { since_ms: NOON - 60_000.0, ..Book::default() }.rate(NOON, 30).is_none(), "under an hour: no rate");
    }

    #[test]
    fn a_full_disk_skips_the_write_without_an_error() {
        let d = std::env::temp_dir().join(format!("bold-wear-full-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("disks.json");
        let mut l = Ledger::default();
        l.sample(NOON, &boot(NOON - DAY_MS), &[sample(1, "0xa")]);
        assert_eq!(save(&mut l, &p, Some(100 << 20), NOON), Saved::SkippedFull(100 << 20));
        assert!(!p.exists(), "nothing was written below the floor");
        assert!(l.dirty && l.skipped == 1 && l.skip_why.as_deref().unwrap().contains("floor"));
        assert!(!l.save_due(NOON + 1000.0), "not tried again at once");
        assert!(l.save_due(NOON + SAVE_EVERY_MS));
        // A write that fails (ENOSPC, or here a directory that is gone) is counted, not raised.
        let gone = d.join("no-such-dir").join("disks.json");
        assert!(matches!(save(&mut l, &gone, None, NOON + SAVE_EVERY_MS), Saved::Failed(_)));
        assert_eq!(l.skipped, 2);
        assert!(std::fs::read_dir(&d).unwrap().count() == 0, "no temp file is left behind");
        // Negative control: with room the write happens and the ledger is clean.
        assert_eq!(save(&mut l, &p, Some(10 << 30), NOON + 2.0 * SAVE_EVERY_MS), Saved::Written);
        assert!(!l.dirty && l.skip_why.is_none() && p.exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_damaged_or_oversized_ledger_starts_empty() {
        let d = std::env::temp_dir().join(format!("bold-wear-bad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("disks.json");
        std::fs::write(&p, "{not json").unwrap();
        assert!(load(&p).disks.is_empty());
        std::fs::write(&p, vec![b' '; (LEDGER_READ_MAX + 1) as usize]).unwrap();
        assert!(load(&p).disks.is_empty());
        assert!(load(&d.join("missing")).disks.is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_ledger_keeps_at_most_sixteen_disks() {
        let mut l = Ledger::default();
        for i in 0..20 {
            let mut x = sample(1, "0xa");
            x.serial = Some(format!("FAKE-{i}"));
            l.sample(NOON + i as f64, &boot(NOON - DAY_MS), &[x]);
        }
        assert_eq!(l.disks.len(), DISKS_MAX);
        assert!(l.disks.iter().all(|b| b.seen_ms >= NOON + 4.0), "the ones seen longest ago went");
    }

    #[test]
    fn the_projection_scales_the_bytes_per_percent() {
        // 200 TB written at 5 % used = 40 TB per percent; 95 % left = 3.8 PB; at 1 TB/day = 3800 days.
        let p = project(5.0, 200e12, 1e12).unwrap();
        assert!((p.years - 3800.0 / 365.25).abs() < 1e-9, "{}", p.years);
        assert!(p.low < p.years && p.years < p.high);
        assert!((p.low - 94.5 * (200e12 / 5.5) / 1e12 / 365.25).abs() < 1e-9);
        // Half the rate, twice the years.
        assert!((project(5.0, 200e12, 0.5e12).unwrap().years - 2.0 * p.years).abs() < 1e-9);
        // Past the rated life: 0. Too early, no writes, or no rate: none.
        assert_eq!(project(100.0, 1.0, 1.0).unwrap().years, 0.0);
        assert_eq!(project(130.0, 1.0, 1.0).unwrap().years, 0.0);
        assert!(project(0.0, 200e12, 1e12).is_none());
        assert!(project(5.0, 0.0, 1e12).is_none());
        assert!(project(5.0, 200e12, 0.0).is_none());
    }

    #[test]
    fn media_errors_rising_needs_an_increase_in_the_last_week() {
        let mut b = Book::default();
        let h = |at: f64, m: f64| Health { source: "diskutil".into(), at_ms: at, media_errors: Some(m), ..Health::default() };
        b.set_health(h(NOON - 20.0 * DAY_MS, 3.0));
        b.set_health(h(NOON - 19.0 * DAY_MS, 3.0));
        assert_eq!(b.media.len(), 1, "an unchanged count is not stored again");
        assert!(!b.media_rising(NOON), "errors > 0 but steady: not rising (negative control)");
        b.set_health(h(NOON - 10.0 * DAY_MS, 4.0));
        assert!(!b.media_rising(NOON), "the rise was 10 days ago");
        b.set_health(h(NOON - DAY_MS, 6.0));
        assert!(b.media_rising(NOON));
    }

    #[test]
    fn the_rate_since_boot_is_of_this_boot() {
        let (boot1, boot2) = (boot(NOON - 10.0 * DAY_MS), boot(NOON + H));
        let rate = |l: &Ledger, now: f64, b: &Boot| view(l, now, b, None).field("disks").unwrap().as_arr().unwrap()[0].num_of("rateSinceBoot");
        let mut l = Ledger::default();
        l.sample(NOON, &boot1, &[sample(10_000_000, "0xa")]);
        assert_eq!(rate(&l, NOON, &boot1), Some(1e6));
        // The supervisor samples at once after a reboot: too early for a rate, and the old one is of another boot.
        let early = NOON + H + 60_000.0;
        l.sample(early, &boot2, &[sample(1_000, "0xa")]);
        assert_eq!(rate(&l, early, &boot2), None);
        let mut l = Ledger::from_json(&l.to_json());
        let later = NOON + H + 0.5 * DAY_MS;
        l.sample(later, &boot2, &[sample(4_000_000, "0xa")]);
        assert_eq!(rate(&l, later, &boot2), Some(8e6), "4 MB in half a day");
    }

    #[test]
    fn the_view_says_unknown_without_smart_and_projects_with_it() {
        let b0 = NOON - 27.0 * DAY_MS;
        let mut l = Ledger::default();
        l.sample(NOON, &boot(b0), &[sample(27_000_000_000_000, "0xa")]);
        l.disks[0].smart_note = "no SMART".into();
        let v = view(&l, NOON, &boot(b0), None);
        let d = &v.field("disks").unwrap().as_arr().unwrap()[0];
        assert_eq!(d.str_of("wearNote").as_deref(), Some("wear: unknown, no SMART"));
        assert!(matches!(d.get("projection"), Some(Null)));
        assert_eq!(d.num_of("rateSinceBoot"), Some(1e12), "27 TB in 27 days");
        // The read counter sits beside the written one, from the same sample (the fixture reads half of what it wrote).
        assert_eq!(d.num_of("sinceBootWrittenBytes"), Some(27_000_000_000_000.0));
        assert_eq!(d.num_of("sinceBootReadBytes"), Some(13_500_000_000_000.0));
        // With the health log: a projection from the since-boot rate (the ledger is younger than a day).
        l.disks[0].set_health(parse_diskutil(DU, NOON).unwrap());
        let v = view(&l, NOON, &boot(b0), None);
        let d = &v.field("disks").unwrap().as_arr().unwrap()[0];
        assert_eq!(d.str_of("wearNote").as_deref(), Some(""));
        let p = d.field("projection").unwrap();
        assert_eq!(p.field("estimate").and_then(Value::as_bool), Some(true));
        let method = p.str_of("method").unwrap();
        assert!(method.starts_with("estimate:") && method.contains("since boot"), "{method}");
        let want = project(5.0, 376_071_286.0 * 512_000.0, 1e12).unwrap().years;
        assert!((p.num_of("years").unwrap() - want).abs() < 1e-9);
        assert_eq!(d.str_of("location").as_deref(), Some("internal"));
    }
}
