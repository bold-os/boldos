//! `boldos energy apps [--hours N] [--top N]` (docs/parts/energy.md, "By app"): which app drew the energy, the whole Mac
//! over the same time, and the power hogs the CPU ledger noted, open and past, as plain facts. A CLI-local read verb
//! (`energy.apps`), so `boldos mcp` has it too. It reads the CPU ledger's folder (`en.jsonl`, `hogs.json`, `hogs.jsonl`)
//! and the energy sampler's minutes, as the caller.

use crate::energy::{self, Minute};
use crate::hogs::{hog_fields, hog_view};
use bold_cpu::hog;
use bold_cpu::res_report::{self, Apps};
use bold_proto::envelope::Envelope;
use bold_proto::json::{arr, b, n, obj, s, Value};
use std::path::Path;

pub const DEFAULT_HOURS: u64 = 24;
pub const DEFAULT_TOP: usize = 15;
/// A row counts in the whole-Mac comparison when the sampler covered this much of it.
const COVERED: f64 = 0.9;

/// The answer of the `energy.apps` verb.
pub fn read(args: &Value, now_ms: u64) -> Result<Envelope, String> {
    let cpu = crate::cpu::state_dir()?;
    let minutes = energy::load_minutes(&energy::store_dir()?);
    Ok(read_in(&cpu, &minutes, args, now_ms))
}

fn r3(x: f64) -> Value {
    n((x * 1000.0).round() / 1000.0)
}

/// Millijoules as watt-hours.
fn wh(mj: u64) -> f64 {
    mj as f64 / 3_600_000.0
}

/// The whole Mac over the rows the sampler covered: (whole Wh, attributed Wh, ms covered). Only `system` scope minutes:
/// the `powermetrics` fallback reads the chip, not the Mac. A minute is split over the rows it overlaps.
fn whole(minutes: &[Minute], spans: &[(u64, u64, u64)]) -> Option<(f64, f64, u64)> {
    let mut m: Vec<&Minute> = minutes.iter().filter(|m| m.scope == "system").collect();
    m.sort_by_key(|m| m.t);
    let (mut total, mut attributed, mut covered) = (0.0, 0.0, 0u64);
    for &(start, end, mj) in spans {
        let first = m.partition_point(|m| (m.t.max(0) as u64) * 1000 + 60_000 <= start);
        let (mut got_ms, mut got_wh) = (0.0, 0.0);
        for min in m.iter().skip(first) {
            let t0 = (min.t.max(0) as u64) * 1000;
            if t0 >= end {
                break;
            }
            let overlap = end.min(t0 + 60_000).saturating_sub(start.max(t0)) as f64 / 60_000.0;
            // The sampler reads every 10 s: a minute with fewer samples covers less than a minute.
            let sampled = min.sampled_s() * 1000.0;
            got_ms += overlap * sampled;
            got_wh += overlap * min.wh;
        }
        let dt = end.saturating_sub(start);
        if dt > 0 && got_ms >= COVERED * dt as f64 {
            // The part of the row no sample covered draws as the rest of it did: the apps' figure is for the whole row.
            let scale = if got_ms < dt as f64 {
                dt as f64 / got_ms
            } else {
                1.0
            };
            total += got_wh * scale;
            attributed += wh(mj);
            covered += dt;
        }
    }
    (covered > 0).then_some((total, attributed, covered))
}

fn whole_value(minutes: &[Minute], a: &Apps) -> Value {
    let Some((total, attributed, ms)) = whole(minutes, &a.spans) else {
        return obj(vec![
            ("wh", Value::Null),
            (
                "why",
                s("no whole-Mac energy for these rows: the energy sampler measured nothing then (energy.measure off, or no sampler), or only the chip"),
            ),
        ]);
    };
    let mut v = vec![
        ("wh", r3(total)),
        ("attributed_wh", r3(attributed)),
        ("covered_h", r3(ms as f64 / 3_600_000.0)),
    ];
    if total >= attributed {
        v.push(("rest_wh", r3(total - attributed)));
    } else {
        v.push(("rest_wh", Value::Null));
        v.push((
            "why",
            s("the kernel's estimate is above the measured energy: the two cannot be subtracted"),
        ));
    }
    obj(v)
}

fn app_value(name: &str, e: hog::Energy, ms: u64, total: u64) -> Value {
    let share = if total > 0 {
        e.total() as f64 * 100.0 / total as f64
    } else {
        0.0
    };
    obj(vec![
        ("app", s(name)),
        ("wh", r3(wh(e.total()))),
        ("avg_w", r3(hog::watts(e.total(), ms))),
        ("share_pct", n((share * 10.0).round() / 10.0)),
        ("cpu_wh", r3(wh(e.cpu_mj))),
        ("gpu_wh", r3(wh(e.gpu_mj))),
        ("ane_wh", r3(wh(e.ane_mj))),
    ])
}

