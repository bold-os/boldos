//! VM slots (`docs/parts/vm.md`): the two macOS guest slots, the reservation file, and the rules that decide who may
//! take a slot. Pure: helperd writes the files, `boldos vm` reads them and asks these functions.
//!
//! macOS runs at most two macOS guests at once on one host (Apple's licence and kernel limit). BoldOS counts them
//! with two slot files, `vm-1` and `vm-2`, in the slot directory (`room::SLOT_DIR`). A slot is a `flock` on its
//! file, as for `boldos slot`. A third slot never exists.
//!
//! Reservations: an installed app may reserve slots (`vm-reserve.json`). Reserved slots are given out from the top
//! down: the first entry gets slot 2 (and slot 1 when it reserves 2), the next entry the next slot down. So slot 1
//! stays the open slot as long as one is left. A reserved slot opens only for its app; an open slot for anyone.
//!
//! Outside guests: a guest VM that runs without a slot (a `tart run` by hand) still uses one of Apple's two. A slot
//! opens only when the free slots the caller may take outnumber the guests that hold no slot (`room_for_guest`).
//! Outside guests are counted against the open slots first, so a reservation keeps its slot while an open one is
//! left for the outside guest.

use crate::ident;
use crate::json::{self, Value};

/// Apple's limit: two running macOS guests per host.
pub const MAX_VM_SLOTS: u32 = 2;
/// The reservation file in the slot directory. helperd writes it (root, 0644); the CLI reads it.
pub const RESERVE_FILE: &str = "vm-reserve.json";
/// The executable name of a running guest: Virtualization.framework's XPC service, one process per VM.
pub const GUEST_EXE: &str = "com.apple.Virtualization.VirtualMachine";
/// The env var a held VM slot passes on to the command: `<slot>:<fd>`.
pub const HELD_ENV: &str = "BOLD_VM_SLOT";

/// The file name of VM slot `n`: `vm-1` or `vm-2`. Any other number has no file.
pub fn slot_file(n: u32) -> Option<String> {
    (1..=MAX_VM_SLOTS).contains(&n).then(|| format!("vm-{n}"))
}

/// The reservations: `(app id, slots)` in file order. Checked: ids per `ident::id_ok`, each app once, each count
/// 1 or more, the sum at most `MAX_VM_SLOTS`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Reserve {
    entries: Vec<(String, u32)>,
}

impl Reserve {
    /// Build a checked reservation list.
    pub fn new(entries: Vec<(String, u32)>) -> Result<Reserve, String> {
        let mut sum = 0u32;
        for (i, (app, n)) in entries.iter().enumerate() {
            if !ident::id_ok(app) {
                return Err(format!("vm-reserve: bad app id '{app}'"));
            }
            if entries[..i].iter().any(|(a, _)| a == app) {
                return Err(format!("vm-reserve: app '{app}' is listed twice"));
            }
            if *n == 0 {
                return Err(format!("vm-reserve: app '{app}' reserves 0 slots"));
            }
            sum = sum.saturating_add(*n);
        }
        if sum > MAX_VM_SLOTS {
            return Err(format!(
                "vm-reserve: {sum} slots reserved, at most {MAX_VM_SLOTS}"
            ));
        }
        Ok(Reserve { entries })
    }

    pub fn entries(&self) -> &[(String, u32)] {
        &self.entries
    }

    /// The app slot `n` is reserved for, or None (an open slot, or no such slot). Slots go from the top down.
    pub fn owner(&self, n: u32) -> Option<&str> {
        let mut next = MAX_VM_SLOTS;
        for (app, k) in &self.entries {
            for _ in 0..*k {
                if next == n {
                    return Some(app);
                }
                next = next.checked_sub(1)?;
            }
        }
        None
    }

    /// The file text: `{"v":1,"reserve":[{"app":"mes","slots":1}]}`.
    pub fn to_json(&self) -> String {
        json::to_string(&json::obj(vec![
            ("v", json::n(1.0)),
            (
                "reserve",
                json::arr(
                    self.entries
                        .iter()
                        .map(|(a, k)| {
                            json::obj(vec![("app", json::s(a)), ("slots", json::n(f64::from(*k)))])
                        })
                        .collect(),
                ),
            ),
        ]))
    }
}

fn only_keys(v: &Value, keys: &[&str], at: &str) -> Result<(), String> {
    let o = v
        .as_obj()
        .ok_or(format!("vm-reserve: {at} is not an object"))?;
    for (i, (k, _)) in o.iter().enumerate() {
        if !keys.contains(&k.as_str()) {
            return Err(format!("vm-reserve: unknown key '{k}' in {at}"));
        }
        if o[..i].iter().any(|(k2, _)| k2 == k) {
            return Err(format!("vm-reserve: key '{k}' twice in {at}"));
        }
    }
    Ok(())
}

fn whole(v: Option<&Value>) -> Option<u32> {
    let x = v?.as_f64()?;
    (x.fract() == 0.0 && (0.0..=f64::from(u32::MAX)).contains(&x)).then_some(x as u32)
}

