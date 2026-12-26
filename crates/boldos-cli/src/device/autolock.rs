//! The Auto-Lock setting of a personal phone, driven in the Settings app through WDA: Display & Brightness, Auto-Lock, a
//! value. There is no other door: iOS has no API, no profile key and no Shortcuts action for it, and nothing that the
//! Mac sends counts as a touch of the owner (`docs/plans/2026-12-21-personal-phone.md`, section 1).
//!
//! `set` is the one entry point. It is written against English labels and it fails closed: when it does not see exactly
//! one checked value, it changes nothing. Every step is a log line.

use super::board::say;
use super::tools::http;
use bold_proto::json::{n, obj, s, Value};
use std::time::{Duration, Instant};

pub const SETTINGS: &str = "com.apple.Preferences";
pub const NEVER: &str = "Never";
/// The values that iOS offers (iPhone, then iPad).
const VALUES: [&str; 9] = [
    "30 seconds",
    "1 minute",
    "2 minutes",
    "3 minutes",
    "4 minutes",
    "5 minutes",
    "10 minutes",
    "15 minutes",
    NEVER,
];
/// How many drags to look for a row.
const DRAGS: u32 = 8;

/// A phone's WDA session, with one time limit for everything done through it.
pub struct Ui<'a> {
    /// For the log lines.
    pub name: &'a str,
    pub port: u16,
    pub session: &'a str,
    pub end: Instant,
    /// The wait after a tap or a drag, so the screen settles.
    pub pause: Duration,
    /// Asked before every request: true gives up (the owner wants the phone back).
    pub stop: &'a dyn Fn() -> bool,
}

