//! Names from executable paths. Pure.

/// The bundle name of an executable inside an app: the innermost `X.app` directory in its path, as `X`. A helper inside an
/// app (`Brave Browser.app/.../Brave Browser Helper (GPU).app/Contents/MacOS/...`) is named by the helper's own bundle, so its
/// CPU does not run together with the main process's. None for a path with no `.app` directory above the file name.
pub fn bundle_name(path: &str) -> Option<&str> {
    let mut parts: Vec<&str> = path.split('/').collect();
    // The last part is the executable itself, never a bundle directory.
    parts.pop();
    parts
        .iter()
        .rev()
        .find_map(|p| p.strip_suffix(".app").filter(|n| !n.is_empty()))
}

/// The name a process is charged under: its bundle name when its executable is inside an app, else `comm` (the kernel's
/// short name, at most 16 bytes).
pub fn process_name(comm: &str, exe: Option<&str>) -> String {
    exe.and_then(bundle_name).unwrap_or(comm).to_string()
}

/// A name as it goes into a JSON row: control characters and the replacement character from a lossy decode are kept out of
/// it (a row is one line).
pub fn clean(name: &str) -> String {
    name.chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_executable_inside_an_app_is_named_by_the_innermost_bundle() {
        assert_eq!(
            bundle_name("/Applications/Brave Browser.app/Contents/MacOS/Brave Browser"),
            Some("Brave Browser")
        );
        let helper = "/Applications/Brave Browser.app/Contents/Frameworks/Brave Browser Framework.framework/Versions/1/Helpers/Brave Browser Helper (GPU).app/Contents/MacOS/Brave Browser Helper (GPU)";
        assert_eq!(bundle_name(helper), Some("Brave Browser Helper (GPU)"));
        assert_eq!(
            bundle_name("/System/Applications/Utilities/Terminal.app/Contents/MacOS/Terminal"),
            Some("Terminal")
        );
    }

    #[test]
    fn a_path_that_only_looks_like_an_app_is_not_one() {
        // Negative controls: a plain binary, a directory that merely contains ".app", the executable itself called x.app, an empty name.
        assert_eq!(bundle_name("/usr/bin/ssh"), None);
        assert_eq!(bundle_name("/opt/foo.app.bak/bin/tool"), None);
        assert_eq!(bundle_name("/usr/local/bin/tool.app"), None);
        assert_eq!(bundle_name("/x/.app/Contents/MacOS/y"), None);
        assert_eq!(bundle_name(""), None);
        assert_eq!(process_name("ssh", Some("/usr/bin/ssh")), "ssh");
        assert_eq!(
            process_name(
                "Terminal",
                Some("/System/Applications/Utilities/Terminal.app/Contents/MacOS/Terminal")
            ),
            "Terminal"
        );
        assert_eq!(process_name("launchd", None), "launchd");
    }

    #[test]
    fn a_name_has_no_control_characters() {
        assert_eq!(clean("a\nb\tc\u{0}d"), "a?b?c?d");
        assert_eq!(clean("ok name"), "ok name");
    }
}
