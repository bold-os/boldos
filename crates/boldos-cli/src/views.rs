//! Short text views for answers that were pretty JSON in text mode: `needs`, `disk` and more. `--json` never comes
//! here. Each view reads only the answer's `data`; a field it cannot read shows as `?`, never a panic. `print_text`
//! passes every line through `plain_text`, so a name from the disk cannot drive the terminal.

use crate::table::table;
use bold_proto::json::{self, Value};
use bold_proto::units::about_kb;

/// The text view of a verb's data, or None to keep the generic form.
pub fn text(verb: &str, d: &Value) -> Option<String> {
    match verb {
        "needs" => Some(needs(d)),
        "disk" => Some(disk(d)),
        "disk.proposals" => Some(proposals(d)),
        "energy" => Some(crate::energy::view(d)),
        "battery" => Some(crate::battery::view(d)),
        "device" => Some(crate::device::view(d)),
        "cover" => Some(crate::cover::view(d)),
        "cpu" => Some(crate::cpu::view(d)),
        "energy.apps" => Some(crate::energy_apps::view(d)),
        "apple.signin" | "apple.signin.allow" | "apple.signin.deny" => Some(crate::signin::view(d)),
        "ports" => Some(crate::ports::view(d)),
        "tcc" => Some(crate::tcc::view(d)),
        "tokens" => Some(crate::tokens::view(d)),
        "update" | "update.apply" | "update.rollback" => update(d),
        _ => None,
    }
}

/// `update`: the status as before, then what the offered release changes, as lines and not as one JSON string. None
/// (the generic form) when the feed says nothing about it.
fn update(d: &Value) -> Option<String> {
    let notes = d.str_of("notes")?;
    let offered = d.str_of("offered")?;
    let mut rest = d.clone();
    if let Value::Obj(kv) = &mut rest {
        kv.retain(|(k, _)| k != "notes");
    }
    let rest = json::to_pretty(&rest);
    Some(format!("{rest}\nwhat {offered} changes:\n{notes}"))
}

/// What a need's status is, in words: covered and checked, or what is missing. An `off` the owner recorded is their
/// choice and reads so, plainly (owner, 2026-12-17).
fn need_status(n: &Value, tool: Option<&Value>) -> String {
    let answer = n.str_of("answer").unwrap_or_default();
    if answer == "off" {
        return if n.str_of("source").as_deref() == Some("recorded") {
            "off (your choice)".to_string()
        } else if n.field("defends").and_then(Value::as_bool) == Some(true) {
            "not covered (it protects the Mac)".to_string()
        } else {
            "not used".to_string()
        };
    }
    let Some(t) = tool else {
        return "no tool chosen".to_string();
    };
    if answer == "yours" && t.field("detected").and_then(Value::as_bool) == Some(false) {
        return "not found on this Mac".to_string();
    }
    let red: Vec<String> = t
        .items("facts")
        .filter(|f| f.field("ok").and_then(Value::as_bool) == Some(false))
        .filter(|f| f.str_of("want").as_deref() != Some("info"))
        .filter_map(|f| f.str_of("check"))
        .collect();
    if !red.is_empty() {
        format!("check failed: {}", red.join(", "))
    } else if answer == "yours" && t.field("detected").and_then(Value::as_bool).is_none() {
        "not checked (its detector gave no answer)".to_string()
    } else {
        "ok".to_string()
    }
}

/// `needs`: one row per need (need, answer, tool, status).
fn needs(d: &Value) -> String {
    let mut rows = vec![vec![
        "NEED".to_string(),
        "ANSWER".to_string(),
        "TOOL".to_string(),
        "STATUS".to_string(),
    ]];
    for n in d.items("needs") {
        let tool_id = n.str_of("tool");
        let tool = tool_id.as_deref().and_then(|id| {
            n.items("tools")
                .find(|t| t.str_of("id").as_deref() == Some(id))
        });
        let tool_name = tool
            .and_then(|t| t.str_of("name"))
            .or(tool_id)
            .unwrap_or_else(|| "-".to_string());
        let mut answer = n.str_of("answer").unwrap_or_else(|| "?".to_string());
        if n.str_of("source").as_deref() == Some("default") {
            answer.push_str(" (default)");
        }
        rows.push(vec![
            n.str_of("id").unwrap_or_else(|| "?".to_string()),
            answer,
            tool_name,
            need_status(n, tool),
        ]);
    }
    let mut t = table(&rows);
    t.push_str(
        "\"default\": nobody chose this answer yet; BoldOS guessed it from what is on the Mac.",
    );
    t
}

