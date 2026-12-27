//! `boldos mcp` in the list of MCP servers that Claude Code and Codex start with each session. `boldos skill install` adds
//! it and `boldos skill remove` takes it out (`skill.rs`).
//!
//! BoldOS does not write the tools' own files: a running Claude Code rewrites `.claude.json` all the time. It runs the
//! tool's own command (`claude mcp add`, `codex mcp add`), as the person, and then reads the entry back. An entry with
//! the name `boldos` that runs another program is the owner's: it stays, and so do arguments that the owner changed.
//!
//! The server is added with `--max-risk read`: it shows and never changes. An agent makes a change with the command line,
//! where the person sees it.

use bold_proto::exec::{self, Outcome};
use bold_proto::json::{self, obj, s, Value};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const NAME: &str = "boldos";
const CLI: &str = bold_proto::paths::CLI_LINK;
const ARGS: [&str; 3] = ["mcp", "--max-risk", "read"];
const LIMIT: Duration = Duration::from_secs(20);

/// The folders of Claude Code under `home`, by name: `.claude` first, then each `.claude-*` that Claude Code has used
/// (`CLAUDE_CONFIG_DIR`, a second account). Only folders that are there.
pub fn claude_dirs(home: &Path) -> Vec<String> {
    let mut more: Vec<String> = std::fs::read_dir(home)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.starts_with(".claude-") && home.join(n).join(".claude.json").is_file())
        .collect();
    more.sort();
    if home.join(".claude").is_dir() {
        more.insert(0, ".claude".to_string());
    }
    more
}

/// Where the programs `claude` and `codex` can be. The setup runs with a short PATH, so the usual places come first.
pub fn bins(home: &Path) -> Vec<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    [home.join(".local/bin"), home.join(".claude/local")]
        .into_iter()
        .chain(["/opt/homebrew/bin", "/usr/local/bin"].map(PathBuf::from))
        .chain(std::env::split_paths(&path).filter(|p| p.is_absolute()))
        .collect()
}

/// What happened to the entry of one tool.
#[derive(Debug, PartialEq, Eq)]
pub enum Did {
    Added,
    Removed,
    Unchanged,
    /// Why nothing was done, and nothing can be until the person acts.
    Left(String),
}

/// One list of servers: a Claude Code folder, or Codex.
struct Host<'a> {
    home: &'a Path,
    exe: Option<PathBuf>,
    /// The folder's name for Claude Code, None for Codex.
    claude: Option<String>,
}

fn hosts<'a>(home: &'a Path, bins: &[PathBuf]) -> Vec<Host<'a>> {
    let find = |name: &str| bins.iter().map(|b| b.join(name)).find(|p| p.is_file());
    let claude = claude_dirs(home).into_iter().map(|dir| Host {
        home,
        exe: find("claude"),
        claude: Some(dir),
    });
    let codex = home.join(".codex").is_dir().then(|| Host {
        home,
        exe: find("codex"),
        claude: None,
    });
    claude.chain(codex).collect()
}

/// The entry of a list.
enum Entry {
    None,
    Ours,
    /// The program that it runs.
    Other(String),
}

/// `at` holds `command` and `args`.
fn judge(at: Option<&Value>) -> Entry {
    let Some(v) = at else { return Entry::None };
    let command = v.str_of("command").unwrap_or_default();
    let first = v.get("args").and_then(Value::as_arr);
    let first = first.and_then(|a| a.first()).and_then(Value::as_str);
    if first == Some(ARGS[0]) && Path::new(&command).file_name().is_some_and(|f| f == NAME) {
        Entry::Ours
    } else {
        Entry::Other(command)
    }
}

