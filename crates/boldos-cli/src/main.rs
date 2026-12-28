//! `boldos`: the command line. It speaks the `bold-proto` contract to the helper (`docs/contract.md`).
//! Local commands: `schema`, `skill`, `mcp`, `--help`, `slot`, `vm`, `sim`, `browser`, and the verbs the table marks
//! CLI-local (`Surfaces::local`: `events` and `timeline` read the event files and need no helper). Every other command is a verb from the table: the words before the first
//! option, joined by `.`, name it (`job wait J` is `job.wait`). The helper is reached through the `Helper`
//! trait. The real client connects to a helper socket (`helper.rs`); the tests and agents may use a fake:
//! `BOLD_TEST_FAKE_HELPER=<dir>`. `setup --answers <file>` is the one interactive command (`prompt.rs`).

mod admit;
mod agent_mcp;
mod agent_note;
mod approve;
mod battery;
mod browser;
mod child;
mod compute;
mod cover;
mod cpu;
mod device;
mod dirs;
mod energy;
mod energy_apps;
#[cfg(test)]
mod fuzz_tests;
mod helper;
mod hogs;
mod job;
mod keep;
mod local;
mod low_battery;
mod mcp;
mod net;
mod package;
mod plugin;
mod ports;
mod prompt;
mod reader;
mod secret;
mod setup;
mod signin;
mod sim;
mod skill;
mod slot_file;
mod table;
mod tcc;
mod tcc_screen;
mod timing;
mod tokens;
mod views;
mod vm;
mod vm_engines;

use bold_proto::envelope::{AskUser, AskWhere, Envelope, Request, Response};
use bold_proto::ident::unsafe_for_a_terminal;
use bold_proto::json::{self, b, n, obj, s, Value};
use bold_proto::verb::{self, ArgKind, Verb};
use bold_proto::{schema, ExitCode};
use helper::{Helper, HelperError};
use std::io::Write;

/// The skill text is compiled in, so the guide cannot drift from the binary (`share/skill/boldos`).
const SKILL: &str = include_str!("../../../share/skill/boldos/SKILL.md");
const SKILL_APPS: &str = include_str!("../../../share/skill/boldos/references/apps-and-models.md");
const SKILL_DOOR_B: &str = include_str!("../../../share/skill/boldos/references/door-b.md");
/// The secret-redaction hook (R1.3, `docs/parts/secrets.md`) and the settings block that runs it in every session.
const SKILL_HOOK: &str = include_str!("../../../share/skill/boldos/hooks/post-tool-use.sh");
const SKILL_HOOK_SETTINGS: &str = include_str!("../../../share/skill/boldos/hooks/settings.json");

/// Every file `skill install` writes, relative to the skill directory.
const SKILL_FILES: [(&str, &str); 5] = [
    ("SKILL.md", SKILL),
    ("references/apps-and-models.md", SKILL_APPS),
    ("references/door-b.md", SKILL_DOOR_B),
    ("hooks/post-tool-use.sh", SKILL_HOOK),
    ("hooks/settings.json", SKILL_HOOK_SETTINGS),
];

/// `skill [name]`: the skill, or one of its references.
fn skill_text(name: Option<&str>) -> Option<&'static str> {
    match name {
        None => Some(SKILL),
        Some("apps") => Some(SKILL_APPS),
        Some("door-b") => Some(SKILL_DOOR_B),
        Some(_) => None,
    }
}

fn help() -> String {
    format!(
        "\
boldos: operate this Mac through the BoldOS helper

usage:
  boldos status|plan [--json]
  boldos verify [module] [--json]
  boldos events [--since 6h] [--boot -1] [--min-sev warn] [--src helperd] [--id 'os.*'] [--row SERVICE]
                [--txn ID] [--after CUR] [--limit N] [--summary] [--json]
  boldos timeline [--since 6h] [--boot -1] [--json]
  boldos <verb words> [id] [--option value]   any verb in `boldos schema verbs`, for example `job wait J`;
                `boldos <noun>` shows, `boldos <noun> <action>` acts
  boldos apple signin [--json]   Apple's pop-up about a sign-in with your Apple Account, on this Mac's screen
  sudo boldos apple signin allow|deny ID   press its button; after allow, the code shows once, on this terminal only
                (never for an agent; docs/parts/signin.md)
  boldos tcc screen [--json] | boldos tcc press ...   the consent prompt on this Mac's screen, and one of its buttons
                (bold-prompt needs the Accessibility right; docs/parts/tcc.md)
  boldos confirm TXN  keep a change that could lock you out; without it the change is undone at its deadline
  boldos approval | sudo boldos approval ok ID   what waits for a person; approve one (a delegate: no sudo, with
                BOLD_DELEGATE_TOKEN set)
  sudo boldos approval delegate add NAME --scope all|CATEGORY,... [--until 8h] | remove NAME
                let one agent approve in your place (docs/use.md, Let an agent decide)
  sudo boldos setup --answers FILE [--json]  show the plan, ask, set the approval passphrase, apply
  sudo boldos setup --answers FILE --passphrase-stdin [--json]   first setup with no terminal: the first line of
                stdin is the new approval passphrase, or the same one at a repeat (docs/use.md, Install with RigValet)
  boldos schema [name] [--check DIR] [--write DIR]
  boldos package check <boldos.json> --app <app.json> [--json]   check a vendor package manifest against a
                catalogue app (docs/parts/apps.md, Package apps); exit 0 accepted, 2 refused
  sudo boldos uninstall [--dry-run] [--purge] [--keep-settings] [--yes] [--leave-accounts]   in Terminal on the Mac itself (macOS asks once)
                --leave-accounts does not keep the hidden accounts: it goes on if macOS refuses to delete them. Where
                macOS allows the delete, the accounts and the group go, with or without the flag (docs/parts/pkg.md)
  boldos skill [apps|door-b]
  boldos skill install [--json]   copy the skill to ~/.claude/skills/boldos and ~/.agents/skills/boldos, and tell Claude Code
                and Codex in ~/.claude/CLAUDE.md and ~/.codex/AGENTS.md that this Mac runs BoldOS, and add boldos mcp to both (as you, never root)
  boldos skill remove [--json]   undo skill install: only the text that BoldOS wrote goes
  boldos mcp [--max-risk read|write|destructive]   the verbs as MCP tools on stdio (JSON-RPC, one message per line)
  boldos secret [name] | boldos secret check|add|rotate|remove|grant|revoke ...   the vault (docs/parts/secrets.md); add, rotate and check ask
                for the value on the terminal (or --stdin), never on the command line
  boldos secret run [--only a,b] [--env-file F] [--as SUBJECT] [--no-mask] -- CMD...   bold://<name> values for one command, masked
  boldos secret scan [--staged]   find keys in .env and shell rc files (or staged files); offers to move them
  boldos secret redact   stdin to stdout with vault values and known key patterns replaced
  boldos ports [PORT] [--json]   who listens on which TCP port, and an app's port that another program holds
  boldos room [--json]   may a heavy job start now? exit 0 yes (OK, LOW-DISK), 5 not now (WAIT, STOP, UNKNOWN)
  boldos compute [--json] | boldos compute facts [--json]   each of your Macs: its sheet and what it measures now; this Mac only
  boldos compute where --kind build|gate|test|vm-test|batch|release-test|rig|soak [--hours N] [--ram GB] [--disk GB]
                [--needs sip-on,macos-27,...] [--json]   which Mac fits a job, best first, and what excludes each other one;
                it starts nothing. Exit 5: none fits now (docs/parts/compute.md)
  boldos slot run [--mem GB] [--timeout 6h] -- CMD...   run CMD in a heavy-job slot; exits with CMD's code
  boldos slot [--json]   who holds the slots (pid, command name, since)
  boldos vm run [--app ID] [--timeout 10m] -- CMD...   run CMD (a VM) in one of the 2 macOS VM slots; exits with
                CMD's code. No --app: a supervisor row's app (BOLD_SUP_ID up to its first -) (docs/parts/vm.md)
  boldos vm [--json]   the 2 VM slots: free, reserved for which app, or busy (pid, command name, app, since);
                then the cores and memory that OrbStack and Colima may use
  boldos vm check   the same OrbStack and Colima limits as verify lines (the vm module runs it)
  boldos sim run [--slim] [--except GROUPS] [--keep LABELS] [--runtime ID] [--device TYPE] [--timeout 6h] -- CMD...
                a new iOS simulator for CMD (BOLD_SIM_UDID), deleted after it; --slim needs simslim (docs/parts/sim.md)
  boldos browser run [--timeout 30m] -- CMD...   a headless browser with a new empty profile for CMD
                (BOLD_BROWSER_URL), deleted after it; never your own profile; BoldOS installs no browser
                (docs/parts/browser.md)
  boldos keep [--json] | boldos keep add NAME -- CMD... | keep start|stop|remove NAME   keep a command of yours running in
                your login session, also after a restart (docs/parts/keep.md)
  boldos plugin [--json] | boldos plugin <id> [args...]   list the plugins; run one (docs/parts/plugins.md)
  boldos plugin install github:<owner>/<repo> | link DIR | update [id] | remove <id> [--purge] | trust|untrust <source>
                | verify [id] | info <id>   plugins run as you, never root; trusting a new source is asked
  boldos tokens [--since 7d] [--by model|machine|source|project|day] [--json]   token use of the agents on this Mac
                and imported Macs (opt-in: boldos prefs set module.tokens on; docs/parts/tokens.md)
  boldos tokens scan [--budget 20s] [--max-mb 1024] | export FILE | import FILE   read new transcript lines (as you,
                never root); write this Mac's counts; merge another Mac's counts
  boldos energy [--json]   the watts this Mac draws now, the kWh of today, 7 and 30 days, and the cost (an estimate;
                docs/parts/energy.md). boldos energy run [--once] is the sampler; a supervisor row runs it
  boldos battery [--json]   the charge, why it charges or not, the method and Apple's own limit (docs/parts/battery.md).
                boldos battery run [--once] is the controller; a row of the root supervisor tree runs it on a laptop
                boldos battery low [--once] tells every agent session at 20% and 10%, also behind a charger that is too
                weak, and sleeps at 5% (docs/parts/low-battery.md); a row runs it on each laptop
  boldos net run --once   one look at the network: is this Mac online, and if not, is it its own link (docs/parts/net.md).
                boldos net run is the row that looks every two minutes (off by default: boldos prefs set net.repair dry)
  boldos cpu [--hours N | --days N] [--top N] [--resource cpu|io|lw|en|mem|churn|all] [--json]   which process, coalition or the kernel used the CPU of this Mac:
                the last 24 hours (or N hours, or N complete days) from the ledger, closed against the host's busy time
                (docs/parts/cpu.md). --resource io|lw|en|mem|churn shows disk, logical writes, energy, memory or wakeups
                the same way, from their own files; all shows the six. boldos cpu since-boot [--top N] [--json] reads each live coalition's lifetime CPU once
  boldos sim [--json] | boldos sim clean [--older 2d] [--dry-run] [--json]   the simulators boldos sim run made; clean
                deletes orphans
  boldos browser [--json] | boldos browser clean [--dry-run] [--json]   what a killed browser run left; clean
                removes it
  boldos device [--json]   the owner's USB test iPhones: each one's rung (ready, or what a person must do), who holds it and
                who waits (docs/parts/devices.md). Exit 6 when the daemon does not run; a supervisor row runs
                boldos device serve [--state DIR] [--notify CMD...]
  boldos device lease SEL --mode wda|bench|inspector|capture [--wait 10m] [--ttl 20m] [--owner TEXT] | renew TOKEN | release TOKEN
                one phone for one job; SEL is phone names with commas, or any. Exit 0 granted, 5 not now
  boldos device with SEL --mode M [--wait 10m] [--ttl 20m] -- CMD...   lease, run CMD (BOLD_DEVICE_*), release; exits with CMD's code
  boldos device enroll UDID --name N [--port P] [--runner ID] [--ipa FILE] [--passcode] [--tag T] | forget NAME |
                up NAME | down NAME --force   the owner's commands; enroll and forget are refused for an agent (exit 4)
  boldos device enroll UDID --name N --personal --home BUNDLE [--apps B1,B2,...] | lend NAME | reclaim NAME   the owner's
                own iPhone, lent to agents until it is taken back or leaves; refused for an agent (exit 4)
  boldos cover [--json] | boldos cover up|lock   Cover, the app that hides this Mac's screen while agents work: its state and whether the
                screen can be used; cover or lock now. Nothing here uncovers (docs/parts/cover.md)
  boldos cover watch --notify CMD...   run CMD with a title and a text when Cover locked this Mac and nobody asked for it
  boldos --help

exit codes: {}
slot, vm run, sim run and browser run also give: {}
events and timeline read the event files (BOLD_EVENTS_DIR=<dir> to read another directory)
set BOLD_TEST_FAKE_HELPER=<dir> to read canned responses instead of the helper socket
set BOLD_SOCKET=<path> to use another helper socket (the default is {})",
        ExitCode::summary(),
        bold_proto::exit::command_summary(),
        helper::SOCKET,
    )
}

