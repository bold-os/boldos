//! `boldos skill install`: copy the compiled-in skill to the invoking user's home, for Claude Code
//! (`~/.claude/skills/boldos/`) and for other agents (`~/.agents/skills/boldos/`), and put the BoldOS block in the
//! instructions that Claude Code and Codex read in every session (`agent_note.rs`). `boldos skill remove` undoes both.
//!
//! They run as the person who typed them, never as root: a skill written as root into a home would be a root-owned
//! file in a user's agent tree, and under `sudo` `HOME` may still name the user. So they refuse uid 0 and any
//! `sudo` environment. An install writes only the files it ships, replaces a file only when its text differs, never
//! follows a symlink at a file it would write, and leaves every other file in those directories alone. It makes no
//! folder for a tool that is not there (`~/.claude`, `~/.codex`).

use crate::agent_note::{self, Step};
use bold_proto::envelope::Envelope;
use bold_proto::json::{self, arr, obj, s, Value};
use bold_proto::sha256::{hex, sha256};
use bold_proto::ExitCode;
use std::io::Write;
use std::path::{Path, PathBuf};

/// The skill directories under `$HOME`, relative.
pub const TARGETS: [&str; 2] = [".claude/skills/boldos", ".agents/skills/boldos"];
/// Beside the skill: `<sha256>  <file>` for each file as it was written. The text changes with each release, and a
/// remove by a later release must still know it as ours.
const RECEIPT: &str = ".installed";

/// What an install did, paths in the order written.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Installed {
    pub written: Vec<PathBuf>,
    pub unchanged: Vec<PathBuf>,
    /// Instructions files that are symlinks: the person pastes the block.
    pub paste: Vec<PathBuf>,
    /// Tools with no folder in this home: nothing is written for them.
    pub absent: Vec<&'static str>,
}

/// What a remove did. `left`: a path that may still hold BoldOS text, and why it stays.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Removed {
    pub removed: Vec<PathBuf>,
    pub left: Vec<(PathBuf, String)>,
}

/// Why this process may not write to a home, or None. `uid` is the real uid.
pub fn refusal(uid: u32, sudo: bool) -> Option<&'static str> {
    match (uid, sudo) {
        (0, _) => Some("boldos skill install and remove change your own home and do not run as root: run it without sudo"),
        (_, true) => Some("boldos skill install and remove do not run under sudo: run it as yourself"),
        _ => None,
    }
}

fn write_one(path: &Path, text: &str) -> Result<bool, String> {
    let at = |e: std::io::Error| format!("{}: {e}", path.display());
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_symlink() => {
            return Err(format!(
                "{} is a symlink; remove it and run again",
                path.display()
            ))
        }
        Ok(m) if !m.is_file() => return Err(format!("{} is not a file", path.display())),
        Ok(_) if std::fs::read_to_string(path).is_ok_and(|old| old == text) => return Ok(false),
        Ok(_) | Err(_) => {}
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(at)?;
    }
    // Write beside it, then rename: a reader never sees half a file.
    bold_proto::fsx::write_atomic(path, text.as_bytes(), 0o644, true).map_err(at)?;
    Ok(true)
}

fn check_home(home: &Path) -> Result<(), String> {
    if home.is_absolute() {
        Ok(())
    } else {
        Err("HOME is not set to an absolute path".to_string())
    }
}

fn receipt_line(rel: &str, text: &[u8]) -> String {
    format!("{}  {rel}\n", hex(&sha256(text)))
}

/// Write every `(relative path, text)` file under each target of `home`, then the block. The instructions files are
/// judged first: one that is refused stops the install before anything is written.
pub fn install(home: &Path, files: &[(&str, &str)]) -> Result<Installed, String> {
    check_home(home)?;
    if let Some((bad, _)) = files.iter().find(|(r, _)| !bold_proto::ident::rel_ok(r)) {
        return Err(format!("internal: bad skill file name {bad}"));
    }
    let mut report = Installed::default();
    let mut steps = Vec::new();
    for (tool, dir, file) in agent_note::TOOLS {
        if home.join(dir).is_dir() {
            steps.push(agent_note::put(home.join(dir).join(file))?);
        } else {
            report.absent.push(tool);
        }
    }
    let receipt: String = files
        .iter()
        .map(|(rel, text)| receipt_line(rel, text.as_bytes()))
        .collect();
    for target in TARGETS {
        if target.starts_with(".claude/") && !home.join(".claude").is_dir() {
            continue;
        }
        let dir = home.join(target);
        for (rel, text) in files {
            let path = dir.join(rel);
            if write_one(&path, text)? {
                report.written.push(path);
            } else {
                report.unchanged.push(path);
            }
        }
        write_one(&dir.join(RECEIPT), &receipt)?;
    }
    for step in steps {
        match step {
            Step::Write { path, text, mode } => {
                write_note(&path, &text, mode)?;
                report.written.push(path);
            }
            Step::Nothing(path) => report.unchanged.push(path),
            Step::ByHand(path) => report.paste.push(path),
        }
    }
    Ok(report)
}

