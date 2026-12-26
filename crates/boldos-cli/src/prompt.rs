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

    /// Keys pressed before the question (an Enter during the install) are not its answer. The whole lines are read, not
    /// flushed: a flush also drops the end of input, and the question then waits for ever. False at the end of input.
    fn drop_early_keys(&mut self) -> bool {
        use nix::sys::{
            select::{select, FdSet},
            time::{TimeVal, TimeValLike},
        };
        use std::os::fd::AsFd;
        let mut early = [0u8; 1024];
        loop {
            // Not `poll`: macOS answers it with POLLNVAL on /dev/tty.
            let mut fds = FdSet::new();
            fds.insert(self.file.as_fd());
            let mut now = TimeVal::seconds(0);
            if !matches!(select(None, &mut fds, None, None, &mut now), Ok(n) if n > 0) {
                break;
            }
            if !matches!(self.file.read(&mut early), Ok(n) if n > 0) {
                return false;
            }
        }
        // What is left has no Enter yet.
        let _ = nix::sys::termios::tcflush(&self.file, nix::sys::termios::FlushArg::TCIFLUSH);
        true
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
        if !self.drop_early_keys() {
            return None;
        }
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

    /// A key pressed during the install must not answer the question that comes after it.
    #[test]
    fn a_line_typed_before_the_question_is_not_its_answer() {
        let p = nix::pty::openpty(None, None).unwrap();
        let mut person = File::from(p.master);
        let mut tty = Tty {
            file: File::from(p.slave),
        };
        person.write_all(b"\nstray\n").unwrap();
        let typing = std::thread::spawn(move || {
            let mut seen = Vec::new();
            let mut b = [0u8; 1];
            while !seen.ends_with(b"Apply? ") {
                person.read_exact(&mut b).unwrap();
                seen.push(b[0]);
            }
            person.write_all(b"y\n").unwrap();
            person
        });
        assert_eq!(tty.ask("Apply? ").as_deref(), Some("y"));
        drop(typing.join().unwrap());
    }

    /// `printf 'y\n' | script -q /dev/null boldos ...`: the answer and the end of input (Ctrl-D) come before the question.
    #[test]
    fn an_end_of_input_before_the_question_does_not_hang() {
        let p = nix::pty::openpty(None, None).unwrap();
        let mut person = File::from(p.master);
        let mut tty = Tty {
            file: File::from(p.slave),
        };
        person.write_all(b"y\n\x04").unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || tx.send(tty.ask("Apply? ")));
        let got = rx.recv_timeout(std::time::Duration::from_secs(5));
        assert_eq!(got, Ok(None));
    }

    /// The real terminal device: macOS answers `poll` on `/dev/tty` with an error, and a pty in this process does not show it.
    /// This test starts itself again under `script`, which gives it a terminal of its own.
    #[test]
    fn a_question_on_the_real_terminal_gets_the_answer_that_comes_after_it() {
        const CHILD: &str = "BOLD_TEST_TTY_CHILD";
        const NAME: &str =
            "prompt::tests::a_question_on_the_real_terminal_gets_the_answer_that_comes_after_it";
        if std::env::var_os(CHILD).is_some() {
            std::thread::sleep(std::time::Duration::from_millis(500));
            let mut tty = Tty::open().unwrap();
            let got = tty.ask("Apply? ");
            tty.say(&format!("got={got:?}"));
            return;
        }
        // What is typed before the question, and after it (None: the input ends before the question).
        for (early, late, want) in [
            ("", Some("y\n"), "got=Some(\"y\")"),
            ("\n", Some("y\n"), "got=Some(\"y\")"),
            ("y\nab", Some("n\n"), "got=Some(\"n\")"),
            ("y\n", None, "got=None"),
        ] {
            let mut c = Command::new("/usr/bin/script")
                .args(["-q", "/dev/null"])
                .arg(std::env::current_exe().unwrap())
                .args([NAME, "--exact", "--nocapture"])
                .env(CHILD, "1")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut keys = c.stdin.take().unwrap();
            keys.write_all(early.as_bytes()).unwrap();
            let mut keys = late.is_some().then_some(keys);
            let mut out = c.stdout.take().unwrap();
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let mut b = [0u8; 256];
                while let Ok(n @ 1..) = out.read(&mut b) {
                    let _ = tx.send(String::from_utf8_lossy(&b[..n]).into_owned());
                }
            });
            let mut seen = String::new();
            let mut answer = late;
            while let Ok(more) = rx.recv_timeout(std::time::Duration::from_secs(8)) {
                seen += &more;
                if seen.contains("Apply? ") {
                    if let (Some(k), Some(a)) = (keys.as_mut(), answer.take()) {
                        k.write_all(a.as_bytes()).unwrap();
                    }
                }
                if seen.contains("got=") && seen.contains("test result") {
                    break;
                }
            }
            let _ = c.kill();
            let _ = c.wait();
            assert!(seen.contains(want), "{early:?} {late:?}: {seen}");
        }
    }
}