fn main() {
    timing::start();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let helper = helper::select();
    let code = run(
        &args,
        helper.as_ref(),
        &mut std::io::stdout(),
        &mut std::io::stderr(),
    );
    let _ = std::io::stdout().flush();
    timing::finish(&mut std::io::stderr());
    std::process::exit(code);
}

/// The message for words that name no verb. A group word (`boldos update`) lists its verbs, so the owner does not have
/// to know about `boldos schema verbs` (found on the test Mac, 2026-12-14: "unknown command 'update'").
fn unknown_command(rest: &[String]) -> String {
    let prefix = rest
        .iter()
        .take_while(|w| !w.starts_with('-'))
        .cloned()
        .collect::<Vec<_>>()
        .join(".");
    let group: Vec<String> = verb::VERBS
        .iter()
        .filter(|v| {
            v.name
                .strip_prefix(prefix.as_str())
                .is_some_and(|r| r.starts_with('.'))
        })
        .map(|v| v.name.replace('.', " "))
        .collect();
    let first = rest.first().map_or("", String::as_str);
    if group.is_empty() {
        format!("unknown command '{first}'")
    } else {
        format!(
            "'{}' needs a verb: boldos {}",
            prefix.replace('.', " "),
            group.join(" | boldos ")
        )
    }
}

fn usage(err: &mut dyn Write, msg: &str) -> i32 {
    let _ = writeln!(err, "boldos: {msg}\ntry: boldos --help");
    ExitCode::Usage.code()
}

fn run(args: &[String], helper: &dyn Helper, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    let is_help = |w: &&str| matches!(*w, "--help" | "-h");
    let help_asked = words.iter().any(is_help);
    // For a command that runs another one, a `--help` after `--` is the other command's.
    let own_help = words.iter().take_while(|w| **w != "--").any(is_help);
    // The local commands that take their words as they are: `--json` and the words after `--` can be another command's.
    match words[..] {
        ["secret", "run", ..] => return secret::cmd(args, false, helper, out, err),
        // R1.8
        ["slot", ..] => return admit::cmd_slot(&args[1..], helper, out, err),
        // `vm shutdown SLOT` is the helperd verb `vm.shutdown` and goes the generic way below (docs/parts/vm.md).
        ["vm", "shutdown", ..] => {}
        ["vm", ..] => return vm::cmd(&args[1..], helper, out, err),
        // What each Mac is for, and which one fits a job (docs/parts/compute.md).
        ["compute", ..] if !help_asked => return compute::cmd(&args[1..], out, err),
        ["keep", ..] if !own_help => return keep::cmd(&args[1..], out, err),
        // The words after the id are the plugin's (docs/parts/plugins.md).
        ["plugin", ..] => return plugin::cmd(&args[1..], helper, out, err),
        ["sim", ..] if !own_help => return sim::cmd(&args[1..], helper, out, err),
        ["browser", ..] if !own_help => return browser::cmd(&args[1..], out, err),
        // The owner's USB test phones (docs/parts/devices.md). `device` alone is the verb, and so are the first words of
        // the commands below.
        ["device", w, ..] if device::WORDS.contains(&w) && !own_help => {
            return device::cmd(&args[1..], out, err)
        }
        // Cover's orders and the watcher (docs/parts/cover.md). `cover` alone is the verb.
        // What comes after `--notify` is another command, also its `-h`.
        ["cover", "watch", "--notify", w, ..] if !is_help(&w) => {
            return cover::cmd(&args[1..], out, err)
        }
        ["cover", w, ..] if cover::WORDS.contains(&w) && !own_help => {
            return cover::cmd(&args[1..], out, err)
        }
        // The sampler (docs/parts/energy.md).
        ["energy", "run", ..] if !help_asked => return energy::run(&args[2..], out, err),
        // One read of the kernel (docs/parts/cpu.md).
        ["cpu", "since-boot", ..] if !help_asked => {
            return cpu::since_boot_cmd(&args[2..], out, err)
        }
        // The prompts on the screen, through bold-prompt, and the watcher (docs/parts/tcc.md).
        ["tcc", "screen" | "press", ..] if !help_asked => {
            return tcc_screen::cmd(&args[1..], out, err)
        }
        ["tcc", "run", ..] if !help_asked => return tcc::run(&args[2..], out, err),
        // The warnings and the sleep at a low charge (docs/parts/low-battery.md).
        ["battery", "low", ..] if !help_asked => return low_battery::run(&args[2..], out, err),
        // The controller (docs/parts/battery.md).
        ["battery", "run", ..] if !help_asked => return battery::run(&args[2..], out, err),
        // One look at the network, or the row that looks (docs/parts/net.md).
        ["net", "run", ..] if !help_asked => return net::run(&args[2..], out, err),
        // The owner's own store (docs/parts/tokens.md).
        ["tokens", "scan" | "export" | "import", ..] if !help_asked => {
            return tokens::cmd(&args[1..], helper, out, err)
        }
        _ => {}
    }
    if help_asked {
        let _ = writeln!(out, "{}", help());
        return 0;
    }
    let json_mode = args.iter().any(|a| a == "--json");
    let rest: Vec<String> = args.iter().filter(|a| *a != "--json").cloned().collect();
    let rest = expose_word_order(rest);
    let Some(cmd) = rest.first() else {
        return usage(err, "no command");
    };
    match cmd.as_str() {
        "schema" => cmd_schema(&rest[1..], out, err),
        "package" => package::cmd(&rest[1..], json_mode, out, err),
        "setup" => setup::cmd(&rest[1..], json_mode, helper, out, err),
        "mcp" => cmd_mcp(&rest[1..], helper, err),
        "uninstall" => cmd_uninstall(&rest[1..], err),
        "secret" => secret::cmd(&rest, json_mode, helper, out, err),
        "room" => admit::cmd_room(&rest[1..], json_mode, helper, out, err),
        // `skill` shows, `skill install` and `skill remove` act.
        "skill" => {
            let words = &rest[1..];
            match words {
                [w] if w == "install" || w == "remove" => {
                    skill::cmd(w == "install", &SKILL_FILES, json_mode, out, err)
                }
                [] | [_] => match skill_text(words.first().map(String::as_str)) {
                    Some(text) => {
                        let _ = write!(out, "{text}");
                        0
                    }
                    None => usage(err, "unknown skill reference (known: apps, door-b)"),
                },
                _ => usage(
                    err,
                    "usage: boldos skill [apps|door-b] | boldos skill install|remove",
                ),
            }
        }
        _ => match resolve(&rest) {
            Some((v, words)) => match build_args(v, words) {
                Ok(a) => {
                    let a = with_origin(v, a, std::env::var("SSH_CONNECTION").ok().as_deref());
                    cmd_verb(v, a, json_mode, helper, out, err)
                }
                Err(m) => usage(err, &m),
            },
            None => usage(err, &unknown_command(&rest)),
        },
    }
}

