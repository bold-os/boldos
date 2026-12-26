//! One place the clean plan judges, as facts. The plan (`cleanplan.rs`), the rubric (`rubric.rs`) and the outcomes
//! (`outcomes.rs`) all read it; it reads none of them.

use crate::markfile::MarkKind;
use bold_proto::json::Value;

/// One candidate: the worker's facts (`disk::Op::Auto`), and its size when one was measured.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Candidate {
    pub place: String,
    pub class: String,
    /// `cargo`, `derived`, `reap` or `native`.
    pub kind: String,
    pub path: String,
    pub proof: Option<String>,
    /// A native prune: what it is (`disk::Native::text`).
    pub prune: Option<String>,
    pub last_used: u64,
    pub created: Option<u64>,
    pub orphan: Option<String>,
    pub incremental: bool,
    /// Only the deep sweep found it, outside the code folders (`sweep.rs`).
    pub swept: bool,
    /// The owning git worktree: `linked`, `main` or none.
    pub worktree: Option<String>,
    /// Commits on no remote and uncommitted changes in it; None: git could not tell.
    pub unpushed: Option<u64>,
    pub dirty: Option<u64>,
    pub kb: Option<u64>,
    pub kb_at: Option<String>,
    /// The mark that covers it (`markfile::covering`), and how it reads.
    pub mark: Option<(MarkKind, String)>,
    /// A regret in the last 30 days (`outcomes::apply`): why.
    pub regret: Option<String>,
}

impl Candidate {
    pub fn from_json(v: &Value) -> Option<Candidate> {
        let n = |k: &str| v.num_of(k).map(|x| x as u64);
        Some(Candidate {
            place: v.str_of("place")?,
            class: v.str_of("class")?,
            kind: v.str_of("kind")?,
            path: v.str_of("path").unwrap_or_default(),
            proof: v.str_of("proof"),
            prune: v.str_of("prune"),
            last_used: n("last_used").unwrap_or(0),
            created: n("created"),
            orphan: v.str_of("orphan"),
            incremental: v.field("incremental").and_then(Value::as_bool) == Some(true),
            swept: v.str_of("found_by").is_some(),
            worktree: v.str_of("worktree"),
            unpushed: n("unpushed"),
            dirty: n("dirty"),
            kb: n("kb"),
            kb_at: v.str_of("kb_at"),
            mark: None,
            regret: None,
        })
    }

    /// Its worktree is linked (never the main one), clean, with no commit off every remote. Unknown is no.
    pub fn lane_done(&self) -> bool {
        self.worktree.as_deref() == Some("linked")
            && self.unpushed == Some(0)
            && self.dirty == Some(0)
    }

    pub fn idle_h(&self, now: u64) -> u64 {
        now.saturating_sub(self.last_used) / 3600
    }
}
