//! Exit codes (`docs/contract.md`). There is no exit 1: an unexpected failure is 70, so "some
//! failure" can never pass for a known state. The few codes outside this table (`slot`, `sim run`, ...) are listed here
//! too, in `command_codes`. `room` uses this table: 0 to start, 5 for not now.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitCode {
    Ok,
    VerifyFailed,
    NeedsHuman,
    RefusedByPolicy,
    StateConflict,
    HelperUnreachable,
    Usage,
    Internal,
}

impl ExitCode {
    pub const ALL: [ExitCode; 8] = [
        ExitCode::Ok,
        ExitCode::VerifyFailed,
        ExitCode::NeedsHuman,
        ExitCode::RefusedByPolicy,
        ExitCode::StateConflict,
        ExitCode::HelperUnreachable,
        ExitCode::Usage,
        ExitCode::Internal,
    ];

    pub fn code(self) -> i32 {
        match self {
            ExitCode::Ok => 0,
            ExitCode::VerifyFailed => 2,
            ExitCode::NeedsHuman => 3,
            ExitCode::RefusedByPolicy => 4,
            ExitCode::StateConflict => 5,
            ExitCode::HelperUnreachable => 6,
            ExitCode::Usage => 64,
            ExitCode::Internal => 70,
        }
    }

    pub fn from_code(c: i64) -> Option<ExitCode> {
        ExitCode::ALL.into_iter().find(|e| i64::from(e.code()) == c)
    }

    pub fn name(self) -> &'static str {
        match self {
            ExitCode::Ok => "ok",
            ExitCode::VerifyFailed => "verify_failed",
            ExitCode::NeedsHuman => "needs_human",
            ExitCode::RefusedByPolicy => "refused_by_policy",
            ExitCode::StateConflict => "state_conflict",
            ExitCode::HelperUnreachable => "helper_unreachable",
            ExitCode::Usage => "usage",
            ExitCode::Internal => "internal",
        }
    }

    /// The table as one line for `--help` and the skill: `0 ok, 2 verify failed, ...`. There is no exit 1.
    pub fn summary() -> String {
        let parts: Vec<String> = ExitCode::ALL
            .iter()
            .map(|e| format!("{} {}", e.code(), e.name().replace('_', " ")))
            .collect();
        format!("{}; never 1", parts.join(", "))
    }

    pub fn meaning(self) -> &'static str {
        match self {
            ExitCode::Ok => "Done. For a change: every verify line for it is green.",
            ExitCode::VerifyFailed => "At least one verify line is red.",
            ExitCode::NeedsHuman => "A human step is needed. The envelope holds ask_user.",
            ExitCode::RefusedByPolicy => "A tier or policy rule refused the call.",
            ExitCode::StateConflict => "The facts moved: a stale plan or a held lock.",
            ExitCode::HelperUnreachable => "The helper socket did not answer.",
            ExitCode::Usage => "The command line or the verb arguments are wrong.",
            ExitCode::Internal => "An unexpected internal error. Never exit 1.",
        }
    }
}

/// `boldos slot` and `boldos vm run`: no slot came in time, so nothing ran (sysexits EX_TEMPFAIL). Otherwise they
/// exit with CMD's code.
pub const SLOT_TIMEOUT: i32 = 75;
/// `boldos sim run` and `browser run`: the command ran past `--timeout` (GNU timeout's code).
pub const JOB_TIMEOUT: i32 = 124;
/// `boldos sim run` and `browser run`: `SIGNAL_BASE + n` when the command died of signal n, or when the run was stopped
/// by signal n.
pub const SIGNAL_BASE: i32 = 128;

/// A `bold-sup` client verb refused the process on the control socket: it is not the pid in `env::SUP_PEER_PID`
/// (`EX_NOPERM`). Distinct from "no answer", so root can tell "no supervisor" from "a forgery".
pub const SUP_WRONG_PEER: i32 = 77;

/// One exit code outside the contract table: a command that runs the caller's own job (`slot`, `sim run`, `browser run`)
/// gives it. The contract table (`ExitCode`) still holds for every other exit of those commands.
pub struct CommandCode {
    pub command: &'static str,
    /// The code, or a range such as `128+n`.
    pub code: String,
    pub name: &'static str,
    pub meaning: &'static str,
}

/// Every exit code outside the contract table, in one list: slot's timeout, and sim's and browser's timeout and signal
/// codes.
/// `--help` and `boldos schema exit-codes` are built from it.
pub fn command_codes() -> Vec<CommandCode> {
    vec![
        CommandCode {
            command: "slot",
            code: SLOT_TIMEOUT.to_string(),
            name: "no slot",
            meaning:
                "No slot came before --timeout; nothing ran. Otherwise slot exits with CMD's own code.",
        },
        CommandCode {
            command: "vm run",
            code: SLOT_TIMEOUT.to_string(),
            name: "no VM slot",
            meaning:
                "No VM slot came before --timeout; nothing ran. Otherwise vm run exits with CMD's own code.",
        },
        CommandCode {
            command: "sim run",
            code: JOB_TIMEOUT.to_string(),
            name: "timeout",
            meaning:
                "CMD ran past --timeout and was stopped. Otherwise sim run exits with CMD's own code.",
        },
        CommandCode {
            command: "sim run",
            code: format!("{SIGNAL_BASE}+n"),
            name: "signal",
            meaning: "CMD died of signal n, or the run was stopped by signal n.",
        },
        CommandCode {
            command: "browser run",
            code: JOB_TIMEOUT.to_string(),
            name: "timeout",
            meaning:
                "CMD ran past --timeout and was stopped. Otherwise browser run exits with CMD's own code.",
        },
        CommandCode {
            command: "browser run",
            code: format!("{SIGNAL_BASE}+n"),
            name: "signal",
            meaning: "CMD died of signal n, or the run was stopped by signal n.",
        },
    ]
}

/// The command codes as `--help` lines: `slot 75 no slot; sim run 124 timeout, 128+n signal`.
pub fn command_summary() -> String {
    let codes = command_codes();
    let mut parts: Vec<String> = Vec::new();
    for c in &codes {
        let me = format!("{} {}", c.code, c.name);
        match parts.last_mut() {
            Some(last) if last.starts_with(&format!("{} ", c.command)) => {
                last.push_str(", ");
                last.push_str(&me);
            }
            _ => parts.push(format!("{} {me}", c.command)),
        }
    }
    parts.join("; ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_codes_are_listed_once_and_avoid_the_contract_table() {
        assert_eq!(
            command_summary(),
            "slot 75 no slot; vm run 75 no VM slot; sim run 124 timeout, 128+n signal; \
             browser run 124 timeout, 128+n signal"
        );
        for c in command_codes() {
            if let Ok(n) = c.code.parse::<i64>() {
                assert!(ExitCode::from_code(n).is_none(), "{}", c.code);
            }
        }
    }

    #[test]
    fn codes_are_fixed_and_never_one() {
        let codes: Vec<i32> = ExitCode::ALL.iter().map(|e| e.code()).collect();
        assert_eq!(codes, [0, 2, 3, 4, 5, 6, 64, 70]);
        assert_eq!(ExitCode::from_code(1), None);
        assert_eq!(ExitCode::from_code(64), Some(ExitCode::Usage));
    }
}
