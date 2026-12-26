//! `bold run <id>`: the run script of every service. It execs in place, so s6-supervise's child pid
//! IS the service's pid. In order:
//!   1. refuse a row Bold may not act on (exit 78: `finish` marks it failed at once);
//!   2. THE ORPHAN GUARD. If the pid recorded by the previous `bold run` of this service is still
//!      alive with the same start time, it is an orphan: its s6-supervise died (kill -9) and the new
//!      supervise is starting a second copy. The spike showed the copy loops on EADDRINUSE while the
//!      orphan keeps the port. So: SIGTERM the orphan's process group, SIGKILL after a grace, then go
//!      on. Then record our own pid + start time (exec keeps both);
//!   3. backoff: sleep until the not-before time `bold finish` wrote (servers only);
//!   4. TCC (step 4): the final exec is `posix_spawn(POSIX_SPAWN_SETEXEC)`, which keeps this pid and
//!      start time. A `disclaim: true` row also gets `responsibility_spawnattrs_setdisclaim`, so it is
//!      its own TCC "responsible process" (§D "TCC / Keychain"), as under launchd. Disclaim is opt-in,
//!      default false (decided 2026-12-13): the call is a private SPI, and only a disclaim row looks it
//!      up. If it is missing, that row's `bold run` exits 78 (fail closed: failed at once);
//!   5. the ready probe: a helper (two spawned stages, `ready-spawn` then `ready`) polls the
//!      row's probe and writes "\n" to the notification fd (s6 then marks the service ready).
//!      The helper is reparented to launchd, so the service never has an unreaped child of ours;
//!   6. exec the row's argv with its cwd and env (proto.mjs spawnSpec semantics).

use crate::ctx::{home, resolve_arg0, tilde, Ctx};
use crate::registry::{can_act, Registry, Row};
use crate::state::{self, Bo, Policy};
use crate::svcdir::NOTIFY_FD;
use crate::sys;
use std::ffi::CString;
use std::process::{Command, Stdio};
use std::time::Duration;

fn die(code: i32, msg: &str) -> ! {
    logeln!("bold-sup run: {msg}");
    std::process::exit(code)
}

pub fn load_row(ctx: &Ctx, id: &str) -> Result<Row, (i32, String)> {
    row_in(&read_registry(ctx)?, id, ctx)
}
pub fn read_registry(ctx: &Ctx) -> Result<String, (i32, String)> {
    std::fs::read_to_string(ctx.registry_path()).map_err(|e| (111, format!("{}: {e}", ctx.registry_path().display())))
}
/// The registry text and its row `id`, or die: the run keeps the text for its ready probe.
fn registry_and_row(ctx: &Ctx, id: &str) -> (String, Row) {
    let src = read_registry(ctx).unwrap_or_else(|(c, m)| die(c, &m));
    let row = row_in(&src, id, ctx).unwrap_or_else(|(c, m)| die(c, &m));
    // A user this supervisor may not switch to: exit 78, so `finish` (which loads the row with `row_in` and must still
    // find it) marks it failed at once. Never a start as the supervisor instead.
    let own = (rustix::process::geteuid().as_raw(), rustix::process::getegid().as_raw());
    if let Err(e) = crate::registry::run_as(&row, own) {
        die(78, &format!("{id}: {e}"));
    }
    (src, row)
}
/// The row `id` of the registry text `src`, if this tree may act on it.
pub fn row_in(src: &str, id: &str, ctx: &Ctx) -> Result<Row, (i32, String)> {
    let reg = Registry::parse(src).map_err(|e| (111, e))?;
    can_act(reg.get(id), &ctx.tree).map_err(|e| (78, format!("{id}: {e}")))?;
    if reg.bad_ids().contains(id) {
        return Err((78, format!("{id}: registry validation error")));
    }
    Ok(reg.get(id).unwrap().clone())
}

