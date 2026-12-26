//! The one plist shape of a LaunchAgent in the owner's session: an app's session agent, a package's session row (both
//! `bold-helperd` `appagent.rs`) and a command that `boldos keep` runs.

/// Text for a plist `<string>`.
pub fn xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// The text of an XML `<string>` (the inverse of `xml`).
pub fn unxml(s: &str) -> String {
    s.replace("&quot;", "\"")
        .replace("&gt;", ">")
        .replace("&lt;", "<")
        .replace("&amp;", "&")
}

/// The exit code of `launchctl print gui/<uid>/<label>` when the session is there and has no such service.
pub const NO_SUCH_SERVICE: i32 = 113;

/// Is this exit code of `launchctl print gui/<uid>/<label>` the answer for an owner who is not logged in at the screen?
/// 125 when the owner has any process, for example an ssh login (macOS 27.3, 2026-12-24, asked by the owner and by
/// root); 112 when there is none.
pub fn no_session(code: i32) -> bool {
    matches!(code, 112 | 125)
}

/// Aqua only (it needs the login session), started at the login. `always`: started again whenever it ends, else only
/// after a failure. `extra`: more keys, already XML.
pub fn render(
    label: &str,
    argv: &[String],
    env: &[(String, String)],
    extra: &str,
    always: bool,
) -> String {
    let argv: String = argv
        .iter()
        .map(|a| format!("    <string>{}</string>\n", xml(a)))
        .collect();
    let env: String = env
        .iter()
        .map(|(k, v)| format!("    <key>{}</key><string>{}</string>\n", xml(k), xml(v)))
        .collect();
    let keep = if always {
        "<true/>"
    } else {
        "\n  <dict>\n    <key>SuccessfulExit</key><false/>\n  </dict>"
    };
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{label}</string>
  <key>ProgramArguments</key>
  <array>
{argv}  </array>
  <key>EnvironmentVariables</key>
  <dict>
{env}  </dict>
{extra}  <key>LimitLoadToSessionType</key><string>Aqua</string>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key>{keep}
  <key>ThrottleInterval</key><integer>10</integer>
</dict>
</plist>
"#,
        label = xml(label),
    )
}
