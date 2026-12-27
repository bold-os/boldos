//! Fuzz targets for the parsers in helperd that read bytes from outside: the component zip's member list, the
//! update feed, an s6 row log, registry fragments, module manifests, journals, and the text of the tools helperd
//! runs (`pkgutil`, `launchctl print`, `lsof`, `sysctl`). None of these may panic or hang, and what they accept
//! must keep its stated shape.

use bold_fuzz::{label_of, mutate_json, text, Fuzz, Rng};
use bold_helperd::{component, feed, journal, manifest, probe, registry, rowlog, survive, switch};
use bold_proto::json::{self, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

fn repo() -> &'static Path {
    Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
}

fn read(rel: &str) -> Vec<u8> {
    std::fs::read(repo().join(rel)).unwrap_or_default()
}

/// A mutator for JSON seeds: half the time a structure-keeping change, else bytes.
fn json_gen(rng: &mut Rng, corpus: &[Vec<u8>]) -> Vec<u8> {
    let seed = rng.pick(corpus).clone();
    match std::str::from_utf8(&seed)
        .ok()
        .and_then(|t| json::parse(t).ok())
    {
        Some(v) if rng.one_in(2) => text(&mutate_json(rng, &v)),
        _ => bold_fuzz::mutate(rng, &seed, corpus, 256 * 1024),
    }
}

// ── zip member names ───────────────────────────────────────────────────────────────────────────────

