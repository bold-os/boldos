//! `boldos setup --answers FILE`: the first setup from an answers file, asked on a terminal or, on a fresh Mac, with
//! the passphrase on stdin. Both show the plan, set the approval passphrase and apply that plan and the answers' apps.
//! Then they tell the owner's agents about BoldOS, when the owner says so (`tell_agents`).

use crate::helper::{self, effective_exit, Helper, HelperError};
use crate::prompt::{self, Human};
use crate::{finish, needs_terminal, plan_words, usage};
use bold_proto::answers::Answers;
use bold_proto::envelope::{AskUser, AskWhere, Envelope, Request, Response, Secret};
use bold_proto::json::{b, obj, s, Value};
use bold_proto::verb;
use bold_proto::ExitCode;
use bold_proto::{exec, paths};
use std::io::Write;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

/// `sudo boldos setup --answers FILE [--passphrase-stdin]`.
pub fn cmd(
    rest: &[String],
    json_mode: bool,
    helper: &dyn Helper,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let (file, piped) = match rest {
        [flag, f] if flag == "--answers" => (f, false),
        [flag, f, p] | [p, flag, f] if flag == "--answers" && p == PASSPHRASE_STDIN => (f, true),
        _ => {
            return usage(
                err,
                "usage: sudo boldos setup --answers FILE [--passphrase-stdin] [--json]",
            )
        }
    };
    // The file is checked before the terminal, so an agent can check what it wrote.
    let answers = match std::fs::read_to_string(file)
        .map_err(|e| format!("cannot read {file}: {e}"))
        .and_then(|t| bold_proto::answers::parse(&t))
    {
        Ok(a) => a,
        Err(m) => return usage(err, &m),
    };
    let run = format!("sudo boldos setup --answers {file}");
    if piped {
        let root = nix::unistd::geteuid().is_root();
        let pass = if root {
            read_first_line(&mut std::io::stdin().lock())
        } else {
            Err(String::new())
        };
        let resp = setup_piped(&answers, root, pass, helper, &skill_as_owner, err);
        let v = verb::find("setup.apply").expect("setup.apply");
        return finish(v, resp, json_mode, out, err);
    }
    let human = if helper::on_terminal() {
        prompt::Tty::open().ok()
    } else {
        None
    };
    let Some(mut human) = human else {
        return needs_terminal("setup.apply", &run, json_mode, out, err);
    };
    let resp = setup_flow(&answers, &run, helper, &skill_as_owner, &mut human);
    finish(
        verb::find("setup.apply").expect("setup.apply"),
        resp,
        json_mode,
        out,
        err,
    )
}

/// One setup: the answers and the helper it is applied through. `tty`: a person at a terminal runs it.
struct Run<'a> {
    answers: &'a Answers,
    helper: &'a dyn Helper,
    tty: bool,
}