/// `disk proposals`: the verdict of each candidate, the ones that go first, then the free space and what is proposed.
fn proposals(d: &Value) -> String {
    let q = |k: &str| d.str_of(k).unwrap_or_else(|| "?".to_string());
    let n = |k: &str| d.num_of(k).unwrap_or(0.0);
    let mut t = format!(
        "free space is {} (about {}); autoclean.mode is {}; rubric {}\n",
        q("band"),
        about_kb(n("free_kb")),
        q("mode"),
        q("rubric")
    );
    let mut rows = vec![vec![
        "VERDICT".to_string(),
        "SIZE".to_string(),
        "SCORE".to_string(),
        "WHY".to_string(),
        "PLACE".to_string(),
    ]];
    for c in d.items("candidates") {
        let mut verdict = c.str_of("verdict").unwrap_or_else(|| "?".to_string());
        if let Some(r) = c.str_of("rule") {
            verdict = format!("{verdict} {r}");
        }
        rows.push(vec![
            verdict,
            c.str_of("about").unwrap_or_else(|| "unsized".to_string()),
            c.num_of("score")
                .map_or("?".to_string(), |x| format!("{x}")),
            c.str_of("why").unwrap_or_default(),
            c.str_of("place").unwrap_or_default(),
        ]);
    }
    t.push_str(&table(&rows));
    t.push_str(&format!(
        "{} go without asking (about {}), {} are proposed (about {}), {} are left alone. Nothing was deleted.\n",
        n("auto"),
        about_kb(n("auto_kb")),
        n("propose"),
        about_kb(n("propose_kb")),
        n("never")
    ));
    t.push_str("Take one: boldos disk clean <class> --place <place>");
    t.push_str(&facts(d));
    t
}

/// What the candidates of `disk proposals` do not show, from the last report. Nothing from an older helperd.
fn facts(d: &Value) -> String {
    let Some(f) = d.get("disk_facts") else {
        return String::new();
    };
    if let Some(why) = f.str_of("why") {
        return format!("\nNo facts from the last report: {why}");
    }
    let Some(at) = f.str_of("at") else {
        return "\nNo disk report yet: boldos disk shows temp folders, VM images, what grew and what is not accounted for"
            .to_string();
    };
    let part = |k: &str, name: &str| {
        f.field(k)
            .and_then(|v| v.str_of(name))
            .unwrap_or_else(|| "?".to_string())
    };
    let mut t = format!(
        "\nNot candidates (report of {at}): temp folders about {}, VM images about {}, not accounted for about {}",
        part("temp", "about"),
        part("vm_images", "physical_about"),
        part("accounting", "unaccounted_about"),
    );
    let grown = f
        .field("growth")
        .into_iter()
        .flat_map(|g| g.items("windows"))
        .find_map(|w| Some((w.num_of("hours")?, w.items("grew").next()?)));
    if let Some((h, g)) = grown {
        t.push_str(&format!(
            "\nGrew most in {h} h: {} {} by {}",
            field(g, "kind"),
            field(g, "name"),
            field(g, "grew_about")
        ));
    }
    t.push_str("\nJudge VM clones as a group: boldos disk");
    t
}

/// The most rows of one section of `disk` in text; `--json` has more.
const SECTION_ROWS: usize = 12;
/// The folders shown inside one home folder.
const HOME_CHILDREN: usize = 5;

/// A header row of a section.
fn head(cells: &[&str]) -> Vec<String> {
    cells.iter().map(|c| c.to_string()).collect()
}

/// A text field of an answer, `?` when it is not there.
fn field(v: &Value, k: &str) -> String {
    v.str_of(k).unwrap_or_else(|| "?".to_string())
}

/// `+` after a size the scan did not finish.
fn plus(v: &Value) -> &'static str {
    if v.field("partial").and_then(Value::as_bool) == Some(true) {
        "+"
    } else {
        ""
    }
}

fn day(v: &Value, k: &str) -> String {
    let t = field(v, k);
    t.get(..10).unwrap_or(&t).to_string()
}

