use std::fmt;
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;

use crate::error::{Result, SweeperError};
use crate::process::guard::{guard_kill, KillGuard};

pub use crate::process::guard::SkipReason;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KillOutcome {
    Terminated,
    ForceKilled,
    StillAlive,
    SkippedProtected(SkipReason),
}

impl fmt::Display for KillOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Terminated => write!(f, "Terminated"),
            Self::ForceKilled => write!(f, "ForceKilled"),
            Self::StillAlive => write!(f, "StillAlive"),
            Self::SkippedProtected(reason) => write!(f, "SkippedProtected ({reason})"),
        }
    }
}

/// How a kill should be carried out. `allow_other_users` is the explicit opt-in
/// required before signaling a process owned by someone else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KillOptions {
    pub force: bool,
    pub allow_other_users: bool,
}

impl KillOptions {
    pub fn new(force: bool, allow_other_users: bool) -> Self {
        Self {
            force,
            allow_other_users,
        }
    }
}

type KillHook = Box<dyn Fn(u32, &str, bool) -> Result<KillOutcome> + Send + Sync>;

static KILL_HOOK: OnceLock<Mutex<Option<KillHook>>> = OnceLock::new();

const BATCH_TERM_WAIT: Duration = Duration::from_secs(2);

fn hook_slot() -> &'static Mutex<Option<KillHook>> {
    KILL_HOOK.get_or_init(|| Mutex::new(None))
}

/// Test-only hook for integration tests. Clears when `None`.
pub fn set_kill_hook(hook: Option<KillHook>) {
    *hook_slot().lock().expect("kill hook lock") = hook;
}

fn pid_alive(pid: u32) -> bool {
    let Ok(raw) = i32::try_from(pid) else {
        return false;
    };
    if raw <= 0 {
        return false;
    }
    kill(Pid::from_raw(raw), None).is_ok()
}

fn signal_pid(pid: u32) -> std::result::Result<Pid, SkipReason> {
    let raw = i32::try_from(pid).map_err(|_| SkipReason::InvalidPid)?;
    if raw <= 0 {
        return Err(SkipReason::PidZero);
    }
    Ok(Pid::from_raw(raw))
}

pub fn kill_pid(pid: u32, name: &str, opts: KillOptions) -> Result<KillOutcome> {
    let results = kill_pids_batch(&[(pid, name)], opts)?;
    Ok(results
        .into_iter()
        .next()
        .map(|(_, outcome)| outcome)
        .unwrap_or(KillOutcome::StillAlive))
}

/// Send SIGTERM to all targets, wait once, then verify each PID.
///
/// Every target goes through [`guard_kill`] before a hook or a real signal.
pub fn kill_pids_batch(
    targets: &[(u32, &str)],
    opts: KillOptions,
) -> Result<Vec<(u32, KillOutcome)>> {
    let guard = KillGuard::live(opts.allow_other_users);
    kill_pids_batch_with_guard(targets, opts.force, &guard)
}

fn kill_pids_batch_with_guard(
    targets: &[(u32, &str)],
    force: bool,
    guard: &KillGuard,
) -> Result<Vec<(u32, KillOutcome)>> {
    let mut outcomes: Vec<(u32, Option<KillOutcome>)> = Vec::with_capacity(targets.len());
    let mut pending: Vec<(usize, Pid)> = Vec::new();

    for (pid, name) in targets {
        let pid = *pid;
        if let Some(reason) = guard_kill(pid, name, guard.owner(pid), guard) {
            outcomes.push((pid, Some(KillOutcome::SkippedProtected(reason))));
            continue;
        }
        let raw = match signal_pid(pid) {
            Ok(raw) => raw,
            Err(reason) => {
                outcomes.push((pid, Some(KillOutcome::SkippedProtected(reason))));
                continue;
            }
        };
        if let Some(outcome) = hook_outcome(pid, name, force)? {
            outcomes.push((pid, Some(outcome)));
            continue;
        }
        match kill(raw, Signal::SIGTERM) {
            Ok(()) => {
                let idx = outcomes.len();
                outcomes.push((pid, None));
                pending.push((idx, raw));
            }
            Err(e) => return Err(SweeperError::Kill(pid, e.to_string())),
        }
    }

    if !pending.is_empty() {
        thread::sleep(BATCH_TERM_WAIT);
    }

    for (idx, raw) in pending {
        let pid = outcomes[idx].0;
        let outcome = if !pid_alive(pid) {
            KillOutcome::Terminated
        } else if force {
            kill(raw, Signal::SIGKILL).map_err(|e| SweeperError::Kill(pid, e.to_string()))?;
            thread::sleep(Duration::from_millis(200));
            if !pid_alive(pid) {
                KillOutcome::ForceKilled
            } else {
                KillOutcome::StillAlive
            }
        } else {
            KillOutcome::StillAlive
        };
        outcomes[idx].1 = Some(outcome);
    }

    Ok(outcomes
        .into_iter()
        .map(|(pid, outcome)| (pid, outcome.expect("every target has an outcome")))
        .collect())
}

