//! Fuzz targets in bold-proto: the JSON reader, the newline framing and its caps, request parsing,
//! `validate_args` for every verb in the table, the approval's canonical args, and the other wire records.

use bold_fuzz::{id_string, label_of, mutate_json, random_value, strict_json, text, Fuzz, Rng};
use bold_proto::json::{self, Value};
use bold_proto::verb::{self, ArgKind, IdKind, VERBS};
use bold_proto::wire::{read_frame, FrameError};
use bold_proto::{Cursor, Envelope, Event, Request, Response, VerifyLine};
use std::path::Path;

fn repo() -> &'static Path {
    Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
}

/// Every `.json` file under the repo's schemas, catalogue and fixtures: the seed corpus of the JSON targets.
fn json_seeds() -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    for dir in [
        "docs/schemas",
        "catalog",
        "crates/bold-helperd/tests/fixtures",
    ] {
        walk(&repo().join(dir), &mut out);
    }
    out.push(
        r#"{"a":[1,2.5,-3e2,true,null],"b":{"c":"x\"y\u00e9"},"e":[]}"#
            .as_bytes()
            .to_vec(),
    );
    out
}

fn walk(dir: &Path, out: &mut Vec<Vec<u8>>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            walk(&p, out);
        } else if p.extension().is_some_and(|x| x == "json") {
            if let Ok(b) = std::fs::read(&p) {
                out.push(b);
            }
        }
    }
}

fn request_seeds() -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    for v in VERBS {
        let args: Vec<(&str, Value)> = v
            .args
            .iter()
            .map(|a| (a.name, good_value(a.kind)))
            .collect();
        let req = json::obj(vec![
            ("v", json::n(1)),
            ("id", json::s("cli-1")),
            ("verb", json::s(v.name)),
            ("args", json::obj(args)),
            ("plan", Value::Null),
            ("caller", json::s("cli")),
        ]);
        out.push(text(&req));
    }
    out
}

/// A value that passes the kind's check.
fn good_value(k: ArgKind) -> Value {
    match k {
        ArgKind::Id(IdKind::Model) => json::s("llama3.2:1b"),
        ArgKind::Id(IdKind::Host) => json::s("lab-1"),
        ArgKind::Id(IdKind::Subject) => json::s("agent:claude"),
        ArgKind::Id(IdKind::Source) => json::s("github:someone/bold-x"),
        ArgKind::Id(IdKind::Sha256) => json::s(&"ab".repeat(32)),
        ArgKind::Id(IdKind::Scope) => json::s("exposure.secret-reach"),
        ArgKind::Id(IdKind::PrefValue) => json::s("~/git:/opt/x"),
        ArgKind::Id(IdKind::Folder) => json::s("~/build/x y"),
        ArgKind::Id(_) => json::s("ollama"),
        ArgKind::Enum(list) => json::s(list[0]),
        ArgKind::Int { min, .. } | ArgKind::Secs { min, .. } => json::n(min as f64),
        ArgKind::Bool => json::b(true),
        ArgKind::Cursor => json::s("c1:helperd=1.2"),
        ArgKind::SecretBytes { .. } => json::s("sk-fuzz-0123456789abcdef"),
        ArgKind::Json { .. } => json::obj(vec![("v", json::n(1.0))]),
    }
}

// ── the JSON reader ────────────────────────────────────────────────────────────────────────────────

/// Contract: no panic; whatever parses is strict RFC 8259 JSON; a parsed value prints and parses back to
/// itself, and printing is idempotent.
#[test]
fn json_reader() {
    Fuzz::new("json").seeds(json_seeds()).run(|b| {
        let Ok(t) = std::str::from_utf8(b) else {
            return Ok("not utf8".into());
        };
        match json::parse(t) {
            Err(e) => Ok(label_of(&e)),
            Ok(v) => {
                if !strict_json(b) {
                    return Err("the reader accepted text that is not strict JSON".into());
                }
                let once = json::to_string(&v);
                let back =
                    json::parse(&once).map_err(|e| format!("own output does not parse: {e}"))?;
                if back != v {
                    return Err(format!("round trip changed the value: {once}"));
                }
                if json::to_string(&back) != once {
                    return Err("printing is not idempotent".into());
                }
                if json::parse(&json::to_pretty(&v)).ok() != Some(v) {
                    return Err("pretty output does not parse back".into());
                }
                Ok("ok".into())
            }
        }
    });
}