impl Run<'_> {
    fn call(
        &self,
        verb: &str,
        args: Value,
        plan: Option<String>,
        passphrase: Option<Secret>,
    ) -> Result<Response, HelperError> {
        self.helper.call(&Request {
            plan,
            tty: self.tty,
            passphrase,
            ..helper::request(verb, args)
        })
    }

    fn plan(&self) -> Result<Response, HelperError> {
        let mut args = obj(vec![("preset", s(&self.answers.preset))]);
        if let Some(u) = &self.answers.laptop_use {
            args.set("laptop_use", s(u));
        }
        self.call("plan", args, None, None)
    }

    fn headline(&self) -> String {
        let a = self.answers;
        format!(
            "BoldOS setup: preset {}, FileVault {}{}{}",
            a.preset,
            a.filevault,
            a.name
                .as_ref()
                .map_or(String::new(), |n| format!(", name {n}.local")),
            match a.update_auto.as_deref() {
                Some("apply") => ", new BoldOS releases install by themselves",
                Some(_) => ", new BoldOS releases wait for boldos update apply",
                None => "",
            }
        )
    }

    /// `setup.apply`, bound to the plan that was shown, then the answers' apps: each is its own Tier 1 job. The first
    /// failure is the answer. Nothing is installed when the apply did not pass.
    fn apply(
        &self,
        plan: &Response,
        passphrase: Option<Secret>,
        say: &mut dyn FnMut(&str),
    ) -> Result<Response, HelperError> {
        say("Applying...");
        let mut done = self.call(
            "setup.apply",
            self.answers.args(),
            plan.envelope.plan.clone(),
            passphrase,
        )?;
        if effective_exit(&done) != ExitCode::Ok || self.answers.apps.is_empty() {
            return Ok(done);
        }
        let mut installed = Vec::new();
        for id in &self.answers.apps {
            say(&format!("Installing {id}..."));
            let r = self.call("app.install", obj(vec![("app", s(id))]), None, None)?;
            if effective_exit(&r) != ExitCode::Ok {
                say(&format!("{id} did not install; setup itself is applied."));
                return Ok(r);
            }
            installed.push(s(id));
        }
        let mut data = done.envelope.data.take().unwrap_or_else(|| obj(vec![]));
        data.set("apps", Value::Arr(installed));
        done.envelope.data = Some(data);
        Ok(done)
    }
}

/// `boldos skill install` as the install owner: its output, or why it did not run.
type Skill<'a> = &'a dyn Fn() -> Result<String, String>;

/// `boldos skill install` as `uid` and `gid`, from root. Root never writes in a home. The supervisor's checked drop
/// (`bold-sup drop-exec`) takes every id and group of root's away, or does not start it. The environment is new: with
/// `SUDO_USER` in it the command refuses.
fn skill_command(uid: u32, gid: u32, home: &Path) -> Command {
    let mut c = Command::new(paths::SUP_EXE);
    c.args(["drop-exec", &uid.to_string(), &gid.to_string(), "--"])
        .arg(format!("{}bin/boldos", paths::INSTALL_PREFIX))
        .args(["skill", "install"])
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("HOME", home)
        .current_dir("/");
    c
}

/// [`Skill`] on a real Mac. The owner is the one the pkg recorded, not the admin who runs `sudo`.
fn skill_as_owner() -> Result<String, String> {
    let file = format!("{}/install.json", paths::STATE);
    let uid = std::fs::read_to_string(file)
        .ok()
        .and_then(|t| bold_proto::json::parse(&t).ok())
        .and_then(|v| v.num_of("owner_uid"))
        .ok_or("the install names no owner")? as u32;
    let user = nix::unistd::User::from_uid(nix::unistd::Uid::from_raw(uid))
        .ok()
        .flatten()
        .ok_or_else(|| format!("there is no user {uid}"))?;
    let cmd = skill_command(uid, user.gid.as_raw(), &user.dir);
    // It runs `claude` and `codex` a few times, each with its own limit.
    let o = exec::run(cmd, Duration::from_secs(180), exec::Opts::default());
    if o.success() {
        Ok(o.stdout)
    } else {
        Err(format!("{} {}", o.why(), o.stderr_tail()))
    }
}

/// After a setup that finished: `want` true runs `boldos skill install` as the owner. When it did not run, or nobody
/// said (None), `next` names the command. The setup's result stays what it is.
fn tell_agents(
    want: Option<bool>,
    done: &mut Response,
    skill: Skill<'_>,
    say: &mut dyn FnMut(&str),
) {
    match want.map(|yes| yes.then(skill)) {
        Some(None) => return,
        Some(Some(Ok(said))) => return said.lines().for_each(say),
        Some(Some(Err(why))) => say(&format!("Claude Code and Codex are not told: {why}")),
        None => {}
    }
    done.envelope.next.push("boldos skill install".to_string());
}

