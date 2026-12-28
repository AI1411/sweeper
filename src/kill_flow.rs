//! Shared kill flow for the CLI and the TUI.
//!
//! Callers hand over the processes they already chose. This module signals
//! that list, offers a force prompt, records history, and reports through
//! [`KillUi`]. This batch is the only production path that applies PID
//! guards, re-checks process identity, and keeps a per-target signal error
//! on that target. Commands and the TUI do not repeat those checks.

use std::io::BufRead;

use crate::history::{entry_for_process, record_history, KillSignal};
use crate::process::kill::{kill_pids_batch_reporting, KillOptions, KillOutcome, TermWaitProgress};
use crate::process::ProcessInfo;
use crate::report::KillResult;
use crate::sanitize::sanitize_cli;
use crate::style;

use crate::commands::confirm::confirm_read;
use crate::commands::select::{confirm_or_pick_from, ParseHigh};

/// Wording of the per-process prompt after SIGTERM leaves a target alive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForcePrompt {
    /// `PID 123 still alive. Force kill?`
    PidStillAlive,
    /// `Force kill?`
    Short,
}

/// One process the caller has already chosen to signal.
#[derive(Debug, Clone, PartialEq)]
pub struct PlannedKill {
    pub process: ProcessInfo,
}

impl PlannedKill {
    pub fn new(process: ProcessInfo) -> Self {
        Self { process }
    }
}

impl From<ProcessInfo> for PlannedKill {
    fn from(process: ProcessInfo) -> Self {
        Self::new(process)
    }
}

pub struct TargetKill {
    pub outcome: KillOutcome,
    pub use_force: bool,
}

/// Prompting and reporting for one kill batch.
///
/// The CLI asks on stdin and prints a line per target. The TUI chooses force
/// before the batch starts and paints progress on its status line.
pub trait KillUi {
    /// `true` escalates this SIGTERM survivor to SIGKILL.
    fn confirm_force(&mut self, pid: u32) -> anyhow::Result<bool>;

    /// SIGTERM wait progress. The CLI ignores it.
    fn on_wait(&mut self, progress: TermWaitProgress) {
        let _ = progress;
    }

    /// One target has a final outcome. History is already recorded.
    fn report_target(&mut self, process: &ProcessInfo, kill: &TargetKill) {
        let _ = (process, kill);
    }

    /// The batch finished. `results` lines up with the planned list.
    fn report_summary(&mut self, results: &[KillResult]) {
        let _ = results;
    }
}

struct SharedRead<'a> {
    is_terminal: bool,
    reader: &'a mut dyn BufRead,
}

/// CLI prompts and stdout for [`execute_planned_kills`].
pub struct CliKillUi<'a> {
    prompt: ForcePrompt,
    shared: Option<SharedRead<'a>>,
}

impl CliKillUi<'static> {
    /// Each force prompt locks stdin on its own, matching `confirm_force`.
    pub fn stdin(prompt: ForcePrompt) -> Self {
        Self {
            prompt,
            shared: None,
        }
    }
}

impl<'a> CliKillUi<'a> {
    /// One reader covers an earlier confirm and any force follow-up.
    pub fn with_reader(
        prompt: ForcePrompt,
        is_terminal: bool,
        reader: &'a mut dyn BufRead,
    ) -> Self {
        Self {
            prompt,
            shared: Some(SharedRead {
                is_terminal,
                reader,
            }),
        }
    }
}

impl KillUi for CliKillUi<'_> {
    fn confirm_force(&mut self, pid: u32) -> anyhow::Result<bool> {
        let prompt = self.prompt;
        if let Some(shared) = self.shared.as_mut() {
            confirm_force_from(prompt, pid, shared.is_terminal, shared.reader)
        } else {
            confirm_force(prompt, pid)
        }
    }

    fn report_target(&mut self, process: &ProcessInfo, kill: &TargetKill) {
        println!(
            "{}",
            format_kill_line(&process.name, process.pid, kill.outcome)
        );
    }

    fn report_summary(&mut self, results: &[KillResult]) {
        crate::report::print_kill_summary(results);
    }
}