/// How many rows of `list` the text left out, as a line, or nothing.
fn left_out(shown: usize, listed: usize, more: f64, what: &str) -> String {
    let n = listed.saturating_sub(shown) as f64 + more;
    if n > 0.0 {
        format!("({n} more {what}: boldos disk --json)\n")
    } else {
        String::new()
    }
}

/// What the volume uses and how much of it this report does not explain.
fn accounting(d: &Value) -> String {
    let Some(a) = d.field("accounting") else {
        return String::new();
    };
    if a.num_of("unaccounted_kb").is_none() {
        return format!(
            "not known how much this report leaves out: {}\n",
            field(a, "why")
        );
    }
    format!(
        "\nthe volume uses {}; this report located about {}; about {} is not accounted for (an estimate).\nIt can be: {}\n",
        field(a, "volume_used_about"),
        field(a, "located_about"),
        field(a, "unaccounted_about"),
        field(a, "can_contain")
    )
}

/// What grew since about a day and about a week ago, the largest first.
fn growth(d: &Value) -> String {
    let Some(v) = d.field("growth") else {
        return String::new();
    };
    let mut t = String::new();
    for w in v.items("windows") {
        let name = field(w, "window");
        let Some(hours) = w.num_of("hours") else {
            t.push_str(&format!("\ngrowth, {name}: {}\n", field(w, "why")));
            continue;
        };
        let used = w
            .num_of("volume_used_change_kb")
            .map_or(String::new(), |k| {
                let sign = if k < 0.0 { "less" } else { "more" };
                format!(" (the volume uses {} {sign})", about_kb(k.abs()))
            });
        t.push_str(&format!("\ngrew in the last {hours} h{used}:\n"));
        let mut notes = String::new();
        for r in w.items("not_comparable").take(SECTION_ROWS) {
            notes.push_str(&format!(
                "not comparable, the older scan did not size it: {} {}, {} now\n",
                field(r, "kind"),
                field(r, "name"),
                field(r, "now_about")
            ));
        }
        for i in w.items("new_vm_images").filter_map(Value::as_str) {
            notes.push_str(&format!("new VM image: {i}\n"));
        }
        let listed = w.items("grew").count();
        if listed == 0 {
            t.push_str(&format!("nothing this report lists\n{notes}"));
            continue;
        }
        let mut rows = vec![head(&["GREW", "KIND", "WHAT"])];
        for g in w.items("grew").take(SECTION_ROWS) {
            let is = |k: &str| g.field(k).and_then(Value::as_bool) == Some(true);
            let mut what = field(g, "name");
            for (k, text) in [
                ("new", " (new)"),
                ("at_least", " (at least)"),
                ("uncertain", " (a scan was cut: uncertain)"),
            ] {
                if is(k) {
                    what.push_str(text);
                }
            }
            rows.push(vec![field(g, "grew_about"), field(g, "kind"), what]);
        }
        t.push_str(&table(&rows));
        let more = w.num_of("more").unwrap_or(0.0);
        t.push_str(&left_out(rows.len() - 1, listed, more, "rows"));
        t.push_str(&notes);
    }
    t
}

/// The VM images: what each frees alone, then the groups that share blocks.
fn vm_images(d: &Value) -> String {
    let Some(v) = d.field("vm_images") else {
        return String::new();
    };
    let listed = v.items("images").count();
    if listed == 0 {
        return String::new();
    }
    let mut rows = vec![head(&["ALONE", "MAPPED", "GROUP", "LAST USED", "IMAGE"])];
    for i in v.items("images").take(SECTION_ROWS) {
        rows.push(vec![
            field(i, "alone_about"),
            format!("{}{}", field(i, "mapped_about"), plus(i)),
            i.num_of("group").map_or("-".into(), |g| format!("{g}")),
            day(i, "last_used"),
            field(i, "path"),
        ]);
    }
    let mut t = format!(
        "\nVM images, report only: about {}{} on the disk (their sizes add up to {}, clones share blocks)\n{}{}",
        field(v, "physical_about"),
        plus(v),
        field(v, "sum_of_sizes_about"),
        table(&rows),
        left_out(
            rows.len() - 1,
            listed,
            v.num_of("more_images").unwrap_or(0.0),
            "images"
        )
    );
    if v.field("search_cut").and_then(Value::as_bool) == Some(true) {
        t.push_str("(the search stopped at a limit: an image may be missing)\n");
    }
    for g in v.items("groups") {
        t.push_str(&format!(
            "group {}: {} images share {}; a delete of all of them frees about {}\n",
            g.num_of("group").unwrap_or(0.0),
            g.items("members").count(),
            field(g, "shared_about"),
            field(g, "frees_about")
        ));
    }
    t.push_str(
        "Judge clones as a group: ALONE is what a delete of only that image frees, at most.\n\n",
    );
    t
}

