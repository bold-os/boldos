//! What grew on the disk (`docs/parts/disk.md`, "Growth"). Each `disk` report leaves a point in
//! `<state>/disk/history.json`: the KiB of each class, of each temp family, of all tart images together, and of each home
//! folder (`rest_kb`: the part in no place and no image, so no byte is in two rows). The next
//! reports compare themselves with the point from about 24 hours and from about 7 days before, the largest growth first.
//!
//! **What is not a growth.** `alone_kb` of a VM image (or what a tart home frees) rises when a clone of it is deleted, so
//! neither is compared: only the blocks of all images, each counted once, are. New images are named beside it. A row the
//! older scan can have missed is `not_comparable`, never new.
//!
//! A point is made only by a report: the owner's, or the daily one (`daily.rs`), at most one an hour. The file is bounded: `thin` keeps one
//! point an hour for a day and one per 6 hours for 9 days, and the report bounds the rows of a point.

use crate::diskbase::human;
use crate::Ctx;
use bold_proto::json::{self, arr, b, obj, s, Value};
use bold_proto::time::{fmt_ts, now_ms};
use std::sync::Mutex;

const POINT_CAP: usize = 64;
const HOUR: i64 = 3_600_000;
/// Growth under this is not listed (KiB).
pub const GROW_MIN_KB: u64 = 64 * 1024;
/// The most rows a list of a window has.
const ROW_CAP: usize = 20;
/// The windows: name, the age wanted, the youngest and the oldest point that will do (hours).
const WINDOWS: [(&str, i64, i64, i64); 2] = [("day", 24, 18, 48), ("week", 168, 120, 216)];

/// One total: `kind` is `class`, `swept` (the part of a class that only the deep sweep found), `temp`, `vm-images` or
/// `home`.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub kind: String,
    pub name: String,
    pub kb: u64,
    /// The scan did not finish it: the size is at least `kb`.
    pub partial: bool,
    /// How many folders or files inside a home folder could not be read: the size compares only with a scan that was refused the same.
    pub denied: u64,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Point {
    pub at_ms: i64,
    /// The never-touch list in force, as a key.
    pub never: String,
    pub used_kb: Option<u64>,
    pub rows: Vec<Row>,
    /// A temp family this large or smaller may be missing (the report's list is capped); 0: none is missing.
    pub temp_floor_kb: u64,
    /// A temp family of any size may be missing.
    pub temp_cut: bool,
    /// The paths of the VM images, and whether one may be missing.
    pub images: Vec<String>,
    pub images_cut: bool,
    /// A home folder this large or smaller may be missing (the list is capped). None: the report had no home folders.
    pub home_floor_kb: Option<u64>,
}

/// The home folders of a report as rows, and the floor. The folders inside one count only where every report shows them
/// (`homedirs::OPENED`): the rest come and go with the size of the folder above.
fn home_rows(report: &Value) -> (Vec<Row>, Option<u64>) {
    let Some(home) = report.field("home_folders") else {
        return (Vec::new(), None);
    };
    let unsure = flag(home, "places_cut");
    let mut rows = Vec::new();
    let mut floor = 0;
    let mut take = |list: &Value| {
        for f in items(Some(list), "folders") {
            rows.extend(f.str_of("folder").map(|name| {
                Row {
                    kind: "home".into(),
                    name,
                    kb: f.num_of("rest_kb").unwrap_or(0.0) as u64,
                    partial: unsure || flag(f, "cut") || flag(f, "denied"),
                    denied: ["denied_inside", "unread_inside"]
                        .iter()
                        .filter_map(|k| f.num_of(k))
                        .sum::<f64>() as u64,
                }
            }));
        }
        if list.num_of("more_folders") > Some(0.0) {
            let last = items(Some(list), "folders").last();
            let kb = last.and_then(|f| f.num_of("kb")).unwrap_or(0.0) as u64;
            floor = floor.max(kb);
        }
    };
    take(home);
    for f in items(Some(home), "folders") {
        let name = f.str_of("folder").unwrap_or_default();
        if crate::homedirs::OPENED
            .iter()
            .any(|o| name == format!("~/{o}"))
        {
            take(f);
        }
    }
    (rows, Some(floor))
}

