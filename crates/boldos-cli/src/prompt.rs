//! Talking to the person at the terminal: `/dev/tty`, never stdout (stdout holds only JSON). The hidden prompt
//! uses `/bin/stty` (no crate, no unsafe): it saves the mode with `stty -g`, turns off echo, line mode and
//! signal keys, reads byte by byte, and puts the saved mode back on every path. With signal keys off, Ctrl-C
//! arrives as a byte, so it cancels the prompt and the mode is restored. A SIGTERM, SIGHUP or SIGKILL during the
//! prompt kills this process before `Restore` runs (there is no safe signal handler in std), so a guard child
//! (`/bin/sh`, `TTY_GUARD`) waits for this pid to end and then puts the saved mode back. On a normal return
//! `Restore` restores the mode itself and stops the guard.

use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::process::{Child, Command, Stdio};

/// The guard child: ignore the terminal's signals, wait while this pid lives, then put the saved mode back on the
/// terminal it holds as stdin. `$1` is our pid, `$2` the `stty -g` mode. It never reads the terminal.
const TTY_GUARD: &str =
    "trap '' HUP INT TERM; while kill -0 \"$1\" 2>/dev/null; do sleep 0.2; done; /bin/stty \"$2\"";

/// What the setup flow needs from a person. The real one is `Tty`; the tests use a script.
pub trait Human {
    fn say(&mut self, text: &str);
    /// One visible line, without the newline. `None` at end of input.
    fn ask(&mut self, prompt: &str) -> Option<String>;
    /// One hidden line. `None` when the person cancels (Ctrl-C, Ctrl-D on an empty line) or input ends.
    fn ask_hidden(&mut self, prompt: &str) -> Option<String>;
}

pub struct Tty {
    file: File,
}

impl Tty {
    pub fn open() -> io::Result<Tty> {
        Ok(Tty {
            file: OpenOptions::new().read(true).write(true).open("/dev/tty")?,
        })
    }

    /// Start the guard child for `saved` (`TTY_GUARD`), with the terminal as its stdin.
    fn guard(&self, saved: &str) -> Option<Child> {
        Command::new("/bin/sh")
            .args([
                "-c",
                TTY_GUARD,
                "boldos-tty-guard",
                &std::process::id().to_string(),
                saved,
            ])
            .stdin(Stdio::from(self.file.try_clone().ok()?))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()
    }

    fn stty(&self, args: &[&str]) -> io::Result<String> {
        let out = Command::new("/bin/stty")
            .args(args)
            .stdin(Stdio::from(self.file.try_clone()?))
            .stderr(Stdio::null())
            .output()?;
        if !out.status.success() {
            return Err(io::Error::other("stty failed"));
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }
}

/// Puts the saved terminal mode back when dropped: on return, on error and on a panic.
struct Restore<'a> {
    tty: &'a Tty,
    saved: String,
    guard: Option<Child>,
}

impl Drop for Restore<'_> {
    fn drop(&mut self) {
        if self.tty.stty(&[&self.saved]).is_err() {
            let _ = self.tty.stty(&["echo", "icanon", "isig"]);
        }
        if let Some(mut g) = self.guard.take() {
            let _ = g.kill();
            let _ = g.wait();
        }
    }
}

impl Human for Tty {
    fn say(&mut self, text: &str) {
        let _ = writeln!(self.file, "{text}");
    }

    fn ask(&mut self, prompt: &str) -> Option<String> {
        let _ = write!(self.file, "{prompt}");
        let _ = self.file.flush();
        let mut line = String::new();
        let mut r = BufReader::new(self.file.try_clone().ok()?);
        match r.read_line(&mut line) {
            Ok(0) | Err(_) => None,
            Ok(_) => Some(line.trim_end_matches(['\n', '\r']).to_string()),
        }
    }

    fn ask_hidden(&mut self, prompt: &str) -> Option<String> {
        let saved = self.stty(&["-g"]).ok()?;
        // Best effort: without a guard the prompt still works, as before.
        let guard = self.guard(&saved);
        let _restore = Restore {
            tty: self,
            saved,
            guard,
        };
        self.stty(&["-echo", "-icanon", "-isig", "min", "1", "time", "0"])
            .ok()?;
        let mut w = self.file.try_clone().ok()?;
        let _ = write!(w, "{prompt}");
        let _ = w.flush();
        let mut r = self.file.try_clone().ok()?;
        let mut buf = Vec::new();
        let mut byte = [0u8; 1];
        let got = loop {
            match r.read(&mut byte) {
                Ok(1) => match edit(&mut buf, byte[0]) {
                    Edit::More => {}
                    Edit::Done => break String::from_utf8(std::mem::take(&mut buf)).ok(),
                    Edit::Cancel => break None,
                },
                _ => break None,
            }
        };
        // Wipe the bytes we held; the String the caller gets is theirs to drop.
        buf.iter_mut().for_each(|b| *b = 0);
        let _ = writeln!(w);
        got
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Edit {
    More,
    Done,
    Cancel,
}

/// One key of a hidden line. Pure: Enter ends it, Backspace drops a character, Ctrl-U clears the line,
/// Ctrl-C cancels, Ctrl-D cancels on an empty line, other control bytes are ignored.
pub fn edit(buf: &mut Vec<u8>, b: u8) -> Edit {
    match b {
        b'\r' | b'\n' => Edit::Done,
        0x03 => Edit::Cancel,
        0x04 if buf.is_empty() => Edit::Cancel,
        0x7f | 0x08 => {
            // Drop one UTF-8 character: its continuation bytes, then its lead byte.
            while buf.last().is_some_and(|c| c & 0xc0 == 0x80) {
                buf.pop();
            }
            buf.pop();
            Edit::More
        }
        0x15 => {
            buf.clear();
            Edit::More
        }
        c if c < 0x20 => Edit::More,
        c => {
            buf.push(c);
            Edit::More
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(keys: &[u8]) -> (Vec<u8>, Edit) {
        let mut buf = Vec::new();
        for &k in keys {
            let e = edit(&mut buf, k);
            if e != Edit::More {
                return (buf, e);
            }
        }
        (buf, Edit::More)
    }

    #[test]
    fn hidden_line_keys() {
        assert_eq!(feed(b"abc\r"), (b"abc".to_vec(), Edit::Done));
        assert_eq!(feed(b"abx\x7fc\n"), (b"abc".to_vec(), Edit::Done));
        assert_eq!(feed(b"junk\x15ok\r"), (b"ok".to_vec(), Edit::Done));
        assert_eq!(feed(b"ab\x03").1, Edit::Cancel);
        assert_eq!(feed(b"\x04").1, Edit::Cancel);
        assert_eq!(feed(b"a\x04b\r"), (b"ab".to_vec(), Edit::Done));
        assert_eq!(
            feed("aé\x7f\r".as_bytes()),
            (b"a".to_vec(), Edit::Done),
            "backspace drops a whole character"
        );
    }
}
