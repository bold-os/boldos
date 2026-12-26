use super::text::plain_name;
use super::*;

const ROW: u64 = 300_000;
const HOUR: u64 = 3_600_000;

fn app(name: &str, w: f64) -> AppRow {
    let mj = (w * ROW as f64).round() as u64;
    AppRow {
        name: name.into(),
        energy: Energy {
            cpu_mj: mj,
            ..Energy::default()
        },
        procs: vec![(format!("{name} Helper"), mj)],
    }
}

/// A detector and a clock that moves one row at a time.
struct Rig {
    d: Detector,
    t: u64,
}

impl Rig {
    fn new(usual: &[(&str, f64)]) -> Rig {
        let mut d = Detector::new(ROW);
        d.set_usuals(
            usual.iter().map(|(n, w)| (n.to_string(), *w)).collect(),
            false,
        );
        Rig { d, t: 1000 * HOUR }
    }

    fn row(&mut self, apps: &[(&str, f64)]) -> Vec<Change> {
        self.t += ROW;
        self.d.on_row(&EnergyRow {
            ts_ms: self.t,
            dt_ms: ROW,
            apps: apps.iter().map(|(n, w)| app(n, *w)).collect(),
        })
    }

    /// `n` rows of Spotify at `w` watts; every change they made.
    fn spotify(&mut self, n: usize, w: f64) -> Vec<Change> {
        (0..n).flat_map(|_| self.row(&[("Spotify", w)])).collect()
    }
}

fn opened(c: &[Change]) -> &Episode {
    match c {
        [Change::Opened(e)] => e,
        other => panic!("expected one open: {other:?}"),
    }
}

#[test]
fn a_stuck_core_opens_after_ten_rows_and_the_sentence_says_it() {
    // The floor holds under a small usual.
    assert_eq!(line_of(Some(0.1), false), 0.5);
    assert_eq!((line_of(None, false), line_of(None, true)), (3.0, 0.5));
    let mut r = Rig::new(&[("Spotify", 0.3)]);
    assert_eq!(r.spotify(9, 1.1), []);
    let out = r.spotify(1, 1.1);
    let e = opened(&out);
    assert_eq!((e.line_w, e.usual_w, e.sum.ms), (0.6, Some(0.3), 10 * ROW));
    assert_eq!(e.start_ms, r.t - 10 * ROW);
    assert_eq!(e.sum.top_procs()[0].0, "Spotify Helper");
    // Plain facts: no advice to quit anything.
    assert_eq!(
        sentence(e, "has used"),
        "Spotify has used 1.1 W for 50 min, 3.7 times its usual 0.3 W."
    );
}

#[test]
fn an_app_that_is_always_heavy_does_not_open_and_the_kernel_never_does() {
    // Usual 2 W: the line is 4 W.
    let mut r = Rig::new(&[("Spotify", 2.0)]);
    assert_eq!(r.spotify(24, 3.5), []);
    // No usual: the line is 3 W.
    let mut r = Rig::new(&[]);
    assert_eq!(r.spotify(24, 2.9), []);
    let out = r.spotify(10, 3.0);
    let e = opened(&out);
    assert_eq!(e.usual_w, None);
    assert!(sentence(e, "used").contains("it has no usual yet, so the line is 3.0 W"));
    // The kernel's coalition is never a hog.
    let mut r = Rig::new(&[]);
    for _ in 0..24 {
        assert_eq!(r.row(&[(KERNEL_COALITION_NAME, 20.0)]), []);
    }
    // WindowServer may be one, and its words say what that can mean.
    let out: Vec<Change> = (0..10)
        .flat_map(|_| r.row(&[(WINDOW_SERVER, 5.0)]))
        .collect();
    assert!(sentence(opened(&out), "has used")
        .ends_with("Something on the screen keeps redrawing, and macOS does not say which app."));
}