fn flag(v: &Value, k: &str) -> bool {
    v.field(k).and_then(Value::as_bool) == Some(true)
}

fn items<'a>(v: Option<&'a Value>, k: &str) -> impl Iterator<Item = &'a Value> {
    v.and_then(|v| v.field(k))
        .and_then(Value::as_arr)
        .into_iter()
        .flatten()
}

impl Point {
    /// The totals of a `disk` report. A total of zero is a row too: only a row that is not there can be new.
    pub fn of(report: &Value, at_ms: i64) -> Point {
        let mut rows = Vec::new();
        let mut add = |kind: &str, name: Option<String>, kb: Option<f64>, partial: bool| {
            if let (Some(name), Some(kb)) = (name, kb) {
                rows.push(Row {
                    kind: kind.into(),
                    name,
                    kb: kb as u64,
                    partial,
                    denied: 0,
                });
            }
        };
        for c in items(Some(report), "classes") {
            let id = c.str_of("class");
            // The temp class is its families. A clone adds its whole size to a walk, so the images are left out.
            if id.as_deref() != Some(crate::tempfam::CLASS) {
                let kb = c.num_of("kb_without_vm_images").or(c.num_of("kb"));
                // Its own row: a first sweep finds old folders, and that is no growth.
                let swept = c.num_of("kb_found_by_sweep");
                let rest = kb.map(|k| (k - swept.unwrap_or(0.0)).max(0.0));
                add("swept", id.clone(), swept, flag(c, "partial"));
                add("class", id, rest, flag(c, "partial"));
            }
        }
        let temp = report.field("temp");
        let family = |f: &Value| Some(format!("{}/{}", f.str_of("root")?, f.str_of("family")?));
        for f in items(temp, "families") {
            let kb = f.num_of("kb_without_vm_images").or(f.num_of("kb"));
            add("temp", family(f), kb, flag(f, "partial"));
        }
        for f in items(temp, "cut_families") {
            add("temp", family(f), f.num_of("kb"), true);
        }
        let more = temp.and_then(|t| t.num_of("more_families")) > Some(0.0);
        let least = items(temp, "families").last().and_then(|f| f.num_of("kb"));
        let vm = report.field("vm_images");
        let images_cut =
            vm.is_some_and(|v| flag(v, "search_cut") || v.num_of("more_images") > Some(0.0));
        add(
            "vm-images",
            Some("all tart images".into()),
            vm.and_then(|v| v.num_of("physical_kb")),
            images_cut || vm.is_some_and(|v| flag(v, "partial")),
        );
        let (home, home_floor_kb) = home_rows(report);
        rows.extend(home);
        Point {
            at_ms,
            home_floor_kb,
            never: String::new(),
            used_kb: report
                .field("accounting")
                .and_then(|a| a.num_of("volume_used_kb"))
                .map(|k| k as u64),
            rows,
            temp_floor_kb: least.filter(|_| more).unwrap_or(0.0) as u64,
            temp_cut: temp.is_some_and(|t| flag(t, "families_cut")),
            images: items(vm, "images")
                .filter_map(|i| i.str_of("path"))
                .collect(),
            images_cut,
        }
    }