/// `read` over a given folder and minutes.
fn read_in(dir: &Path, minutes: &[Minute], args: &Value, now_ms: u64) -> Envelope {
    let get = |k: &str| {
        args.get(k)
            .and_then(Value::as_i64)
            .and_then(|x| u64::try_from(x).ok())
    };
    let hours = get("hours").unwrap_or(DEFAULT_HOURS);
    let top = get("top").map_or(DEFAULT_TOP, |t| usize::try_from(t).unwrap_or(usize::MAX));
    let mut e = Envelope::new("energy.apps", true);
    let mut data = vec![
        ("hours", n(hours as f64)),
        ("state", s(&dir.to_string_lossy())),
    ];
    match res_report::apps(dir, hours, now_ms) {
        Some(a) => {
            let total = a.total.total();
            let cut = a.apps.get(top..).unwrap_or(&[]);
            let mut rest = a.other;
            for (_, x) in cut {
                rest.add(*x);
            }
            data.extend([
                ("rows", n(a.rows as f64)),
                ("measured_h", r3(a.ms as f64 / 3_600_000.0)),
                (
                    "apps",
                    arr(a
                        .apps
                        .iter()
                        .take(top)
                        .map(|(name, x)| app_value(name, *x, a.ms, total))
                        .collect()),
                ),
                (
                    "others",
                    obj(vec![
                        ("more_apps", n(cut.len() as f64)),
                        ("wh", r3(wh(rest.total()))),
                    ]),
                ),
                (
                    "attributed",
                    obj(vec![
                        ("wh", r3(wh(total))),
                        ("avg_w", r3(hog::watts(total, a.ms))),
                        ("cpu_wh", r3(wh(a.total.cpu_mj))),
                        ("gpu_wh", r3(wh(a.total.gpu_mj))),
                        ("ane_wh", r3(wh(a.total.ane_mj))),
                    ]),
                ),
                ("whole_mac", whole_value(minutes, &a)),
            ]);
        }
        None => {
            e.next = vec!["boldos verify cpu".to_string()];
            data.push((
                "nothing_yet",
                s("no energy row in this span yet (the CPU ledger writes en.jsonl every 5 minutes)"),
            ));
        }
    }
    data.extend(hog_fields(dir, now_ms));
    data.push(("estimate", b(true)));
    e.data = Some(obj(data));
    e
}

/// The text view (`views::text`).
pub fn view(d: &Value) -> String {
    let f = |v: Option<&Value>, k: &str| v.and_then(|v| v.num_of(k)).unwrap_or(0.0);
    let hours = d.num_of("hours").unwrap_or(0.0);
    let mut t = String::new();
    if let Some(why) = d.str_of("nothing_yet") {
        t.push_str(&format!("energy by app, last {hours:.0} h: {why}\n"));
    } else {
        t.push_str(&format!(
            "energy by app, last {hours:.0} h ({:.1} h measured). The kernel's estimate of CPU, GPU and ANE energy.\n",
            d.num_of("measured_h").unwrap_or(0.0)
        ));
        let mut rows = vec![["Wh", "W", "share", "CPU Wh", "GPU Wh", "ANE Wh", "app"]
            .map(String::from)
            .to_vec()];
        for a in d.items("apps") {
            let g = |k: &str| a.num_of(k).unwrap_or(0.0);
            rows.push(vec![
                format!("{:.3}", g("wh")),
                format!("{:.2}", g("avg_w")),
                format!("{:.1}%", g("share_pct")),
                format!("{:.3}", g("cpu_wh")),
                format!("{:.3}", g("gpu_wh")),
                format!("{:.3}", g("ane_wh")),
                a.str_of("app").unwrap_or_default(),
            ]);
        }
        t.push_str(&crate::table::table(&rows));
        t.push_str(&format!(
            "all other names  {:.3} Wh\n",
            f(d.field("others"), "wh")
        ));
        let at = d.field("attributed");
        t.push_str(&format!(
            "attributed to apps  {:.3} Wh ({:.2} W on average)\n",
            f(at, "wh"),
            f(at, "avg_w")
        ));
        let w = d.field("whole_mac");
        match w.and_then(|w| w.num_of("wh")) {
            Some(total) => {
                t.push_str(&format!(
                    "whole Mac           {total:.3} Wh over the {:.1} h both were measured (the energy sampler, DC side)\n",
                    f(w, "covered_h")
                ));
                match w.and_then(|w| w.num_of("rest_wh")) {
                    Some(rest) => t.push_str(&format!(
                        "the rest            {rest:.3} Wh: display, memory, radios, SSD and losses (whole Mac less {:.3} Wh of apps in those hours; a subtraction, not a reading)\n",
                        f(w, "attributed_wh")
                    )),
                    None => t.push_str(&format!(
                        "the rest            not known: {}\n",
                        w.and_then(|w| w.str_of("why")).unwrap_or_default()
                    )),
                }
            }
            None => t.push_str(&format!(
                "whole Mac           {}\n",
                w.and_then(|w| w.str_of("why")).unwrap_or_default()
            )),
        }
    }
    t.push_str(&hog_view(d));
    t
}

#[cfg(test)]
mod tests {
    use super::*;
    use bold_cpu::hog_store;

    const T0: u64 = 1_797_600_000_000;