/// TUI status after a batch. Skipped, reused, and permission-denied targets
/// stay out of the killed count and are named on the status line.
pub fn format_tui_kill_status(tree: bool, results: &[KillResult]) -> String {
    let killed = results.iter().filter(|result| result.is_success()).count();
    let kind = if tree { "tree " } else { "" };
    let freed = crate::report::freed_bytes_from_results(results);
    let released = crate::report::released_ports(results);
    let freed_label = crate::memory::format_estimate(freed);
    let ports_hint = if released.is_empty() {
        String::new()
    } else {
        let list = released
            .iter()
            .map(|port| format!(":{port}"))
            .collect::<Vec<_>>()
            .join(", ");
        format!("; ports {list}")
    };
    let skipped: Vec<String> = results
        .iter()
        .filter_map(|result| match result.outcome {
            KillOutcome::SkippedProtected(_)
            | KillOutcome::AlreadyGone
            | KillOutcome::PermissionDenied => Some(result.outcome.to_string()),
            _ => None,
        })
        .collect();
    let skip_hint = if skipped.is_empty() {
        String::new()
    } else {
        format!("; skipped {}", skipped.join(", "))
    };
    format!(
        "Killed {killed} {kind}process(es); {freed_label} freed (estimate){ports_hint}{skip_hint}"
    )
}

pub fn format_kill_failure(err: &impl std::fmt::Display) -> String {
    format!("Kill failed: {err}")
}

pub fn confirm_force(prompt: ForcePrompt, pid: u32) -> anyhow::Result<bool> {
    let stdin = std::io::stdin();
    let is_terminal = std::io::IsTerminal::is_terminal(&stdin);
    let mut reader = stdin.lock();
    confirm_force_from(prompt, pid, is_terminal, &mut reader)
}

/// `--yes` does not answer this prompt. Without a terminal the survivor stays
/// alive unless the caller already passed `--force` (which skips this prompt).
pub fn confirm_force_from(
    prompt: ForcePrompt,
    pid: u32,
    is_terminal: bool,
    reader: &mut dyn BufRead,
) -> anyhow::Result<bool> {
    let text = match prompt {
        ForcePrompt::PidStillAlive => format!("PID {pid} still alive. Force kill?"),
        ForcePrompt::Short => "Force kill?".to_string(),
    };
    if !is_terminal {
        eprintln!("PID {pid} still alive. Not sending SIGKILL without a terminal; pass --force.");
        return Ok(false);
    }
    Ok(confirm_read(&text, false, true, reader)?)
}

/// Inputs for [`run_kill_confirmation`] that are not the target list.
pub struct KillConfirm {
    pub force: bool,
    pub allow_other_users: bool,
    pub assume_yes: bool,
    pub is_terminal: bool,
    pub force_prompt: ForcePrompt,
}

/// Confirm, then signal the chosen rows. A non-terminal stdin returns an error
/// before any kill hook runs. `assume_yes` selects every row and still does
/// not read `reader`.
pub fn run_kill_confirmation(
    targets: &[ProcessInfo],
    label: &str,
    high: ParseHigh<'_>,
    opts: &KillConfirm,
    reader: &mut dyn BufRead,
) -> anyhow::Result<()> {
    let chosen = confirm_or_pick_from(
        targets.len(),
        label,
        high,
        opts.assume_yes,
        opts.is_terminal,
        reader,
    )?;
    if chosen.is_empty() {
        println!("{}", style::warn("Cancelled."));
        return crate::exit_code::cancelled();
    }
    let planned: Vec<PlannedKill> = chosen
        .iter()
        .map(|&idx| PlannedKill::new(targets[idx].clone()))
        .collect();
    let mut ui = CliKillUi::with_reader(opts.force_prompt, opts.is_terminal, reader);
    let results = execute_planned_kills(&planned, opts.force, opts.allow_other_users, &mut ui)?;
    crate::exit_code::finish_results(&results)
}

/// Signal `planned`, then record history and report each result.
///
/// The batch applies PID guards and re-checks name and start time before
/// every signal. A per-target `ESRCH` or `EPERM` stays in that target's
/// outcome; later targets are still signaled. A hard error returns before
/// any history row is written.
pub fn execute_planned_kills(
    planned: &[PlannedKill],
    force: bool,
    allow_other_users: bool,
    ui: &mut impl KillUi,
) -> anyhow::Result<Vec<KillResult>> {
    let specs: Vec<(u32, &str, u64)> = planned
        .iter()
        .map(|item| {
            (
                item.process.pid,
                item.process.name.as_str(),
                item.process.start_time,
            )
        })
        .collect();
    let kills = signal_targets(&specs, force, allow_other_users, ui)?;
    let mut results = Vec::with_capacity(planned.len());
    for (item, kill) in planned.iter().zip(&kills) {
        let result = record_result(&item.process, kill);
        ui.report_target(&item.process, kill);
        results.push(result);
    }
    ui.report_summary(&results);
    Ok(results)
}

