//! `boldos apple signin` on the terminal (`docs/parts/signin.md`): the pop-up's words, and the verification code. The
//! code goes to the person's terminal once and is wiped after a minute; it never goes to stdout, so no pipe, file or
//! `--json` reader gets it.

use bold_proto::json::{s, Value};
use bold_proto::verb::Verb;
use bold_proto::Response;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, IsTerminal, Write};
use std::sync::mpsc;
use std::time::Duration;

const SHOWN: Duration = Duration::from_secs(60);

/// Why a by-hand verb may not run here: its answer can hold a code, and there must be a terminal to show it on. Asked
/// before the call, so nothing is pressed.
pub fn no_place_for_a_code(v: &Verb, json_mode: bool) -> Option<&'static str> {
    if !v.surfaces.by_hand {
        None
    } else if json_mode {
        Some("the answer can hold a verification code, which goes only to a terminal: leave out --json")
    } else if !std::io::stdout().is_terminal() {
        Some("the answer can hold a verification code, which goes only to a terminal: run this in your own")
    } else {
        None
    }
}

/// Take the code out of the answer and show it on the terminal. What is printed after it has no code.
pub fn show_code(r: &mut Response) {
    let Some(d) = r.envelope.data.as_mut() else {
        return;
    };
    let Some(digits) = d.str_of("digits") else {
        return;
    };
    d.set("digits", s("shown on the terminal"));
    let on = OpenOptions::new().read(true).write(true).open("/dev/tty");
    if on.and_then(|tty| reveal(tty, &digits, SHOWN)).is_err() {
        r.envelope.suggestion =
            Some("the code could not be shown on this terminal: ask for a new one".to_string());
    }
}

fn reveal(mut tty: File, digits: &str, wait: Duration) -> std::io::Result<()> {
    let (a, z) = digits.split_at_checked(3).unwrap_or((digits, ""));
    write!(
        tty,
        "Verification code: {a} {z}\nType it on the other device. Press Return to wipe it here (or wait {} s). ",
        wait.as_secs()
    )?;
    tty.flush()?;
    let input = tty.try_clone()?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = BufReader::new(input).read_line(&mut String::new());
        let _ = tx.send(());
    });
    // Return moved the cursor one line further down.
    let up = if rx.recv_timeout(wait).is_ok() { 2 } else { 1 };
    write!(tty, "\r\x1b[{up}A\x1b[J")?;
    tty.flush()
}

/// The text view of a look and of an answer.
pub fn view(d: &Value) -> String {
    let f = |k: &str| d.str_of(k).unwrap_or_default();
    match (f("answer").as_str(), f("state").as_str()) {
        ("denied", _) => "Pressed Don't Allow. The pop-up closed.".to_string(),
        ("allowed", _) if f("code") == "shown" => format!(
            "Pressed Allow. The code was shown once.{}",
            if d.is("window_closed") {
                " Apple's code window is closed."
            } else {
                " Apple's code window is still open on the screen: press Done there."
            }
        ),
        ("allowed", _) => "Pressed Allow.".to_string(),
        (_, "one") => {
            let mut o = format!(
                "An Apple sign-in waits for your answer on {}:\n",
                f("where")
            );
            for t in d.items("texts").filter_map(Value::as_str) {
                o.push_str(&format!("  {t}\n"));
            }
            let id = f("popup");
            o.push_str(&format!(
                "Only if you are signing in there now:  sudo boldos apple signin allow {id}\nElse:  sudo boldos apple signin deny {id}"
            ));
            o
        }
        (_, "none") => {
            "No Apple sign-in pop-up is on this Mac's screen. (A pop-up inside a VM is not seen.)"
                .to_string()
        }
        _ => "Nothing was pressed.".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bold_proto::json::{arr, b, obj};
    use bold_proto::{verb, Envelope, ExitCode};

    #[test]
    fn a_code_never_reaches_stdout_or_json() {
        let allow = verb::find("apple.signin.allow").unwrap();
        assert!(no_place_for_a_code(allow, true).is_some());
        assert!(no_place_for_a_code(verb::find("apple.signin").unwrap(), true).is_none());
        // Whatever the terminal does, the answer that is printed has no code. No /dev/tty here is fine too.
        let mut e = Envelope::new("apple.signin.allow", true);
        e.data = Some(obj(vec![
            ("answer", s("allowed")),
            ("code", s("shown")),
            ("window_closed", b(true)),
        ]));
        let mut r = Response {
            id: String::new(),
            exit: ExitCode::Ok,
            envelope: e,
        };
        show_code(&mut r);
        assert!(view(r.envelope.data.as_ref().unwrap()).contains("shown once"));
    }

    #[test]
    fn the_code_is_written_once_and_wiped() {
        let path = std::env::temp_dir().join(format!("boldos-signin-{}", std::process::id()));
        std::fs::write(&path, "").unwrap();
        let f = OpenOptions::new()
            .read(true)
            .append(true)
            .open(&path)
            .unwrap();
        reveal(f, "012345", Duration::from_secs(5)).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(text.matches("012 345").count(), 1);
        assert!(text.ends_with("\x1b[J"), "wiped at the end");
    }

    #[test]
    fn the_look_gives_both_lines() {
        let d = obj(vec![
            ("state", s("one")),
            ("where", s("this Mac")),
            ("popup", s("p_00000001")),
            ("texts", arr(vec![s("Sign in near Exampleville, ZZ.")])),
        ]);
        let v = view(&d);
        assert!(
            v.contains("near Exampleville, ZZ.")
                && v.contains("sudo boldos apple signin deny p_00000001")
        );
        assert!(view(&obj(vec![("state", s("none"))])).contains("No Apple sign-in"));
    }
}