/// The release's own uninstall script (`scripts/release/pkg/uninstall`, shipped in `libexec/`).
const UNINSTALL: &str = bold_proto::paths::UNINSTALL;
const UNINSTALL_FLAGS: [&str; 5] = [
    "--dry-run",
    "--purge",
    "--keep-settings",
    "--yes",
    "--leave-accounts",
];

/// `sudo boldos uninstall`: the checks before the script runs. Ok = the flags to pass on.
/// Not through helperd: since macOS 27 a user delete needs the TCC right to administer the computer, judged for the
/// RESPONSIBLE process (docs/history/architecture-v0.1.md, "Account deletes on macOS 27"). Run by helperd's LaunchDaemon it can
/// never be granted; exec'd in place from Terminal, Terminal is responsible and macOS asks the person once.
fn uninstall_plan(
    words: &[String],
    uid: u32,
    script_present: bool,
) -> Result<Vec<String>, (ExitCode, String)> {
    if let Some(w) = words
        .iter()
        .find(|w| !UNINSTALL_FLAGS.contains(&w.as_str()))
    {
        let known = UNINSTALL_FLAGS.join(" ");
        return Err((ExitCode::Usage, format!("unknown option {w} ({known})")));
    }
    if uid != 0 {
        return Err((
            ExitCode::RefusedByPolicy,
            "uninstall needs root. In Terminal on the Mac itself, run: sudo boldos uninstall"
                .into(),
        ));
    }
    if !script_present {
        return Err((
            ExitCode::StateConflict,
            format!(
                "{UNINSTALL} is missing: BoldOS is not installed here, or its release is damaged"
            ),
        ));
    }
    Ok(words.to_vec())
}

fn cmd_uninstall(words: &[String], err: &mut dyn Write) -> i32 {
    use std::os::unix::process::CommandExt;
    let script = std::path::Path::new(UNINSTALL);
    match uninstall_plan(words, nix::unistd::getuid().as_raw(), script.is_file()) {
        Err((code, msg)) => {
            let _ = writeln!(err, "boldos: {msg}");
            code.code()
        }
        Ok(flags) => {
            // exec in place: the same process, so the caller's terminal stays the responsible process
            let e = std::process::Command::new("/bin/sh")
                .arg(script)
                .args(&flags)
                .env("BOLD_REAL_INSTALL", "1")
                .exec();
            let _ = writeln!(err, "boldos: could not run {UNINSTALL}: {e}");
            ExitCode::Internal.code()
        }
    }
}

/// Is `ip` a Tailscale address: IPv4 100.64.0.0/10, or IPv6 `fd7a:115c:a1e0::/48`?
fn tailnet_addr(ip: &str) -> bool {
    match ip.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(a)) => a.octets()[0] == 100 && (64..=127).contains(&a.octets()[1]),
        Ok(std::net::IpAddr::V6(a)) => a.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0],
        Err(_) => false,
    }
}

/// `expose.tailnet` over an SSH session whose client is on the tailnet carries `via: tailnet`, so helperd
/// arms the guard (the change could cut off the session that makes it). `SSH_CONNECTION` is
/// `<client ip> <client port> <server ip> <server port>`. An explicit `--via` wins. The value is a hint:
/// a caller who hides it only gives up the safety net on its own call.
fn with_origin(v: &Verb, mut args: Value, ssh_connection: Option<&str>) -> Value {
    let client = ssh_connection.and_then(|c| c.split_whitespace().next());
    if v.name == "expose.tailnet" && args.get("via").is_none() && client.is_some_and(tailnet_addr) {
        args.set("via", s("tailnet"));
    }
    args
}

/// `boldos expose <app> lan|tailnet|off` is the same call as `boldos expose lan|tailnet|off <app>`.
fn expose_word_order(mut rest: Vec<String>) -> Vec<String> {
    let door = |w: &str| matches!(w, "tailnet" | "lan" | "off");
    if rest.len() >= 3 && rest[0] == "expose" && !door(&rest[1]) && door(&rest[2]) {
        rest.swap(1, 2);
    }
    rest
}

/// The one naming rule: the words before the first option, joined by `.`, are the verb
/// (`job wait J` is `job.wait` with the rest `J`). The longest match wins, so `needs set backup yours`
/// is `needs.set`, not `needs` with three bare words.
fn resolve(rest: &[String]) -> Option<(&'static Verb, &[String])> {
    let words = rest
        .iter()
        .take(3)
        .take_while(|w| !w.starts_with('-'))
        .count();
    (1..=words)
        .rev()
        .find_map(|k| verb::find(&rest[..k].join(".")).map(|v| (v, &rest[k..])))
}

/// `boldos mcp [--max-risk read|write|destructive]`: the verb table as MCP tools on stdio (`mcp.rs`).
fn cmd_mcp(rest: &[String], helper: &dyn Helper, err: &mut dyn Write) -> i32 {
    let ceiling = match rest {
        [] => bold_proto::Tier::Disruptive,
        [flag, class] if flag == "--max-risk" => match mcp::max_tier(class) {
            Some(t) => t,
            None => return usage(err, "--max-risk is read, write or destructive"),
        },
        _ => return usage(err, "usage: boldos mcp [--max-risk read|write|destructive]"),
    };
    // Only the installed program: a build in a source tree must not write its text over the installed one.
    let installed = std::env::current_exe().and_then(std::fs::canonicalize);
    let installed = installed.is_ok_and(|p| p.starts_with(bold_proto::paths::INSTALL_PREFIX));
    let person = skill::refusal(nix::unistd::getuid().as_raw(), false).is_none();
    if let Some(home) = std::env::var_os("HOME").filter(|_| installed && person) {
        skill::refresh(std::path::Path::new(&home), &SKILL_FILES);
    }
    let stdin = std::io::stdin();
    let mut input = stdin.lock();
    let mut out = std::io::stdout().lock();
    match mcp::serve(&mut input, &mut out, helper, ceiling) {
        Ok(()) => 0,
        Err(e) => {
            let _ = writeln!(err, "boldos: mcp: {e}");
            ExitCode::Internal.code()
        }
    }
}

// ── schema ──────────────────────────────────────────────────────────────────────────────────────

fn cmd_schema(rest: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let mut name: Option<&str> = None;
    let mut check: Option<&str> = None;
    let mut write: Option<&str> = None;
    let mut it = rest.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--check" => match it.next() {
                Some(d) => check = Some(d),
                None => return usage(err, "--check needs a directory"),
            },
            "--write" => match it.next() {
                Some(d) => write = Some(d),
                None => return usage(err, "--write needs a directory"),
            },
            x if x.starts_with('-') => return usage(err, &format!("unknown option '{x}'")),
            x if name.is_none() => name = Some(x),
            _ => return usage(err, "too many arguments"),
        }
    }
    if let Some(nm) = name {
        if !schema::names().contains(&nm) {
            return usage(
                err,
                &format!(
                    "unknown schema '{nm}' (known: {})",
                    schema::names().join(" ")
                ),
            );
        }
    }
    let wanted: Vec<(&str, String)> = schema::schemas()
        .into_iter()
        .filter(|(nm, _)| name.is_none_or(|w| w == *nm))
        .collect();
    if let Some(dir) = write {
        for (nm, text) in &wanted {
            if let Err(e) =
                std::fs::write(std::path::Path::new(dir).join(format!("{nm}.json")), text)
            {
                let _ = writeln!(err, "boldos: cannot write {nm}.json: {e}");
                return ExitCode::Internal.code();
            }
        }
        let _ = writeln!(out, "wrote {} schema files to {dir}", wanted.len());
        return 0;
    }
    if let Some(dir) = check {
        let mut drift = 0;
        for (nm, text) in &wanted {
            match std::fs::read_to_string(std::path::Path::new(dir).join(format!("{nm}.json"))) {
                Ok(have) if have == *text => {}
                Ok(_) => {
                    drift += 1;
                    let _ = writeln!(err, "schema drift: {nm}.json differs from the code (regenerate: boldos schema --write {dir})");
                }
                Err(_) => {
                    drift += 1;
                    let _ = writeln!(err, "schema drift: {nm}.json is missing in {dir}");
                }
            }
        }
        if drift > 0 {
            return ExitCode::VerifyFailed.code();
        }
        let _ = writeln!(out, "schemas ok: {} files match", wanted.len());
        return 0;
    }
    match name {
        Some(_) => {
            for (_, text) in &wanted {
                let _ = write!(out, "{text}");
            }
        }
        None => {
            for nm in schema::names() {
                let _ = writeln!(out, "{nm}");
            }
        }
    }
    0
}

