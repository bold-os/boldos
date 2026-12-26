//! `boldos tcc screen` and `boldos tcc press` (`docs/parts/tcc.md`, "The screen"): what the prompts on the screen say,
//! and the press of one of their buttons. The screen work is `bold-prompt` (`tools/bold-prompt`, Swift): the
//! Accessibility and code-signing calls are C APIs, and in Rust each would be a new unsafe site.
//!
//! TCC judges the program launchd started, so `bold-prompt` runs as a launchd job of its own (`launchctl submit`):
//! the Accessibility grant is bold-prompt's own, never this program's, a terminal's or ssh's. It is found beside this
//! program (the release's `bin/`), never through a launcher in `/Library/BoldOS/bin`: TCC would judge the launcher.
//!
//! The rule of a press lives here, not in the helper: a button that only refuses or closes ("Don’t Allow", "Cancel",
//! "Not Now", ...) is pressed when the owner names it; any other button ("Allow", "OK", "Open System Settings", a
//! word in another language) needs `--grant` too. The press names the digest of what the scan showed, so a prompt that
//! changed between the two is not pressed.

use bold_proto::json::{self, Value};
use std::io::Write;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

/// How long one helper run may take: a scan is a few AX calls per prompt window, each with a 1 s timeout.
const HELPER_TIMEOUT: Duration = Duration::from_secs(20);

const USAGE: &str = "usage: boldos tcc screen [--json]\n       boldos tcc press --pid P --digest D (--button TITLE | --button-id ID) [--grant]";

/// The words of a button that only refuses, closes or puts off: pressed without `--grant`. Compared lower case, with
/// the typographic apostrophe as a plain one. Anything else could give something away.
const REFUSALS: [&str; 12] = [
    "don't allow",
    "deny",
    "cancel",
    "not now",
    "close",
    "later",
    "ignore",
    "no",
    "don't save",
    "skip",
    "dismiss",
    "remind me later",
];

/// Does pressing this button need `--grant`?
pub fn needs_grant(title: &str) -> bool {
    let t = title.trim().replace('\u{2019}', "'").to_lowercase();
    !REFUSALS.contains(&t.as_str())
}

/// Where bold-prompt is: `BOLD_PROMPT_BIN`, else beside this program.
fn helper_path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("BOLD_PROMPT_BIN") {
        return Some(PathBuf::from(p));
    }
    let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
    let p = exe.parent()?.join("bold-prompt");
    p.is_file().then_some(p)
}

/// The exit status `launchctl list <label>` reports, and whether the job still runs.
fn job_state(label: &str) -> Option<(bool, Option<i64>)> {
    let o = Command::new("/bin/launchctl")
        .args(["list", label])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !o.status.success() {
        return None;
    }
    Some(job_of(&String::from_utf8_lossy(&o.stdout)))
}

/// `job_state` from the text of `launchctl list <label>`. `LastExitStatus` is the raw wait status: 65 shows as 16640. A
/// signal reads as 70, as in a direct run.
fn job_of(text: &str) -> (bool, Option<i64>) {
    let running = text
        .lines()
        .any(|l| l.trim_start().starts_with("\"PID\" = "));
    let code = text
        .lines()
        .find_map(|l| l.trim().strip_prefix("\"LastExitStatus\" = "))
        .and_then(|v| v.trim_end_matches(';').trim().parse::<i32>().ok())
        .map(|raw| i64::from(ExitStatus::from_raw(raw).code().unwrap_or(70)));
    (running, code)
}

/// Run bold-prompt with these words and return its stdout and exit code. As a launchd job of its own (so the grant
/// is its own), or directly when `BOLD_PROMPT_DIRECT=1` (the tests; TCC then judges the caller).
fn run_helper(bin: &Path, words: &[&str]) -> Result<(String, i64), String> {
    if std::env::var_os("BOLD_PROMPT_DIRECT").is_some_and(|v| v == "1") {
        let o = Command::new(bin)
            .args(words)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("cannot run {}: {e}", bin.display()))?;
        return Ok((
            String::from_utf8_lossy(&o.stdout).into_owned(),
            i64::from(o.status.code().unwrap_or(70)),
        ));
    }
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let label = format!("co.boldos.prompt.{}.{nonce}", std::process::id());
    let dir = std::env::temp_dir().join(format!("boldos-prompt-{}-{nonce}", std::process::id()));
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .map_err(|e| format!("cannot make {}: {e}", dir.display()))?;
    }
    let out = dir.join("out");
    let res = (|| {
        let mut cmd = Command::new("/bin/launchctl");
        cmd.args(["submit", "-l", &label, "-o"])
            .arg(&out)
            .args(["-e", "/dev/null", "--"])
            .arg(bin)
            .args(words)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let st = cmd
            .status()
            .map_err(|e| format!("cannot run launchctl: {e}"))?;
        if !st.success() {
            return Err(format!("launchctl submit failed ({st})"));
        }
        let t = Instant::now();
        let code = loop {
            std::thread::sleep(Duration::from_millis(150));
            match job_state(&label) {
                Some((false, Some(c))) => break c,
                Some(_) if t.elapsed() < HELPER_TIMEOUT => continue,
                None if t.elapsed() < Duration::from_secs(2) => continue,
                None => return Err("the bold-prompt job vanished before it reported".into()),
                Some(_) => {
                    return Err(format!(
                        "bold-prompt did not finish in {} s",
                        HELPER_TIMEOUT.as_secs()
                    ))
                }
            }
        };
        let text = std::fs::read_to_string(&out).unwrap_or_default();
        Ok((text, code))
    })();
    let _ = Command::new("/bin/launchctl")
        .args(["remove", &label])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let _ = std::fs::remove_dir_all(&dir);
    res
}

