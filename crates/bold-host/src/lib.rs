//! What BoldOS asks the operating system through its tools (docs/plans/2026-12-27-any-hardware.md, section 3). A caller asks
//! the question ("who holds a file in this folder?") and never sees a tool's name, its arguments or its output.
//!
//! - `procs`: the programs that run.
//! - `files`: the files, folders and ports that they hold.
//! - `accounts`: the local users and groups.
//! - `power`: external power, the low power mode, a battery.
//! - `system`: the build of the system, how busy the disks are, the last input of a person.
//!
//! Each system has its own folder with the same functions. On a system with no folder here a caller does not compile:
//! a missing answer must never read as "nothing runs". For the same reason each function tells "no" from "cannot say".

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use bold_proto::exec::{Opts, Outcome};

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::{accounts, files, power, procs, system};

/// A local account is one of these.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AccountKind {
    #[default]
    User,
    Group,
}

/// One process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Proc {
    pub uid: u32,
    pub pid: u32,
    /// The last part of its program's path.
    pub name: String,
}

/// One process's TCP listener.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listener {
    pub cmd: String,
    /// 0 when the system gave no number.
    pub pid: i32,
    pub user: String,
    pub host: String,
    pub port: u16,
}

const PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";
/// The lists cover the whole computer. A cut list could miss a file in use, so a cut output is a failure.
const CAP: u64 = 64 << 20;

/// Run a system tool with a clean environment, from `/`. UTF-8: in the C locale `ps` and `lsof` print a non-ASCII letter as
/// an escape, and no path would match it.
fn ask(tool: &Path, args: &[&str], limit: Duration) -> Outcome {
    let mut c = Command::new(tool);
    c.args(args)
        .env_clear()
        .env("PATH", PATH)
        .env("LC_CTYPE", "UTF-8")
        .current_dir("/");
    let opts = Opts {
        cap: CAP,
        ..Default::default()
    };
    bold_proto::exec::run(c, limit, opts)
}
