use std::fmt;
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;
use sysinfo::{ProcessesToUpdate, System};

use crate::error::{Result, SweeperError};
use crate::process::guard::{guard_kill, KillGuard};

pub use crate::process::guard::SkipReason;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KillOutcome {
    Terminated,
    ForceKilled,
    StillAlive,
    SkippedProtected(SkipReason),
    /// The snapshot no longer matches the live PID, so nothing was signaled.
    AlreadyGone,
}

impl fmt::Display for KillOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Terminated => write!(f, "Terminated"),
            Self::ForceKilled => write!(f, "ForceKilled"),
            Self::StillAlive => write!(f, "StillAlive"),
            Self::SkippedProtected(reason) => write!(f, "SkippedProtected ({reason})"),
            Self::AlreadyGone => write!(f, "AlreadyGone"),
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

/// Live name and start time used to detect PID reuse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessIdentity {
    pub name: String,
    pub start_time: u64,
}

type KillHook = Box<dyn Fn(u32, &str, bool) -> Result<KillOutcome> + Send + Sync>;
type IdentityHook = Box<dyn Fn(u32) -> Option<ProcessIdentity> + Send + Sync>;

static KILL_HOOK: OnceLock<Mutex<Option<KillHook>>> = OnceLock::new();
static IDENTITY_HOOK: OnceLock<Mutex<Option<IdentityHook>>> = OnceLock::new();

const BATCH_TERM_WAIT: Duration = Duration::from_secs(2);

fn hook_slot() -> &'static Mutex<Option<KillHook>> {
    KILL_HOOK.get_or_init(|| Mutex::new(None))
}

fn identity_slot() -> &'static Mutex<Option<IdentityHook>> {
    IDENTITY_HOOK.get_or_init(|| Mutex::new(None))
}

/// Test-only hook for integration tests. Clears when `None`.
pub fn set_kill_hook(hook: Option<KillHook>) {
    *hook_slot().lock().unwrap_or_else(|err| err.into_inner()) = hook;
}