impl Host<'_> {
    fn name(&self) -> String {
        match &self.claude {
            Some(dir) => format!("Claude Code (~/{dir})"),
            None => "Codex".to_string(),
        }
    }

    fn run(&self, args: &[&str]) -> Result<Outcome, String> {
        let (exe, tool) = (self.exe.as_ref(), self.name());
        let exe = exe.ok_or_else(|| format!("the program of {tool} was not found"))?;
        let mut c = Command::new(exe);
        c.args(args)
            .env("HOME", self.home)
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("CODEX_HOME")
            .current_dir("/");
        // `.claude` is the default. With the variable set, Claude Code would look for its settings in another file.
        if let Some(dir) = self.claude.as_ref().filter(|d| *d != ".claude") {
            c.env("CLAUDE_CONFIG_DIR", self.home.join(dir));
        }
        Ok(exec::run(c, LIMIT, exec::Opts::default()))
    }

    fn entry(&self) -> Result<Entry, String> {
        let Some(dir) = &self.claude else {
            // Exit 1: there is no such server.
            let o = self.run(&["mcp", "get", NAME, "--json"])?;
            if !o.success() {
                return match o.code {
                    Some(1) => Ok(Entry::None),
                    _ => Err(o.why()),
                };
            }
            let v = json::parse(o.stdout.trim()).map_err(|e| format!("codex mcp get: {e}"))?;
            return Ok(judge(v.get("transport").or(Some(&v))));
        };
        let file = match dir.as_str() {
            ".claude" => self.home.join(".claude.json"),
            d => self.home.join(d).join(".claude.json"),
        };
        match std::fs::read_to_string(&file) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Entry::None),
            Err(e) => Err(format!("{}: {e}", file.display())),
            Ok(t) => {
                let v = json::parse(&t).map_err(|e| format!("{}: {e}", file.display()))?;
                Ok(judge(v.get("mcpServers").and_then(|m| m.get(NAME))))
            }
        }
    }

    fn change(&self, args: &[&str], done: fn(&Entry) -> bool, did: Did) -> Result<Did, String> {
        let o = self.run(args)?;
        match self.entry() {
            Ok(e) if done(&e) => Ok(did),
            Err(why) => Err(why),
            _ if o.success() => Err("its command ran, but the entry did not change".to_string()),
            _ => Err(format!("{} {}", o.why(), o.stderr_tail())),
        }
    }

    fn add(&self) -> Result<Did, String> {
        match self.entry()? {
            Entry::Ours => return Ok(Did::Unchanged),
            Entry::Other(p) => {
                return Err(format!("it has another server named {NAME} ({p})"));
            }
            Entry::None => {}
        }
        let mut args = vec!["mcp", "add"];
        if self.claude.is_some() {
            args.extend(["--scope", "user"]);
        }
        args.extend([NAME, "--", CLI]);
        args.extend(ARGS);
        self.change(&args, |e| matches!(e, Entry::Ours), Did::Added)
    }

    fn remove(&self) -> Result<Did, String> {
        if !matches!(self.entry()?, Entry::Ours) {
            return Ok(Did::Unchanged);
        }
        let mut args = vec!["mcp", "remove"];
        if self.claude.is_some() {
            args.extend(["--scope", "user"]);
        }
        args.push(NAME);
        self.change(&args, |e| matches!(e, Entry::None), Did::Removed)
    }
}

/// Add the server to each tool that is there, or take it out. A failure of one does not stop the others.
pub fn put(home: &Path, bins: &[PathBuf], add: bool) -> Vec<(String, Did)> {
    hosts(home, bins)
        .iter()
        .map(|h| {
            let did = if add { h.add() } else { h.remove() };
            (h.name(), did.unwrap_or_else(Did::Left))
        })
        .collect()
}

pub fn data(list: &[(String, Did)]) -> Value {
    json::arr(
        list.iter()
            .map(|(tool, did)| {
                let (state, why) = match did {
                    Did::Added => ("added", None),
                    Did::Removed => ("removed", None),
                    Did::Unchanged => ("unchanged", None),
                    Did::Left(why) => ("left", Some(why)),
                };
                let mut o = obj(vec![("tool", s(tool)), ("state", s(state))]);
                if let Some(why) = why {
                    o.set("why", s(why));
                }
                o
            })
            .collect(),
    )
}

pub fn text(list: &[(String, Did)]) -> String {
    let line = |(tool, did): &(String, Did)| match did {
        Did::Added => format!("added the MCP server to {tool}: a new session has it\n"),
        Did::Removed => format!("removed the MCP server from {tool}\n"),
        Did::Unchanged => format!("unchanged MCP servers of {tool}\n"),
        Did::Left(why) => format!("left the MCP servers of {tool}: {why}\n"),
    };
    list.iter().map(line).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// A `claude` and a `codex` that keep one entry in a file, as the real ones do.
    const FAKE_CLAUDE: &str = r#"#!/bin/sh
f="${CLAUDE_CONFIG_DIR:-$HOME}/.claude.json"
echo "$*" >> "$HOME/calls"
[ -e "$HOME/broken" ] && { echo "no can do" >&2; exit 1; }
case "$2" in
add) echo '{"n":1,"mcpServers":{"boldos":{"type":"stdio","command":"/usr/local/bin/boldos","args":["mcp","--max-risk","read"]}}}' > "$f";;
remove) echo '{"n":1,"mcpServers":{}}' > "$f";;
esac
"#;
    const FAKE_CODEX: &str = r#"#!/bin/sh