/// Is the approval passphrase still to be set? `status` is the answer of the verb.
fn passphrase_unset(status: &Response) -> bool {
    status
        .envelope
        .data
        .as_ref()
        .and_then(|d| d.str_of("approval_passphrase"))
        .as_deref()
        == Some("unset")
}

/// The interactive part of `setup`: status, the plan for the answers' preset, the question about automatic updates when
/// the answers do not say it, `Apply? [y/N]`, the passphrase
/// on first run, then `setup.apply` bound to the plan. The CLI runs as root on a terminal here (`sudo`).
fn setup_flow(
    a: &Answers,
    run: &str,
    helper: &dyn Helper,
    skill: Skill<'_>,
    human: &mut dyn Human,
) -> Result<Response, HelperError> {
    let mut a = a.clone();
    let setup = Run {
        answers: &a,
        helper,
        tty: true,
    };
    let status = setup.call("status", obj(vec![]), None, None)?;
    if status.exit != ExitCode::Ok {
        return Ok(status);
    }
    let plan = setup.plan()?;
    if plan.exit != ExitCode::Ok {
        return Ok(plan);
    }
    human.say(&setup.headline());
    human.say("FileVault: BoldOS records the choice and never turns FileVault on or off.");
    human.say("Plan:");
    for line in plan_words(&plan.envelope) {
        human.say(&line);
    }
    // The default is off, so nobody may miss that a new Mac takes no update.
    if a.update_auto.is_none() {
        let auto = human.ask("Install new BoldOS releases automatically? [y/n, Enter: no change] ");
        a.update_auto = match auto.as_deref().map(str::trim) {
            Some("y" | "Y" | "yes") => Some("apply".to_string()),
            Some("n" | "N" | "no") => Some("off".to_string()),
            _ => None,
        };
    }
    let setup = Run {
        answers: &a,
        helper,
        tty: true,
    };
    let again = AskUser::new(
        "setup was not applied: nothing changed",
        run,
        AskWhere::OwnTerminal,
    );
    let yes = human
        .ask("Apply? [y/N] ")
        .is_some_and(|x| matches!(x.trim(), "y" | "Y" | "yes"));
    if !yes {
        return Ok(unsent(
            "setup.apply",
            ExitCode::NeedsHuman,
            "not applied: the answer was no",
            Some(again),
        ));
    }
    if passphrase_unset(&status) {
        let Some(pass) = new_passphrase(human) else {
            return Ok(unsent(
                "setup.apply",
                ExitCode::NeedsHuman,
                "not applied: no approval passphrase was set",
                Some(again),
            ));
        };
        let set = setup.call("approval.passphrase.set", obj(vec![]), None, Some(pass))?;
        if set.exit != ExitCode::Ok {
            return Ok(set);
        }
        human.say("Approval passphrase set.");
    }
    let mut done = setup.apply(&plan, None, &mut |m| human.say(m))?;
    if effective_exit(&done) == ExitCode::Ok {
        let want = a.agent_note.or_else(|| {
            human.say("boldos skill install writes the BoldOS skill and a short note into your ~/.claude, ~/.codex and ~/.agents.");
            let x = human.ask("Tell Claude Code and Codex on this Mac about BoldOS? [Y/n] ")?;
            Some(matches!(x.trim(), "" | "y" | "Y" | "yes"))
        });
        tell_agents(want, &mut done, skill, &mut |m| human.say(m));
    }
    Ok(done)
}

/// The flag of the first setup with no terminal (RigValet's form, `scripts/release/install-from-feed.sh`).
const PASSPHRASE_STDIN: &str = "--passphrase-stdin";

