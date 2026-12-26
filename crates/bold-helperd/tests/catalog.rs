//! The repo's catalogue builds and passes helperd's strict checks: `scripts/release/catalog-json.sh` joins
//! `catalog/native/*/app.json`, then `bold-helperd --check-catalog` reads the result, as build-pkg does.

use std::path::Path;
use std::process::Command;

#[test]
fn the_repo_catalogue_builds_and_checks() {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let out = std::env::temp_dir().join(format!("bhcat{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&out);
    let st = Command::new("/bin/sh")
        .arg(repo.join("scripts/release/catalog-json.sh"))
        .arg(repo.join("catalog"))
        .arg(&out)
        .status()
        .unwrap();
    assert!(st.success());
    let o = Command::new(env!("CARGO_BIN_EXE_bold-helperd"))
        .arg("--check-catalog")
        .arg(&out)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&o.stdout);
    assert!(o.status.success(), "{text}");
    assert!(
        text.contains("ok   ollama tier=verified component=ollama"),
        "{text}"
    );
    assert!(text.contains("ok   component ollama"), "{text}");
    // The one package app: its rows come from the pkg's manifest, so the catalogue holds none.
    assert!(
        text.contains("ok   mes tier=verified component=mes rows=0"),
        "{text}"
    );
    assert!(text.contains("ok   component mes "), "{text}");

    // A broken app.json fails the same check (negative control).
    let bad = out.join("bad");
    std::fs::create_dir_all(bad.join("native/x")).unwrap();
    std::fs::copy(
        repo.join("catalog/components.json"),
        bad.join("components.json"),
    )
    .unwrap();
    std::fs::write(
        bad.join("native/x/app.json"),
        r#"{"format":1,"id":"x","name":"X","summary":"x","tier":"verified","rows":[{"id":"x","run":["/usr/bin/nc","-l","0.0.0.0"]}],"extra":1}"#,
    )
    .unwrap();
    let st = Command::new("/bin/sh")
        .arg(repo.join("scripts/release/catalog-json.sh"))
        .arg(&bad)
        .arg(bad.join("out"))
        .status()
        .unwrap();
    assert!(st.success());
    let o = Command::new(env!("CARGO_BIN_EXE_bold-helperd"))
        .arg("--check-catalog")
        .arg(bad.join("out"))
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&o.stdout);
    assert!(!o.status.success());
    assert!(
        text.contains("unknown key 'extra'") && text.contains("non-loopback"),
        "{text}"
    );
    let _ = std::fs::remove_dir_all(&out);
}