/// Parse `vm-reserve.json`, strictly: `v` must be 1, no unknown key anywhere, the rules of `Reserve::new`.
pub fn parse_reserve(text: &str) -> Result<Reserve, String> {
    let v = json::parse(text).map_err(|e| format!("vm-reserve: {e}"))?;
    only_keys(&v, &["v", "reserve"], "the file")?;
    if whole(v.field("v")) != Some(1) {
        return Err("vm-reserve: v must be 1".into());
    }
    let list = v
        .field("reserve")
        .and_then(Value::as_arr)
        .ok_or("vm-reserve: reserve must be a list")?;
    let mut entries = Vec::new();
    for (i, e) in list.iter().enumerate() {
        let at = format!("reserve[{i}]");
        only_keys(e, &["app", "slots"], &at)?;
        let app = e
            .str_of("app")
            .ok_or(format!("vm-reserve: {at} has no app"))?;
        let n = whole(e.field("slots"))
            .ok_or(format!("vm-reserve: {at}.slots must be a whole number"))?;
        entries.push((app, n));
    }
    Reserve::new(entries)
}

/// The reservations from the installed apps' asks, `(app id, slots)`, sorted by id. An ask that would push the sum
/// above `MAX_VM_SLOTS`, or that is not a valid entry, is dropped and named in the second list. The install check
/// keeps the sum in bounds; this is the backstop for helperd's start.
pub fn reserve_from(mut asks: Vec<(String, u32)>) -> (Reserve, Vec<String>) {
    asks.sort();
    let mut kept: Vec<(String, u32)> = Vec::new();
    let mut dropped = Vec::new();
    for (app, n) in asks {
        if n == 0 {
            continue;
        }
        let mut next = kept.clone();
        next.push((app.clone(), n));
        match Reserve::new(next) {
            Ok(_) => kept.push((app, n)),
            Err(e) => dropped.push(format!("{app}: {e}")),
        }
    }
    (Reserve { entries: kept }, dropped)
}

/// May `app` (None: no app named) take slot `n` now? The slot must exist, be free (not in `busy`), and be open or
/// reserved for `app`.
pub fn may_take(app: Option<&str>, n: u32, reserve: &Reserve, busy: &[u32]) -> bool {
    slot_file(n).is_some()
        && !busy.contains(&n)
        && match reserve.owner(n) {
            None => true,
            Some(owner) => app == Some(owner),
        }
}

/// The free slots `app` may take, its own reserved slots first, then the open ones from slot 1 up. Taking its own
/// first keeps an open slot for the others.
pub fn free_for(app: Option<&str>, reserve: &Reserve, busy: &[u32]) -> Vec<u32> {
    let ok = |n: &u32| may_take(app, *n, reserve, busy);
    let mine = (1..=MAX_VM_SLOTS).filter(|n| reserve.owner(*n).is_some() && ok(n));
    let open = (1..=MAX_VM_SLOTS).filter(|n| reserve.owner(*n).is_none() && ok(n));
    mine.chain(open).collect()
}

/// The guests that hold no slot: the running guests less the busy slots, never below 0. A slot holder whose VM has
/// not started yet makes this a low count for a moment, never a high one.
pub fn outside_guests(running: u32, busy: u32) -> u32 {
    running.saturating_sub(busy)
}

/// Is there room for one more guest? Only when the free slots the caller may take outnumber the outside guests.
pub fn room_for_guest(free_slots: u32, outside: u32) -> bool {
    free_slots > outside
}

/// The slot `app` gets now, or None: the first of `free_for`, when there is room for one more guest.
pub fn pick(
    app: Option<&str>,
    reserve: &Reserve,
    busy: &[u32],
    running_guests: u32,
) -> Option<u32> {
    let free = free_for(app, reserve, busy);
    let outside = outside_guests(
        running_guests,
        u32::try_from(busy.len()).unwrap_or(u32::MAX),
    );
    if room_for_guest(u32::try_from(free.len()).unwrap_or(0), outside) {
        free.first().copied()
    } else {
        None
    }
}