fn write_note(path: &Path, text: &str, mode: u32) -> Result<(), String> {
    bold_proto::fsx::write_atomic(path, text.as_bytes(), mode, true)
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// Delete each skill file whose text is ours (this release's, or the one the receipt names) and the block. A file with
/// another text stays, and so does a folder that is not empty. What stays does not stop the rest.
pub fn remove(home: &Path, files: &[(&str, &str)]) -> Result<Removed, String> {
    check_home(home)?;
    let mut report = Removed::default();
    for target in TARGETS {
        let dir = home.join(target);
        let receipt = match regular(&dir.join(RECEIPT)) {
            Ok(Some(old)) => String::from_utf8_lossy(&old).into_owned(),
            _ => String::new(),
        };
        let left_before = report.left.len();
        for (rel, text) in files {
            let path = dir.join(rel);
            let why = match regular(&path) {
                Ok(None) => continue,
                Ok(Some(old))
                    if old == text.as_bytes() || receipt.contains(&receipt_line(rel, &old)) =>
                {
                    match std::fs::remove_file(&path) {
                        Ok(()) => {
                            report.removed.push(path);
                            continue;
                        }
                        Err(e) => e.to_string(),
                    }
                }
                Ok(Some(_)) => "its text is not one that this BoldOS knows as its own (it was changed, or an older release wrote it)".to_string(),
                Err(why) => why,
            };
            report.left.push((path, why));
        }
        if !receipt.is_empty() && report.left.len() == left_before {
            let _ = std::fs::remove_file(dir.join(RECEIPT));
        }
        // Only an empty folder goes.
        for (rel, _) in files {
            if let Some(sub) = Path::new(rel).parent().filter(|p| *p != Path::new("")) {
                let _ = std::fs::remove_dir(dir.join(sub));
            }
        }
        let _ = std::fs::remove_dir(&dir);
    }
    for (_, dir, file) in agent_note::TOOLS {
        let path = home.join(dir).join(file);
        match agent_note::take_out(path.clone()) {
            Ok(Step::Nothing(_)) => {}
            Ok(Step::ByHand(_)) => report.left.push((
                path,
                "it is a symlink: delete the BoldOS block in the file it points at".to_string(),
            )),
            Ok(Step::Write { text, mode, .. }) => match write_note(&path, &text, mode) {
                Ok(()) => report.removed.push(path),
                Err(why) => report.left.push((path, why)),
            },
            Err(why) => report.left.push((path, why)),
        }
    }
    Ok(report)
}

/// The bytes of a regular file. None: there is none. Err: it is a link or another kind, or it cannot be read.
fn regular(path: &Path) -> Result<Option<Vec<u8>>, String> {
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
        Ok(m) if !m.is_file() => Err("it is a symlink or not a file".to_string()),
        Ok(_) => std::fs::read(path).map(Some).map_err(|e| e.to_string()),
    }
}

fn paths(list: &[PathBuf]) -> Value {
    arr(list.iter().map(|p| s(&p.to_string_lossy())).collect())
}

impl Installed {
    fn data(&self) -> Value {
        let mut d = obj(vec![
            ("written", paths(&self.written)),
            ("unchanged", paths(&self.unchanged)),
            ("absent", arr(self.absent.iter().map(|t| s(t)).collect())),
        ]);
        if !self.paste.is_empty() {
            d.set("paste", paths(&self.paste));
            d.set("block", s(agent_note::BLOCK));
        }
        d
    }

    fn text(&self) -> String {
        let mut t = String::new();
        for p in &self.written {
            t += &format!("wrote {}\n", p.display());
        }
        for p in &self.unchanged {
            t += &format!("unchanged {}\n", p.display());
        }
        for tool in &self.absent {
            t += &format!("{tool} has no folder here: nothing is written for it. Run boldos skill install again after you install it.\n");
        }
        for p in &self.paste {
            t += &format!("{} is a symlink: BoldOS does not change it. Paste these lines into the file it points at:\n\n{}\n", p.display(), agent_note::BLOCK);
        }
        t
    }
}