/// The helper's one JSON line.
fn line_of(text: &str) -> Result<Value, String> {
    let l = text
        .lines()
        .rev()
        .find(|l| l.trim_start().starts_with('{'))
        .ok_or_else(|| {
            format!(
                "bold-prompt printed no JSON line ({})",
                text.trim().chars().take(200).collect::<String>()
            )
        })?;
    json::parse(l.trim()).map_err(|e| format!("bold-prompt printed bad JSON: {e}"))
}

fn strs(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_arr)
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// A shell word for a press line: plain when safe, else single-quoted.
fn shell_word(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.:/".contains(c))
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

/// The text view of a scan.
pub fn view(scan: &Value) -> String {
    let mut o = String::new();
    let ax = scan.is("ax");
    let prompts: Vec<&Value> = scan.items("prompts").collect();
    if !ax {
        o.push_str(&format!(
            "{}\nWithout it a prompt is found, but not what it says or which buttons it has.\n\n",
            scan.str_of("reason")
                .unwrap_or_else(|| "bold-prompt has no Accessibility grant".into())
        ));
    }
    if prompts.is_empty() {
        o.push_str("No consent or password prompt is on the screen.\n");
        return o;
    }
    o.push_str(&format!("Prompts on the screen: {}\n", prompts.len()));
    for (i, p) in prompts.iter().enumerate() {
        let pid = p.num_of("pid").unwrap_or(0.0) as i64;
        let digest = p.str_of("digest").unwrap_or_default();
        o.push_str(&format!(
            "\n{}. {} prompt of {} (pid {pid})\n",
            i + 1,
            p.str_of("kind").unwrap_or_default(),
            p.str_of("owner").unwrap_or_default()
        ));
        let title = p.str_of("title").unwrap_or_default();
        if !title.is_empty() {
            o.push_str(&format!("   {title}\n"));
        }
        for t in strs(p.get("texts")) {
            o.push_str(&format!("   {t}\n"));
        }
        if p.is("secure_field") {
            o.push_str("   (it has a password field; BoldOS never types into it)\n");
        }
        let buttons: Vec<&Value> = p.items("buttons").collect();
        if buttons.is_empty() {
            continue;
        }
        let names: Vec<String> = buttons
            .iter()
            .map(|b| {
                let t = b.str_of("title").unwrap_or_default();
                let mark = if b.is("checkbox") { " (check box)" } else { "" };
                let off = if b.get("enabled").and_then(Value::as_bool) == Some(false) {
                    " (disabled)"
                } else {
                    ""
                };
                format!("[{t}]{mark}{off}")
            })
            .collect();
        o.push_str(&format!("   buttons: {}\n", names.join(" ")));
        for b in buttons
            .iter()
            .filter(|b| !b.is("checkbox") && b.is("enabled"))
        {
            let t = b.str_of("title").unwrap_or_default();
            if t.is_empty() {
                continue;
            }
            o.push_str(&format!(
                "   press: boldos tcc press --pid {pid} --digest {digest} --button {}{}\n",
                shell_word(&t),
                if needs_grant(&t) { " --grant" } else { "" }
            ));
        }
    }
    o
}

struct PressArgs {
    pid: i64,
    digest: String,
    name: String,
    by_id: bool,
    grant: bool,
}

fn parse_press(words: &[String]) -> Result<PressArgs, String> {
    let (mut pid, mut digest, mut button, mut button_id, mut grant) =
        (None, None, None, None, false);
    let mut it = words.iter();
    while let Some(w) = it.next() {
        let mut val = |slot: &mut Option<String>| -> Result<(), String> {
            let v = it.next().ok_or_else(|| format!("{w} needs a value"))?;
            if slot.replace(v.clone()).is_some() {
                return Err(format!("{w} is given twice"));
            }
            Ok(())
        };
        match w.as_str() {
            "--pid" => val(&mut pid)?,
            "--digest" => val(&mut digest)?,
            "--button" => val(&mut button)?,
            "--button-id" => val(&mut button_id)?,
            "--grant" => grant = true,
            _ => return Err(format!("unknown word {w}")),
        }
    }
    let pid = pid
        .and_then(|p| p.parse::<i64>().ok())
        .filter(|p| *p > 0)
        .ok_or("--pid needs a process id")?;
    let digest = digest
        .filter(|d| !d.is_empty())
        .ok_or("--digest is needed (from boldos tcc screen)")?;
    let (name, by_id) = match (button, button_id) {
        (Some(t), None) => (t, false),
        (None, Some(i)) => (i, true),
        _ => return Err("give one of --button TITLE or --button-id ID".into()),
    };
    Ok(PressArgs {
        pid,
        digest,
        name,
        by_id,
        grant,
    })
}

/// The title of the button a press names, from the scan: Err when the prompt or the button is not there.
fn title_in(scan: &Value, a: &PressArgs) -> Result<String, String> {
    let prompts: Vec<&Value> = scan.items("prompts").collect();
    let p = prompts
        .iter()
        .find(|p| {
            p.num_of("pid") == Some(a.pid as f64)
                && p.str_of("digest").as_deref() == Some(a.digest.as_str())
        })
        .ok_or_else(|| {
            format!(
                "no prompt of pid {} has digest {} now: run boldos tcc screen again",
                a.pid, a.digest
            )
        })?;
    let key = if a.by_id { "id" } else { "title" };
    let hits: Vec<&Value> = p
        .items("buttons")
        .filter(|b| b.str_of(key).as_deref() == Some(a.name.as_str()))
        .collect();
    match hits.as_slice() {
        [b] => Ok(b.str_of("title").unwrap_or_default()),
        [] => Err(format!("the prompt has no button {}", a.name)),
        _ => Err(format!("the prompt has more than one button {}", a.name)),
    }
}

/// `boldos tcc screen|press ...` (words after `tcc`).
pub fn cmd(words: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let fail = |err: &mut dyn Write, code: i32, msg: &str| {
        let _ = writeln!(err, "boldos: {msg}");
        code
    };
    let Some(bin) = helper_path() else {
        return fail(
            err,
            69,
            "bold-prompt was not found beside this program (BOLD_PROMPT_BIN)",
        );
    };
    match words.first().map(String::as_str) {
        Some("screen") => {
            let as_json = match &words[1..] {
                [] => false,
                [j] if j == "--json" => true,
                _ => return fail(err, 64, USAGE),
            };
            let scan = match run_helper(&bin, &["scan"]).and_then(|(t, _)| line_of(&t)) {
                Ok(v) => v,
                Err(e) => return fail(err, 70, &e),
            };
            let _ = if as_json {
                writeln!(out, "{}", json::to_string(&scan))
            } else {
                write!(out, "{}", view(&scan))
            };
            0
        }
        Some("press") => {
            let a = match parse_press(&words[1..]) {
                Ok(a) => a,
                Err(e) => return fail(err, 64, &format!("{e}\n{USAGE}")),
            };
            // The scan first: the rule needs the button's title, and a press of a prompt that is gone stops here.
            let scan = match run_helper(&bin, &["scan"]).and_then(|(t, _)| line_of(&t)) {
                Ok(v) => v,
                Err(e) => return fail(err, 70, &e),
            };
            if !scan.is("ax") {
                return fail(
                    err,
                    69,
                    &scan
                        .str_of("reason")
                        .unwrap_or_else(|| "no Accessibility grant".into()),
                );
            }
            let title = match title_in(&scan, &a) {
                Ok(t) => t,
                Err(e) => return fail(err, 65, &e),
            };
            if needs_grant(&title) && !a.grant {
                return fail(
                    err,
                    77,
                    &format!("\"{title}\" can give something away; press it only with --grant, and only for the owner"),
                );
            }
            let pid = a.pid.to_string();
            let flag = if a.by_id { "--button-id" } else { "--button" };
            let words = ["press", "--pid", &pid, "--digest", &a.digest, flag, &a.name];
            let (text, code) = match run_helper(&bin, &words) {
                Ok(r) => r,
                Err(e) => return fail(err, 70, &e),
            };
            let res = match line_of(&text) {
                Ok(v) => v,
                Err(e) => return fail(err, 70, &e),
            };
            if res.is("pressed") {
                let gone = res.is("gone");
                bold_proto::logeln!("tcc: pressed \"{title}\" on pid {} ({})", a.pid, a.digest);
                let _ = writeln!(
                    out,
                    "pressed \"{title}\"; {}",
                    if gone {
                        "the prompt closed"
                    } else {
                        "the prompt is still on the screen"
                    }
                );
                0
            } else {
                let why = res
                    .str_of("reason")
                    .unwrap_or_else(|| "bold-prompt did not press".into());
                fail(err, i32::try_from(code).unwrap_or(70).max(1), &why)
            }
        }
        _ => fail(err, 64, USAGE),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCAN: &str = r#"{"ax":true,"prompts":[{"buttons":[{"checkbox":false,"enabled":true,"id":"action-button-2","title":"Don’t Allow"},{"checkbox":false,"enabled":true,"id":"action-button-1","title":"Allow"},{"checkbox":true,"enabled":true,"id":"","title":"Remember"}],"digest":"0123abcd","frame":{"h":300,"w":260,"x":10,"y":20},"kind":"consent","owner":"com.apple.UserNotificationCenter","pid":438,"secure_field":false,"texts":["“sh” wants access to control “Mail”."],"title":"","window":0}],"t":1797795358.9,"v":1}"#;

    #[test]
    fn refusals_need_no_grant_everything_else_does() {
        for t in [
            "Don’t Allow",
            "Don't Allow",
            " cancel ",
            "Not Now",
            "Remind Me Later",
        ] {
            assert!(!needs_grant(t), "{t}");
        }
        for t in [
            "Allow",
            "OK",
            "Open System Settings",
            "Always Allow",
            "Ne pas autoriser",
            "",
            "Don't",
        ] {
            assert!(needs_grant(t), "{t}");
        }
    }

    #[test]
    fn the_view_names_the_text_the_buttons_and_the_press_lines() {
        let v = view(&json::parse(SCAN).unwrap());
        assert!(
            v.contains("consent prompt of com.apple.UserNotificationCenter (pid 438)"),
            "{v}"
        );
        assert!(v.contains("“sh” wants access to control “Mail”."), "{v}");
        assert!(
            v.contains("[Don’t Allow] [Allow] [Remember] (check box)"),
            "{v}"
        );
        assert!(
            v.contains("--button 'Don’t Allow'\n"),
            "a refusal has no --grant: {v}"
        );
        assert!(v.contains("--button Allow --grant\n"), "{v}");
        assert!(
            !v.contains("--button Remember"),
            "a check box gets no press line: {v}"
        );
        let none = view(&json::parse(r#"{"ax":false,"reason":"bold-prompt has no Accessibility grant (x)","prompts":[],"v":1}"#).unwrap());
        assert!(
            none.starts_with("bold-prompt has no Accessibility grant (x)"),
            "{none}"
        );
        assert!(none.contains("No consent or password prompt"), "{none}");
    }

    #[test]
    fn a_press_finds_its_button_by_title_or_id_in_the_scan() {
        let scan = json::parse(SCAN).unwrap();
        let w = |s: &str| s.split(' ').map(str::to_string).collect::<Vec<_>>();
        let a = parse_press(&w(
            "--pid 438 --digest 0123abcd --button-id action-button-1",
        ))
        .unwrap();
        assert_eq!(title_in(&scan, &a).unwrap(), "Allow");
        let gone = parse_press(&w("--pid 438 --digest ffff --button-id action-button-1")).unwrap();
        assert!(title_in(&scan, &gone)
            .unwrap_err()
            .contains("run boldos tcc screen again"));
        let other = parse_press(&w(
            "--pid 439 --digest 0123abcd --button-id action-button-1",
        ))
        .unwrap();
        assert!(
            title_in(&scan, &other).is_err(),
            "the pid is part of the match"
        );
        assert!(
            parse_press(&w("--pid 438 --digest d")).is_err(),
            "a button is needed"
        );
        assert!(parse_press(&w("--pid 438 --digest d --button a --button-id b")).is_err());
        assert!(parse_press(&w("--pid 0 --digest d --button a")).is_err());
        assert!(parse_press(&w("--pid 4 --pid 5 --digest d --button a")).is_err());
        assert!(
            parse_press(&w("--pid 4 --digest d --button a --grant"))
                .unwrap()
                .grant
        );
    }

    #[test]
    fn a_job_reports_the_exit_code_of_its_program() {
        let job = |last: &str| job_of(&format!("{{\n\t\"Label\" = \"x\";\n{last}}};\n"));
        let status = |s: i32| job(&format!("\t\"LastExitStatus\" = {s};\n"));
        assert_eq!(status(0), (false, Some(0)));
        assert_eq!(status(65 << 8), (false, Some(65)));
        assert_eq!(status(70 << 8), (false, Some(70)));
        assert_eq!(status(9), (false, Some(70)), "ended by a signal");
        assert_eq!(job("\t\"PID\" = 12;\n"), (true, None));
    }

    #[test]
    fn shell_words() {
        assert_eq!(shell_word("Allow"), "Allow");
        assert_eq!(shell_word("Don't Allow"), "'Don'\\''t Allow'");
        assert_eq!(shell_word(""), "''");
    }
}
