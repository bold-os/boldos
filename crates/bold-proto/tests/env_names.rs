//! The environment-variable rule (`bold_proto::env`): no code, script or skill names a `BOLDOS_*` variable. Docs are left out: they may tell the history.

use std::path::{Path, PathBuf};

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        let name = e.file_name().to_string_lossy().into_owned();
        if name == "target" || name == "node_modules" || name.starts_with('.') {
            continue;
        }
        if p.is_dir() {
            walk(&p, out);
        } else {
            out.push(p);
        }
    }
}

#[test]
fn no_code_names_a_boldos_variable() {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut files = Vec::new();
    for d in ["crates", "boldos", "scripts", "modules", "tests", "share"] {
        walk(&repo.join(d), &mut files);
    }
    assert!(files.len() > 100, "the walk found {} files", files.len());
    let mut bad = Vec::new();
    for f in &files {
        if f.ends_with("env_names.rs") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(f) else {
            continue;
        };
        let mut rest = text.as_str();
        while let Some(i) = rest.find("BOLDOS_") {
            let tok: String = rest[i..]
                .chars()
                .take_while(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == '_')
                .collect();
            bad.push(format!("{}: {tok}", f.display()));
            rest = &rest[i + "BOLDOS_".len()..];
        }
    }
    assert!(
        bad.is_empty(),
        "rename these to BOLD_ (bold_proto::env): {bad:#?}"
    );
}