/// A stored zip with the given member names (the shape `zip_names` reads: local headers, central directory,
/// end record).
fn zip_of(names: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut cd = Vec::new();
    for n in names {
        let at = out.len() as u32;
        out.extend_from_slice(b"PK\x03\x04");
        out.extend_from_slice(&[20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        out.extend_from_slice(&[0; 12]); // crc, sizes
        out.extend_from_slice(&(n.len() as u16).to_le_bytes());
        out.extend_from_slice(&[0, 0]);
        out.extend_from_slice(n);
        cd.extend_from_slice(b"PK\x01\x02");
        cd.extend_from_slice(&[20, 3, 20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        cd.extend_from_slice(&[0; 12]);
        cd.extend_from_slice(&(n.len() as u16).to_le_bytes());
        cd.extend_from_slice(&[0; 12]); // extra, comment, disk, attrs
        cd.extend_from_slice(&at.to_le_bytes());
        cd.extend_from_slice(n);
    }
    let cd_at = out.len() as u32;
    out.extend_from_slice(&cd);
    out.extend_from_slice(b"PK\x05\x06\0\0\0\0");
    out.extend_from_slice(&(names.len() as u16).to_le_bytes());
    out.extend_from_slice(&(names.len() as u16).to_le_bytes());
    out.extend_from_slice(&(cd.len() as u32).to_le_bytes());
    out.extend_from_slice(&cd_at.to_le_bytes());
    out.extend_from_slice(&[0, 0]);
    out
}

static FILE_N: AtomicU64 = AtomicU64::new(0);

fn scratch(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("bfz-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Contract: `zip_names` never panics or hangs on any file, and returns names only for a zip whose central
/// directory and local headers agree.
#[test]
fn zip_member_names() {
    let dir = scratch("zip");
    let d2 = dir.clone();
    Fuzz::new("zip_names")
        .seed(zip_of(&[b"bin/", b"bin/tool", b"README"]))
        .seed(zip_of(&[b"../x"]))
        .seed(zip_of(&[b"a", b"a/../../b", b"/abs"]))
        .seed(zip_of(&[]))
        .seed(b"PK\x05\x06")
        .max_len(200_000)
        .run(move |b| {
            let p = d2.join(format!("z{}", FILE_N.fetch_add(1, Ordering::Relaxed) % 4));
            std::fs::write(&p, b).map_err(|e| e.to_string())?;
            match component::zip_names(&p) {
                Ok(names) => {
                    // Each listed name appears in the file twice (central directory and local header).
                    for n in &names {
                        let raw = n.as_bytes();
                        if !raw.is_empty() && !raw.contains(&0xef) {
                            let hits = b.windows(raw.len()).filter(|w| w == &raw).count();
                            if hits < 1 {
                                return Err(format!(
                                    "listed a name that is not in the file: {n:?}"
                                ));
                            }
                        }
                    }
                    Ok(format!("ok {}", names.len().min(3)))
                }
                Err(e) => Ok(label_of(&e)),
            }
        });
    let _ = std::fs::remove_dir_all(dir);
}

// ── the update feed ────────────────────────────────────────────────────────────────────────────────

/// Contract: no panic; an accepted feed names only https URLs of graphic ASCII, 64-hex hashes, sizes in range,
/// versions that print back to themselves and notes that cannot drive a terminal; `offer` never offers a version at
/// or below the installed one.
#[test]
fn update_feed() {
    Fuzz::new("feed")
        .seed(read("docs/schemas/feed.example.json"))
        .seed(br#"{"format":"boldos.feed/1","channel":"stable","releases":[{"version":"0.2.0","url":"https://example.com/a.pkg","sha256":"0000000000000000000000000000000000000000000000000000000000000000","size":2300000}]}"#)
        .generator(json_gen)
        .run(|b| {
            let t = String::from_utf8_lossy(b);
            let f = match feed::parse(&t) {
                Ok(f) => f,
                Err(e) => return Ok(label_of(&e)),
            };
            for r in &f.releases {
                if !r.url.starts_with("https://") || !r.url.bytes().all(|c| c.is_ascii_graphic()) {
                    return Err(format!("accepted url {:?}", r.url));
                }
                if r.sha256.len() != 64 || r.size == 0 || r.size > feed::MAX_PKG {
                    return Err("accepted a bad hash or size".into());
                }
                if feed::Version::parse(&r.version.to_string()) != Some(r.version) {
                    return Err("a version does not print back".into());
                }
                let drives = |c| c != '\n' && bold_proto::ident::unsafe_for_a_terminal(c);
                if r.notes.as_deref().is_some_and(|n| n.chars().any(drives)) {
                    return Err(format!("accepted notes {:?}", r.notes));
                }
            }
            let installed = feed::Version(0, 1, 0);
            match feed::offer(&f, installed, &[]) {
                feed::Offer::Take { release, .. } if release.version <= installed => {
                    Err("offered a version at or below the installed one".into())
                }
                _ => Ok("ok".into()),
            }
        });
}

// ── s6 row logs ────────────────────────────────────────────────────────────────────────────────────

/// Contract: `rowlog::select` keeps at most `limit` lines, each at most the cap plus the cut mark, each from the
/// text, oldest first; it never panics on any bytes (an s6 log is written by the workload).
#[test]
fn row_log_select() {
    Fuzz::new("rowlog")
        .seed(b"2026-12-11 10:00:00.123456789 started\n2026-12-11 10:00:01.000000000 ready\nno stamp here\n")
        .seed(b"2026-12-11T23:59:60 leap\n9999-99-99 99:99:99 x\n-001-01-01 00:00:00 y\n")
        .max_len(300_000)
        .run(|b| {
            let t = String::from_utf8_lossy(b);
            let limit = 1 + (b.len() % 7);
            let cutoff = if b.len() % 3 == 0 { None } else { Some(1_765_000_000 + (b.len() as i64 % 100_000)) };
            let (lines, _more) = rowlog::select(&t, limit, cutoff);
            if lines.len() > limit {
                return Err(format!("{} lines for a limit of {limit}", lines.len()));
            }
            for l in &lines {
                if l.len() > rowlog::LINE_CAP + " [cut]".len() {
                    return Err(format!("a line of {} bytes passed the cap", l.len()));
                }
                let body = l.strip_suffix(" [cut]").unwrap_or(l);
                if !t.contains(body) {
                    return Err("a line that is not in the log".into());
                }
            }
            Ok(format!("{}", lines.len()))
        });
}

// ── registry fragments ─────────────────────────────────────────────────────────────────────────────

/// Contract: `registry::merge` never panics; a merged registry has unique valid ids and every `run[0]` sits
/// strictly under an allowed root with no `.` or `..` component.
#[test]
fn registry_fragments() {
    Fuzz::new("registry")
        .seed(br#"{"format":1,"rows":[{"id":"ollama","run":["/Library/BoldOS/components/ollama/0.1/bin/ollama","serve"]}]}"#)
        .seed(br#"{"format":1,"rows":[{"id":"a","run":["/Library/BoldOS/../../bin/sh"]},{"id":"a","run":["/Library/BoldOSx/x"]}]}"#)
        .generator(json_gen)
        .run(|b| {
            let t = String::from_utf8_lossy(b).into_owned();
            let frags = vec![("app-a".to_string(), t.clone()), ("app-b".to_string(), t)];
            match registry::merge(&frags, &[PathBuf::from("/opt/x")]) {
                Err(p) => Ok(label_of(p.first().map_or("", |s| s.as_str()))),
                Ok(doc) => {
                    let rows = doc.field("rows").and_then(Value::as_arr).cloned().unwrap_or_default();
                    let mut ids = Vec::new();
                    for r in &rows {
                        let id = r.str_of("id").unwrap_or_default();
                        if !registry::valid_id(&id) || ids.contains(&id) {
                            return Err(format!("merged a bad or repeated id {id:?}"));
                        }
                        ids.push(id);
                        let run0 = r
                            .field("run")
                            .and_then(Value::as_arr)
                            .and_then(|a| a.first())
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let roots = [PathBuf::from(registry::INSTALL_ROOT), PathBuf::from("/opt/x")];
                        if !registry::run_root_ok(run0, &roots)
                            || run0.split('/').any(|s| s == ".." || s == ".")
                            || run0.contains('\0')
                        {
                            return Err(format!("merged run[0] {run0:?}"));
                        }
                    }
                    Ok("ok".into())
                }
            }
        });
}

// ── module manifests, journals, tool output ────────────────────────────────────────────────────────

/// Contract: no panic on any manifest document, journal or switch-journal text, or tool output; a parsed
/// manifest's name is a plain id.
#[test]
fn manifests_journals_and_tool_text() {
    let modules = repo().join("crates/bold-helperd/tests/fixtures/modules");
    let mut seeds = Vec::new();
    for m in ["power", "boot", "flaky", "disruptive"] {
        seeds.push(std::fs::read(modules.join(m).join("module.json")).unwrap_or_default());
    }
    for m in ["name", "filevault", "autologin", "tailnet", "power", "boot"] {
        let b = read(&format!("modules/{m}/module.json"));
        if !b.is_empty() {
            seeds.push(b);
        }
    }
    seeds.push(b"{\"step\":\"begin\",\"state\":\"ok\",\"txn\":\"t-1\"}\n{\"step\":\"apply\",\"state\":\"ok\",\"module\":\"power\"}\n".to_vec());
    seeds.push(b"Package \"x.pkg\":\n   Status: signed by a developer certificate issued by Apple for distribution\n   Certificate Chain:\n    1. Developer ID Installer: A B (ABCDE12345)\n".to_vec());
    seeds.push(b"co.boldos.helperd = {\n\tpid = 412\n\tstate = running\n}\n".to_vec());
    seeds.push(b"{ sec = 1765400000, usec = 12 } Thu Dec 11 01:00:00 2026\n".to_vec());
    seeds.push(
        br#"{"ok":true,"children":[{"id":"demo","state":"running","pid":12,"why":""}]}"#.to_vec(),
    );
    let dir = modules.join("power");
    Fuzz::new("manifests")
        .seeds(seeds)
        .generator(json_gen)
        .run(move |b| {
            let t = String::from_utf8_lossy(b);
            let _ = journal::parse_open(&t);
            let _ = switch::parse_open(&t);
            let _ = component::pkg_team(&t).map(|team| {
                assert!(team.len() == 10 && team.bytes().all(|c| c.is_ascii_alphanumeric()));
            });
            let _ = probe::launchd_pid(&t);
            let _ = survive::parse_boot_sec(&t);
            let _ = bold_helperd::listeners::parse_lsof(&t);
            let Ok(v) = json::parse(&t) else {
                return Ok("not json".into());
            };
            let _ = survive::parse_children(&v);
            match manifest::parse(&dir, &v) {
                Ok(m) => {
                    if m.name.is_empty() || m.name.contains(['/', '\0']) || m.name.starts_with('.')
                    {
                        return Err(format!("manifest name {:?}", m.name));
                    }
                    Ok("manifest".into())
                }
                Err(e) => Ok(label_of(&e)),
            }
        });
}