    fn minute(t_ms: u64, wh: f64, scope: &str) -> Minute {
        Minute {
            t: (t_ms / 1000) as i64,
            wh,
            w_avg: wh * 60.0,
            w_max: wh * 60.0,
            source: "smc:PSTR".into(),
            scope: scope.into(),
            samples: 6,
        }
    }

    /// Two 5-minute rows: "Spotify" 3,600 mJ a row (1 mWh), a game 7,200 mJ of GPU, 1,800 mJ under no listed name.
    fn folder() -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("boldos-energy-apps-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let row = |k: u64| {
            format!(
                r#"{{"v":1,"ts":{},"dt_ms":300000,"en":{{"sum":{{"cpu_mj":5400,"gpu_mj":7200,"ane_mj":0}},"cpu_co":[["Spotify",3600]],"gpu_co":[["Game",7200]],"ane_co":[]}}}}"#,
                T0 + k * 300_000
            )
        };
        std::fs::write(d.join("en.jsonl"), format!("{}\n{}\n", row(1), row(2))).unwrap();
        d
    }

    #[test]
    fn apps_add_up_and_the_rest_is_a_subtraction_only_when_the_mac_was_measured() {
        let d = folder();
        let now = T0 + 600_000;
        // The sampler measured the first row only: 0.01 Wh a minute, 0.05 Wh.
        let minutes: Vec<Minute> = (0..5)
            .map(|k| minute(T0 + k * 60_000, 0.01, "system"))
            .collect();
        let e = read_in(&d, &minutes, &obj(vec![]), now);
        let data = e.data.unwrap();
        let apps = data.get("apps").and_then(Value::as_arr).unwrap();
        assert_eq!(apps[0].str_of("app").as_deref(), Some("Game"));
        assert_eq!(apps[0].num_of("wh"), Some(0.004));
        // 25,200 mJ in all, of which 3,600 under no name.
        let at = data.get("attributed").unwrap();
        assert_eq!(at.num_of("wh"), Some(0.007));
        assert_eq!(data.get("others").and_then(|o| o.num_of("wh")), Some(0.001));
        let w = data.get("whole_mac").unwrap();
        assert_eq!(
            (w.num_of("wh"), w.num_of("covered_h")),
            (Some(0.05), Some(0.083))
        );
        assert_eq!(
            w.num_of("rest_wh"),
            Some(0.047),
            "0.05 less the first row's 0.0035"
        );
        let text = view(&data);
        assert!(text.contains("a subtraction, not a reading"), "{text}");
        assert!(
            !text.contains("power hog"),
            "no ledger said anything: {text}"
        );
        // A row covered over 90 % but not all of it is scaled up to the row: 0.044 Wh in 280 of 300 s.
        let mut part = minutes.clone();
        part[4].samples = 4;
        part[4].wh = 0.004;
        let data = read_in(&d, &part, &obj(vec![]), now).data.unwrap();
        assert_eq!(
            data.get("whole_mac").and_then(|w| w.num_of("wh")),
            Some(0.047)
        );
        // No minute, or only the chip's: no whole-Mac figure and no remainder.
        for minutes in [Vec::new(), vec![minute(T0, 0.01, "chip")]] {
            let data = read_in(&d, &minutes, &obj(vec![]), now).data.unwrap();
            assert!(matches!(
                data.get("whole_mac").and_then(|w| w.get("wh")),
                Some(Value::Null)
            ));
            let text = view(&data);
            assert!(
                text.contains("no whole-Mac energy") && !text.contains("the rest"),
                "{text}"
            );
        }
        // What the ledger noted is listed as facts: the open one and the past one, with nothing to do about them.
        let episode = hog::Episode {
            app: "Game".into(),
            start_ms: T0,
            end_ms: now,
            line_w: 1.0,
            usual_w: Some(0.4),
            sum: hog::Sum {
                energy: hog::Energy {
                    gpu_mj: 1_440_000,
                    ..hog::Energy::default()
                },
                ms: 600_000,
                max_w: 2.5,
                procs: Default::default(),
            },
            cold: Default::default(),
            cold_rows: 0,
        };
        let status = hog::status_text(now, true, [&episode].into_iter());
        std::fs::write(d.join(hog_store::STATUS), status).unwrap();
        let closed = hog::log_line(now, &hog::Change::Closed(episode, hog::Reason::Under));
        std::fs::write(d.join(bold_cpu::store::HOGS.name), format!("{closed}\n")).unwrap();
        let text = view(&read_in(&d, &[], &obj(vec![]), now).data.unwrap());
        assert!(
            text.contains(
                "power hog noted: Game has used 2.4 W for 10 min, 6 times its usual 0.4 W.\n"
            ),
            "{text}"
        );
        assert!(
            text.contains("past power hogs (times in UTC):\n  2026-12-18 13:20  Game used 2.4 W"),
            "{text}"
        );
        assert!(!text.contains("Quit"), "{text}");
        // Outside the span there is no row.
        let data = read_in(&d, &[], &obj(vec![("hours", n(1.0))]), now + 7_200_000)
            .data
            .unwrap();
        assert!(view(&data).contains("no energy row"));
        let _ = std::fs::remove_dir_all(&d);
    }
}