// ── verb commands ───────────────────────────────────────────────────────────────────────────────

/// `30s`, `10m`, `6h`, `2d` to seconds.
pub(crate) fn parse_duration(t: &str) -> Option<i64> {
    let (num, unit) = t.split_at_checked(t.len().checked_sub(1)?)?;
    let mult = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86_400,
        _ => return None,
    };
    num.parse::<i64>().ok()?.checked_mul(mult)
}

/// Turn the command line into the request args, checked against the verb table. A flag is the arg
/// name with `-` for `_`. The leading args of a verb that are ids, notes or enums may be bare words, in
/// table order (`needs set backup yours` is `need: backup, answer: yours`). A `secret_bytes` argument never comes
/// from argv (it would sit in `ps` and the shell history): a flag or a spare word for it is refused, and the
/// message does not quote the word. `secret.rs` fills it later from a hidden prompt or stdin.
fn build_args(v: &Verb, rest: &[String]) -> Result<Value, String> {
    let secret = |a: &&bold_proto::verb::ArgSpec| matches!(a.kind, ArgKind::SecretBytes { .. });
    let has_secret = v.args.iter().any(|a| secret(&a));
    let mut args = obj(vec![]);
    let mut it = rest.iter();
    while let Some(tok) = it.next() {
        let Some(flag) = tok.strip_prefix("--") else {
            let next = v
                .args
                .iter()
                .take_while(|a| {
                    matches!(
                        a.kind,
                        ArgKind::Id(_) | ArgKind::Enum(_) | ArgKind::Json { .. }
                    ) || (v.name, a.name) == ("ports", "port")
                })
                .find(|a| args.get(a.name).is_none());
            let Some(a) = next else {
                if has_secret {
                    return Err(secret::NO_ARGV.to_string());
                }
                return Err(format!("unexpected argument '{tok}'"));
            };
            let val = match a.kind {
                ArgKind::Json { max } => json_file(tok, max)?,
                ArgKind::Int { .. } => num(tok.parse().ok(), a.name, tok)?,
                _ => s(tok),
            };
            args.set(a.name, val);
            continue;
        };
        let key = flag.replace('-', "_");
        let Some(spec) = v.args.iter().find(|a| a.name == key) else {
            return Err(format!("unknown option '--{flag}' for {}", v.name));
        };
        if secret(&spec) {
            return Err(secret::NO_ARGV.to_string());
        }
        let value = if spec.kind == ArgKind::Bool {
            b(true)
        } else {
            let raw = it.next().ok_or_else(|| format!("--{flag} needs a value"))?;
            match spec.kind {
                ArgKind::Int { .. } => num(raw.parse().ok(), flag, raw)?,
                ArgKind::Secs { .. } => {
                    num(parse_duration(raw).or_else(|| raw.parse().ok()), flag, raw)?
                }
                ArgKind::Json { max } => json_file(raw, max)?,
                // `--scope exposure,secret-reach`: the wire joins the parts with `.` (an id has no `,`).
                ArgKind::Id(verb::IdKind::Scope) => s(&raw.replace(',', ".")),
                _ => s(raw),
            }
        };
        args.set(&key, value);
    }
    // The value arguments come later (`secret::fill`): check the rest with a stand-in for them.
    let mut check = args.clone();
    for a in v.args.iter().filter(secret) {
        check.set(a.name, s("x"));
    }
    verb::validate_args(v, &check)?;
    Ok(args)
}

/// A `json` argument: the file at `path` (`-`: stdin), read as the caller, at most `max` bytes, one JSON object.
fn json_file(path: &str, max: usize) -> Result<Value, String> {
    use std::io::Read;
    let mut text = String::new();
    let read = if path == "-" {
        std::io::stdin()
            .take(max as u64 + 1)
            .read_to_string(&mut text)
    } else {
        std::fs::File::open(path).and_then(|f| f.take(max as u64 + 1).read_to_string(&mut text))
    };
    read.map_err(|e| format!("cannot read {path}: {e}"))?;
    if text.len() > max {
        return Err(format!("{path} is larger than {max} bytes"));
    }
    match bold_proto::json::parse(&text) {
        Ok(v @ Value::Obj(_)) => Ok(v),
        Ok(_) => Err(format!("{path} is not a JSON object")),
        Err(e) => Err(format!("{path} is not JSON: {e}")),
    }
}

fn num(x: Option<i64>, flag: &str, raw: &str) -> Result<Value, String> {
    x.map(|x| n(x as f64))
        .ok_or_else(|| format!("--{flag}: '{raw}' is not a number"))
}

fn cmd_verb(
    v: &Verb,
    args: Value,
    json_mode: bool,
    helper: &dyn Helper,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let resp = match local::answer(v, &args, helper) {
        Some(Ok(resp)) => resp,
        Some(Err(m)) => return usage(err, &m),
        None => {
            if let Some(why) = signin::no_place_for_a_code(v, json_mode) {
                return usage(err, why);
            }
            let mut req = Request {
                tty: helper::on_terminal(),
                // A delegate's token goes only with a verb a delegate may call (`approval.ok`), never elsewhere.
                delegate: v
                    .surfaces
                    .delegate
                    .then(bold_proto::env::delegate_token)
                    .flatten(),
                ..helper::request(v.name, args)
            };
            // With no terminal helperd refuses the call itself, and a delegate is an agent.
            if v.name == "approval.ok" && req.tty && req.delegate.is_none() {
                let id = req.args.str_of("approval").unwrap_or_default();
                let run = format!("sudo boldos approval ok {id}");
                let Ok(mut human) = prompt::Tty::open() else {
                    return needs_terminal(v.name, &run, json_mode, out, err);
                };
                match approve::confirm(&id, helper, &mut human) {
                    Ok(true) => {}
                    Ok(false) => {
                        let mut e = Envelope::new(v.name, false);
                        e.error = Some("not approved: nothing changed".to_string());
                        e.ask_user = Some(AskUser::new(
                            "the answer was no",
                            &run,
                            AskWhere::OwnTerminal,
                        ));
                        return ask_exit(&e, json_mode, out, err);
                    }
                    Err(resp) => return finish(v, *resp, json_mode, out, err),
                }
            }
            if v.name == "approval.passphrase.set" {
                let human = if req.tty {
                    prompt::Tty::open().ok()
                } else {
                    None
                };
                let Some(mut human) = human else {
                    return needs_terminal(
                        v.name,
                        "sudo boldos approval passphrase set",
                        json_mode,
                        out,
                        err,
                    );
                };
                match setup::new_passphrase(&mut human) {
                    Some(p) => req.passphrase = Some(p),
                    None => {
                        let mut e = Envelope::new(v.name, false);
                        e.error = Some("no passphrase was set".to_string());
                        e.ask_user = Some(AskUser::new(
                            "the approval passphrase was not set",
                            "sudo boldos approval passphrase set",
                            AskWhere::OwnTerminal,
                        ));
                        return ask_exit(&e, json_mode, out, err);
                    }
                }
            }
            let mut resp = helper.call(&req);
            if let Ok(r) = &mut resp {
                signin::show_code(r);
                keep::add_lines(&req, r);
                ports::add_projects(&req, r);
            }
            return finish(v, resp, json_mode, out, err);
        }
    };
    finish_response(v, resp, json_mode, out)
}

fn finish_response(v: &Verb, mut resp: Response, json_mode: bool, out: &mut dyn Write) -> i32 {
    let code = helper::settle(&mut resp);
    if json_mode {
        print_json(v, &resp, code, out);
    } else {
        print_text(v, &resp, out);
    }
    code.code()
}

// ── setup ───────────────────────────────────────────────────────────────────────────────────────

/// Exit 3 with `ask_user`: this command needs a person at their own terminal.
fn needs_terminal(
    action: &str,
    run: &str,
    json_mode: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let mut e = Envelope::new(action, false);
    e.error = Some("this command needs a person at a terminal".to_string());
    e.ask_user = Some(AskUser::new(
        "it asks questions and a hidden passphrase, so a person must run it",
        run,
        AskWhere::OwnTerminal,
    ));
    ask_exit(&e, json_mode, out, err)
}

/// Exit 3 for a CLI-made answer: the one `ask_user` object in JSON (stdout), the same words in text.
/// A command that exits 3 always goes through here or through the helper's answer, so no exit 3 lacks it.
fn ask_exit(e: &Envelope, json_mode: bool, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let _ = writeln!(
        err,
        "boldos: {}",
        e.error.as_deref().unwrap_or("a person must act")
    );
    if json_mode {
        let _ = writeln!(out, "{}", json::to_string(&e.to_json()));
    } else if let Some(a) = &e.ask_user {
        let _ = writeln!(out, "{}", ask_text(a));
    }
    ExitCode::NeedsHuman.code()
}