    fn to_json(&self) -> Value {
        let rows = self.rows.iter().map(|r| {
            let mut v = obj(vec![
                ("kind", s(&r.kind)),
                ("name", s(&r.name)),
                ("kb", json::n(r.kb as f64)),
            ]);
            if r.partial {
                v.set("partial", b(true));
            }
            if r.denied > 0 {
                v.set("denied", json::n(r.denied as f64));
            }
            v
        });
        obj(vec![
            ("at_ms", json::n(self.at_ms as f64)),
            ("never_touch", s(&self.never)),
            (
                "used_kb",
                self.used_kb.map_or(Value::Null, |k| json::n(k as f64)),
            ),
            ("temp_floor_kb", json::n(self.temp_floor_kb as f64)),
            ("temp_cut", b(self.temp_cut)),
            (
                "home_floor_kb",
                self.home_floor_kb
                    .map_or(Value::Null, |k| json::n(k as f64)),
            ),
            ("images", arr(self.images.iter().map(|i| s(i)).collect())),
            ("images_cut", b(self.images_cut)),
            ("rows", arr(rows.collect())),
        ])
    }

    fn from_json(v: &Value) -> Option<Point> {
        let row = |r: &Value| {
            Some(Row {
                kind: r.str_of("kind")?,
                name: r.str_of("name")?,
                kb: r.num_of("kb")? as u64,
                partial: flag(r, "partial"),
                denied: r.num_of("denied").unwrap_or(0.0) as u64,
            })
        };
        Some(Point {
            at_ms: v.num_of("at_ms")? as i64,
            never: v.str_of("never_touch")?,
            used_kb: v.num_of("used_kb").map(|k| k as u64),
            temp_floor_kb: v.num_of("temp_floor_kb")? as u64,
            temp_cut: flag(v, "temp_cut"),
            home_floor_kb: v.num_of("home_floor_kb").map(|k| k as u64),
            images: items(Some(v), "images")
                .filter_map(|i| i.as_str().map(String::from))
                .collect(),
            images_cut: flag(v, "images_cut"),
            rows: items(Some(v), "rows").filter_map(row).collect(),
        })
    }
}

/// One row that grew. `before` is None when the older list may have left it out: then it grew by `kb` at least.
#[derive(Clone, Debug, PartialEq)]
pub struct Grown {
    pub kind: String,
    pub name: String,
    pub kb: u64,
    pub before: Option<u64>,
    pub now: u64,
    /// The older scan was whole and did not have it.
    pub new: bool,
    /// One of the two sizes was not whole, so the growth can be the scan and not the disk.
    pub uncertain: bool,
}

/// What grew from `old` to `new` by `min` KiB or more, the largest first; and the rows of `min` or more that the older
/// scan missed or did not size, so nobody can say if they grew.
pub fn diff(old: &Point, new: &Point, min: u64) -> (Vec<Grown>, Vec<Row>) {
    let (mut out, mut unknown) = (Vec::new(), Vec::new());
    for r in new.rows.iter().filter(|r| r.kb >= min.max(1)) {
        let same = |o: &&Row| o.kind == r.kind && o.name == r.name;
        let was = old.rows.iter().find(same);
        // The older scan could not look: it had no home folders, or the folder above was refused.
        let above = |o: &Row| o.kind == "home" && r.name.starts_with(&format!("{}/", o.name));
        let missed = was.is_none()
            && match r.kind.as_str() {
                "temp" => old.temp_cut,
                "swept" => true,
                "home" => {
                    old.home_floor_kb.is_none()
                        || old.rows.iter().any(|o| above(o) && o.partial && o.kb == 0)
                }
                _ => false,
            };
        if missed || was.is_some_and(|o| o.partial && o.kb == 0) {
            unknown.push(r.clone());
            continue;
        }
        let floor = match r.kind.as_str() {
            "temp" => old.temp_floor_kb,
            "home" => old.home_floor_kb.unwrap_or(0),
            _ => 0,
        };
        let before = was.map(|o| o.kb).or((floor == 0).then_some(0));
        let kb = r.kb.saturating_sub(before.unwrap_or(floor));
        if kb >= min.max(1) {
            out.push(Grown {
                kind: r.kind.clone(),
                name: r.name.clone(),
                kb,
                before,
                now: r.kb,
                new: was.is_none() && floor == 0,
                uncertain: r.partial || was.is_some_and(|o| o.partial || o.denied != r.denied),
            });
        }
    }
    out.sort_by_key(|g| std::cmp::Reverse(g.kb));
    unknown.sort_by_key(|r| std::cmp::Reverse(r.kb));
    (out, unknown)
}

