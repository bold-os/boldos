//! BoldOS.app: the executable inside `/Applications/BoldOS.app`. A click on the icon (Finder, Dock, Launchpad,
//! Spotlight) opens the dashboard in the person's browser, signed in. It asks `boldos dashboard link --json` for a
//! one-time link (one use, 15 minutes) and hands it to `/usr/bin/open`, then exits. When no link can be had (the
//! person is not the owner, helperd is down, BoldOS is half removed) it opens the sign-in page, which takes the
//! approval passphrase. So Door A needs no Terminal step to reach the dashboard again.
//!
//! The bundle also gives BoldOS its icon where macOS shows apps: the Dock, Launchpad, Spotlight, and Login Items,
//! where the launchd plists name it in `AssociatedBundleIdentifiers`. `scripts/release/build-pkg` assembles it
//! (Info.plist from `scripts/release/app/Info.plist.in`, `Assets.car` compiled from `assets/icon/AppIcon.icon`).
//!
//! `BOLD_APP_PRINT=1` prints the URL instead of opening it: tests use it, and an agent's shell must never start a
//! browser. `BOLD_TEST_APP_CLI` replaces `/usr/local/bin/boldos` (tests only).

use std::process::{Command, ExitCode};

const CLI: &str = bold_proto::paths::CLI_LINK;
/// The dashboard's own address: its sign-in page when opened without a link.
const SIGN_IN: &str = bold_proto::paths::DASHBOARD_URL;

/// The link in a `dashboard.link` answer, only when the verb succeeded and the URL is the dashboard on this Mac.
fn url_from(text: &str) -> Option<String> {
    let v = bold_proto::json::parse(text.trim()).ok()?;
    if v.get("ok")?.as_bool()? {
        let url = v.get("data")?.str_of("url")?;
        let local = ["http://localhost:", "http://127.0.0.1:"]
            .iter()
            .any(|p| url.starts_with(p));
        let clean = !url.chars().any(|c| c.is_whitespace() || c.is_control());
        if local && clean {
            return Some(url);
        }
    }
    None
}

fn target(cli: &str) -> String {
    Command::new(cli)
        .args(["dashboard", "link", "--json"])
        .output()
        .ok()
        .and_then(|o| url_from(&String::from_utf8_lossy(&o.stdout)))
        .unwrap_or_else(|| SIGN_IN.to_string())
}

fn main() -> ExitCode {
    let cli = std::env::var("BOLD_TEST_APP_CLI").unwrap_or_else(|_| CLI.to_string());
    let url = target(&cli);
    if std::env::var("BOLD_APP_PRINT").as_deref() == Ok("1") {
        bold_proto::outln!("{url}");
        return ExitCode::SUCCESS;
    }
    match Command::new("/usr/bin/open").arg(&url).status() {
        Ok(s) if s.success() => ExitCode::SUCCESS,
        _ => ExitCode::FAILURE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_link_answer_gives_its_url() {
        let t = r#"{"v":1,"action":"dashboard.link","ok":true,"data":{"url":"http://localhost:8480/#claim=abc","kind":"link"}}"#;
        assert_eq!(
            url_from(t).as_deref(),
            Some("http://localhost:8480/#claim=abc")
        );
    }

    #[test]
    fn a_refusal_or_a_foreign_url_gives_nothing() {
        assert_eq!(url_from(r#"{"ok":false,"error":"refused"}"#), None);
        assert_eq!(
            url_from(r#"{"ok":true,"data":{"url":"https://evil.example/"}}"#),
            None
        );
        assert_eq!(
            url_from(r#"{"ok":true,"data":{"url":"http://localhost:8480/ x"}}"#),
            None
        );
        assert_eq!(url_from("not json"), None);
        assert_eq!(url_from(""), None);
    }

    #[test]
    fn no_cli_falls_back_to_the_sign_in_page() {
        assert_eq!(target("/nonexistent/boldos"), SIGN_IN);
    }
}