/// Who must act for a plan, in words instead of its tier number (the number stays in `--json`).
fn plan_asks(plan: &Envelope) -> &'static str {
    let tier = plan
        .data
        .as_ref()
        .and_then(|d| d.get("tier"))
        .and_then(Value::as_i64)
        .unwrap_or(2);
    if tier >= 2 {
        "this asks you: apply stops (exit 3) until a person approves it"
    } else {
        "this runs without asking: apply takes a snapshot and rolls back on a red check"
    }
}

/// The plan in plain words: one line per check that will change, as got and want.
fn plan_words(plan: &Envelope) -> Vec<String> {
    let mut lines = Vec::new();
    let mut fine = Vec::new();
    for m in plan.data.iter().flat_map(|d| d.items("modules")) {
        let name = m.str_of("name").unwrap_or_default();
        let changes: Vec<&Value> = m.items("changes").collect();
        if changes.is_empty() {
            fine.push(name);
            continue;
        }
        // `needs_human`: a verify-only module. BoldOS never applies it, so the line says who does.
        let human = m.str_of("state").as_deref() == Some("needs_human");
        for c in &changes {
            let f = |k: &str| c.str_of(k).unwrap_or_default();
            lines.push(if human {
                format!(
                    "  {name}: {} is {}, but it must be {}. BoldOS does not change this: you do it, then run verify",
                    f("check"),
                    f("got"),
                    f("want")
                )
            } else {
                format!(
                    "  {name}: {} is {}, will be {}",
                    f("check"),
                    f("got"),
                    f("want")
                )
            });
        }
    }
    if lines.is_empty() {
        lines.push("  nothing to change".to_string());
    }
    if !fine.is_empty() {
        lines.push(format!("  already right: {}", fine.join(", ")));
    }
    lines
}

/// Print a response and return the exit code, by the same rules as every verb (`cmd_verb`).
fn finish(
    v: &Verb,
    resp: Result<Response, HelperError>,
    json_mode: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let resp = match resp {
        Ok(r) => r,
        Err(e) => {
            let (code, msg) = e.parts();
            let hint = match code {
                ExitCode::HelperUnreachable => "start the helper",
                _ => "report this",
            };
            return failure(v, code, &msg, hint, json_mode, out, err);
        }
    };
    finish_response(v, resp, json_mode, out)
}

fn failure(
    v: &Verb,
    code: ExitCode,
    msg: &str,
    hint: &str,
    json_mode: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let _ = writeln!(err, "boldos: {msg}");
    if json_mode {
        let mut e = Envelope::new(v.name, false);
        e.error = Some(msg.to_string());
        e.suggestion = Some(hint.to_string());
        let _ = writeln!(out, "{}", json::to_string(&e.to_json()));
    }
    code.code()
}

fn print_json(v: &Verb, r: &Response, code: ExitCode, out: &mut dyn Write) {
    let e = &r.envelope;
    let lines_ok = matches!(code, ExitCode::Ok | ExitCode::VerifyFailed);
    match v.name {
        "verify" if lines_ok => {
            for c in &e.checks {
                let _ = writeln!(out, "{}", c.emit());
            }
        }
        "events" if lines_ok => {
            if let Some(d) = &e.data {
                for ev in d.items("events") {
                    let _ = writeln!(out, "{}", json::to_string(ev));
                }
                if let Some(m) = d.field("meta") {
                    let _ = writeln!(out, "{}", json::to_string(m));
                }
            }
        }
        _ => {
            let _ = writeln!(out, "{}", json::to_string(&e.to_json()));
        }
    }
}

/// `ask_user` in text: the same three facts as the JSON object (`why`, `run`, `expires`).
fn ask_text(a: &AskUser) -> String {
    let mut t = format!(
        "needs a human ({}): {}\n  run: {}",
        a.at.name(),
        a.why,
        a.run
    );
    if let Some(x) = &a.expires {
        t.push_str(&format!("\n  expires: {x}"));
    }
    t
}

/// Text from outside (a service's log, an OS log line, a process name in the listener audit, a helper error) must
/// not drive the person's terminal: every control character except tab, and every bidi control, becomes `?`.
/// (`--json` output is for programs; its writer escapes C0 controls.)
pub(crate) fn plain_text(line: &str) -> String {
    line.chars()
        .map(|c| if unsafe_for_a_terminal(c) { '?' } else { c })
        .collect()
}

/// The text form of an answer. Every field in it can carry outside text, so each printed line goes through
/// `plain_text`; the newlines between lines are the only control characters written.
fn print_text(v: &Verb, r: &Response, out: &mut dyn Write) {
    let mut buf: Vec<u8> = Vec::new();
    print_text_raw(v, r, &mut buf);
    for line in String::from_utf8_lossy(&buf).lines() {
        let _ = writeln!(out, "{}", plain_text(line));
    }
}

/// A `svc.stop` or `app.stop` during an update's soak: say that health accepts the stop, and how to roll back.
fn soak_line(e: &Envelope) -> Option<String> {
    let soak = e.data.as_ref()?.field("soak")?;
    if !soak.is("excused") {
        return None;
    }
    let to = soak.str_of("to").unwrap_or_default();
    let rows: Vec<String> = soak
        .items("rows")
        .filter_map(|r| r.as_str().map(String::from))
        .collect();
    let when = soak
        .get("until_ms")
        .and_then(Value::as_i64)
        .map(|ms| {
            let ts = bold_proto::time::fmt_ts(ms);
            format!(" until {} UTC", ts.get(11..16).unwrap_or_default())
        })
        .unwrap_or_default();
    Some(format!(
        "update {to} is soaking{when}: health-2 accepts {} stopped. If the new release caused this, run: boldos update rollback",
        rows.join(", ")
    ))
}

/// The `status` summary line for the lifeboat: the mode of its normal rules and of its last resort, then the last kill
/// if there is one. The wire calls these two the lifeboat's "tiers"; owner text does not, so they are never read as a
/// risk tier (Tier 0/1/2).
/// None when the lifeboat is not installed (no `lifeboat` data, or `installed: false`).
fn lifeboat_line(e: &Envelope) -> Option<String> {
    let lb = e.data.as_ref()?.field("lifeboat")?;
    if !lb.is("installed") {
        return None;
    }
    let mode = |k: &str| lb.str_of(k).unwrap_or_else(|| "unknown".into());
    let mut line = format!(
        "lifeboat: normal {} \u{b7} last resort {}",
        mode("mode"),
        mode("last_resort")
    );
    if let Some(k) = lb.items("recent_kills").next() {
        let name = k.str_of("name").filter(|n| !n.is_empty());
        line.push_str(&format!(
            " \u{b7} last kill: {} ({}, {})",
            name.as_deref().unwrap_or("a process"),
            k.str_of("tier").unwrap_or_default().replace('-', " "),
            k.str_of("why").unwrap_or_default()
        ));
    }
    Some(line)
}

/// The `status` line for the last restart (`status.restart`): when, why, and which services are not running now.
fn restart_line(e: &Envelope) -> Option<String> {
    let r = e.data.as_ref()?.field("restart")?;
    let at = r.str_of("at")?;
    let detail = r.str_of("detail").unwrap_or_default();
    let why = match r.str_of("cause").as_deref() {
        Some("asked") => "a normal restart (a person or a program asked for it)".to_string(),
        Some("update") => format!("a macOS update ({detail})"),
        Some("panic") => format!("macOS crashed (kernel panic, report {detail})"),
        Some("no_shutdown") => {
            "the Mac stopped without a shutdown (a power cut, a freeze and a forced restart look the same)".to_string()
        }
        _ => format!("cause unknown ({detail})"),
    };
    let down: Vec<String> = r
        .items("not_running")
        .filter_map(|c| Some(format!("{} ({})", c.str_of("id")?, c.str_of("state")?)))
        .collect();
    let services = match r.field("not_running") {
        None => "services: unknown, the supervisor does not answer".to_string(),
        Some(_) if down.is_empty() => "all background services are back".to_string(),
        Some(_) => format!("not running now: {}", down.join(", ")),
    };
    Some(format!(
        "last restart: {} {} UTC, {why}; {services}",
        at.get(..10).unwrap_or_default(),
        at.get(11..16).unwrap_or_default()
    ))
}

/// The `status` line for the lifeboat's overload log (`status.lifeboat.last_overload`): when the last overload began,
/// how long it lasted, and the biggest process in it, e.g. `last overload: 2026-12-16 14:03 UTC, 12.5 min, top: Xcode
/// 9.0 GB (owner)`. While a window has no close line yet: `overload now: since ..., 3.0 min so far, ...`. None when
/// the lifeboat is not installed or has never logged an overload.
fn overload_line(e: &Envelope) -> Option<String> {
    let lb = e.data.as_ref()?.field("lifeboat")?;
    if !lb.is("installed") {
        return None;
    }
    let o = lb.field("last_overload")?;
    let since = o.num_of("since_ts")?;
    let ts = bold_proto::time::fmt_ts(since as i64);
    let when = format!(
        "{} {} UTC",
        ts.get(..10).unwrap_or_default(),
        ts.get(11..16).unwrap_or_default()
    );
    let mins = o.num_of("minutes").unwrap_or(0.0);
    let open = o.is("open");
    let mut line = if open {
        format!("overload now: since {when}, {mins:.1} min so far")
    } else {
        format!("last overload: {when}, {mins:.1} min")
    };
    let w = o.field("worst");
    let name = w.and_then(|w| w.str_of("name")).filter(|n| !n.is_empty());
    if let (Some(name), Some(mb)) = (name, w.and_then(|w| w.num_of("mb"))) {
        line.push_str(&format!(", top: {name} {:.1} GB", mb / 1024.0));
        if let Some(c) = w.and_then(|w| w.str_of("class")).filter(|c| !c.is_empty()) {
            line.push_str(&format!(" ({c})"));
        }
    }
    Some(line)
}