// ── framing ────────────────────────────────────────────────────────────────────────────────────────

/// Contract: `read_frame` agrees with a three-line model of it, for any byte stream and any cap.
#[test]
fn wire_framing() {
    Fuzz::new("frame")
        .seeds(request_seeds())
        .seed(b"a\nbb\n\nccc")
        .run(|b| {
            let max = 1 + (b.first().copied().unwrap_or(0) as usize % 64);
            let mut r = std::io::Cursor::new(b.to_vec());
            let mut rest: &[u8] = b;
            loop {
                let got = read_frame(&mut r, max);
                // The model: the next line, or the end; a line over the cap or with no newline is an error.
                let want = if rest.is_empty() {
                    Ok(None)
                } else {
                    match rest.iter().position(|&c| c == b'\n') {
                        Some(n) if n > max => Err(FrameError::TooLong),
                        Some(n) => {
                            let line = &rest[..n];
                            rest = &rest[n + 1..];
                            String::from_utf8(line.to_vec())
                                .map(Some)
                                .map_err(|_| FrameError::NotUtf8)
                        }
                        None if rest.len() > max => Err(FrameError::TooLong),
                        None => Err(FrameError::Truncated),
                    }
                };
                if got != want {
                    return Err(format!("read_frame {got:?}, the model says {want:?}"));
                }
                match got {
                    Ok(Some(_)) => continue,
                    Ok(None) => return Ok("end".into()),
                    Err(e) => return Ok(format!("{e:?}")),
                }
            }
        });
}

// ── requests ───────────────────────────────────────────────────────────────────────────────────────

/// Contract: no panic. A parsed request round-trips, and its `plan` is an id (it names a file under the
/// state root in helperd, so it is held to the same rule as every other id).
#[test]
fn request_parse() {
    Fuzz::new("request")
        .seeds(request_seeds())
        .generator(|rng, corpus| {
            let seed = rng.pick(corpus).clone();
            match json::parse(std::str::from_utf8(&seed).unwrap_or("")) {
                Ok(v) if rng.below(3) > 0 => text(&mutate_json(rng, &v)),
                _ => bold_fuzz::mutate(rng, &seed, corpus, 70_000),
            }
        })
        .run(|b| {
            let Ok(v) = json::parse(std::str::from_utf8(b).unwrap_or("\u{0}")) else {
                return Ok("not json".into());
            };
            match Request::from_json(&v) {
                Err(e) => Ok(label_of(&e)),
                Ok(r) => {
                    if let Some(p) = &r.plan {
                        if !id_shape(p) {
                            return Err(format!("request accepted plan {p:?}, which is not an id"));
                        }
                    }
                    let again = Request::from_json(&r.to_json())
                        .map_err(|e| format!("own output refused: {e}"))?;
                    if again != r {
                        return Err("request round trip changed it".into());
                    }
                    Ok("ok".into())
                }
            }
        });
}

/// The oracle for an id: what may reach a `dir.join(format!("{id}.json"))` safely. Independent of `id_ok`.
fn id_shape(s: &str) -> bool {
    let first = s.bytes().next();
    !s.is_empty()
        && s.len() <= 96
        && first.is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && s.bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"._-*".contains(&c))
        && !s.contains('/')
        && s.split('/').all(|seg| seg != ".." && seg != ".")
}

