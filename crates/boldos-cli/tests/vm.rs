//! `boldos vm` (`docs/parts/vm.md`) against a slot directory in a temp dir (`BOLD_TEST_SLOT_DIR`) and a fixed count of
//! running guests (`BOLD_TEST_VM_GUESTS`). No helperd, no root, no real VM.

mod common;

use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

struct Rig {
    root: PathBuf,
}

impl Rig {
    fn new(tag: &str) -> Rig {
        let root = std::env::temp_dir().join(format!("bvm-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("slots")).unwrap();
        for n in 1..=2 {
            std::fs::write(root.join(format!("slots/vm-{n}")), "").unwrap();
        }
        Rig { root }
    }

    /// The fake helper's `room` answer (`BOLD_TEST_FAKE_HELPER`): this verdict and this much memory headroom.
    fn room(&self, verdict: &str, headroom: u64) {
        std::fs::create_dir_all(self.root.join("fake")).unwrap();
        std::fs::write(self.root.join("slots/starts"), "").unwrap();
        let text = format!(
            r#"{{"v":1,"id":"fixture","exit":0,"envelope":{{"ok":true,"action":"room","changed":false,"job":null,"plan":null,"checks":[],"next":[],"ask_user":null,"error":null,"suggestion":null,"data":{{"verdict":"{verdict}","reasons":[],"memory":{{"state":"ok","headroom_bytes":{headroom}}},"disk":{{"state":"ok"}},"slots":{{"floor":1,"ceiling":2}}}}}}}}"#
        );
        std::fs::write(self.root.join("fake/room.json"), text).unwrap();
    }

    fn reserve(&self, text: &str) {
        std::fs::write(self.root.join("slots/vm-reserve.json"), text).unwrap();
    }

    /// `boldos ARGS` with this many running guests.
    fn cmd(&self, guests: u32, args: &[&str]) -> Command {
        let mut c = common::boldos_bin();
        c.args(args)
            .env("BOLD_TEST_SLOT_DIR", self.root.join("slots"))
            .env("BOLD_TEST_VM_GUESTS", guests.to_string())
            .env("BOLD_TEST_FAKE_HELPER", self.root.join("fake"))
            .env("BOLD_TEST_GUESTS_FILE", self.root.join("guests.json"))
            .env("HOME", self.root.join("home"))
            .env("BOLD_TEST_VM_PS", self.root.join("ps"))
            .env("BOLD_TEST_VM_HOST", "10:65536")
            .env_remove("COLIMA_HOME")
            .env_remove("LIMA_HOME")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("BOLD_SUP_ID")
            .env_remove("BOLD_VM_SLOT");
        c
    }

    fn run(&self, guests: u32, args: &[&str]) -> Output {
        self.cmd(guests, args).output().unwrap()
    }

    /// The slot whose holder line names `pid`, within 10 s.
    fn slot_of(&self, pid: u32) -> Option<u32> {
        let want = format!("\"pid\":{pid},");
        let t = Instant::now();
        while t.elapsed() < Duration::from_secs(10) {
            for n in 1..=2 {
                let p = self.root.join(format!("slots/vm-{n}"));
                if std::fs::read_to_string(p)
                    .unwrap_or_default()
                    .contains(&want)
                {
                    return Some(n);
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        None
    }

    /// Hold a slot with `sleep 30`: the holder and its slot.
    fn hold(&self, args: &[&str]) -> (Child, u32) {
        let mut all = vec!["vm", "run"];
        all.extend_from_slice(args);
        all.extend_from_slice(&["--", "sleep", "30"]);
        let child = self.cmd(0, &all).stderr(Stdio::null()).spawn().unwrap();
        match self.slot_of(child.id()) {
            Some(n) => (child, n),
            None => {
                stop(child);
                panic!("no slot became busy");
            }
        }
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn code(o: &Output) -> i32 {
    o.status.code().unwrap()
}

fn stop(mut c: Child) {
    c.kill().unwrap();
    c.wait().unwrap();
}

#[test]
fn two_slots_then_no_vm_slot_and_the_exit_code_passes_through() {
    let rig = Rig::new("two");
    let o = rig.run(0, &["vm", "run", "--", "sh", "-c", "exit 7"]);
    assert_eq!(code(&o), 7, "{}", String::from_utf8_lossy(&o.stderr));
    // The command sees which slot it holds.
    let o = rig.run(0, &["vm", "run", "--", "sh", "-c", "echo $BOLD_VM_SLOT"]);
    assert!(String::from_utf8_lossy(&o.stdout).starts_with("1:"));
    let (a, sa) = rig.hold(&["--app", "mes"]);
    let (b, sb) = rig.hold(&[]);
    assert_eq!((sa, sb), (1, 2));
    // A third VM never starts: there is no third slot.
    let marker = rig.root.join("ran");
    let o = rig.run(
        2,
        &[
            "vm",
            "run",
            "--timeout",
            "1s",
            "--",
            "touch",
            marker.to_str().unwrap(),
        ],
    );
    assert_eq!(code(&o), 75);
    assert!(String::from_utf8_lossy(&o.stderr).contains("no VM slot"));
    assert!(!marker.exists(), "nothing ran");
    assert!(!rig.root.join("slots/vm-3").exists());
    // `vm` names each holder: command name, pid, app.
    let st = rig.run(2, &["vm"]);
    let text = String::from_utf8(st.stdout).unwrap();
    assert!(
        text.contains(&format!(
            "vm slot 1: busy by sleep (pid {}, app mes, since",
            a.id()
        )),
        "{text}"
    );
    assert!(text.contains("app none"), "{text}");
    assert!(text.contains("running VMs that hold no slot: 0"), "{text}");
    let j = rig.run(2, &["vm", "--json"]);
    assert!(String::from_utf8_lossy(&j.stdout).contains("\"state\":\"busy\""));
    // kill -9: the kernel frees the slot.
    stop(a);
    let o = rig.run(1, &["vm", "run", "--timeout", "5s", "--", "true"]);
    assert_eq!(code(&o), 0, "{}", String::from_utf8_lossy(&o.stderr));
    stop(b);
}

#[test]
fn a_reserved_slot_opens_only_for_its_app() {
    let rig = Rig::new("reserve");
    rig.reserve(r#"{"v":1,"reserve":[{"app":"mes","slots":1}]}"#);
    let st = String::from_utf8(rig.run(0, &["vm"]).stdout).unwrap();
    assert!(st.contains("vm slot 2: free (reserved for mes)"), "{st}");
    let (other, k) = rig.hold(&["--app", "slab"]);
    assert_eq!(k, 1, "slab gets the open slot");
    // Slot 2 is free but reserved: slab and an unnamed caller wait, mes gets it.
    assert_eq!(
        code(&rig.run(
            1,
            &[
                "vm",
                "run",
                "--app",
                "slab",
                "--timeout",
                "1s",
                "--",
                "true"
            ]
        )),
        75
    );
    assert_eq!(
        code(&rig.run(1, &["vm", "run", "--timeout", "1s", "--", "true"])),
        75
    );
    let o = rig.run(
        1,
        &[
            "vm",
            "run",
            "--app",
            "mes",
            "--timeout",
            "2s",
            "--",
            "sh",
            "-c",
            "echo $BOLD_VM_SLOT",
        ],
    );
    assert_eq!(code(&o), 0, "{}", String::from_utf8_lossy(&o.stderr));
    assert!(String::from_utf8_lossy(&o.stdout).starts_with("2:"));
    // A supervisor row names its app by its id: mes-cell is mes.
    let o = rig
        .cmd(1, &["vm", "run", "--timeout", "2s", "--", "true"])
        .env("BOLD_SUP_ID", "mes-cell")
        .output()
        .unwrap();
    assert_eq!(code(&o), 0, "{}", String::from_utf8_lossy(&o.stderr));
    stop(other);
}

#[test]
fn guests_outside_boldos_block_a_slot() {
    let rig = Rig::new("outside");
    // Two VMs run without a slot: both slot files are free, yet nothing opens.
    let o = rig.run(2, &["vm", "run", "--timeout", "1s", "--", "true"]);
    assert_eq!(code(&o), 75);
    assert!(String::from_utf8_lossy(&o.stderr).contains("2 running VMs hold no slot"));
    assert!(String::from_utf8_lossy(&rig.run(2, &["vm"]).stdout).contains("hold no slot: 2"));
    // One outside VM: one slot is left.
    assert_eq!(
        code(&rig.run(1, &["vm", "run", "--timeout", "1s", "--", "true"])),
        0
    );
    // With mes's reservation, that last room is mes's: the outside VM takes the open slot.
    rig.reserve(r#"{"v":1,"reserve":[{"app":"mes","slots":1}]}"#);
    assert_eq!(
        code(&rig.run(
            1,
            &[
                "vm",
                "run",
                "--app",
                "slab",
                "--timeout",
                "1s",
                "--",
                "true"
            ]
        )),
        75
    );
    assert_eq!(
        code(&rig.run(
            1,
            &["vm", "run", "--app", "mes", "--timeout", "1s", "--", "true"]
        )),
        0
    );
}

#[test]
fn usage_and_a_missing_directory() {
    let rig = Rig::new("usage");
    assert_eq!(code(&rig.run(0, &["vm", "run"])), 64);
    assert_eq!(
        code(&rig.run(0, &["vm", "run", "--app", "../x", "--", "true"])),
        64
    );
    assert_eq!(code(&rig.run(0, &["vm", "--app", "mes"])), 64);
    let relative = ["vm", "run", "--link", "vsock.sock", "--", "true"];
    assert_eq!(code(&rig.run(0, &relative)), 64);
    assert_eq!(code(&rig.run(0, &["vm", "--link", "/tmp/x"])), 64);
    let o = common::boldos_bin()
        .args(["vm", "run", "--", "true"])
        .env("BOLD_TEST_SLOT_DIR", rig.root.join("none"))
        .env("BOLD_TEST_VM_GUESTS", "0")
        .output()
        .unwrap();
    assert_eq!(code(&o), 70);
    // A bad reservation file reserves nothing, with a warning; the slots still work.
    rig.reserve(r#"{"v":1,"reserve":[{"app":"mes","slots":3}]}"#);
    let o = rig.run(
        0,
        &[
            "vm",
            "run",
            "--app",
            "slab",
            "--timeout",
            "1s",
            "--",
            "true",
        ],
    );
    assert_eq!(code(&o), 0);
    assert!(String::from_utf8_lossy(&o.stderr).contains("no slot is reserved"));
}

#[test]
fn a_link_is_recorded_with_the_holder_and_shown_with_the_guests_report() {
    use std::os::unix::fs::PermissionsExt;
    let rig = Rig::new("link");
    rig.room("OK", 64 << 30);
    let link = "/tmp/bvm-link-test/vsock-7484.sock";
    let (a, slot) = rig.hold(&["--app", "mes", "--link", link, "--mem-mb", "4096"]);
    let raw = std::fs::read_to_string(rig.root.join(format!("slots/vm-{slot}"))).unwrap();
    assert!(raw.contains(&format!("\"link\":\"{link}\"")), "{raw}");
    assert!(raw.contains("\"mem_mb\":4096"), "{raw}");
    assert!(!raw.contains("sleep 30"), "no argument is recorded: {raw}");
    // No guests.json: the link shows, the report does not.
    let text = String::from_utf8(rig.run(1, &["vm"]).stdout).unwrap();
    assert!(text.contains(&format!("; link {link}")), "{text}");
    assert!(!text.contains("guest report"), "{text}");
    // A fresh guests.json that names this holder: the report shows, in text and in JSON.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let file = |ts: u64, pid: u32| {
        format!(
            r#"{{"v":1,"ts":{ts},"guests":[{{"slot":"vm-{slot}","app":"mes","priority":"normal","holder_pid":{pid},"holder_start":1,"report":{{"guest_level":"act","still_hot":true,"ts":{ts}}}}}]}}"#
        )
    };
    let path = rig.root.join("guests.json");
    let write = |t: String| {
        std::fs::write(&path, t).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    };
    write(file(now, a.id()));
    let text = String::from_utf8(rig.run(1, &["vm"]).stdout).unwrap();
    assert!(
        text.contains("guest report: level act, still hot yes,"),
        "{text}"
    );
    let j = String::from_utf8(rig.run(1, &["vm", "--json"]).stdout).unwrap();
    assert!(j.contains("\"report\":{\"guest_level\":\"act\""), "{j}");
    assert!(j.contains(&format!("\"link\":\"{link}\"")), "{j}");
    // Negative controls: a stale file, and a file for another holder, show no report.
    write(file(now.saturating_sub(300), a.id()));
    assert!(!String::from_utf8(rig.run(1, &["vm"]).stdout)
        .unwrap()
        .contains("guest report"));
    write(file(now, a.id() + 1));
    assert!(!String::from_utf8(rig.run(1, &["vm"]).stdout)
        .unwrap()
        .contains("guest report"));
    stop(a);
}

#[test]
fn mem_mb_waits_like_a_busy_slot_and_exits_75_when_the_memory_does_not_fit() {
    let rig = Rig::new("mem");
    let marker = rig.root.join("ran");
    let ran = |o: &Output| code(o) == 0 && marker.exists();
    let try_run = |mb: &str| {
        let _ = std::fs::remove_file(&marker);
        rig.run(
            0,
            &[
                "vm",
                "run",
                "--mem-mb",
                mb,
                "--timeout",
                "1s",
                "--",
                "touch",
                marker.to_str().unwrap(),
            ],
        )
    };
    // 8 GiB of headroom: a 4 GiB guest fits and records its start; a second 6 GB one does not fit with it.
    rig.room("OK", 8 << 30);
    assert!(ran(&try_run("4096")));
    let o = try_run("6000");
    assert_eq!(code(&o), 75, "{}", String::from_utf8_lossy(&o.stderr));
    assert!(!marker.exists(), "nothing ran");
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(
        err.contains("a slot is free but the memory does not fit"),
        "{err}"
    );
    assert!(err.contains("headroom is 8192 MB"), "{err}");
    // A smaller guest still fits beside the recent start (4096 + 2000 <= 8192).
    assert!(ran(&try_run("2000")));
    // Negative controls: with no --mem-mb the same room does not matter, and a room that says WAIT blocks.
    rig.room("WAIT", 64 << 30);
    assert_eq!(code(&try_run("1024")), 75);
    let o = rig.run(
        0,
        &[
            "vm",
            "run",
            "--timeout",
            "1s",
            "--",
            "touch",
            marker.to_str().unwrap(),
        ],
    );
    assert_eq!(code(&o), 0);
    // No readable room: it does not fit (the helper is down).
    let _ = std::fs::remove_file(rig.root.join("fake/room.json"));
    let o = try_run("1024");
    assert_eq!(code(&o), 75);
    assert!(String::from_utf8_lossy(&o.stderr).contains("cannot be read"));
    // A bad size is a usage error.
    for bad in ["0", "abc", "-5", "99999999999"] {
        assert_eq!(code(&try_run(bad)), 64, "{bad}");
    }
}

/// A home with OrbStack (no limit set) and a running Colima vz guest whose saved core limit is not in force yet.
fn engines(rig: &Rig) {
    let w = |p: &str, t: &str| {
        let p = rig.root.join(p);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, t).unwrap();
    };
    w("home/.orbstack/vmconfig.json", "{}");
    let inst = "home/.colima/_lima/colima";
    w(
        &format!("{inst}/lima.yaml"),
        "vmType: vz\ncpus: 2\nmemory: 2048MiB\n",
    );
    w(&format!("{inst}/ha.pid"), "4242\n");
    w(&format!("{inst}/vz.pid"), "4242\n");
    w(
        "home/.colima/default/colima.yaml",
        "cpu: 4\nmemory: 2\nvmType: vz\n",
    );
    // The owner saved the 4 cores after the VM started.
    std::fs::File::open(rig.root.join(inst).join("ha.pid"))
        .unwrap()
        .set_modified(std::time::SystemTime::now() - Duration::from_secs(60))
        .unwrap();
}

/// The process list: OrbStack, the pid 4242 as `name`, and one guest for each uid.
fn ps(rig: &Rig, name: &str, guests: &[u32]) {
    let me = nix::unistd::getuid();
    let mut t = format!(
        "  {me}  77 /Applications/OrbStack Helper.app/Contents/MacOS/OrbStack Helper\n  {me} 4242 {name}\n"
    );
    for (i, uid) in guests.iter().enumerate() {
        t.push_str(&format!(
            "{uid} {} /x/com.apple.Virtualization.VirtualMachine\n",
            900 + i
        ));
    }
    std::fs::write(rig.root.join("ps"), t).unwrap();
}

#[test]
fn only_a_colima_guest_that_runs_and_is_counted_leaves_the_macos_slots() {
    let rig = Rig::new("colima");
    let me = nix::unistd::getuid().as_raw();
    let other = me + 1;
    let lima = "/opt/homebrew/bin/limactl";
    engines(&rig);
    let run = || {
        let mut c = rig.cmd(0, &["vm", "run", "--timeout", "1s", "--", "true"]);
        code(&c.env_remove("BOLD_TEST_VM_GUESTS").output().unwrap())
    };
    ps(&rig, lima, &[me, me]);
    assert_eq!(run(), 0, "one of the two guests is Colima's");
    ps(&rig, lima, &[other, other]);
    assert_eq!(run(), 75, "both guests are another user's");
    ps(&rig, "/bin/zsh", &[me, me]);
    assert_eq!(
        run(),
        75,
        "ha.pid is left over: another program has the pid"
    );
    ps(&rig, lima, &[me, me]);
    std::fs::remove_file(rig.root.join("home/.colima/_lima/colima/vz.pid")).unwrap();
    assert_eq!(
        run(),
        75,
        "limactl is up, but its VM does not run (or is qemu)"
    );
}

#[test]
fn vm_and_vm_check_report_the_engine_limits() {
    let rig = Rig::new("engines");
    let me = nix::unistd::getuid().as_raw();
    let text = |a: &[&str]| {
        let mut c = rig.cmd(0, a);
        let o = c.env_remove("BOLD_TEST_VM_GUESTS").output().unwrap();
        assert_eq!(code(&o), 0);
        String::from_utf8(o.stdout).unwrap()
    };
    ps(&rig, "/opt/homebrew/bin/limactl", &[me]);
    assert!(text(&["vm", "check"]).contains(r#""check":"engines","want":"info","got":"none""#));
    engines(&rig);
    let t = text(&["vm", "check"]);
    let line = |c: &str| {
        t.lines()
            .find(|l| l.contains(&format!("\"check\":\"{c}\"")))
            .unwrap_or_else(|| panic!("no {c} in {t}"))
            .to_string()
    };
    assert!(line("orbstack.cpu").contains(r#""got":"10","ok":true,"detail":"warn: "#));
    assert!(line("colima.default.cpu").contains(r#""got":"2""#));
    assert!(
        line("colima.default.pending").contains("colima stop default, then colima start default ")
    );
    let j = text(&["vm", "--json"]);
    for want in [
        r#""running_vms":1,"macos_vms":0,"outside_vms":0"#,
        r#""id":"colima.default","running":true,"cpus":2,"host_cpus":10,"mem_mb":2048,"vm_type":"vz","restart_needed":true"#,
    ] {
        assert!(j.contains(want), "{want} not in {j}");
    }
    assert!(text(&["vm"]).contains("OrbStack (running) may use 10 of 10 cores"));

    // A profile started only with unsaved limits has no settings file: it is listed, and nothing is pending.
    std::fs::remove_file(rig.root.join("home/.colima/default/colima.yaml")).unwrap();
    std::fs::write(rig.root.join("home/.orbstack/vmconfig.json"), "{bad").unwrap();
    let t = text(&["vm", "check"]);
    assert!(t.contains("colima.default.cpu") && !t.contains("colima.default.pending"));
    assert!(t.contains(r#""check":"orbstack.settings","want":"info","got":"unknown""#));
}

#[test]
fn the_name_and_app_of_a_holder_cannot_carry_a_terminal_escape() {
    let rig = Rig::new("escape");
    let slot = rig.root.join("slots/vm-1");
    let holder = r#"{"pid":1,"name":"x\u001b[2Jy","app":"a\u001b[2Jb"}"#;
    std::fs::write(&slot, holder).unwrap();
    let held = std::fs::File::open(&slot).unwrap();
    held.lock().unwrap();
    let text = String::from_utf8(rig.run(0, &["vm"]).stdout).unwrap();
    assert!(
        text.contains("busy by x?[2Jy (pid 1, app a?[2Jb"),
        "{text:?}"
    );
}