fn print_text_raw(v: &Verb, r: &Response, out: &mut dyn Write) {
    let e = &r.envelope;
    let _ = writeln!(out, "{} {}", if e.ok { "ok" } else { "NOT OK" }, e.action);
    for c in &e.checks {
        let mark = if c.failed() {
            "RED "
        } else if c.want == "info" {
            "info"
        } else if c.got == "waiting" {
            "wait"
        } else {
            "ok  "
        };
        // The severity shows only when it is not info; the why is in the JSON.
        let sev = match c.severity {
            bold_proto::Severity::Info => String::new(),
            s => format!("[{}] ", s.name()),
        };
        let _ = writeln!(
            out,
            "  {mark} {sev}{}/{} want={} got={} {}",
            c.module, c.check, c.want, c.got, c.detail
        );
    }
    if v.name == "events" {
        for ev in e.data.iter().flat_map(|d| d.items("events")) {
            let f = |k: &str| ev.str_of(k).unwrap_or_default();
            let _ = writeln!(out, "  {} {:5} {} {}", f("ts"), f("sev"), f("id"), f("msg"));
        }
    } else if v.name == "logs" && e.data.is_some() {
        let d = e.data.as_ref();
        for l in d.into_iter().flat_map(|d| d.items("lines")) {
            let _ = writeln!(out, "{}", plain_text(l.as_str().unwrap_or_default()));
        }
        if d.is_some_and(|d| d.is("truncated")) {
            let _ = writeln!(out, "(older lines are left out: raise --limit or --since)");
        }
    } else if v.name == "plan" && e.data.is_some() {
        for l in plan_words(e) {
            let _ = writeln!(out, "{l}");
        }
        let _ = writeln!(out, "{}", plan_asks(e));
    } else if let Some(t) = e.data.as_ref().and_then(|d| views::text(v.name, d)) {
        let _ = writeln!(out, "{t}");
    } else if let Some(d) = &e.data {
        let _ = writeln!(out, "{}", json::to_pretty(d));
    }
    if let Some(line) = soak_line(e) {
        let _ = writeln!(out, "{line}");
    }
    if v.name == "status" {
        if let Some(line) = restart_line(e) {
            let _ = writeln!(out, "{line}");
        }
        if let Some(line) = lifeboat_line(e) {
            let _ = writeln!(out, "{line}");
        }
        if let Some(line) = overload_line(e) {
            let _ = writeln!(out, "{line}");
        }
    }
    if let Some(m) = &e.error {
        let _ = writeln!(out, "error: {m}");
    }
    if let Some(m) = &e.suggestion {
        let _ = writeln!(out, "suggestion: {m}");
    }
    if let Some(a) = &e.ask_user {
        let _ = writeln!(out, "{}", ask_text(a));
    }
    for nx in &e.next {
        let _ = writeln!(out, "next: {nx}");
    }
}

#[cfg(test)]
mod tests {
    /// Safety rule 1 (R1.3): a secret value never comes from argv, and the refusal does not repeat the word.
    #[test]
    fn a_secret_value_on_the_command_line_is_refused_and_not_quoted() {
        let w = |xs: &[&str]| xs.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let add = verb::find("secret.add").unwrap();
        for words in [
            w(&["openai", "sk-argv-0123456789"]),
            w(&["openai", "--value", "sk-argv-0123456789"]),
        ] {
            let e = build_args(add, &words).unwrap_err();
            assert!(!e.contains("sk-argv"), "{e}");
            assert!(e.contains("never comes from the command line"), "{e}");
        }
        // Negative control: the name alone is fine; the value is filled later.
        let ok = build_args(add, &w(&["openai"])).unwrap();
        assert_eq!(ok.str_of("secret").as_deref(), Some("openai"));
        assert!(ok.get("value").is_none());
    }

