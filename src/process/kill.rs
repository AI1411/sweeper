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
type TermWaitHook = Box<dyn Fn(usize) + Send + Sync>;

static KILL_HOOK: OnceLock<Mutex<Option<KillHook>>> = OnceLock::new();
static IDENTITY_HOOK: OnceLock<Mutex<Option<IdentityHook>>> = OnceLock::new();
static SIGNAL_HOOK: OnceLock<Mutex<Option<SignalHook>>> = OnceLock::new();
static TERM_WAIT_HOOK: OnceLock<Mutex<Option<TermWaitHook>>> = OnceLock::new();

const BATCH_TERM_WAIT: Duration = Duration::from_secs(2);
const TERM_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// How many batch targets are still alive during the SIGTERM wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TermWaitProgress {
    pub alive: usize,
    pub total: usize,
    pub elapsed: Duration,
}

fn hook_slot() -> &'static Mutex<Option<KillHook>> {
    KILL_HOOK.get_or_init(|| Mutex::new(None))
}

fn identity_slot() -> &'static Mutex<Option<IdentityHook>> {
    IDENTITY_HOOK.get_or_init(|| Mutex::new(None))
}

fn signal_slot() -> &'static Mutex<Option<SignalHook>> {
    SIGNAL_HOOK.get_or_init(|| Mutex::new(None))
}

fn term_wait_slot() -> &'static Mutex<Option<TermWaitHook>> {
    TERM_WAIT_HOOK.get_or_init(|| Mutex::new(None))
}

#[cfg(test)]
fn set_signal_hook(hook: Option<SignalHook>) {
    *signal_slot().lock().unwrap_or_else(|err| err.into_inner()) = hook;
}

/// Test-only hook for integration tests. Clears when `None`.
pub fn set_kill_hook(hook: Option<KillHook>) {
    *hook_slot().lock().unwrap_or_else(|err| err.into_inner()) = hook;
}

/// Test-only hook invoked once per batch wait, with the number of processes
/// in that wait. When set, it replaces the real 50 ms poll. Clears when `None`.
pub fn set_term_wait_hook(hook: Option<TermWaitHook>) {
    *term_wait_slot()
        .lock()
        .unwrap_or_else(|err| err.into_inner()) = hook;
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
    let pid_arg = pid.to_string();
    let Ok(output) =
        crate::external::output(crate::external::Tool::Ps, &["-o", "stat=", "-p", &pid_arg])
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
/// The SIGTERM wait polls every 50 ms and returns as soon as every signaled
/// target has exited. Two seconds is the upper bound, not a fixed sleep.
///
/// `ESRCH` is [`KillOutcome::AlreadyExited`] and `EPERM` is
/// [`KillOutcome::PermissionDenied`]. Both stay in the returned list, and the
/// remaining targets are still signaled.
pub fn kill_pids_batch(
    targets: &[(u32, &str, u64)],
    opts: KillOptions,
) -> Result<Vec<(u32, KillOutcome)>> {
    kill_pids_batch_reporting(targets, opts, |_| {})
}

/// Same as [`kill_pids_batch`], and reports each SIGTERM poll so a UI can show
/// progress without blocking on the wait.
pub fn kill_pids_batch_reporting<F>(
    targets: &[(u32, &str, u64)],
    opts: KillOptions,
    mut report: F,
) -> Result<Vec<(u32, KillOutcome)>>
where
    F: FnMut(TermWaitProgress),
{
    let guard = KillGuard::live(opts.allow_other_users);
    kill_pids_batch_with_guard_reporting(targets, opts.force, &guard, &mut report)
}

#[cfg(test)]
fn kill_pids_batch_with_guard(
    targets: &[(u32, &str, u64)],
    force: bool,
    guard: &KillGuard,
) -> Result<Vec<(u32, KillOutcome)>> {
    kill_pids_batch_with_guard_reporting(targets, force, guard, &mut |_| {})
}

fn kill_pids_batch_with_guard_reporting<F>(
    targets: &[(u32, &str, u64)],
    force: bool,
    guard: &KillGuard,
    report: &mut F,
) -> Result<Vec<(u32, KillOutcome)>>
where
    F: FnMut(TermWaitProgress),
{
    let verify = identity_hook_installed();
    let mut outcomes: Vec<(u32, Option<KillOutcome>)> = Vec::with_capacity(targets.len());
    let mut pending: Vec<(usize, Pid, &str, u64)> = Vec::new();
    let mut hooked: Vec<u32> = Vec::new();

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
                hooked.push(pid);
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

    let pending_pids: Vec<u32> = pending
        .iter()
        .map(|(idx, _, _, _)| outcomes[*idx].0)
        .collect();
    if !pending_pids.is_empty() {
        // Real signals: poll until they exit. A wait hook replaces that poll.
        wait_for_term_exit(&pending_pids, verify, true, report);
    } else if !hooked.is_empty() {
        // The kill hook already chose each outcome. Still record one wait for
        // the whole batch so tests can tell a batch from a per-process loop.
        wait_for_term_exit(&hooked, verify, false, report);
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

/// `poll` is false when a kill hook already resolved the batch. The wait hook
/// still runs once; the real 50 ms poll does not.
fn wait_for_term_exit<F>(pids: &[u32], verify: bool, poll: bool, report: &mut F)
where
    F: FnMut(TermWaitProgress),
{
    if pids.is_empty() {
        return;
    }
    if invoke_term_wait_hook(pids.len(), report) {
        return;
    }
    if !poll || verify {
        return;
    }
    poll_term_wait(pids, report);
}

/// Returns true when a test hook handled the wait.
fn invoke_term_wait_hook<F>(pending: usize, report: &mut F) -> bool
where
    F: FnMut(TermWaitProgress),
{
    let hook = {
        let mut slot = term_wait_slot()
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        slot.take()
    };
    let Some(hook) = hook else {
        return false;
    };
    report(TermWaitProgress {
        alive: pending,
        total: pending,
        elapsed: Duration::ZERO,
    });
    hook(pending);
    *term_wait_slot()
        .lock()
        .unwrap_or_else(|err| err.into_inner()) = Some(hook);
    true
}

fn poll_term_wait<F>(pids: &[u32], report: &mut F)
where
    F: FnMut(TermWaitProgress),
{
    let total = pids.len();
    drive_term_wait(
        BATCH_TERM_WAIT,
        TERM_POLL_INTERVAL,
        || pids.iter().filter(|pid| pid_alive(**pid)).count(),
        |alive, elapsed| {
            report(TermWaitProgress {
                alive,
                total,
                elapsed,
            });
        },
        thread::sleep,
    );
}

/// Poll `alive_count` immediately and then every `interval` until it returns 0
/// or `max_wait` elapses. `sleep` is advanced by the caller so tests can fake time.
fn drive_term_wait(
    max_wait: Duration,
    interval: Duration,
    mut alive_count: impl FnMut() -> usize,
    mut report: impl FnMut(usize, Duration),
    mut sleep: impl FnMut(Duration),
) {
    let mut elapsed = Duration::ZERO;
    loop {
        let alive = alive_count();
        report(alive, elapsed);
        if alive == 0 || elapsed >= max_wait {
            return;
        }
        let slice = interval.min(max_wait.saturating_sub(elapsed));
        sleep(slice);
        elapsed = elapsed.saturating_add(slice);
    }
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
    let mut system = System::new().ok()?;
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
mod tests;