/// The temp folders by name family. Nothing when helperd gave no such part, or it is empty.
fn temp(d: &Value) -> String {
    let Some(v) = d.field("temp") else {
        return String::new();
    };
    let listed = v.items("families").count();
    if listed == 0 {
        return String::new();
    }
    let mut rows = vec![head(&[
        "SIZE", "IDLE", "ENTRIES", "OLDEST", "NEWEST", "FAMILY",
    ])];
    for f in v.items("families").take(SECTION_ROWS) {
        rows.push(vec![
            format!("{}{}", field(f, "about"), plus(f)),
            field(f, "idle_about"),
            format!("{}", f.num_of("entries").unwrap_or(0.0)),
            day(f, "oldest"),
            day(f, "newest"),
            format!("{}/{}", field(f, "root"), field(f, "family")),
        ]);
    }
    format!(
        "\ntemp folders, report only: about {}{}, of it {} with no change for {} h\n{}{}\n",
        field(v, "about"),
        plus(v),
        about_kb(v.num_of("idle_kb").unwrap_or(0.0)),
        v.num_of("idle_hours").unwrap_or(0.0),
        table(&rows),
        left_out(
            rows.len() - 1,
            listed,
            v.num_of("more_families").unwrap_or(0.0),
            "families"
        )
    )
}

/// The folders of the home folder, the denied ones first, each opened one with the largest folders inside it.
fn home_folders(d: &Value) -> String {
    let Some(v) = d.field("home_folders") else {
        return String::new();
    };
    let listed = v.items("folders").count();
    if listed == 0 {
        return String::new();
    }
    let size = |f: &Value| match f.field("denied").and_then(Value::as_bool) {
        Some(true) => ("denied".to_string(), "?".to_string()),
        _ => (
            field(f, "about") + plus(f),
            f.num_of("rest_kb").map_or("?".into(), about_kb),
        ),
    };
    let mut rows = vec![head(&["SIZE", "IN NO PLACE", "FOLDER"])];
    for f in v.items("folders").take(SECTION_ROWS) {
        let (kb, rest) = size(f);
        rows.push(vec![kb, rest, field(f, "folder")]);
        for c in f.items("folders").take(HOME_CHILDREN) {
            let (kb, rest) = size(c);
            rows.push(vec![kb, rest, format!("  {}", field(c, "folder"))]);
        }
    }
    let shown = listed.min(SECTION_ROWS);
    let mut t = format!(
        "\nhome folders, about {}{}, report only (IN NO PLACE: not in a place or a VM image above; an APFS clone counts \
         once per copy, so a size and its growth can be too high):\n{}{}",
        field(v, "about"),
        plus(v),
        table(&rows),
        left_out(
            shown,
            listed,
            v.num_of("more_folders").unwrap_or(0.0),
            "folders"
        )
    );
    let denied = v.num_of("denied_folders").unwrap_or(0.0);
    if denied > 0.0 {
        t.push_str(&format!(
            "({denied} folders or files are denied: BoldOS could not look inside, so their size is not known)\n"
        ));
    }
    t
}

/// `disk`: the biggest places first, then the total that `disk clean` frees without asking.
/// What the deep sweep of the home folder found outside the code folders, and when it ran.
fn sweep(d: &Value) -> String {
    let Some(v) = d.field("sweep") else {
        return String::new();
    };
    let kb: f64 = d
        .items("classes")
        .filter_map(|c| c.num_of("kb_found_by_sweep"))
        .sum();
    let when = v.str_of("at").unwrap_or_else(|| "never".to_string());
    let cut = match v.field("whole").and_then(Value::as_bool) {
        Some(false) => " (it did not finish, so there can be more)",
        _ => "",
    };
    format!(
        "build output outside the code folders: about {} (last sweep of the home folder: {when}){cut}\n",
        about_kb(kb)
    )
}

