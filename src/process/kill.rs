use std::fmt;
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use nix::errno::Errno;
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
    /// `kill(2)` returned `ESRCH`. The process had already exited.
    AlreadyExited,
    /// `kill(2)` returned `EPERM`. Later targets are still signaled.
    PermissionDenied,
}

impl fmt::Display for KillOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Terminated => write!(f, "Terminated"),
            Self::ForceKilled => write!(f, "ForceKilled"),
            Self::StillAlive => write!(f, "StillAlive"),
            Self::SkippedProtected(reason) => write!(f, "SkippedProtected ({reason})"),
            Self::AlreadyGone => write!(f, "AlreadyGone"),
            Self::AlreadyExited => write!(f, "AlreadyExited"),
            Self::PermissionDenied => write!(f, "PermissionDenied"),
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
type SignalHook = Box<dyn Fn(u32, Signal) -> std::result::Result<(), Errno> + Send + Sync>;

static KILL_HOOK: OnceLock<Mutex<Option<KillHook>>> = OnceLock::new();
static IDENTITY_HOOK: OnceLock<Mutex<Option<IdentityHook>>> = OnceLock::new();
static SIGNAL_HOOK: OnceLock<Mutex<Option<SignalHook>>> = OnceLock::new();

const BATCH_TERM_WAIT: Duration = Duration::from_secs(2);

fn hook_slot() -> &'static Mutex<Option<KillHook>> {
    KILL_HOOK.get_or_init(|| Mutex::new(None))
}

fn identity_slot() -> &'static Mutex<Option<IdentityHook>> {
    IDENTITY_HOOK.get_or_init(|| Mutex::new(None))
}

fn signal_slot() -> &'static Mutex<Option<SignalHook>> {
    SIGNAL_HOOK.get_or_init(|| Mutex::new(None))
}

#[cfg(test)]
fn set_signal_hook(hook: Option<SignalHook>) {
    *signal_slot().lock().unwrap_or_else(|err| err.into_inner()) = hook;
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
    if kill(Pid::from_raw(raw), None).is_err() {
        return false;
    }
    // A zombie has already exited. `kill(pid, 0)` still succeeds and later
    // signals are ignored, so the check after a signal treats it as terminated.
    !process_is_zombie(pid)
}

fn process_is_zombie(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        linux_proc_is_zombie(pid)
    }
    #[cfg(not(target_os = "linux"))]
    {
        ps_stat_is_zombie(pid)
    }
}

#[cfg(target_os = "linux")]
fn linux_proc_is_zombie(pid: u32) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    // `comm` is wrapped in parentheses and may itself contain ')'.
    stat.rfind(')')
        .is_some_and(|end| stat[end + 1..].trim_start().starts_with('Z'))
}

