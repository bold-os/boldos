//! `bold-cpu` (`docs/parts/cpu.md`):
//!
//!   bold-cpu daemon --state D [--sweep-ms 5000] [--pass-s 30] [--row-s 300] [--rows N] [--prefs decisions.json] [--disks disks-status.json]
//!   bold-cpu sample [--secs 60] [--top 10] [--json]
//!   bold-cpu report --state D [--hours 24 | --days 30] [--top 25] [--json]
//!   bold-cpu since-boot [--top 10] [--json]
//!
//! `daemon` is what launchd starts (as root: every process's CPU is read; as a user only the user's own). `sample` runs
//! one window now. `report` reads the files the daemon wrote. `since-boot` reads each live coalition's lifetime CPU.

#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use bold_cpu::{daemon, read, sample, since_boot};
use bold_proto::json;
use bold_proto::{logeln, outln};
use std::path::PathBuf;

const USAGE: &str = "usage: bold-cpu daemon --state D [--sweep-ms N] [--pass-s N] [--row-s N] [--rows N] [--prefs FILE] [--disks FILE] | sample [--secs N] [--top N] [--json] | report --state D [--hours N | --days N] [--top N] [--json] | since-boot [--top N] [--json]";

/// The flags that every command takes, parsed the same way.
#[derive(Default)]
struct Flags {
    state: Option<PathBuf>,
    sweep_ms: Option<u64>,
    pass_s: Option<u64>,
    row_s: Option<u64>,
    rows: Option<u64>,
    prefs: Option<PathBuf>,
    disks: Option<PathBuf>,
    secs: Option<u64>,
    hours: Option<u64>,
    days: Option<u64>,
    top: Option<usize>,
    json: bool,
}

fn parse(args: &[String]) -> Result<Flags, String> {
    let mut f = Flags::default();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut num = |name: &str| -> Result<u64, String> {
            it.next()
                .and_then(|v| v.parse().ok())
                .ok_or_else(|| format!("{name} needs a number"))
        };
        match a.as_str() {
            "--state" => f.state = Some(PathBuf::from(it.next().ok_or("--state needs a folder")?)),
            "--sweep-ms" => f.sweep_ms = Some(num("--sweep-ms")?),
            "--pass-s" => f.pass_s = Some(num("--pass-s")?),
            "--row-s" => f.row_s = Some(num("--row-s")?),
            "--rows" => f.rows = Some(num("--rows")?),
            "--prefs" => f.prefs = Some(PathBuf::from(it.next().ok_or("--prefs needs a file")?)),
            "--disks" => f.disks = Some(PathBuf::from(it.next().ok_or("--disks needs a file")?)),
            "--secs" => f.secs = Some(num("--secs")?),
            "--hours" => f.hours = Some(num("--hours")?),
            "--days" => f.days = Some(num("--days")?),
            "--top" => f.top = Some(usize::try_from(num("--top")?).unwrap_or(usize::MAX)),
            "--json" => f.json = true,
            other => return Err(format!("unknown argument {other}")),
        }
    }
    Ok(f)
}

fn run(args: &[String]) -> i32 {
    let Some(cmd) = args.first() else {
        logeln!("{USAGE}");
        return 64;
    };
    let f = match parse(args.get(1..).unwrap_or(&[])) {
        Ok(f) => f,
        Err(e) => {
            logeln!("bold-cpu: {e}\n{USAGE}");
            return 64;
        }
    };
    match cmd.as_str() {
        "daemon" => {
            let Some(state) = f.state else {
                logeln!("bold-cpu: daemon needs --state\n{USAGE}");
                return 64;
            };
            let mut o = daemon::Opts::new(state);
            o.sweep_ms = f.sweep_ms.unwrap_or(o.sweep_ms);
            o.pass_s = f.pass_s.unwrap_or(o.pass_s);
            o.row_s = f.row_s.unwrap_or(o.row_s);
            o.rows = f.rows;
            if let Some(p) = f.prefs {
                o.prefs = p;
            }
            if let Some(p) = f.disks {
                o.disks = p;
            }
            daemon::daemon(&o)
        }
        "sample" => match sample::run(f.secs.unwrap_or(60), f.sweep_ms.unwrap_or(5000)) {
            Ok(s) => {
                if f.json {
                    outln!("{}", json::to_string(&s.to_json()));
                } else {
                    for l in s.lines(f.top.unwrap_or(10)) {
                        outln!("{l}");
                    }
                }
                0
            }
            Err(e) => {
                logeln!("bold-cpu: {e}");
                1
            }
        },
        "report" => {
            let Some(state) = f.state else {
                logeln!("bold-cpu: report needs --state\n{USAGE}");
                return 64;
            };
            let top = f.top.unwrap_or(25);
            let span = match read::Span::from_flags(f.hours, f.days) {
                Ok(s) => s,
                Err(e) => {
                    logeln!("bold-cpu: {e}");
                    return 64;
                }
            };
            let now = u64::try_from(bold_proto::time::now_ms()).unwrap_or(0);
            let Some(rep) = read::report(&state, span, now) else {
                logeln!("bold-cpu: {}", read::nothing_yet(span));
                return 1;
            };
            if f.json {
                outln!("{}", json::to_string(&rep.to_json(top)));
            } else {
                for l in rep.lines(top) {
                    outln!("{l}");
                }
            }
            0
        }
        "since-boot" => match since_boot::run(3) {
            Ok(s) => {
                let n = f.top.unwrap_or(10);
                if f.json {
                    outln!("{}", json::to_string(&s.to_json(n)));
                } else {
                    for l in s.lines(n) {
                        outln!("{l}");
                    }
                }
                0
            }
            Err(e) => {
                logeln!("bold-cpu: {e}");
                1
            }
        },
        _ => {
            logeln!("{USAGE}");
            64
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    std::process::exit(run(&args));
}
