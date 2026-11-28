//! Process status for target commands.
//!
//! `0` every confirmed target terminated, `1` no match, `2` usage error,
//! `3` at least one target still alive or skipped, `130` cancelled.
//! Already-exited targets count as terminated. Listings and a `--dry-run`
//! that found its targets still exit `0`.

use crate::report::KillResult;

pub const TERMINATED: u8 = 0;
pub const NO_MATCH: u8 = 1;
pub const USAGE: u8 = 2;
pub const INCOMPLETE: u8 = 3;
pub const CANCELLED: u8 = 130;

/// Plain-text table printed by `--help` and copied into the README and man page.
pub const EXIT_STATUS_HELP: &str = "\
Exit status:
  0    all targets terminated
  1    no match
  2    usage error
  3    at least one target still alive or skipped
  130  cancelled

A name, port, or project query that matches nothing exits 1, including with --dry-run.
A cancelled confirmation exits 130.
StillAlive, SkippedProtected, AlreadyGone, and PermissionDenied exit 3.
AlreadyExited counts as terminated.
A finished listing, or --dry-run that found targets, exits 0.
sw doctor exits 1 when a check fails. sw watch exits 1 on timeout.
";

/// Status `main` turns into a process exit code without printing it again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Status {
    pub code: u8,
}

impl std::fmt::Display for Status {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "exit {}", self.code)
    }
}

impl std::error::Error for Status {}

pub fn finish(code: u8) -> anyhow::Result<()> {
    if code == TERMINATED {
        Ok(())
    } else {
        Err(Status { code }.into())
    }
}

pub fn no_match() -> anyhow::Result<()> {
    finish(NO_MATCH)
}

pub fn cancelled() -> anyhow::Result<()> {
    finish(CANCELLED)
}

/// `0` when every result terminated (or had already exited); otherwise `3`.
pub fn code_for_results(results: &[KillResult]) -> u8 {
    if results.iter().all(KillResult::is_success) {
        TERMINATED
    } else {
        INCOMPLETE
    }
}

pub fn finish_results(results: &[KillResult]) -> anyhow::Result<()> {
    finish(code_for_results(results))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::kill::{KillOutcome, SkipReason};

    fn result(outcome: KillOutcome) -> KillResult {
        KillResult::new(1, vec![], outcome)
    }

    #[test]
    fn success_outcomes_exit_zero_and_the_rest_exit_three() {
        for outcome in [
            KillOutcome::Terminated,
            KillOutcome::ForceKilled,
            KillOutcome::AlreadyExited,
        ] {
            assert_eq!(code_for_results(&[result(outcome)]), TERMINATED);
        }
        for outcome in [
            KillOutcome::StillAlive,
            KillOutcome::SkippedProtected(SkipReason::ProtectedName),
            KillOutcome::AlreadyGone,
            KillOutcome::PermissionDenied,
        ] {
            assert_eq!(code_for_results(&[result(outcome)]), INCOMPLETE);
        }
        let mixed = [
            result(KillOutcome::Terminated),
            result(KillOutcome::StillAlive),
        ];
        assert_eq!(code_for_results(&mixed), INCOMPLETE);
        assert_eq!(code_for_results(&[]), TERMINATED);
    }

    #[test]
    fn help_lists_every_status() {
        for line in [
            "  0    all targets terminated",
            "  1    no match",
            "  2    usage error",
            "  3    at least one target still alive or skipped",
            "  130  cancelled",
        ] {
            assert!(EXIT_STATUS_HELP.contains(line), "missing {line}");
        }
        assert_eq!(USAGE, 2);
    }
}
