//! `sudo boldos approval ok <id>`: what the person sees before the yes. The program that asked for the approval also gave
//! the person the line to type, and it can describe the action wrongly. So the CLI shows the record helperd holds, by
//! its id, and asks. helperd binds the approval to exactly that record. A delegate has no terminal and is not asked.

use crate::helper::{self, Helper, HelperError};
use crate::plain_text;
use crate::prompt::Human;
use bold_proto::envelope::Response;
use bold_proto::json::{self, obj, Value};
use bold_proto::ExitCode;

/// A longer value is cut, so it cannot push the action off the screen.
const VALUE_MAX: usize = 300;

/// Show the approval and ask. `Ok(true)`: the person said yes, or no such approval waits and helperd's answer says why.
/// `Err`: the record could not be read, so there is nothing to agree to.
pub fn confirm(
    id: &str,
    helper: &dyn Helper,
    human: &mut dyn Human,
) -> Result<bool, Box<Result<Response, HelperError>>> {
    let list = helper.call(&helper::request("approval", obj(vec![])));
    let data = match &list {
        Ok(r) if r.exit == ExitCode::Ok => r.envelope.data.as_ref(),
        _ => return Err(Box::new(list)),
    };
    let has = |a: &Value, k: &str, want: &str| a.str_of(k).as_deref() == Some(want);
    let waiting = data
        .into_iter()
        .flat_map(|d| d.items("approvals"))
        .find(|a| has(a, "id", id) && has(a, "state", "pending"));
    let Some(a) = waiting else { return Ok(true) };
    for l in words(a) {
        human.say(&plain_text(&l));
    }
    let q = format!("Approve {}? [y/N] ", a.str_of("verb").unwrap_or_default());
    Ok(human
        .ask(&plain_text(&q))
        .is_some_and(|x| matches!(x.trim(), "y" | "Y" | "yes")))
}

fn words(a: &Value) -> Vec<String> {
    let f = |k: &str| a.str_of(k).unwrap_or_default();
    let by = match f("class").as_str() {
        "owner" => "a program that runs as you (it can be an agent)".to_string(),
        "web" => "the dashboard".to_string(),
        c => c.to_string(),
    };
    let mut out = vec![
        format!("This waits for your approval ({}):", f("id")),
        format!("  action: {}", f("verb")),
    ];
    match json::parse(&f("args")) {
        Ok(Value::Obj(args)) => {
            for (k, v) in &args {
                let v = v
                    .as_str()
                    .map_or_else(|| json::to_string(v), str::to_string);
                out.push(format!("  {k}: {}", cut(&v)));
            }
        }
        _ => out.push(format!("  arguments: {}", cut(&f("args")))),
    }
    let modules: Vec<&str> = a.items("modules").filter_map(Value::as_str).collect();
    if !modules.is_empty() {
        out.push(format!("  changes the modules: {}", modules.join(", ")));
    }
    out.push(format!("  asked by: {by}"));
    out.push(format!("  until: {}", f("expires")));
    out
}

fn cut(v: &str) -> String {
    if v.chars().count() <= VALUE_MAX {
        return v.to_string();
    }
    let head: String = v.chars().take(VALUE_MAX).collect();
    format!("{head}... (cut: {} characters)", v.chars().count())
}

#[cfg(test)]
mod tests {
    use super::*;
    use bold_proto::envelope::{Envelope, Request};

    struct List(ExitCode, &'static str);

    impl Helper for List {
        fn call(&self, req: &Request) -> Result<Response, HelperError> {
            assert_eq!(req.verb, "approval", "the preview only reads");
            let mut envelope = Envelope::new("approval", self.0 == ExitCode::Ok);
            envelope.data = json::parse(self.1).ok();
            Ok(Response {
                id: String::new(),
                exit: self.0,
                envelope,
            })
        }
    }

    struct Person(&'static str, Vec<String>);

    impl Human for Person {
        fn say(&mut self, text: &str) {
            self.1.push(text.to_string());
        }
        fn ask(&mut self, prompt: &str) -> Option<String> {
            self.1.push(prompt.to_string());
            (!self.0.is_empty()).then(|| self.0.to_string())
        }
        fn ask_hidden(&mut self, _: &str) -> Option<String> {
            None
        }
    }

    const TWO: &str = r#"{"approvals":[
        {"id":"a_1","verb":"prefs.set","args":"{\"key\":\"x\"}","class":"web","state":"pending","expires":"t"},
        {"id":"a_2","verb":"app.remove","args":"{\"app\":\"mes\\u001b[2K\",\"purge\":true}","modules":["boot"],"class":"owner","state":"pending","expires":"t"},
        {"id":"a_3","verb":"apply","args":"{}","class":"owner","state":"used","expires":"t"}]}"#;

    #[test]
    fn the_person_sees_the_record_and_only_a_yes_approves() {
        let list = List(ExitCode::Ok, TWO);
        for (answer, yes) in [
            ("y", true),
            ("yes", true),
            ("n", false),
            ("", false),
            ("ok", false),
        ] {
            let mut p = Person(answer, vec![]);
            assert_eq!(confirm("a_2", &list, &mut p).ok(), Some(yes), "{answer}");
            let text = p.1.join("\n");
            for want in [
                "action: app.remove",
                "app: mes",
                "purge: true",
                "modules: boot",
                "runs as you",
            ] {
                assert!(text.contains(want), "{want}: {text}");
            }
            assert!(p.1.last().unwrap().starts_with("Approve app.remove?"));
            assert!(
                !text.contains('\u{1b}') && !text.contains("prefs.set"),
                "{text}"
            );
        }
    }

    #[test]
    fn nothing_to_show_asks_nothing_and_a_failed_read_approves_nothing() {
        // Unknown or used: helperd refuses it, with its own words.
        for id in ["a_9", "a_3"] {
            let mut p = Person("n", vec![]);
            assert_eq!(
                confirm(id, &List(ExitCode::Ok, TWO), &mut p).ok(),
                Some(true)
            );
            assert!(p.1.is_empty());
        }
        let mut p = Person("y", vec![]);
        assert!(confirm("a_2", &List(ExitCode::Internal, TWO), &mut p).is_err());
    }

    #[test]
    fn a_long_value_cannot_push_the_action_away() {
        assert_eq!(cut("short"), "short");
        let long = cut(&"x".repeat(VALUE_MAX + 1));
        assert!(long.len() < VALUE_MAX + 40 && long.contains("cut: 301"));
    }
}
