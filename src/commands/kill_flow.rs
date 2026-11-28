use std::io::BufRead;

use crate::history::{entry_for_process, record_history, KillSignal};
use crate::process::kill::{kill_pids_batch, KillOptions, KillOutcome};
use crate::process::ProcessInfo;
use crate::report::KillResult;
use crate::sanitize::sanitize_cli;
use crate::style;

use super::confirm::confirm_read;
use super::select::{confirm_or_pick_from, ParseHigh};

/// Wording of the per-process prompt after SIGTERM leaves a target alive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForcePrompt {
    /// `PID 123 still alive. Force kill?`
    PidStillAlive,
    /// `Force kill?`
    Short,
}

pub struct TargetKill {
    pub outcome: KillOutcome,
    pub use_force: bool,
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
        return Ok(());
    }
    let chosen_targets: Vec<&ProcessInfo> = chosen.iter().map(|&idx| &targets[idx]).collect();
    let specs: Vec<(u32, &str, u64)> = chosen_targets
        .iter()
        .map(|process| (process.pid, process.name.as_str(), process.start_time))
        .collect();
    let kills = kill_outcomes(&specs, opts.force, opts.allow_other_users, |pid| {
        confirm_force_from(opts.force_prompt, pid, opts.is_terminal, reader)
    })?;
    let outcomes: Vec<_> = chosen_targets
        .iter()
        .zip(&kills)
        .map(|(process, kill)| record_and_print(process, kill))
        .collect();
    crate::report::print_kill_summary(&outcomes);
    Ok(())
}

/// SIGTERM every confirmed target, wait once, then SIGKILL the survivors the
/// caller agrees to force in one follow-up batch.
pub fn kill_outcomes(
    targets: &[(u32, &str, u64)],
    force: bool,
    allow_other_users: bool,
    mut ask_force: impl FnMut(u32) -> anyhow::Result<bool>,
) -> anyhow::Result<Vec<TargetKill>> {
    let mut outcomes = kill_pids_batch(targets, KillOptions::new(force, allow_other_users))?;
    let mut forced = vec![force; outcomes.len()];
    if !force {
        let mut again: Vec<(usize, (u32, &str, u64))> = Vec::new();
        for (index, (pid, outcome)) in outcomes.iter().enumerate() {
            if *outcome == KillOutcome::StillAlive && ask_force(*pid)? {
                forced[index] = true;
                again.push((index, targets[index]));
            }
        }
        if !again.is_empty() {
            let refs: Vec<(u32, &str, u64)> = again.iter().map(|(_, target)| *target).collect();
            let forced_results = kill_pids_batch(&refs, KillOptions::new(true, allow_other_users))?;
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

pub fn record_and_print(process: &ProcessInfo, kill: &TargetKill) -> KillResult {
    let signal = if kill.use_force && kill.outcome == KillOutcome::ForceKilled {
        KillSignal::Kill
    } else {
        KillSignal::Term
    };
    record_history(entry_for_process(
        process.pid,
        &process.name,
        process.ports.clone(),
        signal,
        kill.outcome.to_string(),
        Some(process),
    ));
    println!(
        "{}",
        format_kill_line(&process.name, process.pid, kill.outcome)
    );
    KillResult::new(process.memory_bytes, process.ports.clone(), kill.outcome)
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
}