/// `proc_pidinfo` (what sysinfo uses) often fails for a zombie on macOS, so the
/// process is missing from the snapshot. `ps` still prints `Z` for it.
#[cfg(not(target_os = "linux"))]
fn ps_stat_is_zombie(pid: u32) -> bool {
    let Ok(output) = std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
    else {
        return false;
    };
    // The first character is the state. Later characters are flags (`Z`, `Zs`, `ZE`).
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .starts_with('Z')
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
///
/// `ESRCH` is [`KillOutcome::AlreadyExited`] and `EPERM` is
/// [`KillOutcome::PermissionDenied`]. Both stay in the returned list, and the
/// remaining targets are still signaled.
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
        match emit_signal(pid, raw, Signal::SIGTERM, name, force, verify)? {
            SignalEffect::Delivered => {
                let idx = outcomes.len();
                outcomes.push((pid, None));
                pending.push((idx, raw, name, start_time));
            }
            SignalEffect::AlreadyExited => {
                outcomes.push((pid, Some(KillOutcome::AlreadyExited)));
            }
            SignalEffect::PermissionDenied => {
                outcomes.push((pid, Some(KillOutcome::PermissionDenied)));
            }
        }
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
                    match emit_signal(pid, raw, Signal::SIGKILL, name, force, verify)? {
                        SignalEffect::AlreadyExited => KillOutcome::AlreadyExited,
                        SignalEffect::PermissionDenied => KillOutcome::PermissionDenied,
                        SignalEffect::Delivered => {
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

enum SignalEffect {
    Delivered,
    AlreadyExited,
    PermissionDenied,
}

#[cfg(test)]
pub(crate) fn lock_kill_hooks_for_test() -> std::sync::MutexGuard<'static, ()> {
    tests::hook_test_lock()
}

fn classify_signal(pid: u32, result: std::result::Result<(), Errno>) -> Result<SignalEffect> {
    match result {
        Ok(()) => Ok(SignalEffect::Delivered),
        Err(Errno::ESRCH) => Ok(SignalEffect::AlreadyExited),
        Err(Errno::EPERM) => Ok(SignalEffect::PermissionDenied),
        Err(err) => Err(SweeperError::Kill(pid, err.to_string())),
    }
}

/// `Some` when a test installed a stand-in for `kill(2)`.
fn signal_hook_effect(pid: u32, signal: Signal) -> Option<Result<SignalEffect>> {
    let hook = {
        let mut slot = signal_slot().lock().unwrap_or_else(|err| err.into_inner());
        slot.take()
    };
    let hook = hook?;
    let result = hook(pid, signal);
    *signal_slot().lock().unwrap_or_else(|err| err.into_inner()) = Some(hook);
    Some(classify_signal(pid, result))
}

fn emit_signal(
    pid: u32,
    raw: Pid,
    signal: Signal,
    name: &str,
    force: bool,
    verify: bool,
) -> Result<SignalEffect> {
    if let Some(effect) = signal_hook_effect(pid, signal) {
        return effect;
    }
    if verify {
        return match hook_outcome(pid, name, force)? {
            Some(_) => Ok(SignalEffect::Delivered),
            None => Err(SweeperError::Kill(
                pid,
                "process identity hook set without a kill hook".into(),
            )),
        };
    }
    classify_signal(pid, kill(raw, signal))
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
    use crate::history::{append_entry_at, load_entries_at, HistoryEntry, KillSignal};
    use crate::report::{format_kill_summary, KillResult};
    use std::collections::{HashMap, HashSet};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, MutexGuard};

    /// Hook tests share one global slot. Hold this for the whole test.
    pub(super) fn hook_test_lock() -> MutexGuard<'static, ()> {
        static LOCK: Mutex<()> = Mutex::new(());
        LOCK.lock().unwrap_or_else(|err| err.into_inner())
    }

    struct ClearHooks;

    impl Drop for ClearHooks {
        fn drop(&mut self) {
            set_kill_hook(None);
            set_process_identity_hook(None);
            set_signal_hook(None);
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

    #[test]
    fn esrch_and_eperm_do_not_abort_the_batch() {
        let _lock = hook_test_lock();
        let _clear = ClearHooks;
        let calls = Arc::new(Mutex::new(Vec::new()));
        let calls_hook = Arc::clone(&calls);
        let lookups = Arc::new(Mutex::new(HashMap::<u32, usize>::new()));
        let lookups_hook = Arc::clone(&lookups);
        set_process_identity_hook(Some(Box::new(move |pid| {
            let mut seen = lookups_hook.lock().unwrap_or_else(|err| err.into_inner());
            let n = seen.entry(pid).or_insert(0);
            *n += 1;
            let n = *n;
            drop(seen);
            // The signaled process is gone on the re-check, which is Terminated.
            if pid == 42_701 && n > 1 {
                None
            } else {
                node_at(1_000)
            }
        })));
        set_signal_hook(Some(Box::new(move |pid, signal| {
            calls_hook
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .push((pid, signal));
            match pid {
                42_701 => Ok(()),
                42_702 => Err(Errno::ESRCH),
                42_703 => Err(Errno::EPERM),
                other => panic!("unexpected pid {other}"),
            }
        })));

        let results = kill_pids_batch_with_guard(
            &[
                (42_701, "node", 1_000),
                (42_702, "node", 1_000),
                (42_703, "node", 1_000),
            ],
            false,
            &fixed_guard(false),
        )
        .expect("ESRCH and EPERM stay in the batch result");

        assert_eq!(
            results,
            vec![
                (42_701, KillOutcome::Terminated),
                (42_702, KillOutcome::AlreadyExited),
                (42_703, KillOutcome::PermissionDenied),
            ]
        );
        assert_eq!(
            *calls.lock().unwrap_or_else(|err| err.into_inner()),
            vec![
                (42_701, Signal::SIGTERM),
                (42_702, Signal::SIGTERM),
                (42_703, Signal::SIGTERM),
            ]
        );
        assert_eq!(results[1].1.to_string(), "AlreadyExited");
        assert_eq!(results[2].1.to_string(), "PermissionDenied");

        let dir = tempfile::tempdir().expect("tempdir");
        let history_path = dir.path().join("history.json");
        let summary_rows: Vec<KillResult> = results
            .iter()
            .map(|(pid, outcome)| {
                let ports = if *outcome == KillOutcome::PermissionDenied {
                    vec![8080]
                } else {
                    vec![3000]
                };
                append_entry_at(
                    &history_path,
                    HistoryEntry::new(
                        *pid,
                        "node",
                        ports.clone(),
                        KillSignal::Term,
                        outcome.to_string(),
                    ),
                )
                .expect("history");
                KillResult::new(50 * 1024 * 1024, ports, *outcome)
            })
            .collect();
        let entries = load_entries_at(&history_path).expect("load history");
        assert_eq!(
            entries
                .iter()
                .map(|entry| (entry.pid, entry.result.as_str()))
                .collect::<Vec<_>>(),
            vec![
                (42_701, "Terminated"),
                (42_702, "AlreadyExited"),
                (42_703, "PermissionDenied"),
            ]
        );
        assert_eq!(summary_rows.len(), 3, "summary includes every target");
        assert!(
            summary_rows[1].is_success(),
            "ESRCH is a successful outcome"
        );
        assert!(!summary_rows[2].is_success());
        let summary = format_kill_summary(&summary_rows);
        assert!(summary.contains("Terminated 2 process(es)"));
        assert!(summary.contains(":3000"));
        assert!(!summary.contains(":8080"));
    }

    #[test]
    fn sigkill_esrch_and_eperm_still_signal_later_targets() {
        let _lock = hook_test_lock();
        let _clear = ClearHooks;
        let calls = Arc::new(Mutex::new(Vec::new()));
        let calls_hook = Arc::clone(&calls);
        set_process_identity_hook(Some(Box::new(|_| node_at(1_000))));
        set_signal_hook(Some(Box::new(move |pid, signal| {
            calls_hook
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .push((pid, signal));
            match (pid, signal) {
                (_, Signal::SIGTERM) => Ok(()),
                (42_801, Signal::SIGKILL) => Err(Errno::ESRCH),
                (42_802, Signal::SIGKILL) => Err(Errno::EPERM),
                (42_803, Signal::SIGKILL) => Ok(()),
                other => panic!("unexpected signal {other:?}"),
            }
        })));

        let results = kill_pids_batch_with_guard(
            &[
                (42_801, "node", 1_000),
                (42_802, "node", 1_000),
                (42_803, "node", 1_000),
            ],
            true,
            &fixed_guard(false),
        )
        .expect("SIGKILL errno does not abort the batch");

        assert_eq!(
            results,
            vec![
                (42_801, KillOutcome::AlreadyExited),
                (42_802, KillOutcome::PermissionDenied),
                (42_803, KillOutcome::StillAlive),
            ]
        );
        assert_eq!(
            *calls.lock().unwrap_or_else(|err| err.into_inner()),
            vec![
                (42_801, Signal::SIGTERM),
                (42_802, Signal::SIGTERM),
                (42_803, Signal::SIGTERM),
                (42_801, Signal::SIGKILL),
                (42_802, Signal::SIGKILL),
                (42_803, Signal::SIGKILL),
            ]
        );
    }

    #[test]
    fn other_signal_errors_still_fail_before_later_targets() {
        let _lock = hook_test_lock();
        let _clear = ClearHooks;
        let calls = Arc::new(Mutex::new(Vec::new()));
        let calls_hook = Arc::clone(&calls);
        set_process_identity_hook(Some(Box::new(|_| node_at(1_000))));
        set_signal_hook(Some(Box::new(move |pid, signal| {
            calls_hook
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .push((pid, signal));
            match pid {
                42_901 => Err(Errno::EINVAL),
                42_902 => Ok(()),
                other => panic!("unexpected pid {other}"),
            }
        })));

        let err = kill_pids_batch_with_guard(
            &[(42_901, "node", 1_000), (42_902, "node", 1_000)],
            false,
            &fixed_guard(false),
        )
        .expect_err("EINVAL is still a batch error");
        assert!(matches!(err, SweeperError::Kill(42_901, _)));
        assert_eq!(
            *calls.lock().unwrap_or_else(|err| err.into_inner()),
            vec![(42_901, Signal::SIGTERM)]
        );
    }

    /// A zombie stays visible to `kill(pid, 0)` and ignores SIGTERM. After the
    /// signal, `pid_alive` must report it as gone so the kill path does not
    /// return `StillAlive`.
    #[test]
    fn pid_alive_treats_zombie_as_terminated_after_signal() {
        use nix::sys::wait::{waitpid, WaitPidFlag, WaitStatus};
        use nix::unistd::{fork, ForkResult};
        use std::process::Command;

        unsafe extern "C" {
            fn _exit(status: i32) -> !;
        }

        struct Reap(Pid);
        impl Drop for Reap {
            fn drop(&mut self) {
                for _ in 0..50 {
                    match waitpid(self.0, Some(WaitPidFlag::WNOHANG)) {
                        Ok(WaitStatus::StillAlive) => thread::sleep(Duration::from_millis(10)),
                        _ => return,
                    }
                }
                let _ = kill(self.0, Signal::SIGKILL);
                let _ = waitpid(self.0, None);
            }
        }

        // SAFETY: the child calls `_exit` immediately and does not touch locks,
        // Rust destructors, or other threads' state. `_exit` is async-signal-safe.
        let forked = unsafe { fork() }.expect("fork");
        let ForkResult::Parent { child } = forked else {
            unsafe { _exit(0) };
        };
        let _reap = Reap(child);
        let pid = u32::try_from(child.as_raw()).expect("pid fits u32");

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < deadline && !observed_zombie(pid) {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            observed_zombie(pid),
            "exited child must be a zombie before it is reaped"
        );
        assert!(
            kill(child, None).is_ok(),
            "kill(pid, 0) succeeds for a zombie"
        );
        kill(child, Signal::SIGTERM).expect("SIGTERM is delivered and ignored");
        assert!(
            !pid_alive(pid),
            "a zombie is terminated after a signal, not StillAlive"
        );

        let mut live = Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn sleep");
        let live_pid = live.id();
        assert!(
            pid_alive(live_pid),
            "a live process stays alive to pid_alive"
        );
        let _ = live.kill();
        let _ = live.wait();
    }

    fn observed_zombie(pid: u32) -> bool {
        #[cfg(target_os = "linux")]
        {
            let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
                return false;
            };
            stat.rfind(')')
                .is_some_and(|end| stat[end + 1..].trim_start().starts_with('Z'))
        }
        #[cfg(not(target_os = "linux"))]
        {
            let Ok(output) = std::process::Command::new("ps")
                .args(["-o", "stat=", "-p", &pid.to_string()])
                .output()
            else {
                return false;
            };
            String::from_utf8_lossy(&output.stdout)
                .trim()
                .starts_with('Z')
        }
    }
}
