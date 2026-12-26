//! The zip component path of `component::install` (`archive: "zip"`): install, verify, and the refusals. The
//! archives are built here, std only (a stored zip with its own CRC-32), so a test can name any member, including
//! `../x`. The tools are fakes (curl copies the archive, codesign answers from a file); `ditto` is the real
//! `/usr/bin/ditto`, which only unpacks into the temp dir.

use bold_helperd::component;
use bold_helperd::crypto::{hex, sha256};
use bold_helperd::Config;
use bold_proto::catalog::Component;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

static N: AtomicU32 = AtomicU32::new(0);
const TEAM: &str = "ABCDE12345";

fn script(path: &Path, body: &str) {
    std::fs::write(path, format!("#!/bin/sh\n{body}")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn crc32(data: &[u8]) -> u32 {
    let mut c = !0u32;
    for &b in data {
        c ^= u32::from(b);
        for _ in 0..8 {
            c = if c & 1 == 1 {
                (c >> 1) ^ 0xEDB8_8320
            } else {
                c >> 1
            };
        }
    }
    !c
}

/// A zip of stored members `(name, bytes, unix mode)`. Names are written as given.
fn zip(members: &[(&str, &[u8], u32)]) -> Vec<u8> {
    let (mut body, mut cd) = (Vec::new(), Vec::new());
    for (name, data, mode) in members {
        let (crc, off) = (crc32(data), body.len() as u32);
        let n = name.as_bytes();
        let mut local = Vec::new();
        local.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        local.extend_from_slice(&[20, 0, 0, 0, 0, 0, 0, 0, 0, 0]); // version, flags, stored, time, date
        local.extend_from_slice(&crc.to_le_bytes());
        local.extend_from_slice(&(data.len() as u32).to_le_bytes());
        local.extend_from_slice(&(data.len() as u32).to_le_bytes());
        local.extend_from_slice(&(n.len() as u16).to_le_bytes());
        local.extend_from_slice(&0u16.to_le_bytes());
        body.extend_from_slice(&local);
        body.extend_from_slice(n);
        body.extend_from_slice(data);
        cd.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        cd.extend_from_slice(&[20, 3, 20, 0, 0, 0, 0, 0, 0, 0, 0, 0]); // made by Unix, needs 2.0
        cd.extend_from_slice(&crc.to_le_bytes());
        cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(n.len() as u16).to_le_bytes());
        cd.extend_from_slice(&[0; 8]); // extra, comment, disk, internal attrs
        cd.extend_from_slice(&(mode << 16).to_le_bytes());
        cd.extend_from_slice(&off.to_le_bytes());
        cd.extend_from_slice(n);
    }
    let cd_off = body.len() as u32;
    body.extend_from_slice(&cd);
    body.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    body.extend_from_slice(&[0; 4]);
    body.extend_from_slice(&(members.len() as u16).to_le_bytes());
    body.extend_from_slice(&(members.len() as u16).to_le_bytes());
    body.extend_from_slice(&(cd.len() as u32).to_le_bytes());
    body.extend_from_slice(&cd_off.to_le_bytes());
    body.extend_from_slice(&0u16.to_le_bytes());
    body
}

struct Rig {
    root: PathBuf,
    cfg: Config,
}

impl Rig {
    fn new(archive: &[u8]) -> Rig {
        let root = std::env::temp_dir().join(format!(
            "bhzip{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["state", "staging", "BoldOS", "modules"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(root.join("payload.zip"), archive).unwrap();
        std::fs::write(root.join("team"), TEAM).unwrap();
        let r = root.display();
        script(
            &root.join("fake-curl"),
            &format!("[ \"$1\" = -q ] || exit 9\nout=''\nwhile [ $# -gt 0 ]; do [ \"$1\" = --output ] && out=\"$2\"; shift; done\ncp '{r}/payload.zip' \"$out\"\n"),
        );
        script(
            &root.join("fake-codesign"),
            &format!("case \"$1\" in --verify) exit 0;; -dv) echo \"TeamIdentifier=$(cat '{r}/team')\" >&2;; esac\n"),
        );
        let mut cfg = Config::under(&root, &root.join("modules"));
        cfg.test_mode = true;
        cfg.boldos_root = root.join("BoldOS");
        cfg.staging = root.join("staging");
        cfg.curl = root.join("fake-curl");
        cfg.codesign = root.join("fake-codesign");
        Rig { root, cfg }
    }
    fn pin(&self, archive: &[u8]) -> Component {
        Component {
            name: "demo".into(),
            version: "1.0".into(),
            url: "https://example.invalid/demo.zip".into(),
            sha256: hex(&sha256(archive)),
            size: archive.len() as u64,
            team_id: TEAM.into(),
            archive: "zip".into(),
            exe: "demo".into(),
            license: "MIT".into(),
            note: None,
            auth: None,
            channel: None,
        }
    }
    /// Nothing half-installed: no component dir, no work dir, no receipt.
    fn assert_clean(&self) {
        let root = component::root(&self.cfg);
        let left: Vec<_> = std::fs::read_dir(&root)
            .map(|d| d.flatten().map(|e| e.file_name()).collect())
            .unwrap_or_default();
        assert!(
            left.iter()
                .all(|n| n.to_string_lossy() != "demo"
                    && !n.to_string_lossy().starts_with(".staging")),
            "left behind: {left:?}"
        );
        assert!(component::receipt(&self.cfg, "demo").is_none());
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn a_zip_component_installs_with_its_exe_bit_and_a_receipt() {
    let a = zip(&[
        ("demo", b"#!/bin/sh\nexit 0\n", 0o100755),
        ("lib/libdemo.dylib", b"lib", 0o100644),
    ]);
    let rig = Rig::new(&a);
    let c = rig.pin(&a);
    let got = component::install(&rig.cfg, &c, "t-zip-1", None).unwrap();
    assert!(got.fresh);
    assert_eq!(
        std::fs::read(got.dir.join("lib/libdemo.dylib")).unwrap(),
        b"lib"
    );
    let mode = std::fs::metadata(got.dir.join("demo"))
        .unwrap()
        .permissions()
        .mode();
    assert_ne!(mode & 0o100, 0, "the exe keeps its owner execute bit");
    assert_eq!(mode & 0o022, 0, "no group or other write");
    let r = component::receipt(&rig.cfg, "demo").unwrap();
    assert_eq!(r.str_of("sha256").as_deref(), Some(c.sha256.as_str()));
    // A second install confirms the pin and does not unpack again.
    assert!(
        !component::install(&rig.cfg, &c, "t-zip-2", None)
            .unwrap()
            .fresh
    );
}

#[test]
fn a_receipt_that_cannot_be_written_takes_the_placed_version_away() {
    let a = zip(&[("demo", b"#!/bin/sh\nexit 0\n", 0o100755)]);
    let rig = Rig::new(&a);
    // A file where the receipts dir goes.
    std::fs::create_dir_all(&rig.cfg.state).unwrap();
    std::fs::write(rig.cfg.state.join("receipts"), "").unwrap();
    let c = rig.pin(&a);
    let err = component::install(&rig.cfg, &c, "t-zip-r", None).unwrap_err();
    assert_eq!(err.check, "receipt", "{}", err.why);
    assert!(!component::dir_of(&rig.cfg, &c).exists());
}

/// Review r2, finding 5: a staged download that is a hard link (a second name for a file the service user cannot
/// read) was read and its size reported in the `size` error. Now a file with more than one link is refused first.
#[test]
fn a_staged_download_with_a_second_hard_link_is_refused_before_its_size_is_read() {
    let a = zip(&[("demo", b"#!/bin/sh\nexit 0\n", 0o100755)]);
    let rig = Rig::new(&a);
    let secret = rig.root.join("root-only");
    std::fs::write(&secret, vec![b'x'; 12345]).unwrap();
    let r = rig.root.display();
    script(
        &rig.root.join("fake-curl"),
        &format!("out=''\nwhile [ $# -gt 0 ]; do [ \"$1\" = --output ] && out=\"$2\"; shift; done\nln '{r}/root-only' \"$out\"\n"),
    );
    let err = component::install(&rig.cfg, &rig.pin(&a), "t-zip-nl", None).unwrap_err();
    assert_eq!(err.check, "download", "{}", err.why);
    assert!(err.why.contains("links"), "{}", err.why);
    assert!(
        !err.why.contains("12345"),
        "the size is not told: {}",
        err.why
    );
    assert_eq!(
        std::fs::read(&secret).unwrap().len(),
        12345,
        "the file is untouched"
    );
    rig.assert_clean();
}

#[test]
fn a_zip_that_names_a_path_outside_the_dir_is_refused_before_anything_is_written() {
    for evil in [
        "../../escaped",
        "/tmp/bh-abs-escape",
        "a/../../../escaped",
        "..\\..\\escaped",
    ] {
        let a = zip(&[("demo", b"x", 0o100755), (evil, b"pwned", 0o100644)]);
        let rig = Rig::new(&a);
        let err = component::install(&rig.cfg, &rig.pin(&a), "t-zip-3", None).unwrap_err();
        assert_eq!(err.check, "path", "{evil}: {}", err.why);
        // `../../escaped` from the unpack dir is `<components>/escaped`; nothing may land there.
        assert!(
            !component::root(&rig.cfg).join("escaped").exists(),
            "{evil}"
        );
        assert!(!component::root(&rig.cfg)
            .join(".staging-demo-t-zip-3/escaped")
            .exists());
        assert!(!Path::new("/tmp/bh-abs-escape").exists());
        rig.assert_clean();
    }
}

#[test]
fn a_file_that_is_not_a_zip_and_a_zip_without_its_exe_are_refused_and_leave_nothing() {
    let junk = b"this is not a zip archive at all".to_vec();
    let rig = Rig::new(&junk);
    let err = component::install(&rig.cfg, &rig.pin(&junk), "t-zip-4", None).unwrap_err();
    assert_eq!(err.check, "unpack", "{}", err.why);
    rig.assert_clean();

    // A local header that names another file than the central directory does is refused.
    let mut a = zip(&[("demo", b"x", 0o100755)]);
    a[30..34].copy_from_slice(b"../x");
    let rig = Rig::new(&a);
    let err = component::install(&rig.cfg, &rig.pin(&a), "t-zip-9", None).unwrap_err();
    assert!(err.why.contains("differs"), "{} {}", err.check, err.why);
    rig.assert_clean();

    let a = zip(&[("other", b"x", 0o100755)]);
    let rig = Rig::new(&a);
    let err = component::install(&rig.cfg, &rig.pin(&a), "t-zip-5", None).unwrap_err();
    assert_eq!(err.check, "exe", "{}", err.why);
    rig.assert_clean();
}

#[test]
fn a_wrong_hash_a_wrong_size_and_a_wrong_team_are_refused() {
    let a = zip(&[("demo", b"x", 0o100755)]);
    let rig = Rig::new(&a);
    let mut c = rig.pin(&a);
    c.sha256 = hex(&sha256(b"something else"));
    let err = component::install(&rig.cfg, &c, "t-zip-6", None).unwrap_err();
    assert_eq!(err.check, "sha256", "{}", err.why);
    rig.assert_clean();

    let mut c = rig.pin(&a);
    c.size += 1;
    assert_eq!(
        component::install(&rig.cfg, &c, "t-zip-7", None)
            .unwrap_err()
            .check,
        "size"
    );
    rig.assert_clean();

    let mut c = rig.pin(&a);
    c.team_id = "ZZZZZZZZZZ".into();
    assert_eq!(
        component::install(&rig.cfg, &c, "t-zip-8", None)
            .unwrap_err()
            .check,
        "team_id"
    );
    rig.assert_clean();
}

/// 2026-12-14 review: root removed `<staging>/<name>.download` by path, and `_boldsvc` can write the staging dir and
/// its parent, so a staging dir (or a parent) swapped for a link made root delete a file of that name elsewhere.
#[test]
fn a_linked_staging_dir_or_parent_is_refused_and_nothing_elsewhere_is_deleted() {
    let a = zip(&[("demo", b"#!/bin/sh\nexit 0\n", 0o100755)]);
    let rig = Rig::new(&a);
    let c = rig.pin(&a);
    // The staging dir is a link to a directory that holds a file with the download's name.
    let victims = rig.root.join("victims");
    std::fs::create_dir_all(&victims).unwrap();
    std::fs::write(victims.join("demo-1.0.download"), "keep me").unwrap();
    std::fs::remove_dir(rig.root.join("staging")).unwrap();
    std::os::unix::fs::symlink(&victims, rig.root.join("staging")).unwrap();
    let err = component::install(&rig.cfg, &c, "t-st-1", None).unwrap_err();
    assert_eq!(err.check, "download", "{err:?}");
    assert!(err.why.contains("staging"), "{err:?}");
    assert_eq!(
        std::fs::read_to_string(victims.join("demo-1.0.download")).unwrap(),
        "keep me",
        "nothing outside the staging dir is removed"
    );
    rig.assert_clean();

    // A parent of the staging dir is a link (not root's): refused the same way.
    let real = rig.root.join("real");
    std::fs::create_dir_all(real.join("staging")).unwrap();
    std::fs::write(real.join("staging/demo-1.0.download"), "keep me too").unwrap();
    std::os::unix::fs::symlink(&real, rig.root.join("linked")).unwrap();
    let mut cfg = rig.cfg.clone();
    cfg.staging = rig.root.join("linked/staging");
    let err = component::install(&cfg, &c, "t-st-2", None).unwrap_err();
    assert!(err.why.contains("linked"), "{err:?}");
    assert_eq!(
        std::fs::read_to_string(real.join("staging/demo-1.0.download")).unwrap(),
        "keep me too"
    );

    // Negative control: a real staging dir installs, and its download is gone after.
    std::fs::remove_file(rig.root.join("staging")).unwrap();
    std::fs::create_dir_all(rig.root.join("staging")).unwrap();
    assert!(
        component::install(&rig.cfg, &c, "t-st-3", None)
            .unwrap()
            .fresh
    );
    assert_eq!(
        std::fs::read_dir(rig.root.join("staging")).unwrap().count(),
        0
    );
}

const TOKEN: &str = "mft_0123456789abcdefABCDEF";

/// A vault record `demo-feed` holding `value`, written the way the vault stores it.
fn put_secret(rig: &Rig, value: &str) {
    use bold_proto::json::{arr, b, obj, s, Value};
    let dir = rig.cfg.state.join("vault");
    std::fs::create_dir_all(&dir).unwrap();
    let rec = obj(vec![
        ("v", bold_proto::json::n(1.0)),
        ("name", s("demo-feed")),
        ("mode", s("inject")),
        ("value", s(value)),
        ("created", s("2026-12-19T00:00:00Z")),
        ("rotated", Value::Null),
        ("grants", arr(vec![])),
        ("previous", Value::Null),
        ("weak", b(false)),
    ]);
    std::fs::write(
        dir.join("demo-feed.json"),
        bold_proto::json::to_string(&rec),
    )
    .unwrap();
}

/// A fake curl that records its argv and the content of its `--config` file, then copies the archive.
fn recording_curl(rig: &Rig) {
    let r = rig.root.display();
    script(
        &rig.root.join("fake-curl"),
        &format!("echo \"$@\" > '{r}/argv'\nout=''\nconf=''\nwhile [ $# -gt 0 ]; do [ \"$1\" = --output ] && out=\"$2\"; [ \"$1\" = --config ] && conf=\"$2\"; last=\"$1\"; shift; done\n[ -n \"$conf\" ] && cat \"$conf\" > '{r}/conf' && ls -l \"$conf\" > '{r}/confmode'\necho \"$last\" > '{r}/url'\ncp '{r}/payload.zip' \"$out\"\n"),
    );
}

fn auth_pin(rig: &Rig, a: &[u8]) -> Component {
    let mut c = rig.pin(a);
    c.url = "/v1/blob/abc".into();
    c.auth = Some("demo-feed".into());
    c
}

#[test]
fn a_private_download_joins_the_vault_base_and_keeps_the_token_out_of_argv() {
    let a = zip(&[("demo", b"#!/bin/sh\nexit 0\n", 0o100755)]);
    let rig = Rig::new(&a);
    recording_curl(&rig);
    put_secret(
        &rig,
        &format!(r#"{{"base":"https://feed.example.invalid/","token":"{TOKEN}"}}"#),
    );
    let c = auth_pin(&rig, &a);
    assert!(
        component::install(&rig.cfg, &c, "t-auth-1", None)
            .unwrap()
            .fresh
    );
    let argv = std::fs::read_to_string(rig.root.join("argv")).unwrap();
    assert!(!argv.contains(TOKEN), "the token is not in argv: {argv}");
    assert!(
        argv.contains("--proto =https --proto-redir =https"),
        "{argv}"
    );
    assert_eq!(
        std::fs::read_to_string(rig.root.join("url"))
            .unwrap()
            .trim(),
        "https://feed.example.invalid/v1/blob/abc"
    );
    let conf = std::fs::read_to_string(rig.root.join("conf")).unwrap();
    assert_eq!(
        conf,
        format!("header = \"Authorization: Bearer {TOKEN}\"\n")
    );
    assert!(std::fs::read_to_string(rig.root.join("confmode"))
        .unwrap()
        .starts_with("-rw-------"));
    assert_eq!(
        std::fs::read_dir(rig.root.join("staging")).unwrap().count(),
        0,
        "the config is gone"
    );
}

#[test]
fn a_private_download_without_its_secret_fails_with_check_auth_and_places_nothing() {
    let a = zip(&[("demo", b"#!/bin/sh\nexit 0\n", 0o100755)]);
    let rig = Rig::new(&a);
    recording_curl(&rig);
    let c = auth_pin(&rig, &a);
    let err = component::install(&rig.cfg, &c, "t-auth-2", None).unwrap_err();
    assert_eq!(err.check, "auth", "{}", err.why);
    assert!(
        err.why.contains("boldos secret add demo-feed"),
        "{}",
        err.why
    );
    assert!(!rig.root.join("argv").exists(), "curl never ran");
    rig.assert_clean();
    // Bad secrets: each refused, none echoes the token, curl never runs.
    for v in [
        "not json".to_string(),
        format!(r#"{{"base":"http://feed.example.invalid","token":"{TOKEN}"}}"#),
        format!(r#"{{"base":"https://feed.example.invalid/x","token":"{TOKEN}"}}"#),
        r#"{"base":"https://feed.example.invalid","token":"short"}"#.to_string(),
        format!(r#"{{"base":"https://feed.example.invalid","token":"{TOKEN}\" x"}}"#),
    ] {
        put_secret(&rig, &v);
        let err = component::install(&rig.cfg, &c, "t-auth-3", None).unwrap_err();
        assert_eq!(err.check, "auth", "{v}: {}", err.why);
        assert!(!err.why.contains(TOKEN), "{}", err.why);
        assert!(!rig.root.join("argv").exists(), "curl never ran for {v}");
    }
    rig.assert_clean();
    assert_eq!(
        std::fs::read_dir(rig.root.join("staging")).unwrap().count(),
        0
    );
}

#[test]
fn the_auth_config_is_gone_after_a_failed_download() {
    let a = zip(&[("demo", b"#!/bin/sh\nexit 0\n", 0o100755)]);
    let rig = Rig::new(&a);
    put_secret(
        &rig,
        &format!(r#"{{"base":"https://feed.example.invalid","token":"{TOKEN}"}}"#),
    );
    script(&rig.root.join("fake-curl"), "echo denied >&2\nexit 22\n");
    let err = component::install(&rig.cfg, &auth_pin(&rig, &a), "t-auth-4", None).unwrap_err();
    assert_eq!(err.check, "download", "{}", err.why);
    assert!(!err.why.contains(TOKEN));
    assert_eq!(
        std::fs::read_dir(rig.root.join("staging")).unwrap().count(),
        0
    );
    rig.assert_clean();
}