fn disk(d: &Value) -> String {
    let home = d.str_of("home").unwrap_or_default();
    let short = |p: String| match p.strip_prefix(&home) {
        Some(rest) if !home.is_empty() => format!("~{rest}"),
        _ => p,
    };
    // A class that `disk clean` deletes without asking: not report-only, and the owner's rule (or the default) frees it.
    let free_classes: Vec<String> = d
        .items("classes")
        .filter(|c| c.field("asks").and_then(Value::as_bool) == Some(false))
        .filter(|c| c.field("report_only").and_then(Value::as_bool) != Some(true))
        .filter_map(|c| c.str_of("class"))
        .collect();
    let mut t = format!(
        "about {} in the places BoldOS found (biggest first):\n",
        d.str_of("total_about").unwrap_or_else(|| "?".to_string())
    );
    // The Time Machine column shows only when helperd gave the fact (a destination is set).
    let tm = d.items("places").any(|p| p.get("backed_up").is_some());
    let mut head = vec![
        "SIZE".to_string(),
        "CLASS".to_string(),
        "SAFE TO DELETE".to_string(),
    ];
    if tm {
        head.push("BACKED UP".to_string());
    }
    head.push("PLACE".to_string());
    let mut rows = vec![head];
    // The places `disk clean` deletes without asking: (path, KiB).
    let mut counted: Vec<(String, f64)> = Vec::new();
    for p in d.items("places") {
        let class = p.str_of("class").unwrap_or_else(|| "?".to_string());
        let inside = p.field("inside_another_place").and_then(Value::as_bool) == Some(true);
        let safe = match p.field("safe_to_delete").and_then(Value::as_bool) {
            Some(true) => "yes".to_string(),
            Some(false) => format!(
                "no: {}",
                p.str_of("why_not")
                    .unwrap_or_else(|| "no reason given".into())
            ),
            None => "not measured".to_string(),
        };
        if safe == "yes" && free_classes.contains(&class) {
            counted.push((
                p.str_of("path").unwrap_or_default(),
                p.num_of("kb").unwrap_or(0.0),
            ));
        }
        let mut size = p.str_of("about").unwrap_or_else(|| "?".to_string());
        if p.field("partial").and_then(Value::as_bool) == Some(true) {
            size.push('+');
        }
        let id = p.str_of("place").unwrap_or_default();
        let place = if id.starts_with("boldos-sim-") {
            // A simulator `boldos sim run` made: its path is only a UDID under the simulators folder, so the id
            // says what it is.
            format!("{id} (a simulator boldos sim run left)")
        } else if inside {
            format!(
                "{} (inside another place)",
                short(p.str_of("path").unwrap_or_default())
            )
        } else {
            short(p.str_of("path").unwrap_or_default())
        };
        let place = match p.num_of("vm_images_free_kb") {
            Some(kb) => format!("{place} (its VM images free about {})", about_kb(kb)),
            None => place,
        };
        let mut row = vec![size, class, safe];
        if tm {
            row.push(p.str_of("backed_up").unwrap_or_else(|| "?".to_string()));
        }
        row.push(place);
        rows.push(row);
    }
    t.push_str(&table(&rows));
    // A counted place inside another counted place is freed once.
    let free_kb: f64 = counted
        .iter()
        .filter(|(path, _)| {
            !counted
                .iter()
                .any(|(o, _)| o != path && path.starts_with(&format!("{o}/")))
        })
        .map(|(_, kb)| kb)
        .sum();
    let more = d.num_of("more_places").unwrap_or(0.0);
    if more > 0.0 {
        t.push_str(&format!("({more} smaller places are not listed)\n"));
    }
    if d.field("complete").and_then(Value::as_bool) == Some(false) {
        t.push_str("(the scan is not complete: a size with + is at least that)\n");
    }
    t.push_str(&sweep(d));
    t.push_str(&accounting(d));
    t.push_str(&growth(d));
    t.push_str(&vm_images(d));
    t.push_str(&temp(d));
    t.push_str(&home_folders(d));
    t.push_str(&format!(
        "boldos disk clean can free about {} without asking (safe places in the classes {}).\n",
        about_kb(free_kb),
        if free_classes.is_empty() {
            "none".to_string()
        } else {
            free_classes.join(", ")
        }
    ));
    t.push_str("Other places ask first. Sizes are about: copies that share blocks can free less.");
    if let Some(ls) = d.field("local_snapshots") {
        if let Some(n) = ls.num_of("count") {
            let tm = ls.num_of("time_machine").unwrap_or(n);
            let os = ls.num_of("os_update").unwrap_or(0.0);
            t.push_str(&format!(
                "\nlocal snapshots: {n} ({tm} Time Machine, {os} OS update). BoldOS never deletes them; Time Machine \
                 thins its own, and thinning does not remove an OS update snapshot"
            ));
        }
    }
    t
}