/// CLI entry: stdin force prompts, one line per target, then the summary.
pub fn execute_cli(
    planned: &[PlannedKill],
    force: bool,
    allow_other_users: bool,
    prompt: ForcePrompt,
) -> anyhow::Result<Vec<KillResult>> {
    let mut ui = CliKillUi::stdin(prompt);
    execute_planned_kills(planned, force, allow_other_users, &mut ui)
}

/// SIGTERM every confirmed target, wait once, then SIGKILL the survivors the
/// caller agrees to force in one follow-up batch.
#[cfg(test)]
fn kill_outcomes(
    targets: &[(u32, &str, u64)],
    force: bool,
    allow_other_users: bool,
    ask_force: impl FnMut(u32) -> anyhow::Result<bool>,
) -> anyhow::Result<Vec<TargetKill>> {
    struct Answers<F>(F);
    impl<F> KillUi for Answers<F>
    where
        F: FnMut(u32) -> anyhow::Result<bool>,
    {
        fn confirm_force(&mut self, pid: u32) -> anyhow::Result<bool> {
            (self.0)(pid)
        }
    }
    signal_targets(targets, force, allow_other_users, &mut Answers(ask_force))
}

fn signal_targets(
    targets: &[(u32, &str, u64)],
    force: bool,
    allow_other_users: bool,
    ui: &mut impl KillUi,
) -> anyhow::Result<Vec<TargetKill>> {
    let mut outcomes = kill_pids_batch_reporting(
        targets,
        KillOptions::new(force, allow_other_users),
        |progress| ui.on_wait(progress),
    )?;
    let mut forced = vec![force; outcomes.len()];
    if !force {
        let mut again: Vec<(usize, (u32, &str, u64))> = Vec::new();
        for (index, (pid, outcome)) in outcomes.iter().enumerate() {
            if *outcome == KillOutcome::StillAlive && ui.confirm_force(*pid)? {
                forced[index] = true;
                again.push((index, targets[index]));
            }
        }
        if !again.is_empty() {
            let refs: Vec<(u32, &str, u64)> = again.iter().map(|(_, target)| *target).collect();
            let forced_results = kill_pids_batch_reporting(
                &refs,
                KillOptions::new(true, allow_other_users),
                |progress| ui.on_wait(progress),
            )?;
            for ((index, _), (_, outcome)) in again.into_iter().zip(forced_results) {
                outcomes[index].1 = outcome;
            }
        }
    }
    Ok(outcomes
        .into_iter()
        .zip(forced)
        .map(|((_, outcome), use_force)| TargetKill { outcome, use_force })
        .collect())
}

fn record_result(process: &ProcessInfo, kill: &TargetKill) -> KillResult {
    record_history(entry_for_process(
        process.pid,
        &process.name,
        process.ports.clone(),
        recorded_signal(kill),
        kill.outcome.to_string(),
        Some(process),
    ));
    KillResult::new(process.memory_bytes, process.ports.clone(), kill.outcome)
}

fn recorded_signal(kill: &TargetKill) -> KillSignal {
    if kill.use_force && kill.outcome == KillOutcome::ForceKilled {
        KillSignal::Kill
    } else {
        KillSignal::Term
    }
}

fn format_kill_line(name: &str, pid: u32, outcome: KillOutcome) -> String {
    format!(
        "{} {} {}: {}",
        style::process_name(sanitize_cli(name)),
        style::dim("pid"),
        style::pid(pid),
        style::kill_outcome(outcome)
    )
}

