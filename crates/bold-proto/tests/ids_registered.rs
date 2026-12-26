//! Every event id the code emits is in the closed registry (`event::ID_REGISTRY`). The writer refuses an
//! unregistered id at run time, so a missing entry silently drops the event: `sup.persist.failed`,
//! `sup.persist.saved` and `txn.receipts` were emitted for a release and never written (review round 3,
//! 2026-12-14). This scans the workspace's non-test sources for `event("x.y"` / `emit("x.y"` calls (also with one
//! leading argument, `ctx.event(\n "x.y"`) and checks each id.

use std::path::{Path, PathBuf};

/// Ids used on purpose to test the refusal.
const DELIBERATE: &[&str] = &["made.up"];

fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        let name = e.file_name().to_string_lossy().into_owned();
        if p.is_dir() {
            if name == "tests" || name == "target" || name == "bold-fuzz" || name == "vendor" {
                continue;
            }
            sources(&p, out);
        } else if name.ends_with(".rs") {
            out.push(p);
        }
    }
}

/// The ids passed as the first or second argument of an `event(` or `emit(` call.
fn emitted(text: &str) -> Vec<String> {
    let mut ids = Vec::new();
    for call in ["event(", "emit("] {
        let mut from = 0;
        while let Some(i) = text[from..].find(call) {
            let mut j = from + i + call.len();
            from = j;
            let b = text.as_bytes();
            for _ in 0..2 {
                while j < b.len() && (b[j] as char).is_whitespace() {
                    j += 1;
                }
                if j < b.len() && b[j] == b'"' {
                    let rest = &text[j + 1..];
                    if let Some(end) = rest.find('"') {
                        let id = &rest[..end];
                        let ok = id.contains('.')
                            && id.chars().all(|c| {
                                c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.' || c == '_'
                            });
                        if ok {
                            ids.push(id.to_string());
                        }
                    }
                    break;
                }
                // one leading argument (an identifier or a reference), then a comma
                while j < b.len() && (b[j].is_ascii_alphanumeric() || b"_.&*".contains(&b[j])) {
                    j += 1;
                }
                if j < b.len() && b[j] == b',' {
                    j += 1;
                } else {
                    break;
                }
            }
        }
    }
    ids
}

#[test]
fn every_emitted_event_id_is_registered() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut files = Vec::new();
    sources(&root.join("crates"), &mut files);
    sources(&root.join("boldos"), &mut files);
    assert!(
        files.len() > 20,
        "the scan found the sources ({} files)",
        files.len()
    );
    let mut missing = Vec::new();
    let mut seen = 0;
    for f in &files {
        let text = std::fs::read_to_string(f).unwrap_or_default();
        for id in emitted(&text) {
            seen += 1;
            if !bold_proto::event::id_registered(&id) && !DELIBERATE.contains(&id.as_str()) {
                missing.push(format!("{id} ({})", f.display()));
            }
        }
    }
    assert!(seen > 20, "the scan found emitted ids ({seen})");
    assert!(
        missing.is_empty(),
        "emitted but not in event::ID_REGISTRY: {missing:?}"
    );
}

#[test]
fn the_scan_finds_an_id_after_one_leading_argument() {
    assert_eq!(emitted("ctx.event(\n    \"a.b\",\n Sev::Info"), vec!["a.b"]);
    assert_eq!(emitted("self.event(\"sup.x\", s)"), vec!["sup.x"]);
    assert_eq!(emitted("w.emit(&id, \"c.d\")"), vec!["c.d"]);
    assert!(emitted("event(name, sev)").is_empty());
}
