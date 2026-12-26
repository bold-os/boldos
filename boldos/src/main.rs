//! Bold — the `BoldOS` supervisor on the vendored s6 keepers. One binary; installed by
//! scripts/sup/install-boldos.sh.
//!
//!   bold [daemon] [--tree NAME] [flags]   the long-lived supervisor launchd starts
//!   bold run <id>        a service's run script (generated scan/<id>/run execs this)
//!   bold ready-spawn|ready <id> <pid> <start-us>   the ready probe of a run, in two spawned stages (internal)
//!   bold finish <id> …   a service's finish script (backoff / give-up)
//!   bold status [--json] human or JSON status of the tree
//!   bold reload [--json] re-read the registry (the running Bold's `reload` verb)
//!   bold drain [--json]  stop every row in reverse `after` order, keep them stopped; Bold stays up
//!   bold undrain [--json]  end a drain: the rows it held may start (a drain also ends at a reboot or when `start` frees its last row)
//!   bold start|stop|restart <id> [--json]  the running Bold's `start`/`stop`/`restart` verb for one row (helperd's app and update verbs)
//!   bold restart <id> --keep-stopped [--json]  a restart that leaves a row stopped by request stopped (an update rollback)
//!   bold responsible <pid>  the TCC responsible process of a pid (step 4 diagnostic)
//! Shared flags: --tree --state --root --s6-bin --registry-json <file> --namespace <ns>
//! Daemon only: --svc-uid <uid> (the rows' uid; when it is the daemon's own, only root may change state)

// `unsafe_code` is forbidden for the whole crate in Cargo.toml (`[lints.rust]`, 2026-12-20). The system calls
// with no safe form in std, rustix or nix are in crates/bold-sys, re-exported by src/sys.rs (docs/rust-quality.md).
mod quiet;

macro_rules! outln { ($($a:tt)*) => { $crate::quiet::out(format_args!($($a)*), $crate::quiet::OnPipe::Exit) } }
macro_rules! errln { ($($a:tt)*) => { $crate::quiet::err(format_args!($($a)*), $crate::quiet::OnPipe::Exit) } }
macro_rules! logeln { ($($a:tt)*) => { $crate::quiet::err(format_args!($($a)*), $crate::quiet::OnPipe::Ignore) } }
mod backoff;
mod ballast;
mod client;
mod cred;
mod ctx;
mod daemon;
mod finish;
mod guard;
pub(crate) use bold_proto::json;
mod keeper;
mod pcballast;
mod plan;
mod probe;
mod registry;
mod run;
mod s6;
mod schedule;
mod slow;
mod state;
mod svcdir;
mod sys;
mod verdict;
mod wear;

const USAGE: &str = "usage: bold-sup [daemon] [--tree NAME] [--state DIR] [--root DIR] [--s6-bin DIR] [--namespace NS] [--registry-json FILE] [--svc-uid UID]
       bold-sup run <id> [flags] · bold-sup ready-spawn|ready <id> <pid> <start-us> (internal) · bold-sup finish <id> <exitcode> <signal> … · bold-sup status [--json] · bold-sup reload [--json] · bold-sup drain [--json] · bold-sup undrain [--json] · bold-sup shutdown [--json] · bold-sup start|stop|restart <id> [--json] · bold-sup restart <id> --keep-stopped [--json] · bold-sup responsible <pid>";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // The pcontrol ballast (pcballast.rs): hidden, started by the supervisor under `taskpolicy -P kill`. Before the
    // flags are parsed: it needs none and must not touch the state directory.
    if args.first().is_some_and(|a| pcballast::is_fill(a)) {
        std::process::exit(pcballast::cmd_fill(args.get(1).map(String::as_str)));
    }
    // A cmd probe of a row with a user under a root supervisor (cred.rs): before the flags are parsed, so the probe's
    // own argv is passed on as it is.
    if args.first().map(String::as_str) == Some(cred::DROP_EXEC) {
        cred::cmd_drop_exec(&args[1..]);
    }
    let json_flag = args.iter().any(|a| a == "--json");
    let keep_stopped = args.iter().any(|a| a == "--keep-stopped");
    let args: Vec<String> = args.into_iter().filter(|a| a != "--json" && a != "--keep-stopped").collect();
    let (ctx, pos) = match ctx::Ctx::from_args(&args) {
        Ok(x) => x,
        Err(e) => {
            errln!("bold-sup: {e}\n{USAGE}");
            std::process::exit(64);
        }
    };
    let verb = pos.first().map_or("daemon", String::as_str);
    let id = pos.get(1).cloned();
    let need_id = || -> String {
        match &id {
            Some(i) if bold_proto::ident::id_ok(i) => i.clone(),
            _ => {
                errln!("bold-sup {verb}: needs a registry id\n{USAGE}");
                std::process::exit(64);
            }
        }
    };
    let code = match verb {
        "daemon" => daemon::cmd_daemon(ctx),
        "run" => run::cmd_run(&ctx, &need_id()),
        "ready-spawn" | "ready" => {
            need_id(); // validates pos[1]; cmd_ready reads it with the rest
            run::cmd_ready(&ctx, &pos[1..], verb == "ready-spawn")
        }
        "finish" => finish::cmd_finish(&ctx, &need_id(), &pos[2..]),
        "status" => client::cmd_status(&ctx, json_flag),
        "reload" => client::cmd_reload(&ctx, json_flag),
        "drain" => client::cmd_drain(&ctx, json_flag),
        "undrain" => client::cmd_undrain(&ctx, json_flag),
        "shutdown" => client::cmd_shutdown(&ctx, json_flag),
        "restart" => client::cmd_row(&ctx, verb, &need_id(), json_flag, keep_stopped),
        _ if keep_stopped => {
            errln!("bold-sup {verb}: --keep-stopped is a flag of `restart` only\n{USAGE}");
            64
        }
        "start" | "stop" => client::cmd_row(&ctx, verb, &need_id(), json_flag, false),
        "responsible" => run::cmd_responsible(id.as_deref()),
        "help" | "-h" | "--help" => {
            outln!("{USAGE}");
            0
        }
        other => {
            errln!("bold-sup: unknown command {other}\n{USAGE}");
            64
        }
    };
    std::process::exit(code);
}