/// Test-only override for the pre-signal process lookup. Clears when `None`.
///
/// When set, [`kill_pids_batch`] checks this identity before every signal and
/// uses the kill hook as the signal stand-in instead of `kill(2)`.
pub fn set_process_identity_hook(hook: Option<IdentityHook>) {
    *identity_slot()
        .lock()
        .unwrap_or_else(|err| err.into_inner()) = hook;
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

pub fn kill_pid(pid: u32, name: &str, start_time: u64, opts: KillOptions) -> Result<KillOutcome> {
    let results = kill_pids_batch(&[(pid, name, start_time)], opts)?;
    Ok(results
        .into_iter()
        .next()
        .map(|(_, outcome)| outcome)
        .unwrap_or(KillOutcome::StillAlive))
}

/// Send SIGTERM to all targets, wait once, then verify each PID.
///
/// Every target goes through [`guard_kill`] before a hook or a real signal.
/// Immediately before SIGTERM, and again before SIGKILL, the live name and
/// start time must still match the snapshot. A miss is
/// [`KillOutcome::AlreadyGone`] and is not signaled.
pub fn kill_pids_batch(
    targets: &[(u32, &str, u64)],
    opts: KillOptions,
) -> Result<Vec<(u32, KillOutcome)>> {
    let guard = KillGuard::live(opts.allow_other_users);
    kill_pids_batch_with_guard(targets, opts.force, &guard)
}

fn kill_pids_batch_with_guard(
    targets: &[(u32, &str, u64)],
    force: bool,
    guard: &KillGuard,
) -> Result<Vec<(u32, KillOutcome)>> {
    let verify = identity_hook_installed();
    let mut outcomes: Vec<(u32, Option<KillOutcome>)> = Vec::with_capacity(targets.len());
    let mut pending: Vec<(usize, Pid, &str, u64)> = Vec::new();

    for &(pid, name, start_time) in targets {
        if let Some(reason) = guard_kill(pid, name, guard.owner(pid), guard) {
            outcomes.push((pid, Some(KillOutcome::SkippedProtected(reason))));
            continue;
        }
        if !identity_matches(pid, name, start_time) {
            outcomes.push((pid, Some(KillOutcome::AlreadyGone)));
            continue;
        }
        // Existing tests replace the whole kill with the hook. An identity hook
        // means the hook is only the signal, so escalation still runs.
        if !verify {
            if let Some(outcome) = hook_outcome(pid, name, force)? {
                outcomes.push((pid, Some(outcome)));
                continue;
            }
        }
        let raw = match signal_pid(pid) {
            Ok(raw) => raw,
            Err(reason) => {
                outcomes.push((pid, Some(KillOutcome::SkippedProtected(reason))));
                continue;
            }
        };
        emit_signal(pid, raw, Signal::SIGTERM, name, force, verify)?;
        let idx = outcomes.len();
        outcomes.push((pid, None));
        pending.push((idx, raw, name, start_time));
    }

    if !pending.is_empty() && !verify {
        thread::sleep(BATCH_TERM_WAIT);
    }

    for (idx, raw, name, start_time) in pending {
        let pid = outcomes[idx].0;
        let outcome = match observe_identity(pid) {
            LiveIdentity::Missing => KillOutcome::Terminated,
            LiveIdentity::Found(live) if live.name != name || live.start_time != start_time => {
                KillOutcome::AlreadyGone
            }
            LiveIdentity::Found(_) | LiveIdentity::Unchecked => {
                if !force {
                    if target_alive(pid, verify) {
                        KillOutcome::StillAlive
                    } else {
                        KillOutcome::Terminated
                    }
                } else {
                    emit_signal(pid, raw, Signal::SIGKILL, name, force, verify)?;
                    if !verify {
                        thread::sleep(Duration::from_millis(200));
                    }
                    if target_alive(pid, verify) {
                        KillOutcome::StillAlive
                    } else {
                        KillOutcome::ForceKilled
                    }
                }
            }
        };
        outcomes[idx].1 = Some(outcome);
    }

    Ok(outcomes
        .into_iter()
        .map(|(pid, outcome)| (pid, outcome.expect("every target has an outcome")))
        .collect())
}

enum LiveIdentity {
    /// Kill hook stands in for the signal and no identity hook is installed.
    Unchecked,
    Missing,
    Found(ProcessIdentity),
}

fn identity_matches(pid: u32, name: &str, start_time: u64) -> bool {
    match observe_identity(pid) {
        LiveIdentity::Unchecked => true,
        LiveIdentity::Missing => false,
        LiveIdentity::Found(live) => live.name == name && live.start_time == start_time,
    }
}

fn observe_identity(pid: u32) -> LiveIdentity {
    if let Some(hooked) = call_identity_hook(pid) {
        return match hooked {
            Some(identity) => LiveIdentity::Found(identity),
            None => LiveIdentity::Missing,
        };
    }
    if kill_hook_installed() {
        return LiveIdentity::Unchecked;
    }
    match read_live_process(pid) {
        Some(identity) => LiveIdentity::Found(identity),
        None => LiveIdentity::Missing,
    }
}

fn target_alive(pid: u32, verify: bool) -> bool {
    if verify {
        return matches!(observe_identity(pid), LiveIdentity::Found(_));
    }
    pid_alive(pid)
}

fn read_live_process(pid: u32) -> Option<ProcessIdentity> {
    i32::try_from(pid).ok().filter(|raw| *raw > 0)?;
    let mut system = System::new();
    let spid = sysinfo::Pid::from_u32(pid);
    system.refresh_processes(ProcessesToUpdate::Some(&[spid]), true);
    let proc_ = system.process(spid)?;
    Some(ProcessIdentity {
        name: proc_.name().to_string_lossy().into_owned(),
        start_time: proc_.start_time(),
    })
}

fn identity_hook_installed() -> bool {
    identity_slot()
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .is_some()
}

fn kill_hook_installed() -> bool {
    hook_slot()
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .is_some()
}

/// `None` when no identity hook is installed. `Some(None)` when the hook says the PID is gone.
fn call_identity_hook(pid: u32) -> Option<Option<ProcessIdentity>> {
    let hook = {
        let mut slot = identity_slot()
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        slot.take()
    };
    let hook = hook?;
    let result = hook(pid);
    *identity_slot()
        .lock()
        .unwrap_or_else(|err| err.into_inner()) = Some(hook);
    Some(result)
}

fn emit_signal(
    pid: u32,
    raw: Pid,
    signal: Signal,
    name: &str,
    force: bool,
    verify: bool,
) -> Result<()> {
    if verify {
        return match hook_outcome(pid, name, force)? {
            Some(_) => Ok(()),
            None => Err(SweeperError::Kill(
                pid,
                "process identity hook set without a kill hook".into(),
            )),
        };
    }
    kill(raw, signal).map_err(|e| SweeperError::Kill(pid, e.to_string()))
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
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, MutexGuard};

    /// Hook tests share one global slot. Hold this for the whole test.
    fn hook_test_lock() -> MutexGuard<'static, ()> {
        static LOCK: Mutex<()> = Mutex::new(());
        LOCK.lock().unwrap_or_else(|err| err.into_inner())
    }

    struct ClearHooks;

    impl Drop for ClearHooks {
        fn drop(&mut self) {
            set_kill_hook(None);
            set_process_identity_hook(None);
        }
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

    fn node_at(start_time: u64) -> Option<ProcessIdentity> {
        Some(ProcessIdentity {
            name: "node".into(),
            start_time,
        })
    }

    #[test]
    fn kill_hook_is_used_when_set() {
        let _lock = hook_test_lock();
        let _clear = ClearHooks;
        set_kill_hook(Some(Box::new(|pid, _name, _force| {
            Ok(if pid == 42_001 {
                KillOutcome::Terminated
            } else {
                KillOutcome::StillAlive
            })
        })));
        assert_eq!(
            kill_pid(42_001, "node", 0, opts(false)).unwrap(),
            KillOutcome::Terminated
        );
        assert_eq!(
            kill_pid(42_002, "node", 0, opts(false)).unwrap(),
            KillOutcome::StillAlive
        );
    }

    #[test]
    fn batch_kill_uses_hook_for_each_pid() {
        let _lock = hook_test_lock();
        let _clear = ClearHooks;
        set_kill_hook(Some(Box::new(|pid, _name, _force| {
            Ok(if pid == 42_010 || pid == 42_020 {
                KillOutcome::Terminated
            } else {
                KillOutcome::StillAlive
            })
        })));
        let results = kill_pids_batch(
            &[(42_010, "a", 0), (42_020, "b", 0), (42_030, "c", 0)],
            opts(false),
        )
        .unwrap();
        assert_eq!(results.len(), 3);
        assert_eq!(results[0], (42_010, KillOutcome::Terminated));
        assert_eq!(results[1], (42_020, KillOutcome::Terminated));
        assert_eq!(results[2], (42_030, KillOutcome::StillAlive));
    }

    #[test]
    fn kill_path_skips_guarded_targets_in_order_without_signaling() {
        let _lock = hook_test_lock();
        let _clear = ClearHooks;
        set_kill_hook(Some(Box::new(|pid, _, _| {
            assert_eq!(pid, 5_555, "hook must not see a guarded pid");
            Ok(KillOutcome::Terminated)
        })));
        let guard = fixed_guard(false);
        let too_big = u32::try_from(i32::MAX).unwrap().saturating_add(1);
        let results = kill_pids_batch_with_guard(
            &[
                (0, "node", 0),
                (1, "node", 0),
                (42_424, "sw", 0),
                (10_001, "zsh", 0),
                (10_002, "tmux", 0),
                (too_big, "node", 0),
                (7_777, "?", 0),
                (6_666, "node", 0),
                (5_555, "node", 0),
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
    }

    #[test]
    fn kill_path_allows_other_user_only_with_flag() {
        let _lock = hook_test_lock();
        let _clear = ClearHooks;
        set_kill_hook(Some(Box::new(|pid, name, _| {
            assert_eq!((pid, name), (6_666, "node"));
            Ok(KillOutcome::Terminated)
        })));
        let results =
            kill_pids_batch_with_guard(&[(6_666, "node", 0)], false, &fixed_guard(true)).unwrap();
        assert_eq!(results, vec![(6_666, KillOutcome::Terminated)]);
    }

    #[test]
    fn kill_pid_reports_pid_zero_without_calling_hook() {
        let _lock = hook_test_lock();
        let _clear = ClearHooks;
        set_kill_hook(Some(Box::new(|_, _, _| {
            panic!("pid 0 must not reach the hook");
        })));
        let outcome = kill_pid(0, "node", 0, opts(false)).unwrap();
        assert_eq!(outcome, KillOutcome::SkippedProtected(SkipReason::PidZero));
        assert_eq!(outcome.to_string(), "SkippedProtected (pid 0)");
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
        let _clear = ClearHooks;
        set_kill_hook(Some(Box::new(|_, _, _| {
            panic!("protected name must not be signaled")
        })));
        let outcome = kill_pid(42_100, name, 0, opts(false)).unwrap();
        assert_eq!(
            outcome,
            KillOutcome::SkippedProtected(SkipReason::ProtectedName)
        );
    }

    #[test]
    fn kill_hook_skips_when_start_time_changes() {
        let _lock = hook_test_lock();
        let _clear = ClearHooks;
        let signaled = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&signaled);
        set_process_identity_hook(Some(Box::new(|_| node_at(2_000))));
        set_kill_hook(Some(Box::new(move |_, _, _| {
            flag.store(true, Ordering::SeqCst);
            Ok(KillOutcome::Terminated)
        })));

        let outcome = kill_pid(42_501, "node", 1_000, opts(true)).unwrap();
        assert_eq!(outcome, KillOutcome::AlreadyGone);
        assert_eq!(outcome.to_string(), "AlreadyGone");
        assert!(
            !signaled.load(Ordering::SeqCst),
            "a reused pid must not be signaled"
        );
    }

    #[test]
    fn kill_hook_skips_sigkill_when_start_time_changes() {
        let _lock = hook_test_lock();
        let _clear = ClearHooks;
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_hook = Arc::clone(&calls);
        let lookups = Arc::new(AtomicUsize::new(0));
        let lookups_hook = Arc::clone(&lookups);
        set_process_identity_hook(Some(Box::new(move |_| {
            let n = lookups_hook.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                node_at(1_000)
            } else {
                node_at(9_999)
            }
        })));
        set_kill_hook(Some(Box::new(move |pid, name, force| {
            calls_hook.fetch_add(1, Ordering::SeqCst);
            assert_eq!((pid, name, force), (42_502, "node", true));
            Ok(KillOutcome::Terminated)
        })));

        let results = kill_pids_batch(&[(42_502, "node", 1_000)], opts(true)).unwrap();
        assert_eq!(results, vec![(42_502, KillOutcome::AlreadyGone)]);
        assert_eq!(calls.load(Ordering::SeqCst), 1, "SIGTERM only");
        assert_eq!(
            lookups.load(Ordering::SeqCst),
            2,
            "identity is checked before SIGTERM and again before SIGKILL"
        );
    }

    #[test]
    fn kill_hook_skips_when_name_changes() {
        let _lock = hook_test_lock();
        let _clear = ClearHooks;
        let signaled = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&signaled);
        set_process_identity_hook(Some(Box::new(|_| {
            Some(ProcessIdentity {
                name: "nginx".into(),
                start_time: 1_000,
            })
        })));
        set_kill_hook(Some(Box::new(move |_, _, _| {
            flag.store(true, Ordering::SeqCst);
            Ok(KillOutcome::Terminated)
        })));

        let outcome = kill_pid(42_503, "node", 1_000, opts(false)).unwrap();
        assert_eq!(outcome, KillOutcome::AlreadyGone);
        assert!(!signaled.load(Ordering::SeqCst));
    }

    #[test]
    fn kill_hook_skips_when_process_is_already_gone() {
        let _lock = hook_test_lock();
        let _clear = ClearHooks;
        let signaled = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&signaled);
        set_process_identity_hook(Some(Box::new(|_| None)));
        set_kill_hook(Some(Box::new(move |_, _, _| {
            flag.store(true, Ordering::SeqCst);
            Ok(KillOutcome::Terminated)
        })));

        let outcome = kill_pid(42_504, "node", 1_000, opts(false)).unwrap();
        assert_eq!(outcome, KillOutcome::AlreadyGone);
        assert!(!signaled.load(Ordering::SeqCst));
    }

    #[test]
    fn kill_hook_signals_when_identity_still_matches() {
        let _lock = hook_test_lock();
        let _clear = ClearHooks;
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_hook = Arc::clone(&calls);
        set_process_identity_hook(Some(Box::new(|_| node_at(1_000))));
        set_kill_hook(Some(Box::new(move |_, _, _| {
            calls_hook.fetch_add(1, Ordering::SeqCst);
            Ok(KillOutcome::Terminated)
        })));

        let term = kill_pid(42_505, "node", 1_000, opts(false)).unwrap();
        assert_eq!(term, KillOutcome::StillAlive);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        calls.store(0, Ordering::SeqCst);
        let forced = kill_pid(42_505, "node", 1_000, opts(true)).unwrap();
        assert_eq!(forced, KillOutcome::StillAlive);
        assert_eq!(calls.load(Ordering::SeqCst), 2, "SIGTERM then SIGKILL");
    }
}
