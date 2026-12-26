//! `disk.mark` (`docs/parts/disk.md`, "Marks"): what the owner or the owner's agent knows that BoldOS does not.
//! `keep` makes a place (and every candidate inside it) `never`; `expendable` makes it a clear win (rule CW0); `clear`
//! takes the mark away. Stored in `<state>/disk/marks.json` (root's dir; only this verb writes it), each mark with
//! `by`, `proof`, `at` and `why`.
//!
//! A mark made with a proof (a person's approval, the passphrase, a delegate's token, root on a terminal) is replaced
//! or cleared only by a call with a proof: the call rises (`rises`). `expendable` inside a folder that such a mark keeps
//! rises too. `expendable` on a class that `disk.clean` asks
//! for rises too, and so does every `expendable` while `autoclean.agent-expendable` is `off`.

use crate::disk::{self, Op, Work};
use crate::markfile::{self, path, Mark, MarkKind};
use crate::policy::Proof;
use crate::{prefs, Ctx};
use bold_proto::json::{self, arr, obj, s, Value};
use bold_proto::time::now_ms;
use bold_proto::{Envelope, ExitCode};
use std::sync::Mutex;

/// One mark at a time reads, changes and writes the file.
static WRITE: Mutex<()> = Mutex::new(());

pub const AGENT_EXPENDABLE: &str = "autoclean.agent-expendable";

/// The place `id` as the worker resolves it (as the owner): (path, class).
fn resolve(ctx: &Ctx, id: &str) -> Result<(String, String), String> {
    let home = disk::home(ctx)?;
    let mut w = Work::new(Op::Resolve, home);
    w.place = id.to_string();
    let v = disk::run_worker(ctx, &w)?;
    v.str_of("path")
        .zip(v.str_of("class"))
        .ok_or_else(|| "no such place: run boldos disk".into())
}

/// Would the call (`kind`; None: `clear`) go against a mark that was made with a proof? One on the place `id` at `path`
/// itself, or, for `expendable`, a `keep` on a folder above it.
fn against_proof(marks: &[Mark], id: &str, path: &str, kind: Option<MarkKind>) -> bool {
    let proved: Vec<Mark> = marks.iter().filter(|m| m.proved()).cloned().collect();
    proved.iter().any(|m| m.place == id || m.path == path)
        || (kind == Some(MarkKind::Expendable)
            && markfile::covering(&proved, path).is_some_and(|m| m.kind == MarkKind::Keep))
}

/// Whether a `disk.mark` call rises to Tier 2: it goes against a proved mark, or it marks `expendable` a class
/// `disk.clean` asks for, or any `expendable` while `autoclean.agent-expendable` is `off`. Err: the place is unknown.
pub fn rises(ctx: &Ctx, args: &Value) -> Result<bool, String> {
    let id = args.str_of("place").unwrap_or_default();
    let kind = MarkKind::of(&args.str_of("mark").unwrap_or_default());
    let (p, class) = resolve(ctx, &id)?;
    if against_proof(&markfile::read(ctx)?, &id, &p, kind) {
        return Ok(true);
    }
    if kind == Some(MarkKind::Expendable) {
        if disk::free_rule(&ctx.cfg.state, &class).is_none() {
            return Ok(true);
        }
        let d = prefs::read(&ctx.cfg.state);
        let on = prefs::spec(AGENT_EXPENDABLE).map(|s| prefs::value(&d, &s));
        if on.as_deref() != Some("on") {
            return Ok(true);
        }
    }
    Ok(false)
}

