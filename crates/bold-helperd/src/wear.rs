//! The disk wear lines (`docs/parts/guard.md`): helperd's view of the supervisor's disk view (`boldos/src/wear.rs`
//! samples the disks and writes `<state>/sup/disks-status.json` after each sample; helperd only reads it).
//!
//! One verify line per attached disk, module `disk`, check `wear.<bsd name>`:
//! - **red**: the SMART critical warning is set (smartctl `critical_warning` not 0 or `smart_status.passed` false;
//!   diskutil `SMARTStatus` "Failing").
//! - **ok with a warning** (`got` starts with `warn:`, `detail` with `warning:`): percentage used at 80 or more, the
//!   available spare under its threshold, or media errors above 0 that rose in the last 7 days. The disk still
//!   works; a red line would fail `verify` (exit 2) for a disk that only needs watching. The same rule as
//!   `disk/local-snapshots` (a warning in `detail`).
//! - **info** (`want: info`): no SMART for the disk ("wear: unknown, no SMART"); the write volume is still given.

use bold_proto::json::Value;
use bold_proto::VerifyLine;

/// Percentage used from which a disk gets a warning.
pub const WARN_USED_PCT: f64 = 80.0;

fn gb(bytes: f64) -> String {
    if bytes >= 1e12 {
        format!("{:.2} TB", bytes / 1e12)
    } else {
        format!("{:.1} GB", bytes / 1e9)
    }
}

fn line(check: &str, want: &str, got: String, ok: bool, detail: String) -> VerifyLine {
    VerifyLine::new("disk", check, want, got, ok, detail).cut(80, 240)
}

/// The line of one disk from the supervisor's `disks.disks[]`. None for a disk that is not attached now.
pub fn disk_line(d: &Value) -> Option<VerifyLine> {
    if d.field("attached").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let bsd = d.str_of("bsd").unwrap_or_default();
    let check = format!("wear.{bsd}");
    let who = format!(
        "{} ({}, {}, id {})",
        d.str_of("name").unwrap_or_default(),
        d.str_of("location").unwrap_or_default(),
        d.str_of("bus").unwrap_or_default(),
        d.str_of("id").unwrap_or_default()
    );
    let today = gb(d.num_of("writtenTodayBytes").unwrap_or(0.0));
    let Some(w) = d.field("wear") else {
        let note = d
            .str_of("wearNote")
            .filter(|x| !x.is_empty())
            .unwrap_or_else(|| "wear: unknown, no SMART".into());
        return Some(line(
            &check,
            "info",
            format!("wear: unknown, no SMART; {today} written today"),
            true,
            format!("{who}: {note}"),
        ));
    };
    let want = "< 80 % used, spare >= threshold, no new media errors, no SMART critical warning";
    let num = |k: &str| w.num_of(k);
    if w.field("critical").and_then(Value::as_bool) == Some(true) {
        let status = w.str_of("smartStatus").unwrap_or_else(|| "critical".into());
        return Some(line(
            &check,
            want,
            format!("FAIL: SMART critical warning ({status})"),
            false,
            format!(
                "{who}: back up this disk now and replace it; boldos status --json shows disks"
            ),
        ));
    }
    let used = num("percentUsed");
    let (spare, thr) = (num("availableSpare"), num("availableSpareThreshold"));
    let media = num("mediaErrors").unwrap_or(0.0);
    let rising = d.field("mediaErrorsRising").and_then(Value::as_bool) == Some(true);
    let mut warns: Vec<String> = Vec::new();
    if let Some(u) = used.filter(|u| *u >= WARN_USED_PCT) {
        warns.push(format!("{u:.0} % of rated life used"));
    }
    if let (Some(s), Some(t)) = (spare, thr) {
        if s < t {
            warns.push(format!("spare {s:.0} % under its threshold {t:.0} %"));
        }
    }
    if media > 0.0 && rising {
        warns.push(format!("{media:.0} media errors, rising"));
    }
    let years = d
        .field("projection")
        .and_then(|p| p.num_of("years"))
        .map_or(String::new(), |y| {
            format!("; about {y:.0} years left (estimate)")
        });
    let facts = format!(
        "{} used, {media:.0} media errors{years}",
        used.map_or("unknown %".to_string(), |u| format!("{u:.0} %"))
    );
    Some(if warns.is_empty() {
        line(
            &check,
            want,
            facts,
            true,
            format!("{who}: {today} written today"),
        )
    } else {
        line(
            &check,
            want,
            format!("warn: {}", warns.join(", ")),
            true,
            format!("warning: {who}: {}; {facts}", warns.join(", ")),
        )
    })
}

/// The wear lines from the supervisor's `disks` section (None: no fresh supervisor status, then no lines).
pub fn lines(disks: Option<&Value>) -> Vec<VerifyLine> {
    disks
        .and_then(|x| x.field("disks"))
        .and_then(Value::as_arr)
        .into_iter()
        .flatten()
        .filter_map(disk_line)
        .collect()
}

/// The supervisor writes its disk view after each 60 s sample: older than this, it is not shown.
pub const VIEW_STALE_MS: i64 = 180_000;

/// The supervisor's disk view (`<state>/sup/disks-status.json`), if it is fresh.
pub fn view(cfg: &crate::Config) -> Option<Value> {
    let (text, age) = crate::guard::sup_file(cfg, "disks-status.json")?;
    if age > VIEW_STALE_MS.max(crate::guard::sup_stale_ms()) {
        return None;
    }
    bold_proto::json::parse(&text).ok()
}