impl Ui<'_> {
    fn call(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value, String> {
        if (self.stop)() {
            return Err("stopped by the owner".to_string());
        }
        let left = self.end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err("out of time".to_string());
        }
        let path = format!("/session/{}{path}", self.session);
        let (code, v) = http(
            self.port,
            method,
            &path,
            body,
            left.min(Duration::from_secs(15)),
        )?;
        let v = v.get("value").cloned().unwrap_or(Value::Null);
        match v.str_of("error") {
            Some(e) => Err(format!("WDA: {e}")),
            None if code != 200 => Err(format!("WDA answered {code}")),
            None => Ok(v),
        }
    }

    /// `launch`, `activate` or `terminate` an app.
    pub fn app(&self, what: &str, bundle: &str) -> Result<(), String> {
        let body = obj(vec![("bundleId", s(bundle))]);
        self.call("POST", &format!("/wda/apps/{what}"), Some(&body))
            .map(|_| ())
    }

    /// The elements whose label or name is one of `labels`.
    fn find(&self, labels: &[&str]) -> Result<Vec<String>, String> {
        let words: Vec<String> = labels
            .iter()
            .map(|l| format!("label == '{l}' OR name == '{l}'"))
            .collect();
        self.find_where(&words.join(" OR "))
    }

    fn find_where(&self, predicate: &str) -> Result<Vec<String>, String> {
        let body = obj(vec![
            ("using", s("predicate string")),
            ("value", s(predicate)),
        ]);
        let v = self.call("POST", "/elements", Some(&body))?;
        Ok(v.as_arr()
            .into_iter()
            .flatten()
            .filter_map(|e| {
                e.str_of("ELEMENT")
                    .or_else(|| e.str_of("element-6066-11e4-a52e-4f735466cecf"))
            })
            .collect())
    }

    fn attr(&self, id: &str, name: &str) -> Result<Value, String> {
        self.call("GET", &format!("/element/{id}/attribute/{name}"), None)
    }

    fn click(&self, id: &str) -> Result<(), String> {
        self.call("POST", &format!("/element/{id}/click"), Some(&obj(vec![])))?;
        std::thread::sleep(self.pause);
        Ok(())
    }

    /// Tap the row `label`: scroll down until it is there and clear of the bottom edge (a search field floats there).
    fn open(&self, label: &str) -> Result<(), String> {
        let size = self.call("GET", "/window/size", None)?;
        let (Some(w), Some(h)) = (size.num_of("width"), size.num_of("height")) else {
            return Err("WDA gave no window size".to_string());
        };
        let mut last_y = None;
        for drags in 0..=DRAGS {
            if let Some(id) = self.find(&[label])?.first() {
                let y = self
                    .call("GET", &format!("/element/{id}/rect"), None)
                    .ok()
                    .and_then(|r| Some(r.num_of("y")? + r.num_of("height")? / 2.0));
                // At the end of the list it does not move any more: tap it where it is.
                if y.is_none_or(|y| y < h * 0.8) || y == last_y || drags == DRAGS {
                    self.log(&format!("tap {label} (after {drags} drags)"));
                    return self.click(id);
                }
                last_y = y;
            }
            let body = obj(vec![
                ("fromX", n(w / 2.0)),
                ("fromY", n(h * 0.65)),
                ("toX", n(w / 2.0)),
                ("toY", n(h * 0.35)),
                ("duration", n(0.1)),
            ]);
            self.call("POST", "/wda/dragfromtoforduration", Some(&body))?;
            std::thread::sleep(self.pause);
        }
        Err(format!("no row '{label}' in Settings"))
    }

    /// The Auto-Lock page: each value with an element to tap, and whether it is checked. Which attribute shows the
    /// checkmark differs, so both are read. One value alone is the row on the page before, not this page.
    fn rows(&self) -> Result<Vec<(String, String, bool)>, String> {
        for _ in 0..5 {
            let mut rows: Vec<(String, String, bool)> = Vec::new();
            for id in self.find(&VALUES)? {
                let known = |a: &str| {
                    let v = self.attr(&id, a).ok()?;
                    VALUES.into_iter().find(|x| Some(*x) == v.as_str())
                };
                let Some(label) = known("label").or_else(|| known("name")) else {
                    continue;
                };
                let on = ["value", "selected"]
                    .iter()
                    .any(|a| self.attr(&id, a).is_ok_and(|v| yes(&v)));
                match rows.iter_mut().find(|r| r.0 == label) {
                    Some(r) => r.2 |= on,
                    None => rows.push((label.to_string(), id, on)),
                }
            }
            if rows.len() > 1 {
                return Ok(rows);
            }
            std::thread::sleep(self.pause);
        }
        Err(
            "the list of Auto-Lock values did not open (Low Power Mode fixes it at 30 seconds)"
                .into(),
        )
    }

    /// Leave the list of values by its Back button, and read the value on the page before. iOS saves the choice only
    /// when the list is left: a Settings app that is closed on the list keeps the old value, whatever the checkmark
    /// showed (seen on iOS 27).
    fn saved(&self, want: &str) -> Result<(), String> {
        let back = self.find_where(
            "type == 'XCUIElementTypeButton' AND (name == 'BackButton' OR label == 'Display & Brightness' OR label == 'Back')",
        )?;
        self.click(back.first().ok_or("no Back button on the Auto-Lock page")?)?;
        // The row reads `Auto-Lock, Never` as one label, or has the value as a text of its own.
        let row = |v: &str| format!("Auto-Lock, {v}");
        let mut last = String::new();
        for _ in 0..4 {
            let mut seen = Vec::new();
            for v in VALUES {
                if !self.find(&[v, &row(v)])?.is_empty() {
                    seen.push(v);
                }
            }
            if seen == [want] {
                return Ok(());
            }
            last = format!("after Back, Settings shows {seen:?} for Auto-Lock");
            std::thread::sleep(self.pause);
        }
        Err(last)
    }

    fn log(&self, m: &str) {
        say(&format!("{}: auto-lock: {m}", self.name));
    }
}

/// `1`, `true`, `"1"` or `"true"`.
fn yes(v: &Value) -> bool {
    v.as_bool() == Some(true)
        || v.as_f64() == Some(1.0)
        || v.as_str()
            .is_some_and(|t| t == "1" || t.eq_ignore_ascii_case("true"))
}

