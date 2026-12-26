//! `boldos sim run` (`docs/parts/sim.md`) against a fake `xcrun` and a fake `simslim` on PATH, in a temp dir. No real
//! simulator is created, booted or deleted: PATH is the fake folder and `/bin` only, so the real `xcrun`
//! (`/usr/bin`) cannot be reached.

mod common;

use std::path::PathBuf;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

const UDID: &str = "0A1B2C3D-4E5F-6071-8293-A4B5C6D7E8F9";

const FAKE_XCRUN: &str = r#"#!/bin/sh
d="$FAKE_SIM_STATE"
echo "$*" >> "$d/log"
[ "$1" = simctl ] || exit 9
shift
case "$1" in
  create) echo "$2" > "$d/name"; : > "$d/exists"; echo "0A1B2C3D-4E5F-6071-8293-A4B5C6D7E8F9" ;;
  list)
    case "$3" in
      runtimes) echo '{"runtimes":[{"isAvailable":true,"platform":"iOS","version":"26.3","identifier":"rt.iOS-26-3","supportedDeviceTypes":[{"productFamily":"iPhone","identifier":"dt.iPhone-17"}]}]}' ;;
      devices)
        if [ -f "$d/exists" ]; then
          printf '{"devices":{"rt.iOS-26-3":[{"udid":"0A1B2C3D-4E5F-6071-8293-A4B5C6D7E8F9","name":"%s","state":"Booted"}]}}\n' "$(cat "$d/name")"
        else
          echo '{"devices":{}}'
        fi ;;
      *) exit 9 ;;
    esac ;;
  shutdown) ;;
  delete) rm -f "$d/exists" ;;
  *) exit 9 ;;
esac
"#;

const FAKE_SIMSLIM: &str = "#!/bin/sh\necho \"$*\" >> \"$FAKE_SIM_STATE/simslim.log\"\n";

struct Rig {
    root: PathBuf,
}

impl Rig {
    fn new(tag: &str, with_simslim: bool) -> Rig {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("bsim-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("bin")).unwrap();
        std::fs::create_dir_all(root.join("state")).unwrap();
        let mut fakes = vec![("xcrun", FAKE_XCRUN)];
        if with_simslim {
            fakes.push(("simslim", FAKE_SIMSLIM));
        }
        for (name, text) in fakes {
            let p = root.join("bin").join(name);
            std::fs::write(&p, text).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        Rig { root }
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = common::boldos_bin();
        c.args(args)
            .env("PATH", format!("{}:/bin", self.root.join("bin").display()))
            .env("FAKE_SIM_STATE", self.root.join("state"))
            .env("BOLD_TEST_SIM_DIR", self.root.join("records"))
            .env("BOLD_TEST_FAKE_HELPER", self.root.join("no-helper"));
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        self.cmd(args).output().unwrap()
    }

    fn read(&self, f: &str) -> String {
        std::fs::read_to_string(self.root.join("state").join(f)).unwrap_or_default()
    }

    /// The simulator was deleted by its UDID and its record is gone.
    fn assert_deleted(&self, o: &Output) {
        let log = self.read("log");
        assert!(
            log.contains(&format!("simctl delete {UDID}")),
            "{log}\n{}",
            String::from_utf8_lossy(&o.stderr)
        );
        assert!(!self.root.join("state/exists").exists());
        let left: Vec<_> = std::fs::read_dir(self.root.join("records"))
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert!(left.is_empty(), "records left: {left:?}");
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn a_failed_command_passes_its_code_and_the_simulator_is_deleted() {
    let r = Rig::new("fail", true);
    let o = r.run(&[
        "sim",
        "run",
        "--slim",
        "--except",
        "widgets",
        "--",
        "sh",
        "-c",
        "echo \"$BOLD_SIM_UDID\" > \"$FAKE_SIM_STATE/udid\"; exit 3",
    ]);
    assert_eq!(o.status.code(), Some(3));
    assert_eq!(r.read("udid").trim(), UDID);
    assert_eq!(
        r.read("simslim.log").trim(),
        format!("on {UDID} --except widgets")
    );
    assert!(r.read("log").contains("simctl create boldos-sim-"));
    r.assert_deleted(&o);
}

#[test]
fn a_timeout_stops_the_command_and_deletes_the_simulator() {
    let r = Rig::new("timeout", false);
    let t = Instant::now();
    let o = r.run(&["sim", "run", "--timeout", "1s", "--", "sleep", "30"]);
    assert_eq!(o.status.code(), Some(124));
    // TERM reached sleep (`sim __exec` unblocked it in the child): no 10 s wait for KILL.
    assert!(t.elapsed() < Duration::from_secs(8), "{:?}", t.elapsed());
    r.assert_deleted(&o);
}

#[test]
fn term_stops_the_job_and_deletes_the_simulator() {
    let r = Rig::new("term", false);
    let child = r.cmd(&["sim", "run", "--", "sleep", "30"]).spawn().unwrap();
    let rec = r.root.join(format!("records/{UDID}.json"));
    let t = Instant::now();
    while !rec.exists() {
        assert!(t.elapsed() < Duration::from_secs(10), "no record");
        std::thread::sleep(Duration::from_millis(50));
    }
    // The command starts right after the record: give it a moment, then TERM the boldos the test started.
    std::thread::sleep(Duration::from_millis(300));
    let k = Command::new("/bin/kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(k.success());
    let o = child.wait_with_output().unwrap();
    assert_eq!(o.status.code(), Some(143));
    r.assert_deleted(&o);
}

#[test]
fn slim_without_simslim_refuses_before_creating_anything() {
    let r = Rig::new("noslim", false);
    let o = r.run(&["sim", "run", "--slim", "--", "true"]);
    assert_eq!(o.status.code(), Some(64));
    assert!(String::from_utf8_lossy(&o.stderr).contains("simslim"));
    assert!(!r.read("log").contains("create"));
}