/// The oracle for one argument, written apart from `check_arg`.
fn arg_ok(kind: ArgKind, v: &Value) -> Result<(), String> {
    let bad = |why: &str| Err(why.to_string());
    match kind {
        ArgKind::Id(k) => {
            let Some(s) = v.as_str() else {
                return bad("an id that is not a string");
            };
            // A subject is `any` or `<agent|app|row>:<id>`: the id part has the plain id shape.
            if k == IdKind::Subject {
                let id = s
                    .split_once(':')
                    .filter(|(w, _)| ["agent", "app", "row"].contains(w));
                return match id {
                    _ if s == "any" => Ok(()),
                    Some((_, id)) if id_shape(id) && !id.contains('*') => Ok(()),
                    _ => bad("a subject that is not any or kind:id"),
                };
            }
            // A preference value may hold paths: printable ASCII, no `..` part, nothing that breaks the shell reader.
            if k == IdKind::PrefValue {
                let clean = s
                    .chars()
                    .all(|c| matches!(c, ' '..='~') && !"\"\\{}".contains(c));
                let up = s.split(['/', ':']).any(|p| p == "..");
                let first = !s.is_empty() && !s.starts_with(' ') && !s.starts_with('-');
                return if clean && first && !up && s.len() <= 4096 {
                    Ok(())
                } else {
                    bad("a preference value with a byte or a part that is not allowed")
                };
            }
            // A place id, or a folder as text: `/…` or `~/…`, no `.` or `..` part, nothing that breaks a receipt's reader.
            if k == IdKind::Folder && !id_shape(s) {
                let clean = !s.chars().any(|c| c.is_control() || "\"\\".contains(c));
                let rooted = s.starts_with('/') || s.starts_with("~/");
                let dots = s.split('/').any(|p| p == "." || p == "..");
                return if clean && rooted && !dots && s.len() <= 1024 {
                    Ok(())
                } else {
                    bad("a folder with a byte or a part that is not allowed")
                };
            }
            // A plugin source is `local:<id>` or `github:<owner>/<repo>`: one `/`, each part the plain id shape
            // (a repo may start with `_`, never with `.`), and never `.` or `..`.
            if k == IdKind::Source {
                let part = |p: &str| {
                    !p.is_empty()
                        && !p.starts_with('.')
                        && p != ".."
                        && p.bytes().all(|c| {
                            c.is_ascii_lowercase() || c.is_ascii_digit() || b"._-".contains(&c)
                        })
                };
                let ok = match s.split_once(':') {
                    Some(("local", id)) => id_shape(id) && !id.contains('*'),
                    Some(("github", r)) => {
                        r.split_once('/').is_some_and(|(o, n)| part(o) && part(n))
                    }
                    _ => false,
                };
                return if ok && s.len() <= 160 {
                    Ok(())
                } else {
                    bad("a source that is not local:<id> or github:<owner>/<repo>")
                };
            }
            let parts: Vec<&str> = if k == IdKind::Model {
                s.splitn(2, ':').collect()
            } else {
                vec![s]
            };
            // A model part may start with `_` (Ollama names); never with `.` or `-`, never a `..`.
            let model_part = |p: &&str| {
                !p.is_empty()
                    && !p.starts_with(['.', '-'])
                    && !p.contains("..")
                    && p.bytes().all(|c| {
                        c.is_ascii_lowercase() || c.is_ascii_digit() || b"._-".contains(&c)
                    })
            };
            let shaped = if k == IdKind::Model {
                parts.iter().all(model_part)
            } else {
                parts.iter().all(|p| id_shape(p))
            };
            if !shaped || s.len() > 96 {
                return bad("an id with a path, control or non-ASCII character");
            }
            if s.contains('*') && k != IdKind::EventId {
                return bad("a glob in an id that is not an event id");
            }
            if k == IdKind::Host && (s.contains('.') || s.contains('_')) {
                return bad("a host label with . or _");
            }
            if k == IdKind::Model && s.matches(':').count() > 1 {
                return bad("a model with two tags");
            }
            Ok(())
        }
        ArgKind::Enum(list) => match v.as_str() {
            Some(s) if list.contains(&s) => Ok(()),
            _ => bad("an enum value outside the list"),
        },
        ArgKind::Int { min, max } | ArgKind::Secs { min, max } => match v.as_f64() {
            Some(x) if x.is_finite() && x.fract() == 0.0 && x >= min as f64 && x <= max as f64 => {
                Ok(())
            }
            _ => bad("a number that is not an integer in range"),
        },
        ArgKind::Bool => match v {
            Value::Bool(_) => Ok(()),
            _ => bad("a bool that is not a bool"),
        },
        ArgKind::Cursor => match v.as_str().map(Cursor::decode) {
            Some(Ok(c)) if !c.streams.is_empty() => Ok(()),
            _ => bad("a cursor that does not decode"),
        },
        ArgKind::SecretBytes { max } => match v.as_str() {
            Some(s) if !s.is_empty() && s.len() <= max => Ok(()),
            _ => bad("a secret that is not a string of 1 to max bytes"),
        },
        ArgKind::Json { max } => match v {
            Value::Obj(_) if json::to_string(v).len() <= max => Ok(()),
            _ => bad("a json argument that is not an object of at most max bytes"),
        },
    }
}