#[cfg(test)]
mod tests {
    use super::*;
    use bold_proto::json::{self, obj};

    #[test]
    fn update_shows_the_notes_as_lines_and_keeps_the_generic_form_without_them() {
        let d = json::parse(r#"{"state":"available","offered":"0.2.0","notes":"keep:\n- Why: x"}"#)
            .unwrap();
        let t = text("update", &d).unwrap();
        assert!(t.starts_with('{') && !t.contains("\"notes\""), "{t}");
        assert!(
            t.ends_with("}\nwhat 0.2.0 changes:\nkeep:\n- Why: x"),
            "{t}"
        );
        let d = json::parse(r#"{"state":"current","offered":null,"notes":null}"#).unwrap();
        assert_eq!(text("update", &d), None);
    }

    #[test]
    fn needs_is_a_table_of_need_answer_tool_and_status() {
        let d = json::parse(
            r#"{"needs":[
              {"id":"backup","answer":"yours","tool":"time-machine","source":"recorded","defends":true,
               "tools":[{"id":"time-machine","name":"Time Machine","detected":true,
                         "facts":[{"module":"tm","check":"last-backup","want":"<2d","got":"9d","ok":false,"detail":""}]}]},
              {"id":"local-ai","answer":"ours","tool":"ollama","source":"default","defends":false,
               "tools":[{"id":"ollama","name":"Ollama","detected":null,"facts":[]}]},
              {"id":"token-tracking","answer":"yours","tool":"tokens","source":"recorded","defends":false,
               "tools":[{"id":"tokens","name":"Tokens","detected":null,
                         "facts":[{"module":"tokens","check":"detector","want":"info","got":"missing","ok":true,"detail":""}]}]},
              {"id":"firewall","answer":"off","tool":null,"source":"default","defends":true,"tools":[]},
              {"id":"backup2","answer":"off","tool":null,"source":"recorded","defends":true,"tools":[]},
              {"id":"slim-simulators","answer":"off","tool":null,"source":"default","defends":false,
               "tools":[{"id":"simslim","name":"simslim","detected":false,"facts":[]}]}
            ]}"#,
        )
        .unwrap();
        let want = "\
NEED             ANSWER          TOOL          STATUS
backup           yours           Time Machine  check failed: last-backup
local-ai         ours (default)  Ollama        ok
token-tracking   yours           Tokens        not checked (its detector gave no answer)
firewall         off (default)   -             not covered (it protects the Mac)
backup2          off             -             off (your choice)
slim-simulators  off (default)   -             not used
\"default\": nobody chose this answer yet; BoldOS guessed it from what is on the Mac.";
        assert_eq!(text("needs", &d).unwrap(), want);
    }