/// The point nearest to `want` hours before `now`, between `lo` and `hi` hours old.
pub fn pick(points: &[Point], now: i64, want: i64, lo: i64, hi: i64) -> Option<&Point> {
    points
        .iter()
        .filter(|p| (lo * HOUR..=hi * HOUR).contains(&(now - p.at_ms)))
        .min_by_key(|p| (now - p.at_ms - want * HOUR).abs())
}

/// The points to keep: none from the future or older than 9 days, one an hour for the last 26 hours, then one per 6
/// hours. The older point of two that are too near stays, so a run of reports does not push the history away.
pub fn thin(mut points: Vec<Point>, now: i64) -> Vec<Point> {
    points.retain(|p| (0..=9 * 24 * HOUR).contains(&(now - p.at_ms)));
    points.sort_by_key(|p| p.at_ms);
    let mut out: Vec<Point> = Vec::new();
    for p in points {
        let gap = if now - p.at_ms > 26 * HOUR { 6 } else { 1 };
        if out.last().is_none_or(|l| p.at_ms - l.at_ms >= gap * HOUR) {
            out.push(p);
        }
    }
    let extra = out.len().saturating_sub(POINT_CAP);
    out.split_off(extra)
}

fn window(points: &[Point], new: &Point, w: (&str, i64, i64, i64)) -> Value {
    let (name, want, lo, hi) = w;
    let mut v = obj(vec![("window", s(name)), ("since", Value::Null)]);
    let Some(old) = pick(points, new.at_ms, want, lo, hi) else {
        v.set(
            "why",
            s(&format!(
                "no report from {lo} to {hi} hours ago to compare with: a boldos disk run or the daily report \
                 (disk.daily-report) leaves one, and a change of disk.never-touch starts again"
            )),
        );
        return v;
    };
    v.set("since", s(&fmt_ts(old.at_ms)));
    v.set("hours", json::n(((new.at_ms - old.at_ms) / HOUR) as f64));
    if let (Some(a), Some(z)) = (old.used_kb, new.used_kb) {
        // The volume's own change, measured; below zero when it uses less now.
        v.set("volume_used_change_kb", json::n(z as f64 - a as f64));
    }
    let (grown, unknown) = diff(old, new, GROW_MIN_KB);
    v.set("more", json::n(grown.len().saturating_sub(ROW_CAP) as f64));
    let rows = grown.iter().take(ROW_CAP).map(|g| {
        let mut r = obj(vec![
            ("kind", s(&g.kind)),
            ("name", s(&g.name)),
            ("grew_kb", json::n(g.kb as f64)),
            ("grew_about", s(&human(g.kb))),
            (
                "before_kb",
                g.before.map_or(Value::Null, |k| json::n(k as f64)),
            ),
            ("now_kb", json::n(g.now as f64)),
        ]);
        if g.new {
            r.set("new", b(true));
        }
        if g.before.is_none() {
            r.set("at_least", b(true));
        }
        if g.uncertain {
            r.set("uncertain", b(true));
        }
        r
    });
    v.set("grew", arr(rows.collect()));
    let unknown = unknown.iter().take(ROW_CAP).map(|r| {
        obj(vec![
            ("kind", s(&r.kind)),
            ("name", s(&r.name)),
            ("now_kb", json::n(r.kb as f64)),
            ("now_about", s(&human(r.kb))),
        ])
    });
    v.set("not_comparable", arr(unknown.collect()));
    if old.images_cut {
        v.set("new_vm_images", Value::Null);
        v.set(
            "new_vm_images_why",
            s("the older scan can have missed an image"),
        );
    } else {
        // Names only: what a new image added is in the `vm-images` row and in its own figures.
        let fresh = new.images.iter().filter(|i| !old.images.contains(i));
        v.set("new_vm_images", arr(fresh.map(|i| s(i)).collect()));
    }
    v
}