/// The one checked value.
fn checked(rows: &[(String, String, bool)]) -> Result<&str, String> {
    let on: Vec<&str> = rows.iter().filter(|r| r.2).map(|r| r.0.as_str()).collect();
    match on.as_slice() {
        [one] => Ok(one),
        _ => Err(format!(
            "{} of the {} Auto-Lock values are checked, not one",
            on.len(),
            rows.len()
        )),
    }
}

/// Set Auto-Lock to `want`, leave the list so iOS saves it, and read it back. `before` gets the value that was checked, and it runs before
/// the change: when it fails, nothing is changed. It does not run when `want` was checked already. The Settings app
/// is closed at the end; the caller brings the next app to the front.
pub fn set(
    ui: &Ui,
    want: &str,
    before: &mut dyn FnMut(&str) -> Result<(), String>,
) -> Result<(), String> {
    let r = drive(ui, want, before);
    match &r {
        Ok(()) => ui.log(&format!("it is {want}")),
        Err(m) => ui.log(&format!("not set to {want}: {m}")),
    }
    let _ = ui.app("terminate", SETTINGS);
    r
}

fn drive(
    ui: &Ui,
    want: &str,
    before: &mut dyn FnMut(&str) -> Result<(), String>,
) -> Result<(), String> {
    ui.log(&format!("open Settings, to set {want}"));
    // A fresh start shows its first page.
    let _ = ui.app("terminate", SETTINGS);
    ui.app("launch", SETTINGS)?;
    std::thread::sleep(ui.pause);
    ui.open("Display & Brightness")?;
    ui.open("Auto-Lock")?;
    let rows = ui.rows()?;
    let was = checked(&rows)?;
    ui.log(&format!("{was} is checked, of {} values", rows.len()));
    if was == want {
        return Ok(());
    }
    let (_, id, _) = rows
        .iter()
        .find(|r| r.0 == want)
        .ok_or(format!("the phone does not offer {want}"))?;
    before(was)?;
    ui.click(id)?;
    let mut last = String::new();
    for _ in 0..4 {
        match ui.rows().and_then(|r| checked(&r).map(String::from)) {
            Ok(now) if now == want => return ui.saved(want),
            Ok(now) => last = format!("{now} is still checked after the tap"),
            Err(m) => last = m,
        }
        std::thread::sleep(ui.pause);
    }
    Err(last)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exactly_one_checked_value_or_nothing() {
        let row = |l: &str, on: bool| (l.to_string(), String::new(), on);
        assert_eq!(
            checked(&[row("1 minute", false), row(NEVER, true)]),
            Ok(NEVER)
        );
        assert!(checked(&[row("1 minute", false), row(NEVER, false)]).is_err());
        assert!(checked(&[row("1 minute", true), row(NEVER, true)]).is_err());
        // A static text's value is its own label: that is not a checkmark.
        assert!(yes(&s("1")) && yes(&Value::Bool(true)) && !yes(&s(NEVER)) && !yes(&Value::Null));
    }

    /// By hand, on a real phone with a live WDA session: `AUTOLOCK=<port>,<session>,<value>
    /// cargo test -p boldos-cli autolock_on_a_real_phone -- --ignored --nocapture`.
    #[test]
    #[ignore = "needs a real phone"]
    fn autolock_on_a_real_phone() {
        let spec = std::env::var("AUTOLOCK").unwrap();
        let w: Vec<&str> = spec.splitn(3, ',').collect();
        let ui = Ui {
            name: "phone",
            port: w[0].parse().unwrap(),
            session: w[1],
            end: Instant::now() + Duration::from_secs(60),
            pause: Duration::from_millis(700),
            stop: &|| false,
        };
        let t = Instant::now();
        let r = set(&ui, w[2], &mut |was| {
            ui.log(&format!("was {was}"));
            Ok(())
        });
        ui.log(&format!("{r:?} in {:?}", t.elapsed()));
        r.unwrap();
    }
}