    #[test]
    fn disk_lists_the_biggest_first_and_the_total_clean_frees_without_asking() {
        let d = json::parse(
            r#"{"home":"/Users/o","total_kb":3000000,"total_about":"3.1 GB","complete":true,"more_places":2,
              "classes":[{"class":"build-output","asks":false,"report_only":false},
                         {"class":"simulators","asks":false,"report_only":false},
                         {"class":"vm-disk","asks":true,"report_only":false},
                         {"class":"worktree-stale","asks":true,"report_only":true}],
              "places":[
                {"class":"vm-disk","path":"/Users/o/.tart/vms/a","kb":2000000,"about":"2.0 GB","safe_to_delete":true},
                {"class":"simulators","path":"/Users/o/Library/Developer/CoreSimulator/Devices","kb":1500000,
                 "about":"1.5 GB","safe_to_delete":false,"why_not":"report only"},
                {"class":"build-output","path":"/Users/o/src/x/target","kb":900000,"about":"922 MB","safe_to_delete":true},
                {"place":"boldos-sim-0a1b2c3d","class":"simulators","kb":500000,"about":"512 MB","safe_to_delete":true,
                 "path":"/Users/o/Library/Developer/CoreSimulator/Devices/0A1B2C3D-4E5F-6071-8293-A4B5C6D7E8F9",
                 "inside_another_place":true},
                {"class":"build-output","path":"/Users/o/src/y/target","kb":100000,"about":"102 MB","safe_to_delete":false,
                 "why_not":"used in the last hour"}
              ],
              "local_snapshots":{"count":3}}"#,
        )
        .unwrap();
        let want = "\
about 3.1 GB in the places BoldOS found (biggest first):
SIZE    CLASS         SAFE TO DELETE             PLACE
2.0 GB  vm-disk       yes                        ~/.tart/vms/a
1.5 GB  simulators    no: report only            ~/Library/Developer/CoreSimulator/Devices
922 MB  build-output  yes                        ~/src/x/target
512 MB  simulators    yes                        boldos-sim-0a1b2c3d (a simulator boldos sim run left)
102 MB  build-output  no: used in the last hour  ~/src/y/target
(2 smaller places are not listed)
boldos disk clean can free about 1.4 GB without asking (safe places in the classes build-output, simulators).
Other places ask first. Sizes are about: copies that share blocks can free less.
local snapshots: 3 (3 Time Machine, 0 OS update). BoldOS never deletes them; Time Machine thins its own, and thinning does not remove an OS update snapshot";
        assert_eq!(text("disk", &d).unwrap(), want);
        // Negative control: a verb with no view keeps the generic form.
        assert!(text("status", &d).is_none());
    }

    #[test]
    fn disk_says_what_is_not_accounted_for_and_calls_it_an_estimate() {
        let d = json::parse(
            r#"{"accounting":{"volume_used_about":"100.0 GB","located_about":"60.0 GB","unaccounted_kb":4,
                "unaccounted_about":"40.0 GB","can_contain":"photos"}}"#,
        )
        .unwrap();
        let want = "
the volume uses 100.0 GB; this report located about 60.0 GB; about 40.0 GB is not accounted for (an estimate).
It can be: photos
";
        assert_eq!(accounting(&d), want);
        let d = json::parse(r#"{"accounting":{"unaccounted_kb":null,"why":"no df"}}"#).unwrap();
        assert!(accounting(&d).ends_with("leaves out: no df\n"));
    }

    #[test]
    fn disk_shows_what_grew_and_says_when_it_cannot_compare() {
        let d = json::parse(
            r#"{"growth":{"windows":[
                {"window":"day","since":"2026-01-02T03:04:05.000Z","hours":25,"volume_used_change_kb":-2000000,"more":0,
                 "grew":[{"kind":"temp","name":"tmp/lab","grew_about":"92.0 GB","new":true},
                         {"kind":"temp","name":"T/a*","grew_about":"1.0 GB","uncertain":true}],
                 "not_comparable":[{"kind":"temp","name":"T/b*","now_about":"5.0 GB"}],"new_vm_images":["/x/vms/a"]},
                {"window":"week","since":null,"why":"no report to compare with"}]}}"#,
        )
        .unwrap();
        let want = "
grew in the last 25 h (the volume uses 2.0 GB less):
GREW     KIND  WHAT
92.0 GB  temp  tmp/lab (new)
1.0 GB   temp  T/a* (a scan was cut: uncertain)
not comparable, the older scan did not size it: temp T/b*, 5.0 GB now
new VM image: /x/vms/a

growth, week: no report to compare with
";
        assert_eq!(growth(&d), want);
    }

    #[test]
    fn proposals_point_at_what_is_no_candidate() {
        let d = json::parse(
            r#"{"disk_facts":{"at":"2026-01-02T03:04:05.000Z","temp":{"about":"94.0 GB"},
                "vm_images":{"physical_about":"224.0 GB"},"accounting":{"unaccounted_kb":null},
                "growth":{"windows":[{"window":"day","why":"x"},
                  {"window":"week","hours":170,"grew":[{"kind":"vm-images","name":"all tart images","grew_about":"92.0 GB"}]}]}}}"#,
        )
        .unwrap();
        let want = "