/// One line from stdin, the new approval passphrase: the line end goes, nothing else changes. At most 1 KiB is
/// read, so a longer line is refused here and the strength rules stay helperd's (`approver::check_new`).
fn read_first_line(input: &mut dyn std::io::BufRead) -> Result<String, String> {
    use std::io::{BufRead, Read};
    let mut line = String::new();
    input
        .take(1024)
        .read_line(&mut line)
        .map_err(|_| "the passphrase on stdin is not UTF-8 text".to_string())?;
    let had_end = line.ends_with('\n');
    let line = line
        .strip_suffix("\r\n")
        .or_else(|| line.strip_suffix('\n'))
        .unwrap_or(&line)
        .to_string();
    if !had_end && line.len() >= 1023 {
        return Err("the passphrase on stdin is longer than 1 KiB".to_string());
    }
    if line.trim().is_empty() {
        return Err("the passphrase on stdin is empty or only spaces".to_string());
    }
    Ok(line)
}

/// `sudo boldos setup --answers FILE --passphrase-stdin`: the first setup with no terminal. Root only. While no approval
/// passphrase is set, the person who runs root setup on a fresh Mac is the owner (directly, or through RigValet's form)
/// and it sets the passphrase (`approval.passphrase.set` with `first_setup`). Then it applies the answers with the
/// passphrase as the human factor, and installs the answers' apps. Once a passphrase is set it never sets one: helperd
/// applies the answers only with that same passphrase, so a setup that failed halfway can be repeated. No question is asked: the command is the
/// consent. The plan goes to stderr. The passphrase is never printed. `pass` is `Err` when stdin gave none (`""` when
/// the caller is not root and stdin was not read).
fn setup_piped(
    a: &Answers,
    root: bool,
    pass: Result<String, String>,
    helper: &dyn Helper,
    skill: Skill<'_>,
    err: &mut dyn Write,
) -> Result<Response, HelperError> {
    if !root {
        let why = "--passphrase-stdin needs root";
        let mut r = unsent("setup.apply", ExitCode::RefusedByPolicy, why, None);
        r.envelope.suggestion = Some(format!(
            "sudo boldos setup --answers <file> {PASSPHRASE_STDIN}"
        ));
        return Ok(r);
    }
    let pass = match pass {
        Ok(p) => Secret::new(p),
        Err(m) => return Ok(unsent("setup.apply", ExitCode::Usage, &m, None)),
    };
    let setup = Run {
        answers: a,
        helper,
        tty: false,
    };
    let status = setup.call("status", obj(vec![]), None, None)?;
    if status.exit != ExitCode::Ok {
        return Ok(status);
    }
    let plan = setup.plan()?;
    if plan.exit != ExitCode::Ok {
        return Ok(plan);
    }
    let mut say = |m: &str| {
        let _ = writeln!(err, "{m}");
    };
    say(&setup.headline());
    say("Plan:");
    for line in plan_words(&plan.envelope) {
        say(&line);
    }
    if passphrase_unset(&status) {
        let first = obj(vec![("first_setup", b(true))]);
        let set = setup.call("approval.passphrase.set", first, None, Some(pass.clone()))?;
        if set.exit != ExitCode::Ok {
            return Ok(set);
        }
        say("Approval passphrase set.");
    }
    let mut done = setup.apply(&plan, Some(pass), &mut say)?;
    if effective_exit(&done) == ExitCode::Ok {
        tell_agents(a.agent_note, &mut done, skill, &mut say);
    }
    Ok(done)
}

/// Ask for a new passphrase twice, at most three rounds. `None` when the person cancels or gives up.
pub fn new_passphrase(human: &mut dyn Human) -> Option<Secret> {
    human.say("The approval passphrase approves BoldOS changes from the dashboard. It is not your Mac password.");
    for _ in 0..3 {
        let first = human.ask_hidden("New approval passphrase (8 or more characters): ")?;
        if first.chars().count() < 8 {
            human.say("That is shorter than 8 characters.");
            continue;
        }
        let again = human.ask_hidden("Type it again: ")?;
        if first == again {
            return Some(Secret::new(first));
        }
        human.say("The two do not match.");
    }
    None
}