/// `disk.mark`.
pub fn set(ctx: &Ctx, args: &Value, proof: Proof, person: bool) -> (ExitCode, Envelope) {
    let act = "disk.mark";
    let fail = |code, e: &str| (code, Envelope::fail(act, e, Some("boldos disk")));
    let id = args.str_of("place").unwrap_or_default();
    let kind = MarkKind::of(&args.str_of("mark").unwrap_or_default());
    let (p, class) = match resolve(ctx, &id) {
        Ok(x) => x,
        Err(e) => return fail(ExitCode::Usage, &e),
    };
    let _w = crate::lock(&WRITE);
    let now = now_ms();
    let mut all = match markfile::read(ctx) {
        Ok(x) => x,
        Err(e) => return fail(ExitCode::Internal, &e),
    };
    // `rises` looked before this lock: a person's mark can have come since.
    if proof == Proof::None && against_proof(&all, &id, &p, kind) {
        return fail(
            ExitCode::StateConflict,
            "a person marked this place or a folder above it a moment ago: run it again, and it is asked",
        );
    }
    let before = all
        .iter()
        .find(|m| m.place == id || m.path == p)
        .map(Mark::to_json);
    all.retain(|m| m.place != id && m.path != p);
    let mark = kind.map(|kind| Mark {
        place: id.clone(),
        path: p.clone(),
        class: class.clone(),
        kind,
        by: if person { "person" } else { "agent" }.into(),
        proof: proof.name().into(),
        at_ms: now,
        until_ms: args
            .num_of("for")
            .filter(|_| kind == MarkKind::Keep)
            .map(|secs| now + secs as i64 * 1000),
        why: args.str_of("why"),
    });
    if let Some(m) = &mark {
        all.push(m.clone());
    }
    let changed = before.is_some() || mark.is_some();
    let file = obj(vec![
        ("v", json::n(1.0)),
        ("marks", arr(all.iter().map(Mark::to_json).collect())),
    ]);
    if let Err(e) = std::fs::create_dir_all(ctx.dir("disk"))
        .and_then(|()| crate::store::write_json(&path(ctx), &file, 0o644))
    {
        return fail(ExitCode::Internal, &format!("marks not written: {e}"));
    }
    let mut e = Envelope::new(act, true);
    e.changed = changed;
    e.data = Some(obj(vec![
        ("place", s(&id)),
        ("path", s(&p)),
        ("mark", mark.as_ref().map_or(Value::Null, Mark::to_json)),
        ("before", before.unwrap_or(Value::Null)),
    ]));
    e.next = vec!["boldos disk proposals".to_string()];
    (ExitCode::Ok, e)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::markfile::covering;

    fn m(path: &str, kind: MarkKind) -> Mark {
        Mark {
            place: path.into(),
            path: path.into(),
            class: "worktrees".into(),
            kind,
            by: "agent".into(),
            proof: "none".into(),
            at_ms: 0,
            until_ms: None,
            why: None,
        }
    }

    /// A mark on a folder covers what is inside it; the nearest mark wins; a sibling with a longer name is not inside.
    #[test]
    fn the_nearest_mark_covers() {
        let marks = vec![
            m("/h/git/a-wt/lane", MarkKind::Keep),
            m("/h/git/a-wt/lane/target", MarkKind::Expendable),
        ];
        assert_eq!(
            covering(&marks, "/h/git/a-wt/lane/target").unwrap().kind,
            MarkKind::Expendable
        );
        assert_eq!(
            covering(&marks, "/h/git/a-wt/lane/other/target")
                .unwrap()
                .kind,
            MarkKind::Keep
        );
        assert!(covering(&marks, "/h/git/a-wt/lane2/target").is_none());
        // A keep with a proof wins over an expendable with none below it, until a nearer mark with a proof frees it.
        let proved = |path: &str, kind| Mark {
            proof: "approval".into(),
            ..m(path, kind)
        };
        let mut marks = vec![
            proved("/a", MarkKind::Keep),
            m("/a/b/c", MarkKind::Expendable),
        ];
        assert_eq!(covering(&marks, "/a/b/c").unwrap().path, "/a");
        marks.push(proved("/a/b", MarkKind::Expendable));
        assert_eq!(covering(&marks, "/a/b/c").unwrap().path, "/a/b/c");
        let mut old = m("/x", MarkKind::Keep);
        old.until_ms = Some(1);
        assert!(!old.live(2) && old.live(0));
    }
}
