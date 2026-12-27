//! The marked block that tells Claude Code and Codex, in every session, that this Mac runs BoldOS. `boldos skill install`
//! puts it in the file each tool reads at the start of a session; `boldos skill remove` takes it out (`skill.rs`).
//!
//! The file is the owner's. BoldOS owns only the bytes between its two marker lines, the lines included. A new block goes
//! at the top: then no byte of the owner's text changes, a remove gives back the exact file, and the owner's own rules
//! are read last. Markers that do not pair up are refused, because then nobody can say which text is ours.

use std::io::ErrorKind;
use std::ops::Range;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// Each tool and its folder under `$HOME`. The folder is there once the tool has run. BoldOS never makes it.
pub const TOOLS: [(&str, &str); 2] = [("Claude Code", ".claude"), ("Codex", ".codex")];

const BEGIN: &str = "<!-- boldos:begin -->";
const END: &str = "<!-- boldos:end -->";

/// The block, both marker lines included. Under 1 KB: it is in the context of every session.
pub const BLOCK: &str = "\
<!-- boldos:begin -->
## This Mac runs BoldOS

BoldOS looks after this Mac through one command, `boldos` (`/usr/local/bin/boldos`). Read `boldos skill` before you change the Mac.

- Do not use `sudo`. Exit code 3 from `boldos` means that a person must act: give them its `run` line and wait.
- Before heavy work (a build, a test suite, a model load), ask `boldos room`. Then run it with `boldos slot run -- <command>`.
- A port is in use: `boldos ports <port>` names the program. Do not stop a program that you did not start.
- iOS tests: `boldos sim run -- <command>`. Never use a simulator that you find.
- A command that must stay up after your session: `boldos keep add <name> -- <command>`.
- Never start a browser on the owner's profile. `boldos browser run -- <command>` gives a temporary one.

`boldos skill install` wrote these lines. `boldos skill remove` deletes them.
<!-- boldos:end -->
";

/// Where the block is in `text`, or None. Err: the marker lines are not one pair.
fn find(text: &str) -> Result<Option<Range<usize>>, String> {
    let (mut begin, mut block, mut at) = (None, None, 0);
    for line in text.split_inclusive('\n') {
        let next = at + line.len();
        match (line.trim_end(), begin, &block) {
            (BEGIN, None, None) => begin = Some(at),
            (END, Some(b), None) => block = Some(b..next),
            (BEGIN | END, ..) => return Err(unpaired()),
            _ => {}
        }
        at = next;
    }
    match (begin, block) {
        (Some(_), None) => Err(unpaired()),
        (_, block) => Ok(block),
    }
}

fn unpaired() -> String {
    format!("the lines {BEGIN} and {END} are not one pair: repair or delete them by hand, then run again")
}

/// `text` with the current block: in place of an older one, else at the top.
fn with_block(text: &str) -> Result<String, String> {
    let at = find(text)?.unwrap_or(0..0);
    Ok([&text[..at.start], BLOCK, &text[at.end..]].concat())
}

/// `text` without the block, or None when it has none.
fn without_block(text: &str) -> Result<Option<String>, String> {
    Ok(find(text)?.map(|at| [&text[..at.start], &text[at.end..]].concat()))
}

/// An instructions file as it is now.
struct Now {
    text: String,
    mode: u32,
    link: bool,
}

/// None: there is no file. A link is read, never written.
fn read(path: &Path) -> Result<Option<Now>, String> {
    let at = |e: std::io::Error| format!("{}: {e}", path.display());
    let link = match std::fs::symlink_metadata(path) {
        Ok(m) => m.file_type().is_symlink(),
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(at(e)),
    };
    let (text, mode) = match std::fs::metadata(path) {
        Ok(m) if !m.is_file() => return Err(format!("{} is not a file", path.display())),
        Ok(m) => (
            std::fs::read_to_string(path).map_err(at)?,
            m.permissions().mode() & 0o7777,
        ),
        // A link to nothing.
        Err(e) if link && e.kind() == ErrorKind::NotFound => (String::new(), 0),
        Err(e) => return Err(at(e)),
    };
    Ok(Some(Now { text, mode, link }))
}

/// What one instructions file needs. Making it changes nothing.
#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    Write {
        path: PathBuf,
        text: String,
        mode: u32,
    },
    /// Already right.
    Nothing(PathBuf),
    /// A symlink: the owner changes the file it points at.
    ByHand(PathBuf),
}

/// Does the file have a block, of any release?
pub fn has_block(path: &Path) -> bool {
    matches!(read(path), Ok(Some(now)) if matches!(find(&now.text), Ok(Some(_))))
}

/// The step that puts the current block in `path`.
pub fn put(path: PathBuf) -> Result<Step, String> {
    let now = read(&path)?.unwrap_or(Now {
        text: String::new(),
        mode: 0o644,
        link: false,
    });
    let text = with_block(&now.text).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(match (text == now.text, now.link) {
        (true, _) => Step::Nothing(path),
        (false, true) => Step::ByHand(path),
        (false, false) => Step::Write {
            path,
            text,
            mode: now.mode,
        },
    })
}

/// The step that takes the block out of `path`. A file that is then empty stays: nobody recorded who made it.
pub fn take_out(path: PathBuf) -> Result<Step, String> {
    let Some(now) = read(&path)? else {
        return Ok(Step::Nothing(path));
    };
    let text = without_block(&now.text).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(match (text, now.link) {
        (None, _) => Step::Nothing(path),
        (Some(_), true) => Step::ByHand(path),
        (Some(text), false) => Step::Write {
            path,
            text,
            mode: now.mode,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_block_is_short_and_is_one_pair_of_markers() {
        assert!(BLOCK.len() < 1024, "{} bytes", BLOCK.len());
        assert_eq!(find(BLOCK), Ok(Some(0..BLOCK.len())));
    }

    #[test]
    fn only_the_bytes_between_the_markers_change() {
        // No newline at the end, a CRLF line, and the marker words inside a line are all the owner's.
        for own in [
            "",
            "# Mine\r\nno end",
            "see `<!-- boldos:begin -->` here\n\n\n",
        ] {
            let put = with_block(own).unwrap();
            assert_eq!(put, format!("{BLOCK}{own}"));
            assert_eq!(
                with_block(&put).unwrap(),
                put,
                "a second run changes nothing"
            );
            assert_eq!(without_block(&put).unwrap().as_deref(), Some(own));
            assert_eq!(without_block(own), Ok(None));
        }
        // An older block that the owner moved is replaced where it is.
        let old = format!("top\n{BEGIN}\nold words\n{END}\nend");
        assert_eq!(with_block(&old).unwrap(), format!("top\n{BLOCK}end"));
    }

    #[test]
    fn markers_that_are_not_one_pair_are_refused() {
        for bad in [
            format!("a\n{BEGIN}\nmine\n"),
            format!("{END}\nmine\n"),
            format!("{END}\n{BEGIN}\n"),
            format!("{BEGIN}\n{BEGIN}\n{END}\n"),
            format!("{BLOCK}{BLOCK}"),
        ] {
            assert!(
                with_block(&bad).is_err() && without_block(&bad).is_err(),
                "{bad}"
            );
        }
    }
}