/// A local answer that never reached the helper (the person said no, or cancelled).
fn unsent(action: &str, exit: ExitCode, error: &str, ask: Option<AskUser>) -> Response {
    let mut e = Envelope::new(action, false);
    e.error = Some(error.to_string());
    e.ask_user = ask;
    Response {
        id: String::new(),
        exit,
        envelope: e,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bold_proto::json;

    /// A helper that answers from a table and remembers each request.
    struct Mem {
        answers: Vec<(&'static str, Response)>,
        calls: std::cell::RefCell<Vec<Request>>,
    }

    impl Helper for Mem {
        fn call(&self, req: &Request) -> Result<Response, HelperError> {
            self.calls.borrow_mut().push(req.clone());
            self.answers
                .iter()
                .find(|(v, _)| *v == req.verb)
                .map(|(_, r)| r.clone())
                .ok_or_else(|| HelperError::Bad(format!("no answer for {}", req.verb)))
        }
    }

    /// A person who answers from a script.
    struct Script {
        lines: Vec<&'static str>,
        hidden: Vec<&'static str>,
        said: Vec<String>,
    }

    impl Human for Script {
        fn say(&mut self, text: &str) {
            self.said.push(text.to_string());
        }
        fn ask(&mut self, _: &str) -> Option<String> {
            (!self.lines.is_empty()).then(|| self.lines.remove(0).to_string())
        }
        fn ask_hidden(&mut self, _: &str) -> Option<String> {
            (!self.hidden.is_empty()).then(|| self.hidden.remove(0).to_string())
        }
    }

    fn ok(action: &str, data: Value, plan: Option<&str>) -> Response {
        let mut e = Envelope::new(action, true);
        e.data = Some(data);
        e.plan = plan.map(String::from);
        Response {
            id: String::new(),
            exit: ExitCode::Ok,
            envelope: e,
        }
    }

    fn mem() -> Mem {
        let change = json::parse(r#"{"modules":[{"name":"power","state":"needs_change","changes":[{"check":"sleep","want":"0","got":"10"}]},{"name":"boot","state":"ok"}]}"#).unwrap();
        Mem {
            answers: vec![
                (
                    "status",
                    ok(
                        "status",
                        obj(vec![("approval_passphrase", s("unset"))]),
                        None,
                    ),
                ),
                ("plan", ok("plan", change, Some("p_1"))),
                (
                    "approval.passphrase.set",
                    ok("approval.passphrase.set", obj(vec![]), None),
                ),
                ("setup.apply", ok("setup.apply", obj(vec![]), None)),
                ("app.install", ok("app.install", obj(vec![]), None)),
            ],
            calls: std::cell::RefCell::new(Vec::new()),
        }
    }

    fn answers() -> bold_proto::answers::Answers {
        bold_proto::answers::parse(
            r#"{"format":"boldos.answers/1","preset":"server","filevault":"keep","name":"lab","apps":["ollama"]}"#,
        )
        .unwrap()
    }

    fn not_run() -> Result<String, String> {
        panic!("the skill was installed with no word from the owner")
    }

    /// One finished setup at a terminal, with this answer about the agents: did the skill run, and what is `next`.
    fn told(line: Option<&'static str>, answer: Option<bool>, works: bool) -> (bool, Vec<String>) {
        let ran = std::cell::Cell::new(false);
        let skill = || {
            ran.set(true);
            works
                .then(|| "wrote it\n".to_string())
                .ok_or_else(|| "exit 78".to_string())
        };
        let mut person = Script {
            lines: ["", "y"].into_iter().chain(line).collect(),
            hidden: vec!["long enough", "long enough"],
            said: Vec::new(),
        };
        let a = Answers {
            agent_note: answer,
            ..answers()
        };
        let r = setup_flow(&a, "run", &mem(), &skill, &mut person)
            .ok()
            .unwrap();
        assert_eq!(r.exit, ExitCode::Ok);
        assert_eq!(
            person.said.iter().any(|l| l == "wrote it"),
            ran.get() && works
        );
        (ran.get(), r.envelope.next)
    }

    #[test]
    fn after_a_finished_setup_the_owner_decides_if_the_agents_are_told() {
        let by_hand = vec!["boldos skill install".to_string()];
        assert_eq!(told(Some(""), None, true), (true, vec![]));
        assert_eq!(told(Some("n"), None, true), (false, vec![]));
        assert_eq!(told(None, None, true), (false, by_hand.clone()));
        // The answers file decides without a question. A failure does not fail the setup.
        assert_eq!(told(Some("n"), Some(true), true), (true, vec![]));
        assert_eq!(told(Some(""), Some(false), true), (false, vec![]));
        assert_eq!(told(Some(""), None, false), (true, by_hand));
    }

    #[test]
    fn the_skill_is_installed_through_the_checked_drop_with_nothing_of_roots_environment() {
        let c = skill_command(501, 20, Path::new("/Users/o"));
        assert_eq!(c.get_program(), "/Library/BoldOS/bin/bold-sup");
        let args: Vec<_> = c.get_args().map(|a| a.to_string_lossy()).collect();
        let want = "drop-exec 501 20 -- /Library/BoldOS/bin/boldos skill install";
        assert_eq!(args.join(" "), want);
        let env: Vec<_> = c
            .get_envs()
            .map(|(k, v)| (k.to_owned(), v.map(|v| v.to_owned())))
            .collect();
        assert_eq!(env.len(), 2);
        assert!(env.contains(&("HOME".into(), Some("/Users/o".into()))));
    }

    #[test]
    fn setup_shows_the_plan_asks_sets_the_passphrase_and_applies_that_plan() {
        let h = mem();
        let mut person = Script {
            lines: vec!["y", "y"],
            hidden: vec![
                "too",
                "long enough",
                "long enougj",
                "long enough",
                "long enough",
            ],
            said: Vec::new(),
        };
        let r = setup_flow(
            &answers(),
            "sudo boldos setup --answers a.json",
            &h,
            &not_run,
            &mut person,
        )
        .ok()
        .unwrap();
        assert_eq!(r.exit, ExitCode::Ok);
        assert!(person
            .said
            .iter()
            .any(|l| l == "  power: sleep is 10, will be 0"));
        assert!(person.said.iter().any(|l| l == "  already right: boot"));
        assert!(person.said.iter().any(|l| l.contains("do not match")));
        let calls = h.calls.borrow();
        let verbs: Vec<&str> = calls.iter().map(|c| c.verb.as_str()).collect();
        assert_eq!(
            verbs,
            [
                "status",
                "plan",
                "approval.passphrase.set",
                "setup.apply",
                "app.install"
            ]
        );
        assert_eq!(calls[4].args.str_of("app").as_deref(), Some("ollama"));
        let apps = r
            .envelope
            .data
            .as_ref()
            .and_then(|d| d.get("apps"))
            .cloned();
        assert_eq!(apps, Some(Value::Arr(vec![s("ollama")])));
        assert_eq!(calls[1].args.str_of("preset").as_deref(), Some("server"));
        assert_eq!(
            calls[2].passphrase.as_ref().map(Secret::expose),
            Some("long enough")
        );
        assert_eq!(
            calls[3].plan.as_deref(),
            Some("p_1"),
            "setup applies the plan it showed"
        );
        let mut told = answers();
        told.update_auto = Some("apply".to_string());
        assert_eq!(calls[3].args, told.args(), "the answer about updates");
        assert!(calls[3].passphrase.is_none() && calls.iter().all(|c| c.tty));
    }

    /// `--passphrase-stdin`: no question; the first passphrase goes with `first_setup`, then with `setup.apply` as its
    /// human factor. Refused for a non-root caller and for an empty line. A repeat sets no passphrase.
    #[test]
    fn setup_from_stdin_sets_the_first_passphrase_once_and_applies_with_it() {
        let mut err = Vec::new();
        let h = mem();
        let pass = || Ok("long enough".to_string());
        let r = setup_piped(&answers(), true, pass(), &h, &not_run, &mut err)
            .ok()
            .unwrap();
        assert_eq!(r.exit, ExitCode::Ok);
        assert_eq!(r.envelope.next, ["boldos skill install"]);
        let said = String::from_utf8(err).unwrap();
        assert!(said.contains("  power: sleep is 10, will be 0"), "{said}");
        assert!(!said.contains("long enough"), "the passphrase was printed");
        let calls = h.calls.borrow();
        let verbs: Vec<&str> = calls.iter().map(|c| c.verb.as_str()).collect();
        assert_eq!(
            verbs,
            [
                "status",
                "plan",
                "approval.passphrase.set",
                "setup.apply",
                "app.install"
            ]
        );
        assert_eq!(calls[2].args.get("first_setup"), Some(&b(true)));
        for i in [2, 3] {
            let p = calls[i].passphrase.as_ref().map(Secret::expose);
            assert_eq!(p, Some("long enough"));
        }
        assert_eq!(calls[3].plan.as_deref(), Some("p_1"));
        assert!(calls[4].passphrase.is_none() && calls.iter().all(|c| !c.tty));
        drop(calls);

        // Not root: refused before stdin or the helper.
        let h = mem();
        let r = setup_piped(
            &answers(),
            false,
            Err(String::new()),
            &h,
            &not_run,
            &mut Vec::new(),
        );
        assert_eq!(r.ok().unwrap().exit, ExitCode::RefusedByPolicy);
        assert!(h.calls.borrow().is_empty());

        // An empty line: usage, nothing called.
        let empty = read_first_line(&mut "   \n".as_bytes());
        let r = setup_piped(&answers(), true, empty, &h, &not_run, &mut Vec::new());
        assert_eq!(r.ok().unwrap().exit, ExitCode::Usage);
        assert!(h.calls.borrow().is_empty());

        // A passphrase is already set (a repeat): it is not set again, and helperd judges the one given.
        let mut h = mem();
        h.answers[0].1 = ok("status", obj(vec![("approval_passphrase", s("set"))]), None);
        let r = setup_piped(&answers(), true, pass(), &h, &not_run, &mut Vec::new())
            .ok()
            .unwrap();
        assert_eq!(r.exit, ExitCode::Ok);
        let calls = h.calls.borrow();
        let verbs: Vec<&str> = calls.iter().map(|c| c.verb.as_str()).collect();
        assert_eq!(verbs, ["status", "plan", "setup.apply", "app.install"]);
        let given = calls[2].passphrase.as_ref().map(Secret::expose);
        assert_eq!((given, calls[2].tty), (Some("long enough"), false));
    }

    #[test]
    fn the_stdin_passphrase_is_one_line_without_its_end() {
        let line = |t: &str| read_first_line(&mut t.as_bytes());
        assert_eq!(line("a b c d e\r\nrest\n").unwrap(), "a b c d e");
        assert_eq!(line(" spaced  \n").unwrap(), " spaced  ");
        assert_eq!(line("no end").unwrap(), "no end");
        assert!(line("").is_err() && line("\n").is_err() && line(" \t \n").is_err());
        assert!(line(&"x".repeat(2000)).is_err());
    }

    #[test]
    fn setup_stops_on_no_or_a_cancelled_passphrase() {
        for (line, hidden) in [("n", vec![]), ("", vec![]), ("y", vec![])] {
            let h = mem();
            let mut person = Script {
                lines: vec!["", line],
                hidden,
                said: Vec::new(),
            };
            let r = setup_flow(&answers(), "run", &h, &not_run, &mut person)
                .ok()
                .unwrap();
            assert_eq!(r.exit, ExitCode::NeedsHuman);
            assert_eq!(r.envelope.ask_user.unwrap().run, "run");
            assert!(h.calls.borrow().iter().all(|c| c.verb != "setup.apply"));
        }
    }
}