#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::process::kill::{lock_kill_hooks_for_test, set_kill_hook, set_term_wait_hook};

    struct ClearHooks;

    impl Drop for ClearHooks {
        fn drop(&mut self) {
            set_kill_hook(None);
            set_term_wait_hook(None);
        }
    }

    fn proc(pid: u32) -> ProcessInfo {
        ProcessInfo {
            uid: None,
            pid,
            ppid: 1,
            name: format!("worker-{pid}"),
            cpu: 0.0,
            memory_bytes: 1024,
            ports: vec![],
            command: None,
            argv: Vec::new(),
            cwd: None,
            run_time_secs: 0,
            start_time: 1_700_000_000,
            is_zombie: false,
        }
    }

    fn specs(processes: &[ProcessInfo]) -> Vec<(u32, &str, u64)> {
        processes
            .iter()
            .map(|process| (process.pid, process.name.as_str(), process.start_time))
            .collect()
    }

    #[test]
    fn ten_confirmed_targets_wait_once() {
        let _lock = lock_kill_hooks_for_test();
        let _clear = ClearHooks;
        let waits = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&waits);
        set_kill_hook(Some(Box::new(|_, _, _| Ok(KillOutcome::Terminated))));
        set_term_wait_hook(Some(Box::new(move |count| {
            seen.lock()
                .unwrap_or_else(|err| err.into_inner())
                .push(count);
        })));

        let processes: Vec<ProcessInfo> = (1..=10).map(|index| proc(50_000 + index)).collect();
        let targets = specs(&processes);
        let mut asks = 0;
        let kills = kill_outcomes(&targets, false, false, |_| {
            asks += 1;
            Ok(true)
        })
        .expect("batch");

        assert_eq!(
            waits
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .as_slice(),
            &[10],
            "CLI kill flows wait once for the confirmed batch"
        );
        assert_eq!(asks, 0, "terminated targets do not ask for SIGKILL");
        assert_eq!(kills.len(), 10);
        assert!(kills
            .iter()
            .all(|kill| kill.outcome == KillOutcome::Terminated));
    }

    #[test]
    fn survivors_are_force_killed_in_one_follow_up_batch() {
        let _lock = lock_kill_hooks_for_test();
        let _clear = ClearHooks;
        let waits = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&waits);
        let signals = Arc::new(AtomicUsize::new(0));
        let signals_hook = Arc::clone(&signals);
        set_kill_hook(Some(Box::new(move |_pid, _name, force| {
            signals_hook.fetch_add(1, Ordering::SeqCst);
            if force {
                Ok(KillOutcome::ForceKilled)
            } else {
                Ok(KillOutcome::StillAlive)
            }
        })));
        set_term_wait_hook(Some(Box::new(move |count| {
            seen.lock()
                .unwrap_or_else(|err| err.into_inner())
                .push(count);
        })));

        let processes: Vec<ProcessInfo> = (1..=10).map(|index| proc(60_000 + index)).collect();
        let targets = specs(&processes);
        let asks = Arc::new(AtomicUsize::new(0));
        let asks_hook = Arc::clone(&asks);
        let kills = kill_outcomes(&targets, false, false, move |_| {
            asks_hook.fetch_add(1, Ordering::SeqCst);
            Ok(true)
        })
        .expect("batch");

        assert_eq!(
            waits
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .as_slice(),
            &[10, 10]
        );
        assert_eq!(asks.load(Ordering::SeqCst), 10);
        assert_eq!(
            signals.load(Ordering::SeqCst),
            20,
            "SIGTERM batch then SIGKILL batch"
        );
        assert!(kills
            .iter()
            .all(|kill| { kill.use_force && kill.outcome == KillOutcome::ForceKilled }));
    }

    #[test]
    fn piped_yes_does_not_reach_the_kill_hook() {
        let _lock = lock_kill_hooks_for_test();
        let _clear = ClearHooks;
        let hits = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&hits);
        set_kill_hook(Some(Box::new(move |_, _, _| {
            seen.fetch_add(1, Ordering::SeqCst);
            Ok(KillOutcome::Terminated)
        })));

        let process = proc(42_424);
        let mut input = std::io::Cursor::new(&b"y\ny\n"[..]);
        let err = run_kill_confirmation(
            &[process],
            "Kill this process?",
            ParseHigh::None,
            &KillConfirm {
                force: false,
                allow_other_users: false,
                assume_yes: false,
                is_terminal: false,
                force_prompt: ForcePrompt::PidStillAlive,
            },
            &mut input,
        )
        .expect_err("piped y must not confirm a kill");

        let message = err.to_string();
        assert!(
            message.contains("non-terminal") && message.contains("--yes"),
            "{message}"
        );
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        let mut rest = String::new();
        input.read_to_string(&mut rest).unwrap();
        assert_eq!(rest, "y\ny\n", "piped answers must stay unread");
    }

    #[test]
    fn declined_confirmation_is_cancelled_and_sends_no_signal() {
        let _lock = lock_kill_hooks_for_test();
        let _clear = ClearHooks;
        let hits = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&hits);
        set_kill_hook(Some(Box::new(move |_, _, _| {
            seen.fetch_add(1, Ordering::SeqCst);
            Ok(KillOutcome::Terminated)
        })));

        let process = proc(42_501);
        let mut input = std::io::Cursor::new(&b"n\n"[..]);
        let err = run_kill_confirmation(
            &[process],
            "Kill this process?",
            ParseHigh::None,
            &KillConfirm {
                force: false,
                allow_other_users: false,
                assume_yes: false,
                is_terminal: true,
                force_prompt: ForcePrompt::PidStillAlive,
            },
            &mut input,
        )
        .expect_err("declining the prompt must not succeed");
        let status = err
            .downcast_ref::<crate::exit_code::Status>()
            .expect("cancelled status");
        assert_eq!(status.code, crate::exit_code::CANCELLED);
        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn still_alive_without_force_is_not_success() {
        let _lock = lock_kill_hooks_for_test();
        let _clear = ClearHooks;
        set_kill_hook(Some(Box::new(|_, _, force| {
            if force {
                Ok(KillOutcome::ForceKilled)
            } else {
                Ok(KillOutcome::StillAlive)
            }
        })));

        let process = proc(42_502);
        let mut input = std::io::Cursor::new(&b""[..]);
        let err = run_kill_confirmation(
            &[process],
            "Kill this process?",
            ParseHigh::None,
            &KillConfirm {
                force: false,
                allow_other_users: false,
                assume_yes: true,
                is_terminal: false,
                force_prompt: ForcePrompt::PidStillAlive,
            },
            &mut input,
        )
        .expect_err("StillAlive must not succeed");
        let status = err
            .downcast_ref::<crate::exit_code::Status>()
            .expect("incomplete status");
        assert_eq!(status.code, crate::exit_code::INCOMPLETE);
    }

    #[test]
    fn non_terminal_force_prompt_does_not_read_or_escalate() {
        let mut input = std::io::Cursor::new(&b"y\n"[..]);
        let escalate = confirm_force_from(ForcePrompt::Short, 7, false, &mut input).unwrap();
        assert!(!escalate);
        let mut rest = String::new();
        input.read_to_string(&mut rest).unwrap();
        assert_eq!(rest, "y\n");
    }

    #[test]
    fn kill_line_replaces_clear_screen_in_the_process_name() {
        std::env::set_var("NO_COLOR", "1");
        let line = format_kill_line("\u{1b}[2J", 42, KillOutcome::Terminated);
        assert!(!line.contains('\u{1b}'));
        assert!(line.contains("?[2J"));
        assert!(line.contains("42"));
    }

    #[test]
    fn tui_status_names_per_target_errors_and_does_not_count_them() {
        let results = vec![
            KillResult::new(1024 * 1024, vec![3000], KillOutcome::Terminated),
            KillResult::new(
                0,
                vec![],
                KillOutcome::SkippedProtected(crate::process::kill::SkipReason::ProtectedName),
            ),
            KillResult::new(0, vec![], KillOutcome::AlreadyGone),
            KillResult::new(0, vec![], KillOutcome::PermissionDenied),
        ];
        let status = format_tui_kill_status(false, &results);
        assert_eq!(
            status,
            "Killed 1 process(es); ~1 MB freed (estimate); ports :3000; skipped SkippedProtected (protected name), AlreadyGone, PermissionDenied"
        );
    }

    #[test]
    fn tui_status_picks_memory_unit_by_size() {
        let small = format_tui_kill_status(
            false,
            &[KillResult::new(
                19 * 1024 * 1024,
                vec![],
                KillOutcome::Terminated,
            )],
        );
        assert!(small.contains("~19 MB"), "{small}");
        assert!(!small.contains("GB"), "{small}");

        let large = format_tui_kill_status(
            false,
            &[KillResult::new(
                2 * 1024 * 1024 * 1024,
                vec![],
                KillOutcome::Terminated,
            )],
        );
        assert!(large.contains("~2.0 GB"), "{large}");
        assert!(!large.contains("2048"), "{large}");
    }
}