/// Args for one verb: good, nasty or random values for its own names, plus unknown, missing or doubled keys.
fn gen_args(rng: &mut Rng, v: &verb::Verb) -> Value {
    let mut kv: Vec<(String, Value)> = Vec::new();
    for a in v.args {
        if !a.required && rng.one_in(2) || rng.one_in(12) {
            continue;
        }
        let val = match rng.below(4) {
            0 => good_value(a.kind),
            1 => json::s(&id_string(rng)),
            2 => random_value(rng, 1),
            _ => match a.kind {
                ArgKind::Int { min, max } | ArgKind::Secs { min, max } => json::n(*rng.pick(&[
                    min as f64 - 1.0,
                    max as f64 + 1.0,
                    min as f64 + 0.5,
                    f64::from(u32::MAX),
                    1e300,
                ])),
                _ => good_value(a.kind),
            },
        };
        kv.push((a.name.to_string(), val));
    }
    if rng.one_in(8) {
        kv.push((id_string(rng), random_value(rng, 1)));
    }
    if rng.one_in(6) && !kv.is_empty() {
        // The same key twice: the second value must not slip past the check.
        let i = rng.below(kv.len());
        let k = kv[i].0.clone();
        kv.push((k, json::s(&id_string(rng))));
    }
    Value::Obj(kv)
}

/// Contract, for every verb: `validate_args` never panics, and what it accepts passes the independent
/// oracle (no unknown key, no doubled key, every required key, every value of its declared kind: an id but
/// a plugin source and a preference value has no `/`, `..` segment, NUL, control or non-ASCII byte).
#[test]
fn validate_args_every_verb() {
    Fuzz::new("validate_args")
        .generator(|rng, _| {
            let v = rng.pick(VERBS);
            let args = if rng.one_in(10) {
                random_value(rng, 0)
            } else {
                gen_args(rng, v)
            };
            text(&json::obj(vec![("verb", json::s(v.name)), ("args", args)]))
        })
        .run(|b| {
            let doc = json::parse(std::str::from_utf8(b).unwrap()).unwrap();
            let v = verb::find(&doc.str_of("verb").unwrap()).unwrap();
            let args = doc.get("args").unwrap();
            match verb::validate_args(v, args) {
                Err(e) => Ok(format!("{} {}", v.name, label_of(&e))),
                Ok(()) => {
                    let kv = args
                        .as_obj()
                        .ok_or("accepted args that are not an object")?;
                    for (i, (k, val)) in kv.iter().enumerate() {
                        if kv[..i].iter().any(|(k2, _)| k2 == k) {
                            return Err(format!("{}: accepted the key '{k}' twice", v.name));
                        }
                        let spec = v
                            .args
                            .iter()
                            .find(|a| a.name == k)
                            .ok_or_else(|| format!("{}: accepted unknown key '{k}'", v.name))?;
                        if !spec.required && matches!(val, Value::Null) {
                            continue;
                        }
                        arg_ok(spec.kind, val).map_err(|e| {
                            format!("{}: '{k}' = {}: {e}", v.name, json::to_string(val))
                        })?;
                    }
                    Ok(format!("{} ok", v.name))
                }
            }
        });
}