/// When the newest report of this never-touch list was, or None.
pub fn last_ms(ctx: &Ctx, never: &str) -> Option<i64> {
    let v = crate::store::read_json(&ctx.dir("disk").join("history.json"))?;
    let now = now_ms();
    let points = items(Some(&v), "points").filter_map(Point::from_json);
    points
        .filter(|p| p.never == never && p.at_ms <= now)
        .map(|p| p.at_ms)
        .max()
}

/// One report at a time reads, adds to and writes the history.
static HISTORY: Mutex<()> = Mutex::new(());

/// Compare `report` with the history, then add its own point. A history that cannot be written is a log line: the
/// report still answers. `never`: the never-touch list in force; the points of another list go, because their totals do
/// not compare and their names may be on the list now.
pub fn update(ctx: &Ctx, report: &Value, never: &str) -> Value {
    let _one = crate::lock(&HISTORY);
    // Read inside the lock: a point from the future would be dropped.
    let now_ms = now_ms();
    let path = ctx.dir("disk").join("history.json");
    let mut points: Vec<Point> = crate::store::read_json(&path)
        .and_then(|v| v.field("points").and_then(Value::as_arr).cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(Point::from_json)
        .filter(|p| p.never == never)
        .collect();
    let new = Point {
        never: never.to_string(),
        ..Point::of(report, now_ms)
    };
    let windows = WINDOWS.map(|w| window(&points, &new, w)).into();
    points.push(new);
    let doc = obj(vec![
        ("v", json::n(1.0)),
        (
            "points",
            arr(thin(points, now_ms).iter().map(Point::to_json).collect()),
        ),
    ]);
    if let Err(e) = std::fs::create_dir_all(ctx.dir("disk"))
        .and_then(|()| crate::store::write_json(&path, &doc, 0o600))
    {
        bold_proto::logeln!("bold-helperd: {} not written: {e}", path.display());
    }
    obj(vec![
        ("windows", arr(windows)),
        (
            "note",
            s("class and temp rows leave the VM images out; the vm-images row is the blocks of all tart images, each counted \
               once; a home row is the part of the folder in no place and no image. A home folder and a folder in it are \
               both rows, so do not add them up. A clone \
               counts in full in a home row, so a copy that took no space can show as growth"),
        ),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn point(hours_ago: i64, rows: &[(&str, u64)]) -> Point {
        Point {
            at_ms: 1_000 * HOUR - hours_ago * HOUR,
            used_kb: Some(1000),
            rows: rows
                .iter()
                .map(|(n, kb)| Row {
                    kind: "temp".into(),
                    name: n.to_string(),
                    kb: *kb,
                    partial: false,
                    denied: 0,
                })
                .collect(),
            ..Point::default()
        }
    }
    const NOW: i64 = 1_000 * HOUR;

    #[test]
    fn the_diff_gives_the_largest_growth_first_and_never_guesses_a_missing_row() {
        let diff = |a: &Point, b: &Point, min| super::diff(a, b, min).0;
        let old = point(24, &[("a", 100), ("b", 500), ("same", 7)]);
        let mut new = point(0, &[("a", 150), ("b", 300), ("new", 900), ("same", 7)]);
        let names = |g: &[Grown]| {
            g.iter()
                .map(|g| (g.name.clone(), g.kb, g.before))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            names(&diff(&old, &new, 1)),
            [("new".into(), 900, Some(0)), ("a".into(), 50, Some(100))]
        );
        assert_eq!(diff(&old, &new, 51).len(), 1, "the floor");
        // The older point left out rows up to 80: "new" may have been there, so it grew by 820 at least.
        let capped = Point {
            temp_floor_kb: 80,
            ..old.clone()
        };
        assert_eq!(diff(&capped, &new, 1)[0].kb, 820);
        assert_eq!(diff(&capped, &new, 1)[0].before, None);
        assert!(!diff(&capped, &new, 1)[0].new && diff(&old, &new, 1)[0].new);
        // A size that was cut short is marked; the same name in another kind is another row.
        new.rows[0].partial = true;
        assert!(diff(&old, &new, 1)[1].uncertain);
        new.rows[0].kind = "class".into();
        assert_eq!(diff(&old, &new, 1)[1].before, Some(0));
    }

    #[test]
    fn a_window_takes_the_nearest_point_in_its_range() {
        let pts = [
            point(200, &[]),
            point(47, &[]),
            point(20, &[]),
            point(3, &[]),
        ];
        let age = |p: Option<&Point>| p.map(|p| (NOW - p.at_ms) / HOUR);
        assert_eq!(age(pick(&pts, NOW, 24, 18, 48)), Some(20));
        assert_eq!(age(pick(&pts, NOW, 168, 120, 216)), Some(200));
        // Negative control: a point from 3 hours ago is not "about 24 hours ago".
        assert_eq!(age(pick(&pts[3..], NOW, 24, 18, 48)), None);
    }

    /// A report every 10 minutes for 20 days: the file stays small and both windows still have a point.
    #[test]
    fn the_history_is_bounded_and_keeps_a_point_for_both_windows() {
        let mut pts: Vec<Point> = Vec::new();
        let step = HOUR / 6;
        for i in 0..20 * 24 * 6 {
            let now = NOW + i * step;
            pts.push(Point {
                at_ms: now,
                ..point(0, &[])
            });
            pts = thin(pts, now);
        }
        let now = pts.last().unwrap().at_ms;
        assert!(pts.len() <= POINT_CAP, "{}", pts.len());
        for (_, want, lo, hi) in WINDOWS {
            let p = pick(&pts, now, want, lo, hi).unwrap();
            assert!((now - p.at_ms - want * HOUR).abs() <= 6 * HOUR);
        }
        // A clock that went back: a point from the future goes.
        assert!(thin(vec![point(-5, &[])], NOW).is_empty());
    }

    fn day(old: &str, new: &str) -> Value {
        let at = |t: &str, h: i64| Point::of(&json::parse(t).unwrap(), NOW - h * HOUR);
        window(&[at(old, 24)], &at(new, 0), WINDOWS[0])
    }

    fn rows(w: &Value, k: &str) -> Vec<Value> {
        w.field(k).and_then(Value::as_arr).cloned().unwrap()
    }

    /// Yesterday's search for tart homes stopped early: the home it missed is not new today, and the blocks are uncertain.
    #[test]
    fn an_image_that_a_cut_search_missed_is_not_new() {
        let full = r#"{"vm_images":{"partial":false,"search_cut":false,"more_images":0,"physical_kb":90000000,
            "homes":[{"path":"/h","frees_kb":90000000}],"images":[{"path":"/h/vms/a","alone_kb":90000000}]}}"#;
        let missed = |cut: bool| {
            format!(
                r#"{{"vm_images":{{"partial":false,"search_cut":{cut},"more_images":0,"physical_kb":0,"homes":[],
                   "images":[]}}}}"#
            )
        };
        let w = day(&missed(true), full);
        for g in rows(&w, "grew") {
            assert!(!flag(&g, "new") && flag(&g, "uncertain"), "{g:?}");
        }
        assert_eq!(rows(&w, "not_comparable").len(), 1);
        assert_eq!(w.get("new_vm_images"), Some(&Value::Null));
        // Negative control: a whole search that did not have it.
        let w = day(&missed(false), full);
        assert!(!flag(&rows(&w, "grew")[0], "uncertain"), "{w:?}");
        assert_eq!(rows(&w, "new_vm_images"), [s("/h/vms/a")]);
    }

    /// Yesterday's scan ran out of time before it sized a family: today's size is not a growth.
    #[test]
    fn a_family_that_a_cut_scan_did_not_size_is_not_new() {
        let fam = |kb: u64, partial: bool| {
            format!(
                r#"{{"temp":{{"more_families":0,"families":[{{"family":"x*","root":"T","kb":{kb},"partial":{partial}}}]}}}}"#
            )
        };
        let none = r#"{"temp":{"more_families":0,"families_cut":true,"families":[]}}"#;
        for old in [fam(0, true), none.to_string()] {
            let w = day(&old, &fam(90_000_000, false));
            assert!(rows(&w, "grew").is_empty(), "{w:?}");
            assert_eq!(rows(&w, "not_comparable").len(), 1);
        }
        // Negative control: a whole scan had it at zero: it grew, and it is not new.
        let w = day(&fam(0, false), &fam(90_000_000, false));
        assert!(rows(&w, "grew").len() == 1 && !flag(&rows(&w, "grew")[0], "new"));
    }

    /// A home folder is compared by the part in no place. An older report with no home folders, or one that was refused the
    /// folder, compares with nothing; another number of refused folders inside is uncertain.
    #[test]
    fn a_home_folder_that_was_not_seen_is_not_new() {
        let home =
            |rows: &str| format!(r#"{{"home_folders":{{"more_folders":0,"folders":[{rows}]}}}}"#);
        let lib = |kb: u64, more: &str| {
            home(&format!(
                r#"{{"folder":"~/Library","kb":{kb},"rest_kb":{kb}{more}}}"#
            ))
        };
        let refused = home(r#"{"folder":"~/Library","kb":null,"rest_kb":null,"denied":true}"#);
        let now = lib(
            90_000_000,
            r#","folders":[{"folder":"~/Library/App","kb":80000000,"rest_kb":80000000}],"more_folders":0"#,
        );
        for old in ["{}", &refused] {
            let w = day(old, &now);
            assert!(rows(&w, "grew").is_empty(), "{w:?}");
            assert_eq!(rows(&w, "not_comparable").len(), 2);
        }
        let w = day(&lib(1_000_000, r#","denied_inside":2"#), &now);
        let grew = rows(&w, "grew");
        assert!(flag(&grew[0], "uncertain"), "{w:?}");
        // Negative control: the older report was whole.
        let grew = rows(&day(&lib(1_000_000, ""), &now), "grew");
        assert!(grew.len() == 2 && !flag(&grew[0], "uncertain"));
        assert!(flag(&grew[1], "new"));
    }

    #[test]
    fn a_point_survives_its_json_and_takes_its_rows_from_a_report() {
        let r = json::parse(
            r#"{"classes":[{"class":"caches","kb":50,"partial":true},{"class":"vm-disk","kb":70,"kb_without_vm_images":6},{"class":"temp","kb":9},{"class":"models","kb":0}],
                "temp":{"more_families":3,"families":[{"family":"x*","root":"T","kb":9},{"family":"y*","root":"T","kb":4}],
                        "cut_families":[{"family":"z*","root":"tmp","kb":1}],"families_cut":true},
                "accounting":{"volume_used_kb":77},
                "vm_images":{"partial":false,"physical_kb":30,"homes":[{"path":"/h","frees_kb":30}],
                             "images":[{"path":"/h/vms/a","alone_kb":20}]}}"#,
        )
        .unwrap();
        let p = Point::of(&r, 5);
        let names: Vec<&str> = p.rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "caches",
                "vm-disk",
                "models",
                "T/x*",
                "T/y*",
                "tmp/z*",
                "all tart images"
            ]
        );
        let kbs: Vec<u64> = p.rows.iter().map(|r| r.kb).collect();
        assert_eq!(kbs, [50, 6, 0, 9, 4, 1, 30]);
        assert!(p.rows[0].partial && !p.rows[1].partial && p.rows[5].partial);
        assert!(p.temp_cut && !p.images_cut && p.images == ["/h/vms/a"]);
        assert_eq!((p.temp_floor_kb, p.used_kb), (4, Some(77)));
        assert_eq!(Point::from_json(&p.to_json()), Some(p));
    }
}