#[test]
fn a_dip_does_not_reset_it_and_three_rows_under_close_it() {
    let mut r = Rig::new(&[("Spotify", 0.3)]);
    assert_eq!(r.spotify(5, 1.5), []);
    assert_eq!(r.spotify(2, 0.1), []);
    assert_eq!(r.spotify(4, 1.5), []);
    let out = r.spotify(1, 1.5);
    assert_eq!(opened(&out).sum.ms, 12 * ROW, "the dips are in the episode");
    // Two rows under, one over, two under: still the same open hog.
    for (n, w) in [(2, 0.1), (1, 1.5), (2, 0.1)] {
        assert_eq!(r.spotify(n, w), []);
    }
    let e = r.d.open().next().expect("still open");
    let (end, ms) = (e.end_ms, e.sum.ms);
    assert_eq!(
        ms,
        15 * ROW,
        "the trailing rows under the line are not held time"
    );
    let out = r.spotify(1, 0.1);
    match out.as_slice() {
        [Change::Closed(e, Reason::Under)] => {
            assert_eq!((e.end_ms, e.sum.ms), (end, ms));
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(r.d.open().count(), 0);
}

#[test]
fn a_runaway_does_not_become_the_usual() {
    let now = 1000 * HOUR;
    let feed = |episodes: Vec<(String, u64, u64, bool)>, rows: &[(usize, f64)]| {
        let total: usize = rows.iter().map(|(n, _)| n).sum();
        let mut u = Usuals::new(ROW, now, episodes);
        let mut t = now - total as u64 * ROW;
        for (n, w) in rows {
            for _ in 0..*n {
                t += ROW;
                u.add(t, ROW, vec![("Spotify".into(), (w * ROW as f64) as u64)]);
            }
        }
        u.finish().get("Spotify").copied()
    };
    let near = |u: Option<f64>, w: f64| u.is_some_and(|u| (u - w).abs() < 1e-6);
    let rows: &[(usize, f64)] = &[(100, 0.3), (50, 2.0), (12, 0.3)];
    // The 50 rows were a hog: left out. Without the episode they would set the usual.
    let start = now - 62 * ROW;
    let episode = vec![("Spotify".to_string(), start, start + 50 * ROW, true)];
    assert!(near(feed(episode, rows), 0.3));
    assert!(near(feed(Vec::new(), rows), 2.0));
    // The hour being judged is never in it, episode or not.
    assert!(near(feed(Vec::new(), &[(100, 0.3), (12, 2.0)]), 0.3));
    // Two hours of active rows before there is a usual at all (and the newest 12 are not counted).
    assert_eq!(feed(Vec::new(), &[(23 + 12, 0.3)]), None);
    assert!(near(feed(Vec::new(), &[(24 + 12, 0.3)]), 0.3));
    // Idle rows are not active rows.
    assert_eq!(feed(Vec::new(), &[(100, 0.05)]), None);
}

#[test]
fn a_restart_keeps_the_open_hog_and_does_not_record_it_twice() {
    let mut r = Rig::new(&[("Spotify", 0.3)]);
    let out = r.spotify(10, 1.3);
    let first = opened(&out).clone();
    let text = status_text(r.t, true, r.d.open());

    let mut d = Detector::new(ROW);
    for e in open_from_text(&text) {
        d.restore(e);
    }
    assert_eq!(d.open().cloned().collect::<Vec<_>>(), [first]);
    r.d = d;
    assert_eq!(r.spotify(1, 1.3), [], "no second open after the restart");
    assert_eq!(r.d.open().next().map(|e| e.sum.ms), Some(11 * ROW));
    assert_eq!(r.spotify(3, 0.0).len(), 1, "closed");
    // A second episode the same day is recorded too: every episode is.
    opened(&r.spotify(10, 3.5));
    assert_eq!(r.spotify(3, 0.0).len(), 1);
}

#[test]
fn a_sleep_or_a_short_row_is_not_time_held() {
    let mut r = Rig::new(&[("Spotify", 0.3)]);
    assert_eq!(r.spotify(9, 1.5), []);
    // A row cut short by a sleep counts neither way.
    r.t += ROW / 4;
    let cut = EnergyRow {
        ts_ms: r.t,
        dt_ms: ROW / 4,
        apps: vec![app("Spotify", 1.5)],
    };
    assert_eq!(r.d.on_row(&cut), []);
    // Three hours later the nine rows are gone: the hour starts again.
    r.t += 3 * HOUR;
    assert_eq!(r.spotify(9, 1.5), []);
    let out = r.spotify(1, 1.5);
    assert_eq!(opened(&out).sum.ms, 10 * ROW);
    // An open hog with no row for that long ends there.
    r.t += 3 * HOUR;
    let out = r.spotify(1, 1.5);
    assert!(
        matches!(out.as_slice(), [Change::Closed(_, Reason::Gap)]),
        "{out:?}"
    );
}

#[test]
fn what_a_reader_may_say_about_now() {
    let mut r = Rig::new(&[("Spotify", 0.3)]);
    r.spotify(10, 1.3);
    let text = status_text(r.t, true, r.d.open());
    let Now::Fresh { note, open } = read_now(Some(&text), r.t) else {
        panic!("{text}")
    };
    assert!(note.is_some_and(|w| w.starts_with("Spotify has used 1.3 W")));
    assert_eq!(open.len(), 1);
    // The sh module cuts `note` out of the line: it must come first and hold no quote.
    assert!(text.find("\"note\"") < text.find("\"open\""));
    assert_eq!(read_now(Some(&text), r.t + STALE_MS + 1), Now::Stale);
    assert_eq!(read_now(None, r.t), Now::Absent);
    let off = status_text(r.t, false, std::iter::empty());
    assert_eq!(read_now(Some(&off), r.t), Now::Off);
    assert_eq!(plain_name("a\"b\\c"), "a'b'c");
}