/// Contract: the approval's canonical args are independent of key order, idempotent, parse back, and two
/// arg sets with one canonical text are the same arguments.
#[test]
fn approval_canonical_args() {
    let seen = std::sync::Mutex::new(std::collections::HashMap::<String, Value>::new());
    Fuzz::new("canonical")
        .generator(|rng, _| {
            let v = rng.pick(VERBS);
            text(&gen_args(rng, v))
        })
        .run(move |b| {
            let args = json::parse(std::str::from_utf8(b).unwrap()).unwrap();
            let c = verb::canonical_args(&args);
            let Value::Obj(mut kv) = args.clone() else {
                return Ok("not an object".into());
            };
            kv.reverse();
            if verb::canonical_args(&Value::Obj(kv)) != c && !has_dup(&args) {
                return Err("key order changed the canonical args".into());
            }
            let parsed =
                json::parse(&c).map_err(|e| format!("canonical text does not parse: {e}"))?;
            if verb::canonical_args(&parsed) != c {
                return Err("canonical args are not idempotent".into());
            }
            let sorted = sorted(&args);
            let mut m = seen.lock().unwrap();
            if let Some(prev) = m.get(&c) {
                if *prev != sorted {
                    return Err(format!(
                        "two different arg sets share the canonical text {c}"
                    ));
                }
            } else if m.len() < 200_000 {
                m.insert(c, sorted);
            }
            Ok("ok".into())
        });
}

fn has_dup(v: &Value) -> bool {
    v.as_obj().is_some_and(|kv| {
        kv.iter()
            .enumerate()
            .any(|(i, (k, _))| kv[..i].iter().any(|(k2, _)| k2 == k))
    })
}

fn sorted(v: &Value) -> Value {
    let mut kv = v.as_obj().cloned().unwrap_or_default();
    kv.sort_by(|a, b| a.0.cmp(&b.0));
    Value::Obj(kv)
}

// ── the other wire records ─────────────────────────────────────────────────────────────────────────

/// Contract: no panic on any line for the cursor, verify line, event, envelope and response readers; a
/// record that parses prints and parses back the same.
#[test]
fn wire_records() {
    let mut seeds = json_seeds();
    seeds.push(b"c1:helperd=41.88123,sup=12.4410".to_vec());
    seeds.push(br#"{"module":"power","check":"sleep","want":"0","got":"0","ok":true,"detail":"pmset -g custom"}"#.to_vec());
    seeds.push(bold_proto::event::sample().emit().into_bytes());
    seeds.push(text(&Envelope::new("status", true).to_json()));
    Fuzz::new("records").seeds(seeds).run(|b| {
        let t = String::from_utf8_lossy(b);
        if let Ok(c) = Cursor::decode(&t) {
            if Cursor::decode(&c.encode()).ok() != Some(c) {
                return Err("cursor round trip".into());
            }
        }
        if let Ok(l) = VerifyLine::parse(&t) {
            if VerifyLine::parse(&l.emit()).ok() != Some(l) {
                return Err("verify line round trip".into());
            }
        }
        if let Ok(e) = Event::parse(&t) {
            let line = e.emit();
            if line.contains('\n') {
                return Err("an event printed on two lines".into());
            }
        }
        let Ok(v) = json::parse(&t) else {
            return Ok("not json".into());
        };
        if let Ok(e) = Envelope::from_json(&v) {
            Envelope::from_json(&e.to_json()).map_err(|x| format!("envelope round trip: {x}"))?;
        }
        if let Ok(r) = Response::from_json(&v) {
            Response::from_json(&r.to_json()).map_err(|x| format!("response round trip: {x}"))?;
        }
        let _ = bold_proto::answers::parse(&t);
        let _ = bold_proto::catalog::parse_catalog(&t);
        let _ = bold_proto::catalog::parse_components(&t);
        if let Ok(app) = bold_proto::catalog::parse_app(&v) {
            for row in &app.rows {
                let _ = bold_proto::catalog::check_row(&app.id, row, 0);
            }
        }
        Ok("parsed".into())
    });
}