/// The lines from the live box.
pub fn verify_lines(cfg: &crate::Config) -> Vec<VerifyLine> {
    lines(view(cfg).as_ref())
}

#[cfg(test)]
mod tests {
    use super::*;
    use bold_proto::json;

    fn disk(wear: &str, rising: bool) -> Value {
        json::parse(&format!(
            r#"{{"id":"d1","name":"Example SSD","bsd":"disk0","bus":"Apple Fabric","location":"internal",
               "attached":true,"writtenTodayBytes":12000000000,"mediaErrorsRising":{rising},
               "wearNote":"","projection":{{"years":15.4}},"wear":{wear}}}"#
        ))
        .unwrap()
    }

    fn healthy() -> String {
        r#"{"percentUsed":5,"availableSpare":100,"availableSpareThreshold":99,"mediaErrors":0,"critical":false}"#
            .to_string()
    }

    #[test]
    fn a_healthy_disk_is_ok_with_its_facts() {
        let l = disk_line(&disk(&healthy(), false)).unwrap();
        assert!(
            l.ok && l.check == "wear.disk0" && l.module == "disk",
            "{l:?}"
        );
        assert!(
            l.got.starts_with("5 % used") && l.got.contains("15 years"),
            "{}",
            l.got
        );
        assert!(!l.got.starts_with("warn"));
    }

    #[test]
    fn eighty_percent_used_warns_and_seventy_nine_does_not() {
        let w = |p: u32| {
            disk_line(&disk(
                &healthy().replace("\"percentUsed\":5", &format!("\"percentUsed\":{p}")),
                false,
            ))
            .unwrap()
        };
        let l = w(80);
        assert!(
            l.ok && l.got.starts_with("warn: 80 %") && l.detail.starts_with("warning:"),
            "{l:?}"
        );
        assert!(!w(79).got.starts_with("warn"), "negative control");
    }

    #[test]
    fn spare_under_its_threshold_warns_and_at_it_does_not() {
        let w = |s: u32| {
            let t = healthy().replace("\"availableSpare\":100", &format!("\"availableSpare\":{s}"));
            disk_line(&disk(&t, false)).unwrap()
        };
        assert!(w(98).got.starts_with("warn: spare 98 %"), "{}", w(98).got);
        assert!(
            !w(99).got.starts_with("warn"),
            "at the threshold: negative control"
        );
    }

    #[test]
    fn media_errors_warn_only_when_rising() {
        let t = healthy().replace("\"mediaErrors\":0", "\"mediaErrors\":6");
        let l = disk_line(&disk(&t, true)).unwrap();
        assert!(
            l.ok && l.got.contains("6 media errors, rising"),
            "{}",
            l.got
        );
        // Negative controls: errors steady, and rising from nothing (0 errors).
        assert!(!disk_line(&disk(&t, false)).unwrap().got.starts_with("warn"));
        assert!(!disk_line(&disk(&healthy(), true))
            .unwrap()
            .got
            .starts_with("warn"));
    }

    #[test]
    fn the_critical_warning_is_red() {
        let t = healthy().replace(
            "\"critical\":false",
            "\"critical\":true,\"smartStatus\":\"Failing\"",
        );
        let l = disk_line(&disk(&t, false)).unwrap();
        assert!(
            !l.ok && l.got.contains("FAIL") && l.got.contains("Failing"),
            "{l:?}"
        );
        assert!(l.failed(), "a red line");
        // Negative control: the same disk without the flag is ok.
        assert!(disk_line(&disk(&healthy(), false)).unwrap().ok);
    }

    #[test]
    fn no_smart_is_an_info_line_with_the_write_volume() {
        let mut d = disk("null", false);
        d.set(
            "wearNote",
            Value::Str("wear: unknown, no SMART: a USB bridge".into()),
        );
        let l = disk_line(&d).unwrap();
        assert!(l.want == "info" && l.ok && !l.failed(), "{l:?}");
        assert!(
            l.got.starts_with("wear: unknown, no SMART") && l.got.contains("12.0 GB"),
            "{}",
            l.got
        );
        assert!(l.detail.contains("USB bridge"));
    }

    #[test]
    fn the_view_file_is_read_fresh_and_ignored_stale() {
        let d = std::env::temp_dir().join(format!("bh-wear-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("sup/sup")).unwrap();
        let mut cfg = crate::Config::under(&d, &d);
        cfg.test_mode = true;
        cfg.svc_root = d.clone();
        assert!(view(&cfg).is_none(), "no file");
        let doc = format!(
            r#"{{"disks":[{}]}}"#,
            json::to_string(&disk(&healthy(), false))
        );
        let p = d.join("sup/sup/disks-status.json");
        std::fs::write(&p, &doc).unwrap();
        assert_eq!(lines(view(&cfg).as_ref()).len(), 1);
        // Older than VIEW_STALE_MS: the supervisor stopped sampling; nothing is shown (negative control above).
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(600);
        std::fs::File::options()
            .write(true)
            .open(&p)
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert!(view(&cfg).is_none(), "a stale view is not shown");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_detached_disk_and_no_status_give_no_line() {
        let mut d = disk(&healthy(), false);
        d.set("attached", Value::Bool(false));
        assert!(disk_line(&d).is_none());
        assert!(lines(None).is_empty());
        let doc = json::parse(&format!(
            r#"{{"disks":[{}]}}"#,
            json::to_string(&disk(&healthy(), false))
        ))
        .unwrap();
        assert_eq!(lines(Some(&doc)).len(), 1);
    }
}