/// Step 2. Returns a log line when it acted.
pub fn orphan_guard(ctx: &Ctx, id: &str, grace_ms: u64) -> Option<String> {
    let me = std::process::id() as i32;
    let (pid, start) = state::read_pid_record(ctx, id)?;
    if pid == me || !sys::alive(pid) || sys::start_time_us(pid) != Some(start) {
        return None;
    }
    if std::env::var("BOLD_TEST_DISABLE_ORPHAN_GUARD").is_ok() {
        return Some(format!("orphan guard DISABLED (negative-control test): pid {pid} left running"));
    }
    // Our supervise's current child is us; a pid with the same parent would be a sibling it still
    // owns. Never touch that (it cannot happen with one supervise per dir, but be sure).
    if sys::ppid_of(pid) == Some(sys::parent_pid()) {
        return Some(format!("orphan guard: pid {pid} is still our supervisor's child; left alone"));
    }
    let _ = sys::send_signal(-pid, sys::SIGTERM);
    let _ = sys::send_signal(pid, sys::SIGTERM);
    let end = sys::now_ms() + grace_ms as f64;
    while sys::now_ms() < end && sys::start_time_us(pid) == Some(start) {
        std::thread::sleep(Duration::from_millis(50));
    }
    let mut how = "SIGTERM";
    if sys::start_time_us(pid) == Some(start) {
        let _ = sys::send_signal(-pid, sys::SIGKILL);
        let _ = sys::send_signal(pid, sys::SIGKILL);
        how = "SIGKILL after the grace";
        let end = sys::now_ms() + 3000.0;
        while sys::now_ms() < end && sys::start_time_us(pid) == Some(start) {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    Some(format!("orphan guard: pid {pid} (the previous {id}, its supervisor gone) still ran; stopped it with {how}"))
}

pub fn cmd_run(ctx: &Ctx, id: &str) -> ! {
    sys::dup2_stdout_onto_stderr(); // stderr joins stdout: both reach s6-log
    let (src, row) = registry_and_row(ctx, id);
    let grace = std::env::var("BOLD_GRACE_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(5000);
    if let Some(line) = orphan_guard(ctx, id, grace) {
        logeln!("bold-sup run: {line}");
    }
    let me = std::process::id() as i32;
    if let Some(st) = sys::start_time_us(me) {
        state::write_pid_record(ctx, id, me, st);
        // No record (a write that failed, or no start time) is no evidence: helperd's verify says so, never green.
        if let Err(e) = state::write_started(ctx, id, me, st, &row.run) {
            logeln!("bold-sup run: {id}: the start record was not written: {e}");
        }
    }
    if row.is_server() {
        if let Policy::Backoff { until } = Bo::read(ctx, id).policy {
            let wait = until - sys::now_ms();
            if wait > 0.0 {
                logeln!("bold-sup run: {id}: backoff, starting in {:.1}s", wait / 1000.0);
                sleep_until(until, wait);
            }
        }
    }
    // Step 4 (TCC disclaim) happens at the exec itself: final_exec → sys::exec_spawn.
    final_exec(ctx, &row, &src)
}

/// The child's environment: Bold's own minus BOLD_*/BOLDD_*, plus the row's (with `~/` expanded), `BOLD_SUP_ID` and
/// `BOLD_SUP_LAST_USED`.
pub fn child_env(ctx: &Ctx, row: &Row, base: impl Iterator<Item = (String, String)>) -> Vec<(String, String)> {
    let h = home();
    let mut env: Vec<(String, String)> = base.filter(|(k, _)| !k.starts_with("BOLD_") && !k.starts_with("BOLDD_")).collect();
    let mut set = |k: &str, v: String| {
        env.retain(|(x, _)| x != k);
        env.push((k.into(), v));
    };
    for (k, v) in &row.env {
        set(k, tilde(v, &h));
    }
    set("BOLD_SUP_ID", row.id.clone());
    set("BOLD_SUP_LAST_USED", ctx.file(&row.id, "last-used").to_string_lossy().into());
    env
}

pub fn child_cwd(ctx: &Ctx, row: &Row) -> std::path::PathBuf {
    let h = home();
    match &row.cwd {
        Some(c) if c.starts_with("~/") || c.starts_with('/') => resolve_arg0(c, &ctx.root, &h).into(),
        Some(c) => ctx.root.join(c),
        None => ctx.root.clone(),
    }
}

/// `src` is the registry text `row` came from: the ready probe reads the same one, so it checks this run's row.
fn final_exec(ctx: &Ctx, row: &Row, src: &str) -> ! {
    let h = home();
    // The s6 notification fd is never the service's: only the ready probe gets it. NOTIFY_FD, not the
    // notification-fd file: svcdir writes only that constant, and a reload may remove the file after s6 handed fd 5
    // over. take_inherited's precondition holds: nothing here holds fd 5.
    if let Some(notify) = sys::take_inherited(NOTIFY_FD) {
        if row.ready.is_some() {
            spawn_ready_helper(ctx, &row.id, src, notify);
        }
    }
    let cmd = resolve_arg0(&row.run[0], &ctx.root, &h);
    let args: Vec<String> = row.run[1..].iter().map(|a| tilde(a, &h)).collect();
    let env = child_env(ctx, row, std::env::vars());
    let cwd = child_cwd(ctx, row);
    // A row with a user that cannot enter its cwd is a config error (exit 78, failed at once), not a crash to retry.
    let chdir = || {
        if let Err(e) = std::env::set_current_dir(&cwd) {
            die(if row.cred.is_some() { 78 } else { 127 }, &format!("chdir {}: {e}", cwd.display()));
        }
    };
    // A row with a user enters its cwd after the drop, with its own rights (below).
    if row.cred.is_none() {
        chdir();
    }
    let path = search_path(&cmd, env.iter().find(|(k, _)| k == "PATH").map(|(_, v)| v.as_str()));
    let cstr = |s: &str| CString::new(s).unwrap_or_else(|_| die(127, &format!("NUL byte in {s:?}")));
    // The resource guard's spawn policy (guard.rs): nice, RLIMIT_NOFILE and RLIMIT_NPROC here, the disk I/O
    // policy through taskpolicy at the exec. All inherited by every process the service starts.
    let own_nproc = rustix::process::getrlimit(rustix::process::Resource::Nproc).current;
    let pol = crate::guard::spawn_policy(row.priority, row.nofile, row.nproc, own_nproc, row.pcontrol_kill);
    for note in apply_spawn_policy(&pol) {
        logeln!("bold-sup run: {}: {note}", row.id);
    }
    let words: Vec<String> = std::iter::once(cmd.clone()).chain(args.iter().cloned()).collect();
    let (path, words) = crate::guard::wrap_argv(&path, &words, pol.iopol, pol.pcontrol_kill, std::path::Path::new(crate::guard::TASKPOLICY).is_file());
    let argv: Vec<CString> = words.iter().map(|w| cstr(w)).collect();
    let envp: Vec<CString> = env.iter().map(|(k, v)| cstr(&format!("{k}={v}"))).collect();
    // A row with a user (`user`, `group`: the apps tree's rows, each its app's own pool user) drops to it here, after
    // the limits and the nice value (root's to set) and before the cwd and the exec (cred.rs: every id checked, no
    // other group left, or exit 78). The exec below is then the same in-place spawn as every row's, as that user.
    if let Some((uid, gid)) = row.cred {
        if let Err(e) = crate::cred::become_user(uid, gid) {
            die(78, &format!("{}: the drop to {uid}:{gid} was refused: {e}", row.id));
        }
        chdir();
    }
    // Step 4 (TCC): the exec happens IN PLACE (POSIX_SPAWN_SETEXEC keeps the pid and start time). A
    // `disclaim: true` row also becomes its own TCC responsible process, as under launchd; other rows
    // keep Bold's (a prompt would name Bold, and a grant to Bold covers them). Disclaim is opt-in
    // (default false, 2026-12-13): only those rows touch the private SPI, so a macOS change to it
    // stops only them, not every row.
    match sys::exec_spawn(&cstr(&path), &argv, &envp, row.disclaim) {
        sys::ExecErr::Disclaim(why) => die(78, &format!("{}: TCC disclaim failed ({why}); refusing to start it as Bold's responsibility. disclaim is opt-in; set disclaim: true only for a TCC-bound row.", row.id)),
        sys::ExecErr::Spawn(errno) => die(127, &format!("exec {path}: {}", std::io::Error::from_raw_os_error(errno))),
        sys::ExecErr::NotReplaced(pid) => die(127, &format!("exec {path}: posix_spawn started child {pid} instead of an exec in place (killed)")),
    }
}

/// Set this process's nice value and its file and process limits (soft = hard, so the service cannot raise
/// them back). A step that fails is reported and skipped: a limit the kernel refuses must not stop the row.
/// rustix's safe setpriority and setrlimit: no new unsafe site.
pub fn apply_spawn_policy(p: &crate::guard::SpawnPolicy) -> Vec<String> {
    use rustix::process::{getrlimit, setpriority_process, setrlimit, Resource, Rlimit};
    let mut notes = Vec::new();
    if let Some(nice) = p.nice {
        if let Err(e) = setpriority_process(None, nice) {
            notes.push(format!("nice {nice} not set: {e}"));
        }
    }
    for (res, want, name) in [(Resource::Nofile, p.nofile, "RLIMIT_NOFILE"), (Resource::Nproc, p.nproc, "RLIMIT_NPROC")] {
        // Never above the current hard limit: only root may raise a hard limit.
        let v = getrlimit(res).maximum.map_or(want, |hard| want.min(hard));
        if let Err(e) = setrlimit(res, Rlimit { current: Some(v), maximum: Some(v) }) {
            notes.push(format!("{name} {v} not set: {e}"));
        }
    }
    notes
}

/// execvp's search, but over the CHILD's PATH (as Rust's Command does when the env is replaced):
/// a name with a `/` is used as is; otherwise the first executable file on PATH, else the name.
pub fn search_path(cmd: &str, path: Option<&str>) -> String {
    use std::os::unix::fs::PermissionsExt;
    if cmd.contains('/') {
        return cmd.into();
    }
    for dir in path.unwrap_or("/usr/bin:/bin").split(':').filter(|d| !d.is_empty()) {
        let p = std::path::Path::new(dir).join(cmd);
        if let Ok(m) = std::fs::metadata(&p) {
            if m.is_file() && m.permissions().mode() & 0o111 != 0 {
                return p.to_string_lossy().into();
            }
        }
    }
    cmd.into()
}

/// `bold responsible <pid>`: the TCC responsible process of a pid, for checking step 4 without sudo.
/// Prints `pid=<p> responsible=<r> self=yes|no comm=<name> rcomm=<name>`; exit 1 if unknown.
pub fn cmd_responsible(arg: Option<&str>) -> i32 {
    let Some(pid) = arg.and_then(|a| a.parse::<i32>().ok()).filter(|p| *p > 0) else {
        errln!("bold-sup responsible: needs a pid");
        return 64;
    };
    match sys::responsible_pid(pid) {
        Err(e) => {
            errln!("bold-sup responsible: {e}");
            111
        }
        Ok(r) if r <= 0 => {
            errln!("bold-sup responsible: pid {pid}: unknown (gone, or not this uid's)");
            1
        }
        Ok(r) => {
            let name = |p| sys::comm_of(p).unwrap_or_else(|| "?".into());
            outln!("pid={pid} responsible={r} self={} comm={} rcomm={}", if r == pid { "yes" } else { "no" }, name(pid), name(r));
            0
        }
    }
}

/// Start the ready probe for this service (pid and start time: ours, kept by the exec in place). Two stages, each
/// a spawn of this binary: `ready-spawn` starts `ready` and exits at once, so `ready` is reparented to launchd and
/// is never a zombie child of the service. Waits only for the first stage. Both stages get the registry text
/// `src` on stdin and `notify` (a copy of the s6 notification fd) as stdout; the row's socket keeps `FD_CLOEXEC`
/// until this returns, so neither holds the port.
fn spawn_ready_helper(ctx: &Ctx, id: &str, src: &str, notify: std::fs::File) {
    let svc = std::process::id() as i32;
    let Some(start) = sys::start_time_us(svc) else {
        logeln!("bold-sup run: {id}: no start time for pid {svc}; the service will not be marked ready");
        return;
    };
    let started = self_cmd(ctx, "ready-spawn", &[id.to_string(), svc.to_string(), start.to_string()])
        .stdin(Stdio::piped())
        .stdout(notify)
        .spawn()
        .and_then(|mut c| {
            // write_all blocks until `ready` has read it all; EPIPE if `ready` never started.
            let sent = c.stdin.take().map_or(Ok(()), |mut i| std::io::Write::write_all(&mut i, src.as_bytes()));
            let st = c.wait()?;
            sent.and(if st.success() { Ok(()) } else { Err(std::io::Error::other(format!("ready-spawn: {st}"))) })
        });
    if let Err(e) = started {
        logeln!("bold-sup run: {id}: the ready probe did not start ({e}); the service will not be marked ready");
    }
}

/// This binary with `verb`, the run's flags and `args` (the ready stages).
fn self_cmd(ctx: &Ctx, verb: &str, args: &[String]) -> Command {
    let mut c = Command::new(&ctx.exe);
    c.arg(verb).args(ctx.script_flags_vec()).args(args);
    c
}

/// `bold-sup ready-spawn|ready <id> <svc-pid> <svc-start-us>` (internal; `args` starts at `<id>`), with the
/// registry text on stdin and the s6 notification fd as stdout. ready-spawn (`detach`): start `ready` with the
/// same stdin, stdout and arguments, and exit. ready: poll the row's probe and write "\n" to stdout (the only
/// write to stdout in this verb), then exit; give up when the service pid is gone (its start time changed). After the
/// row's ready.timeoutS it asks less often (`READY_LATE_EVERY`). A cmd probe runs every `everyS`, each run limited to its
/// `timeoutS`, and less often after `CMD_READY_WAIT_S`; it gets /dev/null as stdout (probe.rs), so it cannot signal
/// readiness itself.
pub fn cmd_ready(ctx: &Ctx, args: &[String], detach: bool) -> i32 {
    let parsed = (|| Some((args.first()?.as_str(), args.get(1)?.parse::<i32>().ok()?, args.get(2)?.parse::<u64>().ok()?)))();
    let Some((id, svc, svc_start)) = parsed.filter(|_| args.len() == 3) else {
        logeln!("bold-sup ready: needs <id> <svc-pid> <svc-start-us>");
        return 64;
    };
    if detach {
        return match self_cmd(ctx, "ready", args).spawn() {
            Ok(_) => 0,
            Err(e) => {
                logeln!("bold-sup ready-spawn: {id}: {e}");
                1
            }
        };
    }
    let mut src = String::new();
    let row = std::io::Read::read_to_string(&mut std::io::stdin(), &mut src).map_err(|e| (111, format!("stdin: {e}"))).and_then(|_| row_in(&src, id, ctx));
    let row = match row {
        Ok(row) => row,
        Err((_, m)) => {
            logeln!("bold-sup ready: {m}");
            return 1;
        }
    };
    let Some(r) = &row.ready else {
        logeln!("bold-sup ready: {id}: the row has no ready probe");
        return 1;
    };
    let is_cmd = !r.cmd.is_empty();
    let (wait_s, each, pause) = if is_cmd {
        (crate::registry::CMD_READY_WAIT_S, Duration::from_secs_f64(r.timeout_s), Duration::from_secs_f64(r.every_s))
    } else {
        (r.timeout_s, Duration::from_millis(1500), Duration::from_millis(150))
    };
    // `timeoutS` of a port probe has no limits in the registry: a bad one must not end this helper.
    let wait = Duration::try_from_secs_f64(wait_s).unwrap_or_default();
    let up = || sys::start_time_us(svc) == Some(svc_start);
    let ready = wait_ready(|| crate::probe::ready(r, &ctx.root, each), up, wait, pause, READY_LATE_EVERY);
    i32::from(!(ready && std::io::Write::write_all(&mut std::io::stdout().lock(), b"\n").is_ok()))
}

/// How often the ready probe runs once its wait has passed.
const READY_LATE_EVERY: Duration = Duration::from_secs(10);

/// Ask `probe` until it passes (true) or the service is gone (false): every `pause`, and once `wait` has passed every
/// `late`. A slow start still gets ready: nothing else marks this run ready, and its health probe and the rows `after`
/// it wait for that.
fn wait_ready(probe: impl Fn() -> bool, up: impl Fn() -> bool, wait: Duration, pause: Duration, late: Duration) -> bool {
    let t = std::time::Instant::now();
    while up() {
        if probe() {
            // Asked again: a slow probe can pass after the service is gone.
            return up();
        }
        // In slices: this process holds the service's log pipe, so it must see the end of the service soon.
        let mut left = if t.elapsed() < wait { pause } else { pause.max(late) };
        while !left.is_zero() && up() {
            let slice = left.min(Duration::from_millis(500));
            std::thread::sleep(slice);
            left -= slice;
        }
    }
    false
}

/// Sleep until `until` (wall ms), at most `left` ms awake. In slices: a sleep stands still while the Mac sleeps, so one
/// long sleep ended up to hours after the pause. A clock that moves back cannot make it longer than `left`.
fn sleep_until(until: f64, mut left: f64) {
    while left > 0.0 {
        let slice = left.min(15_000.0);
        std::thread::sleep(Duration::from_millis(slice as u64 + 1));
        left = (left - slice).min(until - sys::now_ms());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt;
    use std::path::PathBuf;

    fn ctx() -> Ctx {
        Ctx { tree: "bold".into(), state: "/r/.state".into(), root: "/r".into(), s6bin: "/b".into(), exe: "/x/bold".into(), registry_json: None, namespace: "co.boldos".into(), svc_uid: None }
    }

    #[test]
    fn child_env_strips_bold_vars_and_adds_the_row() {
        let mut r = Row::test("mk", "server", "useful");
        r.env = vec![("MK_DIR".into(), "~/git/mk/.state".into()), ("MK_PORT".into(), "8501".into())];
        let base = vec![("PATH".to_string(), "/bin".to_string()), ("BOLD_TEST_LAUNCHD_LOADED".into(), "x".into()), ("BOLDD_X".into(), "y".into())];
        let env = child_env(&ctx(), &r, base.into_iter());
        let get = |e: &Vec<(String, String)>, k: &str| e.iter().find(|(x, _)| x == k).map(|(_, v)| v.clone());
        assert_eq!(get(&env, "PATH").as_deref(), Some("/bin"));
        assert_eq!(get(&env, "BOLD_TEST_LAUNCHD_LOADED"), None);
        assert_eq!(get(&env, "BOLDD_X"), None);
        assert_eq!(get(&env, "MK_DIR"), Some(format!("{}/git/mk/.state", home().display())));
        assert_eq!(get(&env, "BOLD_SUP_ID").as_deref(), Some("mk"));
        assert_eq!(get(&env, "BOLD_SUP_LAST_USED").as_deref(), Some("/r/.state/sup/svc/mk.last-used"));
    }

    #[test]
    fn search_path_uses_the_childs_path() {
        assert_eq!(search_path("/bin/sh", Some("/nowhere")), "/bin/sh");
        assert_eq!(search_path("sh", Some("/nowhere:/bin")), "/bin/sh");
        assert_eq!(search_path("sh", None), "/bin/sh");
        assert_eq!(search_path("no-such-bold-cmd", Some("/bin")), "no-such-bold-cmd", "not found: posix_spawn reports ENOENT");
        assert_eq!(search_path("bin/x", Some("/bin")), "bin/x");
    }

    #[test]
    fn a_service_that_is_ready_after_the_wait_is_still_marked_ready() {
        let ms = Duration::from_millis;
        let t = std::time::Instant::now();
        let after = |n: u64| move || t.elapsed() >= ms(n);
        assert!(wait_ready(after(300), || true, ms(100), ms(10), ms(50)), "ready 200 ms after the wait");
        // Negative controls: a service that ends is not ready, and its end is seen inside a long pause.
        let t = std::time::Instant::now();
        assert!(!wait_ready(|| false, || t.elapsed() < ms(300), ms(100), ms(10), ms(60_000)));
        assert!(t.elapsed() < ms(10_000), "{:?}", t.elapsed());
        assert!(!wait_ready(|| true, || false, ms(100), ms(10), ms(50)));
    }

    #[test]
    fn child_cwd_rules() {
        let mut r = Row::test("mk", "server", "useful");
        assert_eq!(child_cwd(&ctx(), &r), PathBuf::from("/r"));
        r.cwd = Some("hub/x".into());
        assert_eq!(child_cwd(&ctx(), &r), PathBuf::from("/r/hub/x"));
        r.cwd = Some("/abs".into());
        assert_eq!(child_cwd(&ctx(), &r), PathBuf::from("/abs"));
    }

    #[test]
    fn orphan_guard_leaves_a_dead_or_reused_pid_alone_and_stops_a_live_orphan() {
        let dir = std::env::temp_dir().join(format!("bold-guard-{}", std::process::id()));
        let mut c = ctx();
        c.state = dir.clone();
        // No record: nothing to do.
        assert_eq!(orphan_guard(&c, "svc", 200), None);
        // A live process whose start time does NOT match (pid reuse): left alone.
        let mut child = Command::new("/bin/sleep").arg("30").process_group(0).spawn().unwrap();
        let pid = child.id() as i32;
        let st = sys::start_time_us(pid).unwrap();
        state::write_pid_record(&c, "svc", pid, st + 1);
        assert_eq!(orphan_guard(&c, "svc", 200), None);
        assert!(sys::alive(pid));
        // Sibling: the same pid with the matching start time is an orphan, and is stopped.
        // (Its parent is this test, not our parent, so the "still our supervisor's child" check passes.)
        state::write_pid_record(&c, "svc", pid, st);
        let line = orphan_guard(&c, "svc", 2000).unwrap();
        assert!(line.contains(&format!("pid {pid}")) && line.contains("SIGTERM"), "{line}");
        let _ = child.wait();
        assert!(!sys::alive(pid));
        std::fs::remove_dir_all(&dir).ok();
    }
}