    /// `disk rubric set FILE`: the CLI reads the file as the caller and sends the object; a file that is not one
    /// JSON object, or is missing, is refused before any call.
    #[test]
    fn a_json_argument_is_read_from_a_file() {
        let w = |xs: &[&str]| xs.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let words = w(&["disk", "rubric", "set", "x.json"]);
        let (v, rest) = resolve(&words).unwrap();
        assert_eq!((v.name, rest.len()), ("disk.rubric.set", 1));
        let dir = std::env::temp_dir().join(format!("boldos-cli-json-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let good = dir.join("r.json");
        std::fs::write(&good, r#"{"v":1,"weights":{"dead":10}}"#).unwrap();
        let bad = dir.join("bad.json");
        std::fs::write(&bad, "[1,2]").unwrap();
        let ok = build_args(v, &w(&[good.to_str().unwrap()])).unwrap();
        let r = ok.get("rubric").unwrap();
        assert_eq!(r.get("weights").and_then(|x| x.num_of("dead")), Some(10.0));
        assert!(build_args(v, &w(&[bad.to_str().unwrap()]))
            .unwrap_err()
            .contains("not a JSON object"));
        assert!(build_args(
            v,
            &w(&["--rubric", dir.join("none.json").to_str().unwrap()])
        )
        .unwrap_err()
        .contains("cannot read"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn uninstall_runs_only_as_root_with_known_flags_and_an_installed_script() {
        let w = |xs: &[&str]| xs.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let ok = uninstall_plan(&w(&["--dry-run", "--leave-accounts"]), 0, true);
        assert_eq!(ok.ok(), Some(w(&["--dry-run", "--leave-accounts"])));
        let code = |r: Result<Vec<String>, (ExitCode, String)>| r.err().map(|e| e.0.code());
        // negative controls: not root, an unknown flag, no installed release
        assert_eq!(code(uninstall_plan(&w(&[]), 501, true)), Some(4));
        assert_eq!(code(uninstall_plan(&w(&["--force"]), 0, true)), Some(64));
        assert_eq!(
            code(uninstall_plan(&w(&[]), 0, false)),
            Some(ExitCode::StateConflict.code())
        );
    }

    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|x| x.to_string()).collect()
    }

    /// Fuzz finding: only `logs` lines went through `plain_text`. A verify line's `got` and `detail` (the
    /// listener audit names other users' processes), an event's `msg` (collectors read OS logs), the error, the
    /// suggestion, `ask_user` and `next` reached the terminal raw, so an escape could recolour, retitle or hide
    /// text, and a bidi override could make the `run:` line read differently from what it runs.
    #[test]
    fn no_text_field_can_carry_a_terminal_escape() {
        let esc = "x\u{1b}]0;pwn\u{7}\u{1b}[2Ky\u{202e}gnp.exe\u{9b}31m";
        let mut e = Envelope::new("verify", false);
        e.checks = vec![bold_proto::VerifyLine {
            module: esc.to_string(),
            check: esc.to_string(),
            want: esc.to_string(),
            got: esc.to_string(),
            ok: false,
            detail: esc.to_string(),
            ..Default::default()
        }];
        e.error = Some(esc.to_string());
        e.suggestion = Some(esc.to_string());
        e.next = vec![esc.to_string()];
        e.ask_user = Some(AskUser::new(esc, esc, AskWhere::OwnTerminal));
        e.data = Some(obj(vec![(
            "events",
            Value::Arr(vec![obj(vec![("msg", s(esc)), ("ts", s(esc))])]),
        )]));
        let r = Response {
            id: "1".to_string(),
            exit: ExitCode::NeedsHuman,
            envelope: e,
        };
        for verb in ["verify", "events", "status"] {
            let mut out = Vec::new();
            print_text(verb::find(verb).unwrap(), &r, &mut out);
            let text = String::from_utf8(out).unwrap();
            let bad: Vec<char> = text
                .chars()
                .filter(|c| *c != '\n' && unsafe_for_a_terminal(*c))
                .collect();
            assert!(bad.is_empty(), "{verb}: {bad:?} in {text:?}");
        }
    }

    #[test]
    fn verify_text_shows_a_severity_only_when_it_is_not_info() {
        let line = |check: &str, severity| bold_proto::VerifyLine {
            module: "security".into(),
            check: check.into(),
            want: "info".into(),
            got: "off".into(),
            ok: true,
            detail: "d".into(),
            severity,
            why: "w".into(),
        };
        let mut e = Envelope::new("verify", true);
        e.checks = vec![
            line("gatekeeper", bold_proto::Severity::High),
            line("guest", bold_proto::Severity::Info),
        ];
        let r = Response {
            id: "1".to_string(),
            exit: ExitCode::Ok,
            envelope: e,
        };
        let mut out = Vec::new();
        print_text(verb::find("verify").unwrap(), &r, &mut out);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("info [high] security/gatekeeper"), "{text}");
        assert!(text.contains("info security/guest"), "{text}");
        assert!(!text.contains("[info]"), "{text}");
    }

    #[test]
    fn a_group_word_lists_its_verbs_and_a_stranger_stays_unknown() {
        let w =
            |a: &[&str]| unknown_command(&a.iter().map(|s| (*s).to_string()).collect::<Vec<_>>());
        let m = w(&["update"]);
        assert!(
            m.contains("boldos update apply") && m.contains("boldos update rollback"),
            "{m}"
        );
        assert!(!m.contains("unknown"), "{m}");
        // Negative controls: a word that starts no verb name, and a verb name's prefix that is not a whole word.
        assert_eq!(w(&["frobnicate"]), "unknown command 'frobnicate'");
        assert_eq!(w(&["upd"]), "unknown command 'upd'");
    }

    #[test]
    fn log_text_cannot_carry_a_terminal_escape() {
        assert_eq!(plain_text("a\u{1b}[31mred\u{7}\tok"), "a?[31mred?\tok");
        let v = verb::find("logs").unwrap();
        let mut e = Envelope::new("logs", true);
        e.data = Some(obj(vec![(
            "lines",
            Value::Arr(vec![s("x\u{1b}]0;pwn\u{7}y")]),
        )]));
        let mut out = Vec::new();
        print_text(
            v,
            &Response {
                id: String::new(),
                exit: ExitCode::Ok,
                envelope: e,
            },
            &mut out,
        );
        let text = String::from_utf8(out).unwrap();
        assert!(
            !text.contains('\u{1b}') && text.contains("x?]0;pwn?y"),
            "{text:?}"
        );
    }

    /// The local commands: each takes its own words, and leaves a `--help` that is its own to the one help text.
    /// Not `energy run` and `tcc run`: with a fault here they would start their loop on this Mac.
    #[test]
    fn a_local_command_takes_its_words_and_help_stays_help() {
        struct NoHelper;
        impl Helper for NoHelper {
            fn call(&self, _: &Request) -> Result<Response, HelperError> {
                Err(HelperError::Unreachable("no helper".into()))
            }
        }
        let go = |line: &str| {
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let words: Vec<&str> = line.split_whitespace().collect();
            let code = run(&args(&words), &NoHelper, &mut out, &mut err);
            let text = [out, err].concat();
            (code, String::from_utf8(text).unwrap())
        };
        for line in [
            "vm shutdown --help",
            "keep add x --help",
            "sim -h",
            "browser run -h",
            "device up --help",
            "device lease any -h -- x",
            "cpu since-boot --help",
            "cpu since-boot -- -h",
            "tcc screen --help",
            "tcc press -h",
            "battery run --help",
            "battery low --help",
            "net run --help",
            "tokens scan --help",
            "tokens export -- --help",
            "status --help",
        ] {
            assert_eq!(go(line), (0, format!("{}\n", help())), "{line}");
        }
        // Each of these is refused by the command itself, and nothing runs.
        for (line, code, says) in [
            ("secret run --help", 64, "secret run"),
            ("slot --help", 64, "boldos slot run"),
            ("vm --help", 64, "boldos vm"),
            ("vm shutdown", 64, "slot"),
            ("keep nope -- --help", 64, "usage: boldos keep"),
            ("sim nope -- --help", 64, "usage: boldos sim"),
            ("browser nope -- --help", 64, "usage: boldos browser"),
            ("device lease -- --help", 64, "unknown option --"),
            ("device nope", 64, "unexpected argument 'nope'"),
            ("energy nope", 64, "unexpected argument 'nope'"),
            ("cpu since-boot nope", 64, "cpu since-boot: unknown"),
            ("tcc nope", 64, "unexpected argument 'nope'"),
            ("tcc run --state /dev/null/x", 70, "cannot make /dev/null/x"),
            ("battery run", 77, "battery run needs root"),
            ("net run", 77, "net run needs root"),
            ("tokens scan", 4, "token tracking is off"),
            ("tokens export", 4, "token tracking is off"),
            ("tokens import x", 4, "token tracking is off"),
            ("tokens nope", 64, "unexpected argument 'nope'"),
        ] {
            let (got, text) = go(line);
            assert_eq!(got, code, "{line}: {text}");
            assert!(text.contains(says), "{line}: {text}");
        }
    }

    #[test]
    fn expose_takes_the_app_before_or_after_the_door() {
        let a = |l: &[&str]| expose_word_order(args(l));
        assert_eq!(
            a(&["expose", "ollama", "lan"]),
            args(&["expose", "lan", "ollama"])
        );
        assert_eq!(
            a(&["expose", "lan", "ollama"]),
            args(&["expose", "lan", "ollama"])
        );
        assert_eq!(
            a(&["expose", "ollama", "off"]),
            args(&["expose", "off", "ollama"])
        );
        assert_eq!(a(&["app", "info", "lan"]), args(&["app", "info", "lan"]));
        let swapped = a(&["expose", "ollama", "lan"]);
        assert_eq!(
            resolve(&swapped).map(|(v, w)| (v.name, w.to_vec())),
            Some(("expose.lan", args(&["ollama"])))
        );
    }

    #[test]
    fn a_tailnet_ssh_client_marks_expose_tailnet() {
        let v = verb::find("expose.tailnet").unwrap();
        let base = || build_args(v, &args(&["ollama"])).unwrap();
        let via = |c: Option<&str>| with_origin(v, base(), c).str_of("via");
        assert_eq!(
            via(Some("100.101.102.103 50000 100.64.0.1 22")).as_deref(),
            Some("tailnet")
        );
        assert_eq!(
            via(Some("fd7a:115c:a1e0::1 50000 fd7a:115c:a1e0::2 22")).as_deref(),
            Some("tailnet")
        );
        for other in [
            Some("192.168.1.5 1 192.168.1.9 22"),
            Some("100.128.0.1 1 2 22"),
            Some(""),
            None,
        ] {
            assert_eq!(via(other), None, "{other:?}");
        }
        let off = verb::find("expose.off").unwrap();
        let a = build_args(off, &args(&["ollama"])).unwrap();
        assert!(with_origin(off, a, Some("100.100.1.1 1 2 22"))
            .get("via")
            .is_none());
        let explicit = build_args(v, &args(&["ollama", "--via", "local"])).unwrap();
        assert_eq!(
            with_origin(v, explicit, Some("100.100.1.1 1 2 22"))
                .str_of("via")
                .as_deref(),
            Some("local")
        );
    }

    #[test]
    fn a_duration_is_a_number_and_one_known_unit() {
        assert_eq!(parse_duration("10m"), Some(600));
        for bad in [
            "",
            "m",
            "10",
            "10x",
            "10\u{43c}",
            "\u{43c}",
            "9999999999999999d",
        ] {
            assert_eq!(parse_duration(bad), None, "{bad:?}");
        }
        let ev = verb::find("events").unwrap();
        assert!(build_args(ev, &args(&["--since", "10\u{43c}"])).is_err());
    }

    #[test]
    fn command_line_becomes_checked_args() {
        let ev = verb::find("events").unwrap();
        let a = build_args(
            ev,
            &args(&[
                "--since",
                "6h",
                "--boot",
                "-1",
                "--min-sev",
                "warn",
                "--summary",
            ]),
        )
        .unwrap();
        assert_eq!(a.get("since").and_then(Value::as_i64), Some(21_600));
        assert_eq!(a.get("boot").and_then(Value::as_i64), Some(-1));
        assert_eq!(a.str_of("min_sev").as_deref(), Some("warn"));
        assert!(build_args(ev, &args(&["--after", "garbage"])).is_err());
        assert!(build_args(ev, &args(&["--grep", "x"])).is_err());
        assert!(build_args(verb::find("status").unwrap(), &args(&["extra"])).is_err());
        let words = args(&["job", "wait", "j1"]);
        let (v, rest) = resolve(&words).unwrap();
        assert_eq!(v.name, "job.wait");
        assert_eq!(
            build_args(v, rest).unwrap().str_of("job").as_deref(),
            Some("j1")
        );
        assert!(resolve(&args(&["--json", "status"])).is_none());
        assert_eq!(
            build_args(verb::find("verify").unwrap(), &args(&["power"]))
                .unwrap()
                .str_of("module")
                .as_deref(),
            Some("power")
        );
        // `boldos confirm <txn>` keeps an armed lockout change; `--deadline 10m` sets its window.
        let words = args(&["confirm", "t-20261210t120000z-apply-91c2"]);
        let (v, rest) = resolve(&words).unwrap();
        assert_eq!(v.name, "confirm");
        assert_eq!(
            build_args(v, rest).unwrap().str_of("txn").as_deref(),
            Some("t-20261210t120000z-apply-91c2")
        );
        let repair = verb::find("module.repair").unwrap();
        let a = build_args(repair, &args(&["power", "--deadline", "10m"])).unwrap();
        assert_eq!(a.get("deadline").and_then(Value::as_i64), Some(600));
        assert!(build_args(repair, &args(&["power", "--deadline", "2h"])).is_err());
        // `approval delegate add ci --scope exposure,defences --until 8h`: the wire joins the scope with `.`.
        let words = args(&[
            "approval",
            "delegate",
            "add",
            "ci",
            "--scope",
            "exposure,defences",
            "--until",
            "8h",
        ]);
        let (v, rest) = resolve(&words).unwrap();
        assert_eq!(v.name, "approval.delegate.add");
        let a = build_args(v, rest).unwrap();
        assert_eq!(a.str_of("name").as_deref(), Some("ci"));
        assert_eq!(a.str_of("scope").as_deref(), Some("exposure.defences"));
        assert_eq!(a.get("until").and_then(Value::as_i64), Some(28_800));
    }

    /// The longest verb wins (`needs` and `needs.set` both exist), and the leading id or enum args take
    /// bare words in table order.
    #[test]
    fn longest_verb_and_leading_bare_words() {
        let words = args(&["needs", "set", "backup", "yours"]);
        let (v, rest) = resolve(&words).unwrap();
        assert_eq!(v.name, "needs.set");
        let a = build_args(v, rest).unwrap();
        assert_eq!(a.str_of("need").as_deref(), Some("backup"));
        assert_eq!(a.str_of("answer").as_deref(), Some("yours"));
        assert!(build_args(v, &args(&["backup", "maybe"])).is_err());
        assert!(build_args(v, &args(&["backup", "ours", "tm", "extra"])).is_err());
        let words = args(&["needs", "backup"]);
        let (v, rest) = resolve(&words).unwrap();
        assert_eq!((v.name, rest.len()), ("needs", 1));
        let words = args(&["needs", "--need", "backup"]);
        assert_eq!(resolve(&words).unwrap().0.name, "needs");
        let words = args(&["secret", "grant", "openai", "agent:claude"]);
        let (v, rest) = resolve(&words).unwrap();
        let a = build_args(v, rest).unwrap();
        assert_eq!(a.str_of("subject").as_deref(), Some("agent:claude"));
        // A bare word never reaches an arg after a non-id one: `logs demo 5` stays an error.
        assert!(build_args(verb::find("logs").unwrap(), &args(&["demo", "5"])).is_err());
    }

    #[test]
    fn a_stop_during_the_soak_says_health_accepts_it_and_how_to_roll_back() {
        let mut e = Envelope::new("svc.stop", true);
        e.data = Some(json::parse(r#"{"row":"ollama","soak":{"txn":"t1","to":"0.2.0","rows":["ollama"],"excused":true,"until_ms":1000000000123}}"#).unwrap());
        assert_eq!(
            soak_line(&e).unwrap(),
            "update 0.2.0 is soaking until 01:46 UTC: health-2 accepts ollama stopped. If the new release caused this, run: boldos update rollback"
        );
        e.data = Some(
            json::parse(
                r#"{"soak":{"to":"0.2.0","rows":["a","b"],"excused":true,"until_ms":null}}"#,
            )
            .unwrap(),
        );
        assert!(soak_line(&e)
            .unwrap()
            .starts_with("update 0.2.0 is soaking: health-2 accepts a, b stopped."));
        e.data = Some(json::parse(r#"{"soak":{"to":"0.2.0","excused":false}}"#).unwrap());
        assert!(soak_line(&e).is_none());
        e.data = Some(json::parse(r#"{"row":"ollama"}"#).unwrap());
        assert!(soak_line(&e).is_none());
    }

    #[test]
    fn status_says_both_lifeboat_modes_and_the_last_kill() {
        let mut e = Envelope::new("status", true);
        e.data = Some(json::parse(r#"{"lifeboat":{"installed":true,"mode":"dry-run","last_resort":"armed","recent_kills":[{"name":"perl","tier":"last-resort","why":"last-resort"}]}}"#).unwrap());
        assert_eq!(
            lifeboat_line(&e).unwrap(),
            "lifeboat: normal dry-run \u{b7} last resort armed \u{b7} last kill: perl (last resort, last-resort)"
        );
        e.data = Some(json::parse(r#"{"lifeboat":{"installed":false}}"#).unwrap());
        assert!(lifeboat_line(&e).is_none());
        assert!(overload_line(&e).is_none());
        e.data = Some(json::parse(r#"{"lifeboat":{"installed":true,"last_overload":{"since_ts":1765893780000,"open":false,"minutes":12.5,"worst":{"name":"Xcode","class":"owner","mb":9216}}}}"#).unwrap());
        assert_eq!(
            overload_line(&e).unwrap(),
            "last overload: 2025-12-16 14:03 UTC, 12.5 min, top: Xcode 9.0 GB (owner)"
        );
        e.data =
            Some(json::parse(r#"{"lifeboat":{"installed":true,"last_overload":null}}"#).unwrap());
        assert!(overload_line(&e).is_none());
    }

    #[test]
    fn plan_words_say_who_does_a_needs_human_step() {
        let plan = json::parse(r#"{"modules":[{"name":"filevault","state":"needs_human","changes":[{"check":"on","want":"on","got":"off"}]},{"name":"power","state":"needs_change","changes":[{"check":"sleep","want":"0","got":"10"}]}]}"#).unwrap();
        let mut e = Envelope::new("plan", true);
        e.data = Some(plan);
        let lines = plan_words(&e);
        assert!(
            lines[0]
                .contains("filevault: on is off, but it must be on. BoldOS does not change this"),
            "{lines:?}"
        );
        assert_eq!(lines[1], "  power: sleep is 10, will be 0");
        // The tier is said in words, never as a number.
        assert!(
            plan_asks(&e).starts_with("this asks you"),
            "no tier: fail toward a person"
        );
        e.data.as_mut().unwrap().set("tier", json::n(1.0));
        assert!(plan_asks(&e).starts_with("this runs without asking"));
    }

    #[test]
    fn the_skill_matches_the_binary() {
        // Every exit code is in the skill's table, with its real name.
        for e in ExitCode::ALL {
            let row = format!("| {} | {} |", e.code(), e.name());
            assert!(SKILL.contains(&row), "SKILL.md lacks the row {row}");
        }
        assert!(SKILL.starts_with("---\nname: boldos\ndescription: "));
        // Every `boldos ...` command the skill and its references show is a local command or a verb.
        let local = [
            "schema", "skill", "setup", "mcp", "events", "timeline", "slot", "vm", "sim",
            "browser", "package", "keep", "compute",
        ];
        let secret_local = |w: &[String]| {
            w.len() >= 2 && w[0] == "secret" && secret::LOCAL.contains(&w[1].as_str())
        };
        assert!(
            SKILL.contains("boldos skill install"),
            "the skill must name skill install"
        );
        assert!(
            SKILL_APPS.contains("boldos expose lan <app>"),
            "the apps reference must name expose lan"
        );
        for doc in [SKILL, SKILL_APPS, SKILL_DOOR_B, agent_note::BLOCK] {
            for span in doc.split('`').skip(1).step_by(2) {
                let span = span.trim_start_matches("/usr/local/bin/");
                let Some(cmd) = span.strip_prefix("boldos ") else {
                    continue;
                };
                let words: Vec<String> = cmd
                    .split_whitespace()
                    .take_while(|w| {
                        w.chars()
                            .all(|c| c.is_ascii_lowercase() || c == '.' || c == '-')
                            && !w.starts_with('-')
                    })
                    .map(String::from)
                    .collect();
                let first = words.first().map(String::as_str).unwrap_or("");
                assert!(
                    local.contains(&first)
                        || secret_local(&words)
                        || resolve(&words).is_some()
                        || {
                            // a trailing id or argument word: `app install ollama` stops at the verb
                            (1..words.len()).any(|k| resolve(&words[..k]).is_some())
                        },
                    "the skill shows `boldos {cmd}`, which is no command or verb"
                );
            }
        }
        for name in [None, Some("apps"), Some("door-b")] {
            assert!(skill_text(name).is_some());
        }
        assert!(skill_text(Some("nope")).is_none());
    }

    fn ask_object(json_text: &str) -> Value {
        json::parse(json_text.trim())
            .unwrap()
            .get("ask_user")
            .cloned()
            .unwrap()
    }

    #[test]
    fn every_cli_exit_3_carries_one_uniform_ask_user() {
        // A command that needs a terminal: JSON has the four keys (`expires` null), text has the same words.
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = needs_terminal(
            "setup.apply",
            "sudo boldos setup --answers a.json",
            true,
            &mut out,
            &mut err,
        );
        assert_eq!(code, 3);
        let a = ask_object(&String::from_utf8(out).unwrap());
        assert_eq!(
            a.str_of("run").as_deref(),
            Some("sudo boldos setup --answers a.json")
        );
        assert_eq!(a.str_of("where").as_deref(), Some("own_terminal"));
        assert!(a.str_of("why").is_some());
        assert_eq!(
            a.get("expires"),
            Some(&Value::Null),
            "the key is there, null"
        );
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(
            needs_terminal("setup.apply", "sudo boldos x", false, &mut out, &mut err),
            3
        );
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("needs a human (own_terminal)") && text.contains("run: sudo boldos x"),
            "{text}"
        );
        // An approval carries its expiry in both forms.
        let ask = AskUser::new("w", "sudo boldos approval ok a_1", AskWhere::OwnTerminal)
            .until("2026-12-10T10:10:00.000Z");
        assert!(ask_text(&ask).ends_with("\n  expires: 2026-12-10T10:10:00.000Z"));
        assert_eq!(
            ask.to_json().str_of("expires").as_deref(),
            Some("2026-12-10T10:10:00.000Z")
        );
        // A helper that says exit 3 with no ask_user broke the contract: exit 70, never a bare 3.
        let bad = Response {
            id: String::new(),
            exit: ExitCode::NeedsHuman,
            envelope: Envelope::new("module.repair", false),
        };
        let mut out = Vec::new();
        let v = verb::find("module.repair").unwrap();
        assert_eq!(finish_response(v, bad, true, &mut out), 70);
        assert!(String::from_utf8(out).unwrap().contains("no ask_user"));
    }
}