f="$HOME/.codex/entry"
case "$2" in
get) [ -e "$f" ] || exit 1; echo '{"name":"boldos","transport":{"type":"stdio","command":"/usr/local/bin/boldos","args":["mcp"]}}';;
add) touch "$f";;
remove) rm "$f";;
esac
"#;

    fn rig(tag: &str) -> (PathBuf, Vec<PathBuf>) {
        let home = std::env::temp_dir().join(format!("boldos-amcp-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        for d in ["bin", ".claude", ".claude-second", ".claude-old", ".codex"] {
            std::fs::create_dir_all(home.join(d)).unwrap();
        }
        std::fs::write(home.join(".claude-second/.claude.json"), "{}").unwrap();
        for (name, text) in [("claude", FAKE_CLAUDE), ("codex", FAKE_CODEX)] {
            let p = home.join("bin").join(name);
            std::fs::write(&p, text).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let bins = vec![home.join("bin")];
        (home, bins)
    }

    fn states(list: &[(String, Did)]) -> Vec<&Did> {
        list.iter().map(|(_, d)| d).collect()
    }

    #[test]
    fn each_account_and_codex_get_the_server_once_and_lose_it_again() {
        let (home, bins) = rig("a");
        assert_eq!(claude_dirs(&home), [".claude", ".claude-second"]);
        let r = put(&home, &bins, true);
        assert_eq!(states(&r), [&Did::Added, &Did::Added, &Did::Added], "{r:?}");
        // The default account's file is beside its folder, not in it.
        assert!(home.join(".claude.json").exists() && !home.join(".claude/.claude.json").exists());
        assert_eq!(states(&put(&home, &bins, true)), [&Did::Unchanged; 3]);
        let calls = std::fs::read_to_string(home.join("calls")).unwrap();
        let add = "mcp add --scope user boldos -- /usr/local/bin/boldos mcp --max-risk read\n";
        assert_eq!(calls, add.repeat(2));
        assert_eq!(states(&put(&home, &bins, false)), [&Did::Removed; 3]);
        assert_eq!(states(&put(&home, &bins, false)), [&Did::Unchanged; 3]);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn the_owners_entry_stays_and_a_failure_is_told() {
        let (home, bins) = rig("b");
        // Another program under our name, and our program with the owner's own arguments.
        let theirs = r#"{"mcpServers":{"boldos":{"command":"/x/mine","args":["mcp"]}}}"#;
        let wider = r#"{"mcpServers":{"boldos":{"command":"/usr/local/bin/boldos","args":["mcp","--max-risk","write"]}}}"#;
        std::fs::write(home.join(".claude.json"), theirs).unwrap();
        std::fs::write(home.join(".claude-second/.claude.json"), wider).unwrap();
        let r = put(&home, &bins, true);
        assert!(
            matches!(&r[0].1, Did::Left(w) if w.contains("/x/mine")),
            "{r:?}"
        );
        assert_eq!(r[1].1, Did::Unchanged);
        assert_eq!(put(&home, &bins, false)[0].1, Did::Unchanged);
        let now = std::fs::read_to_string(home.join(".claude.json")).unwrap();
        assert_eq!(now, theirs);
        // The tool's command fails, its program is missing, its file is damaged.
        std::fs::remove_file(home.join(".claude.json")).unwrap();
        std::fs::write(home.join("broken"), "").unwrap();
        let r = put(&home, &bins, true);
        assert!(
            matches!(&r[0].1, Did::Left(w) if w.contains("no can do")),
            "{r:?}"
        );
        assert!(text(&r).contains("left the MCP servers of Claude Code (~/.claude): "));
        assert!(matches!(&put(&home, &[], true)[0].1, Did::Left(w) if w.contains("not found")));
        std::fs::write(home.join(".claude.json"), "{ half").unwrap();
        assert!(matches!(&put(&home, &bins, true)[0].1, Did::Left(_)));
        let _ = std::fs::remove_dir_all(&home);
    }
}