/// The app a supervisor row runs for: the row id (`BOLD_SUP_ID`) up to its first `-`. Row ids are `<app>` or
/// `<app>-<name>`, so an app id that itself has a `-` must be named with `--app`.
pub fn app_of_row(row: &str) -> Option<String> {
    let app = row.split('-').next()?;
    ident::id_ok(app).then(|| app.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn res(e: &[(&str, u32)]) -> Reserve {
        Reserve::new(e.iter().map(|(a, n)| (a.to_string(), *n)).collect()).unwrap()
    }

    #[test]
    fn two_slot_files_and_never_a_third() {
        assert_eq!(slot_file(1).as_deref(), Some("vm-1"));
        assert_eq!(slot_file(2).as_deref(), Some("vm-2"));
        assert_eq!(slot_file(0), None);
        assert_eq!(slot_file(3), None, "a third slot never exists");
        let none = Reserve::default();
        assert!(!may_take(None, 3, &none, &[]));
        assert_eq!(free_for(None, &none, &[]), [1, 2]);
    }

    #[test]
    fn the_reserve_file_parses_strictly() {
        let r = parse_reserve(r#"{"v":1,"reserve":[{"app":"mes","slots":1}]}"#).unwrap();
        assert_eq!(r.entries(), [("mes".to_string(), 1)]);
        assert_eq!(parse_reserve(&r.to_json()).unwrap(), r, "round trip");
        assert_eq!(
            parse_reserve(r#"{"v":1,"reserve":[]}"#).unwrap(),
            Reserve::default()
        );
        for bad in [
            r#"{"v":1,"reserve":[],"x":1}"#,
            r#"{"v":1,"reserve":[{"app":"mes","slots":1,"why":"x"}]}"#,
            r#"{"v":2,"reserve":[]}"#,
            r#"{"reserve":[]}"#,
            r#"{"v":1}"#,
            r#"{"v":1,"reserve":[{"app":"Mes","slots":1}]}"#,
            r#"{"v":1,"reserve":[{"app":"../x","slots":1}]}"#,
            r#"{"v":1,"reserve":[{"app":"mes","slots":3}]}"#,
            r#"{"v":1,"reserve":[{"app":"mes","slots":1.5}]}"#,
            r#"{"v":1,"reserve":[{"app":"mes","slots":-1}]}"#,
            r#"{"v":1,"reserve":[{"app":"mes","slots":0}]}"#,
            r#"{"v":1,"reserve":[{"app":"mes","slots":2},{"app":"slab","slots":1}]}"#,
            r#"{"v":1,"reserve":[{"app":"mes","slots":1},{"app":"mes","slots":1}]}"#,
            r#"{"v":1,"v":1,"reserve":[]}"#,
            "[]",
            "",
        ] {
            assert!(parse_reserve(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn reserved_slots_go_from_the_top_down() {
        let r = res(&[("mes", 1)]);
        assert_eq!(
            (r.owner(1), r.owner(2), r.owner(3)),
            (None, Some("mes"), None)
        );
        let r = res(&[("mes", 1), ("slab", 1)]);
        assert_eq!((r.owner(1), r.owner(2)), (Some("slab"), Some("mes")));
        let r = res(&[("mes", 2)]);
        assert_eq!((r.owner(1), r.owner(2)), (Some("mes"), Some("mes")));
    }

    #[test]
    fn a_reserved_slot_opens_only_for_its_app() {
        let r = res(&[("mes", 1)]);
        assert!(may_take(Some("mes"), 2, &r, &[]));
        assert!(!may_take(Some("slab"), 2, &r, &[]), "reserved for mes");
        assert!(!may_take(None, 2, &r, &[]), "no app: open slots only");
        assert!(may_take(Some("slab"), 1, &r, &[]));
        assert!(!may_take(Some("slab"), 1, &r, &[1]), "busy");
        // mes takes its own slot first, so the open one stays for the others.
        assert_eq!(free_for(Some("mes"), &r, &[]), [2, 1]);
        assert_eq!(pick(Some("mes"), &r, &[], 0), Some(2));
        assert_eq!(
            pick(Some("slab"), &r, &[1], 1),
            None,
            "only mes's slot is free"
        );
        assert_eq!(pick(Some("mes"), &r, &[1], 1), Some(2));
    }

    #[test]
    fn outside_guests_block() {
        let none = Reserve::default();
        // Two guests run without a slot: nothing opens, though both slot files are free.
        assert_eq!(pick(None, &none, &[], 2), None);
        assert_eq!(pick(None, &none, &[], 1), Some(1));
        // One slot held (its guest runs) and one outside guest: full.
        assert_eq!(pick(None, &none, &[1], 2), None);
        assert_eq!(
            pick(None, &none, &[1], 1),
            Some(2),
            "the one guest is the holder's"
        );
        // An outside guest takes the open slot first: mes keeps its reservation, slab gets nothing.
        let r = res(&[("mes", 1)]);
        assert_eq!(pick(Some("slab"), &r, &[], 1), None);
        assert_eq!(pick(Some("mes"), &r, &[], 1), Some(2));
        assert!(room_for_guest(1, 0) && !room_for_guest(1, 1) && !room_for_guest(0, 0));
        assert_eq!(
            outside_guests(1, 2),
            0,
            "a holder whose VM has not started yet"
        );
    }

    #[test]
    fn reserve_from_receipts_keeps_the_sum_in_bounds() {
        let (r, dropped) = reserve_from(vec![
            ("slab".into(), 1),
            ("mes".into(), 1),
            ("idle".into(), 0),
        ]);
        assert_eq!(r, res(&[("mes", 1), ("slab", 1)]));
        assert!(dropped.is_empty());
        let (r, dropped) = reserve_from(vec![
            ("mes".into(), 2),
            ("slab".into(), 1),
            ("Bad".into(), 1),
        ]);
        assert_eq!(r, res(&[("mes", 2)]));
        assert_eq!(dropped.len(), 2, "{dropped:?}");
    }

    #[test]
    fn a_row_names_its_app_before_the_first_dash() {
        assert_eq!(app_of_row("mes-cell").as_deref(), Some("mes"));
        assert_eq!(app_of_row("mes").as_deref(), Some("mes"));
        assert_eq!(app_of_row("-x"), None);
        assert_eq!(app_of_row("Mes-cell"), None);
    }
}
