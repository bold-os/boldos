//! The files, folders and ports that programs hold, from `lsof`.
//!
//! `-b`: no stat, lstat or readlink, so a hung network or external volume cannot hang the caller (survival scenario 10); `-w`:
//! no warning for what `-b` skips. `-n -P`: no DNS or port-name lookups.

use crate::{ask, Listener};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

const LSOF: &str = "/usr/sbin/lsof";

/// Every TCP listener. Err: why the table could not be read whole.
pub fn listeners(lsof: &Path) -> Result<Vec<Listener>, String> {
    let args = ["-b", "-w", "-nP", "-iTCP", "-sTCP:LISTEN", "-F", "pcLn"];
    let o = ask(lsof, &args, Duration::from_secs(20));
    // lsof exits 1 when it finds nothing; only a failure to run, or a part of the list, is a problem.
    if o.spawn_error.is_none() && !o.timed_out && !o.cut() {
        Ok(parse_listeners(&o.stdout))
    } else {
        Err(o.why())
    }
}

/// Parse `lsof -F pcLn`: a `p` line starts a process, `c` and `L` name it, each `n` line is one listener
/// (`127.0.0.1:8480`, `*:80`, `[::1]:80`).
pub fn parse_listeners(text: &str) -> Vec<Listener> {
    let (mut cmd, mut user, mut pid) = (String::new(), String::new(), 0);
    let mut v = Vec::new();
    for line in text.lines() {
        let (tag, rest) = line.split_at(line.chars().next().map_or(0, char::len_utf8));
        match tag {
            "p" => {
                pid = rest.parse().unwrap_or(0);
                cmd.clear();
                user.clear();
            }
            "c" => cmd = rest.to_string(),
            "L" => user = rest.to_string(),
            "n" => {
                if let Some((host, port)) = rest.rsplit_once(':') {
                    if let Ok(port) = port.parse::<u16>() {
                        v.push(Listener {
                            cmd: cmd.clone(),
                            pid,
                            user: user.clone(),
                            host: host.to_string(),
                            port,
                        });
                    }
                }
            }
            _ => {}
        }
    }
    v
}

/// The program file that `pid` runs from. None: no such process, or no answer.
pub fn program_of(lsof: &Path, pid: u32) -> Option<String> {
    let args = ["-w", "-a", "-p", &pid.to_string(), "-d", "txt", "-Fn"];
    ask(lsof, &args, Duration::from_secs(600))
        .stdout
        .lines()
        .find_map(|l| l.strip_prefix('n'))
        .filter(|p| p.starts_with('/'))
        .map(String::from)
}

/// Does a process hold a file open in `dir`? Err when that is not known.
pub fn open_under(lsof: &Path, dir: &Path) -> Result<bool, String> {
    let args = ["-w", "-Fp", "+D", &dir.to_string_lossy()];
    let o = ask(lsof, &args, Duration::from_secs(60));
    // A line is a holder, whatever the exit: with `+D` lsof exits 1 also when one file of the folder is open and another is not.
    if !o.stdout.trim().is_empty() {
        return Ok(true);
    }
    match o.code {
        Some(0 | 1) if !o.cut() && !o.timed_out => Ok(false),
        _ => Err(format!("lsof {}", o.why())),
    }
}

/// The name of every open file that the caller can see, from the kernel's file tables. Err: the list is not whole.
pub fn open_names(lsof: &Path) -> Result<Vec<String>, String> {
    let args = ["-b", "-nP", "-w", "-F", "n"];
    let o = ask(lsof, &args, Duration::from_secs(60));
    if !o.whole() || o.stdout.is_empty() {
        return Err(format!("lsof failed ({})", o.why()));
    }
    let names = o.stdout.lines().filter_map(|l| l.strip_prefix('n'));
    Ok(names.map(String::from).collect())
}

/// The folder that each of `pids` runs in, where the caller can read it.
pub fn folders_of(pids: &[String]) -> HashMap<i64, PathBuf> {
    let args = ["-b", "-w", "-a", "-p", &pids.join(","), "-d", "cwd", "-Fn"];
    parse_folders(&ask(Path::new(LSOF), &args, Duration::from_secs(20)).stdout)
}

/// `lsof -d cwd -Fn`: a `p` line starts a process, its `n` line is the folder.
pub fn parse_folders(text: &str) -> HashMap<i64, PathBuf> {
    let mut pid = None;
    let mut out = HashMap::new();
    for line in text.lines() {
        if let Some(p) = line.strip_prefix('p') {
            pid = p.parse().ok();
        } else if let (Some(p), Some(dir)) = (pid, line.strip_prefix("n/")) {
            out.insert(p, Path::new("/").join(dir));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listeners_parse_per_process() {
        let ls = parse_listeners(
            "p101\ncollama\nL_x\nn127.0.0.1:11434\np104\ncollama\nLme\nn*:11434\nn[::1]:11434\n",
        );
        assert_eq!(ls.len(), 3);
        assert_eq!((ls[0].pid, ls[0].user.as_str()), (101, "_x"));
        assert_eq!((ls[2].host.as_str(), ls[2].port), ("[::1]", 11434));
        assert!(parse_listeners("garbage\nn:x\nnnonsense").is_empty());
    }

    /// The real `lsof`, on this process: its own port, program, folder and open file.
    #[test]
    fn this_process_is_seen() {
        let lsof = Path::new(LSOF);
        let me = std::process::id();
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let ls = listeners(lsof).unwrap();
        assert!(ls.iter().any(|x| x.port == port && x.pid == me as i32));
        let exe = std::env::current_exe().unwrap().canonicalize().unwrap();
        assert_eq!(program_of(lsof, me).map(PathBuf::from), Some(exe));
        let cwd = std::env::current_dir().unwrap().canonicalize().unwrap();
        assert_eq!(folders_of(&[me.to_string()])[&i64::from(me)], cwd);

        let dir = std::env::temp_dir().join(format!("bold-host-é-{me}"));
        std::fs::create_dir_all(&dir).unwrap();
        let dir = dir.canonicalize().unwrap();
        assert_eq!(open_under(lsof, &dir), Ok(false));
        let f = std::fs::File::create(dir.join("held")).unwrap();
        assert_eq!(open_under(lsof, &dir), Ok(true));
        let held = dir.join("held").to_string_lossy().into_owned();
        assert!(open_names(lsof).unwrap().contains(&held));
        drop(f);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