impl Removed {
    fn data(&self) -> Value {
        let left = |(p, why): &(PathBuf, String)| {
            obj(vec![("path", s(&p.to_string_lossy())), ("why", s(why))])
        };
        obj(vec![
            ("removed", paths(&self.removed)),
            ("left", arr(self.left.iter().map(left).collect())),
        ])
    }

    fn text(&self) -> String {
        let mut t = String::new();
        for p in &self.removed {
            t += &format!("removed BoldOS from {}\n", p.display());
        }
        for (p, why) in &self.left {
            t += &format!("left {}: {why}\n", p.display());
        }
        if t.is_empty() {
            t += "nothing to remove\n";
        }
        t
    }
}

/// `boldos skill install|remove`, as the invoking user.
pub fn cmd(
    install_it: bool,
    files: &[(&str, &str)],
    json_mode: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let sudo = std::env::var_os("SUDO_USER").is_some() || std::env::var_os("SUDO_UID").is_some();
    let result = match refusal(nix::unistd::getuid().as_raw(), sudo) {
        Some(why) => Err((ExitCode::RefusedByPolicy, why.to_string())),
        None => match std::env::var_os("HOME").map(PathBuf::from) {
            None => Err((ExitCode::Usage, "HOME is not set".to_string())),
            Some(home) if install_it => install(&home, files)
                .map(|r| (!r.written.is_empty(), r.data(), r.text()))
                .map_err(|e| (ExitCode::Internal, e)),
            Some(home) => remove(&home, files)
                .map(|r| (!r.removed.is_empty(), r.data(), r.text()))
                .map_err(|e| (ExitCode::Internal, e)),
        },
    };
    let mut e = Envelope::new(
        if install_it {
            "skill.install"
        } else {
            "skill.remove"
        },
        result.is_ok(),
    );
    let code = match result {
        Ok((changed, data, text)) => {
            e.changed = changed;
            e.data = Some(data);
            if !json_mode {
                let _ = write!(out, "{text}");
            }
            0
        }
        Err((code, why)) => {
            if !json_mode {
                let _ = writeln!(err, "boldos: {why}");
            }
            e.error = Some(why);
            code.code()
        }
    };
    if json_mode {
        let _ = writeln!(out, "{}", json::to_string(&e.to_json()));
    }
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("boldos-skill-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    const FILES: [(&str, &str); 2] = [("SKILL.md", "one\n"), ("references/a.md", "two\n")];

    #[test]
    fn root_and_sudo_are_refused_a_user_is_not() {
        assert!(refusal(0, false).is_some());
        assert!(refusal(501, true).is_some());
        assert!(refusal(501, false).is_none());
    }

    #[test]
    fn it_writes_both_targets_is_idempotent_and_touches_only_its_files() {
        let home = tmp("w");
        let other = home.join(".claude/skills/boldos/mine.md");
        std::fs::create_dir_all(other.parent().unwrap()).unwrap();
        std::fs::write(&other, "keep me").unwrap();
        let r = install(&home, &FILES).unwrap();
        assert_eq!(r.written.len(), 5, "two files twice, and CLAUDE.md");
        assert!(r.unchanged.is_empty());
        for t in TARGETS {
            assert_eq!(
                std::fs::read_to_string(home.join(t).join("references/a.md")).unwrap(),
                "two\n"
            );
        }
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "keep me");
        // Again: nothing written. A changed file of ours is replaced; a leftover temp file never remains.
        let again = install(&home, &FILES).unwrap();
        assert!(again.written.is_empty() && again.unchanged.len() == 5);
        std::fs::write(home.join(".agents/skills/boldos/SKILL.md"), "old").unwrap();
        let fixed = install(&home, &FILES).unwrap();
        assert_eq!(fixed.written, [home.join(".agents/skills/boldos/SKILL.md")]);
        let left: Vec<_> = std::fs::read_dir(home.join(".agents/skills/boldos"))
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(left.is_empty(), "no temp file is left: {left:?}");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A home with both tools, and the text of a file in it.
    fn with_tools(tag: &str) -> (PathBuf, impl Fn(&str) -> String) {
        let home = tmp(tag);
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        std::fs::create_dir_all(home.join(".codex")).unwrap();
        let base = home.clone();
        (home, move |rel: &str| {
            std::fs::read_to_string(base.join(rel)).unwrap()
        })
    }

    #[test]
    fn the_block_goes_only_to_a_tool_that_is_there_and_keeps_the_owners_text_and_mode() {
        use std::os::unix::fs::PermissionsExt;
        let (home, text) = with_tools("n");
        std::fs::remove_dir(home.join(".codex")).unwrap();
        let mine = home.join(".claude/CLAUDE.md");
        std::fs::write(&mine, "# Mine").unwrap();
        std::fs::set_permissions(&mine, std::fs::Permissions::from_mode(0o600)).unwrap();
        let r = install(&home, &FILES).unwrap();
        assert_eq!(r.absent, ["Codex"]);
        assert!(r.written.contains(&mine) && !home.join(".codex").exists());
        assert_eq!(
            text(".claude/CLAUDE.md"),
            format!("{}# Mine", agent_note::BLOCK)
        );
        let mode = std::fs::metadata(&mine).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(install(&home, &FILES).unwrap().written.is_empty());
        // No Claude Code either: its folder is not made for the skill.
        std::fs::remove_dir_all(home.join(".claude")).unwrap();
        assert_eq!(install(&home, &FILES).unwrap().absent.len(), 2);
        assert!(!home.join(".claude").exists());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn a_linked_instructions_file_is_the_owners_to_change_and_a_broken_block_stops_the_install() {
        let (home, text) = with_tools("d");
        std::fs::write(home.join("dotfile"), "mine").unwrap();
        std::os::unix::fs::symlink(home.join("dotfile"), home.join(".claude/CLAUDE.md")).unwrap();
        let r = install(&home, &FILES).unwrap();
        assert_eq!(r.paste, [home.join(".claude/CLAUDE.md")]);
        assert!(r.text().contains(agent_note::BLOCK) && r.written.len() == 5);
        assert_eq!(text("dotfile"), "mine");
        // Pasted: nothing more to say. A remove leaves it and says so.
        std::fs::write(home.join("dotfile"), format!("mine\n{}", agent_note::BLOCK)).unwrap();
        assert!(install(&home, &FILES).unwrap().paste.is_empty());
        let r = remove(&home, &FILES).unwrap();
        assert_eq!(r.left.len(), 1, "{:?}", r.left);
        assert!(text("dotfile").contains(agent_note::BLOCK));
        // Half a block: refused before a file is written.
        std::fs::write(home.join(".codex/AGENTS.md"), "<!-- boldos:begin -->\nmine").unwrap();
        assert!(install(&home, &FILES).is_err());
        assert!(!home.join(".claude/skills/boldos").exists());
        assert_eq!(text(".codex/AGENTS.md"), "<!-- boldos:begin -->\nmine");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn a_remove_deletes_only_text_that_boldos_wrote_also_that_of_an_older_release() {
        let (home, text) = with_tools("r");
        std::fs::write(home.join(".codex/AGENTS.md"), "mine\n").unwrap();
        install(
            &home,
            &[("SKILL.md", "older\n"), ("references/a.md", "older\n")],
        )
        .unwrap();
        std::fs::write(
            home.join(".agents/skills/boldos/references/a.md"),
            "changed",
        )
        .unwrap();
        let r = remove(&home, &FILES).unwrap();
        assert!(!home.join(".claude/skills/boldos").exists());
        assert!(!home.join(".agents/skills/boldos/SKILL.md").exists());
        assert_eq!(text(".agents/skills/boldos/references/a.md"), "changed");
        assert_eq!(r.left.len(), 1, "{:?}", r.left);
        assert_eq!(text(".codex/AGENTS.md"), "mine\n");
        // The file that only held the block is empty, and stays.
        assert_eq!(text(".claude/CLAUDE.md"), "");
        assert_eq!(remove(&home, &FILES).unwrap().removed, [] as [PathBuf; 0]);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn a_symlink_at_a_target_file_is_never_written_through() {
        let home = tmp("l");
        let victim = home.join("victim");
        std::fs::write(&victim, "precious").unwrap();
        let dir = home.join(".claude/skills/boldos");
        std::fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink(&victim, dir.join("SKILL.md")).unwrap();
        assert!(install(&home, &FILES).unwrap_err().contains("symlink"));
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "precious");
        assert!(install(Path::new("relative"), &FILES).is_err());
        let _ = std::fs::remove_dir_all(&home);
    }
}