fn hook_outcome(pid: u32, name: &str, force: bool) -> Result<Option<KillOutcome>> {
    // Release the lock before calling the hook so a panicking test hook cannot
    // poison it, and a hook that kills again cannot deadlock.
    let hook = {
        let mut slot = hook_slot().lock().unwrap_or_else(|err| err.into_inner());
        slot.take()
    };
    let Some(hook) = hook else {
        return Ok(None);
    };
    let result = hook(pid, name, force);
    *hook_slot().lock().unwrap_or_else(|err| err.into_inner()) = Some(hook);
    result.map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, HashSet};
    use std::sync::{Mutex, MutexGuard};

    /// Hook tests share one global slot. Hold this for the whole test.
    fn hook_test_lock() -> MutexGuard<'static, ()> {
        static LOCK: Mutex<()> = Mutex::new(());
        LOCK.lock().unwrap_or_else(|err| err.into_inner())
    }

    fn fixed_guard(allow_other_users: bool) -> KillGuard {
        KillGuard::new(
            42_424,
            HashSet::from([10_001, 10_002]),
            1_000,
            allow_other_users,
            HashMap::from([(6_666, 0), (5_555, 1_000)]),
        )
    }

    fn opts(force: bool) -> KillOptions {
        KillOptions::new(force, false)
    }

    #[test]
    fn kill_hook_is_used_when_set() {
        let _lock = hook_test_lock();
        set_kill_hook(Some(Box::new(|pid, _name, _force| {
            Ok(if pid == 42_001 {
                KillOutcome::Terminated
            } else {
                KillOutcome::StillAlive
            })
        })));
        assert_eq!(
            kill_pid(42_001, "node", opts(false)).unwrap(),
            KillOutcome::Terminated
        );
        assert_eq!(
            kill_pid(42_002, "node", opts(false)).unwrap(),
            KillOutcome::StillAlive
        );
        set_kill_hook(None);
    }

    #[test]
    fn batch_kill_uses_hook_for_each_pid() {
        let _lock = hook_test_lock();
        set_kill_hook(Some(Box::new(|pid, _name, _force| {
            Ok(if pid == 42_010 || pid == 42_020 {
                KillOutcome::Terminated
            } else {
                KillOutcome::StillAlive
            })
        })));
        let results =
            kill_pids_batch(&[(42_010, "a"), (42_020, "b"), (42_030, "c")], opts(false)).unwrap();
        assert_eq!(results.len(), 3);
        assert_eq!(results[0], (42_010, KillOutcome::Terminated));
        assert_eq!(results[1], (42_020, KillOutcome::Terminated));
        assert_eq!(results[2], (42_030, KillOutcome::StillAlive));
        set_kill_hook(None);
    }

    #[test]
    fn kill_path_skips_guarded_targets_in_order_without_signaling() {
        let _lock = hook_test_lock();
        set_kill_hook(Some(Box::new(|pid, _, _| {
            assert_eq!(pid, 5_555, "hook must not see a guarded pid");
            Ok(KillOutcome::Terminated)
        })));
        let guard = fixed_guard(false);
        let too_big = u32::try_from(i32::MAX).unwrap().saturating_add(1);
        let results = kill_pids_batch_with_guard(
            &[
                (0, "node"),
                (1, "node"),
                (42_424, "sw"),
                (10_001, "zsh"),
                (10_002, "tmux"),
                (too_big, "node"),
                (7_777, "?"),
                (6_666, "node"),
                (5_555, "node"),
            ],
            false,
            &guard,
        )
        .unwrap();
        assert_eq!(
            results,
            vec![
                (0, KillOutcome::SkippedProtected(SkipReason::PidZero)),
                (1, KillOutcome::SkippedProtected(SkipReason::PidOne)),
                (
                    42_424,
                    KillOutcome::SkippedProtected(SkipReason::CurrentProcess)
                ),
                (10_001, KillOutcome::SkippedProtected(SkipReason::Ancestor)),
                (10_002, KillOutcome::SkippedProtected(SkipReason::Ancestor)),
                (
                    too_big,
                    KillOutcome::SkippedProtected(SkipReason::InvalidPid)
                ),
                (
                    7_777,
                    KillOutcome::SkippedProtected(SkipReason::UnknownName)
                ),
                (6_666, KillOutcome::SkippedProtected(SkipReason::OtherUser)),
                (5_555, KillOutcome::Terminated),
            ]
        );
        set_kill_hook(None);
    }

    #[test]
    fn kill_path_allows_other_user_only_with_flag() {
        let _lock = hook_test_lock();
        set_kill_hook(Some(Box::new(|pid, name, _| {
            assert_eq!((pid, name), (6_666, "node"));
            Ok(KillOutcome::Terminated)
        })));
        let results =
            kill_pids_batch_with_guard(&[(6_666, "node")], false, &fixed_guard(true)).unwrap();
        assert_eq!(results, vec![(6_666, KillOutcome::Terminated)]);
        set_kill_hook(None);
    }

    #[test]
    fn kill_pid_reports_pid_zero_without_calling_hook() {
        let _lock = hook_test_lock();
        set_kill_hook(Some(Box::new(|_, _, _| {
            panic!("pid 0 must not reach the hook");
        })));
        let outcome = kill_pid(0, "node", opts(false)).unwrap();
        assert_eq!(outcome, KillOutcome::SkippedProtected(SkipReason::PidZero));
        assert_eq!(outcome.to_string(), "SkippedProtected (pid 0)");
        set_kill_hook(None);
    }

    #[test]
    fn protected_name_is_skipped_on_the_kill_path() {
        #[cfg(target_os = "linux")]
        let name = "sshd";
        #[cfg(target_os = "macos")]
        let name = "launchd";
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let name = "systemd";

        let _lock = hook_test_lock();
        set_kill_hook(Some(Box::new(|_, _, _| {
            panic!("protected name must not be signaled")
        })));
        let outcome = kill_pid(42_100, name, opts(false)).unwrap();
        assert_eq!(
            outcome,
            KillOutcome::SkippedProtected(SkipReason::ProtectedName)
        );
        set_kill_hook(None);
    }
}