Not candidates (report of 2026-01-02T03:04:05.000Z): temp folders about 94.0 GB, VM images about 224.0 GB, not accounted for about ?
Grew most in 170 h: vm-images all tart images by 92.0 GB
Judge VM clones as a group: boldos disk";
        assert_eq!(facts(&d), want);
        let none = json::parse(r#"{"disk_facts":null}"#).unwrap();
        assert!(facts(&none).contains("No disk report yet"));
        assert_eq!(facts(&obj(vec![])), "");
        let old = json::parse(r#"{"disk_facts":{"why":"changed"}}"#).unwrap();
        assert!(facts(&old).ends_with("last report: changed"));
    }

    #[test]
    fn disk_shows_what_a_vm_image_frees_alone_and_with_its_group() {
        let d = json::parse(
            r#"{"vm_images":{"partial":false,"physical_about":"30.0 GB","sum_of_sizes_about":"52.0 GB","more_images":0,
              "images":[{"image":"vm-a","path":"/x/vms/a","mapped_about":"26.0 GB","alone_about":"3.0 GB","group":1,
                         "last_used":"2026-01-02T03:04:05.000Z"},
                        {"image":"vm-c","path":"/x/vms/c","mapped_about":"1.0 GB","alone_about":"1.0 GB","group":null,
                         "last_used":"2026-01-02T03:04:05.000Z","partial":true}],
              "groups":[{"group":1,"members":["vm-a","vm-b"],"shared_about":"23.0 GB","frees_about":"29.0 GB"}]}}"#,
        )
        .unwrap();
        let want = "
VM images, report only: about 30.0 GB on the disk (their sizes add up to 52.0 GB, clones share blocks)
ALONE   MAPPED   GROUP  LAST USED   IMAGE
3.0 GB  26.0 GB  1      2026-01-02  /x/vms/a
1.0 GB  1.0 GB+  -      2026-01-02  /x/vms/c
group 1: 2 images share 23.0 GB; a delete of all of them frees about 29.0 GB
Judge clones as a group: ALONE is what a delete of only that image frees, at most.

";
        assert_eq!(vm_images(&d), want);
        assert_eq!(vm_images(&obj(vec![])), "");
    }

    #[test]
    fn disk_shows_a_denied_home_folder_as_denied() {
        let d = json::parse(
            r#"{"home_folders":{"about":"9.0 GB","partial":true,"denied_folders":1,"more_folders":3,"folders":[
              {"folder":"~/Mailbox","kb":null,"rest_kb":null,"denied":true},
              {"folder":"~/Library","kb":9000000,"about":"9.2 GB","rest_kb":1000000,"partial":true,
               "folders":[{"folder":"~/Library/App","about":"8.0 GB","rest_kb":0}]}]}}"#,
        )
        .unwrap();
        let t = home_folders(&d);
        let line = |w: &str| {
            t.lines()
                .find(|l| l.trim_end().ends_with(w))
                .unwrap()
                .to_string()
        };
        assert!(line("~/Mailbox").starts_with("denied"), "{t}");
        assert!(line("~/Library").starts_with("9.2 GB+"), "{t}");
        assert!(line("~/Library/App").contains("8.0 GB"), "{t}");
        assert!(t.contains("(3 more folders") && t.contains("1 folders or files are denied"));
    }

    #[test]
    fn disk_shows_the_temp_families_and_says_they_are_report_only() {
        let d = json::parse(
            r#"{"temp":{"partial":true,"kb":3000000,"about":"3.1 GB","idle_kb":1000000,"idle_hours":72,
              "more_families":4,"families":[
               {"family":"trace*.log","root":"T","kb":3000000,"about":"3.1 GB","entries":78,"idle_about":"1.0 GB",
                "oldest":"2026-01-02T03:04:05.000Z","newest":"2026-01-09T03:04:05.000Z"}]}}"#,
        )
        .unwrap();
        let want = "
temp folders, report only: about 3.1 GB+, of it 1.0 GB with no change for 72 h
SIZE    IDLE    ENTRIES  OLDEST      NEWEST      FAMILY
3.1 GB  1.0 GB  78       2026-01-02  2026-01-09  T/trace*.log
(4 more families: boldos disk --json)

";
        assert_eq!(temp(&d), want);
        assert_eq!(temp(&obj(vec![])), "");
    }
}
