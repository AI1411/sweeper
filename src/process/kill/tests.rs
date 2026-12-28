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
        set_term_wait_hook(None);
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
fn kill_hook_waits_once_per_batch_not_once_per_process() {
    let _lock = hook_test_lock();
    let _clear = ClearHooks;
    let waits = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&waits);
    set_kill_hook(Some(Box::new(|_, _, _| Ok(KillOutcome::Terminated))));
    set_term_wait_hook(Some(Box::new(move |count| {
        seen.lock()
            .unwrap_or_else(|err| err.into_inner())
            .push(count);
    })));

    let batch = [
        (42_010, "a", 0),
        (42_020, "b", 0),
        (42_030, "c", 0),
        (42_040, "d", 0),
    ];
    kill_pids_batch(&batch, opts(false)).unwrap();
    assert_eq!(
        waits
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .as_slice(),
        &[4]
    );

    waits.lock().unwrap_or_else(|err| err.into_inner()).clear();
    kill_pid(42_010, "a", 0, opts(false)).unwrap();
    kill_pid(42_020, "b", 0, opts(false)).unwrap();
    assert_eq!(
        waits
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .as_slice(),
        &[1, 1],
        "each kill_pid is its own batch"
    );
}

#[test]
fn signals_every_target_before_the_single_wait() {
    let _lock = hook_test_lock();
    let _clear = ClearHooks;
    let signals = Arc::new(Mutex::new(Vec::new()));
    let signals_hook = Arc::clone(&signals);
    let waits = Arc::new(AtomicUsize::new(0));
    let waits_hook = Arc::clone(&waits);
    set_process_identity_hook(Some(Box::new(|_| node_at(1_000))));
    set_signal_hook(Some(Box::new(move |pid, signal| {
        signals_hook
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .push((pid, signal));
        Ok(())
    })));
    set_term_wait_hook(Some(Box::new(move |count| {
        let signaled = signals.lock().unwrap_or_else(|err| err.into_inner());
        assert_eq!(
            signaled.len(),
            count,
            "the wait starts only after every SIGTERM"
        );
        assert!(
            signaled
                .iter()
                .all(|(_, signal)| *signal == Signal::SIGTERM),
            "SIGKILL must not run before the single wait: {signaled:?}"
        );
        waits_hook.fetch_add(1, Ordering::SeqCst);
    })));

    let results = kill_pids_batch(
        &[
            (42_011, "node", 1_000),
            (42_012, "node", 1_000),
            (42_013, "node", 1_000),
        ],
        opts(false),
    )
    .unwrap();
    assert_eq!(waits.load(Ordering::SeqCst), 1);
    assert_eq!(
        results,
        vec![
            (42_011, KillOutcome::StillAlive),
            (42_012, KillOutcome::StillAlive),
            (42_013, KillOutcome::StillAlive),
        ]
    );
}

#[test]
fn term_wait_polls_every_50ms_and_stops_at_two_seconds() {
    assert_eq!(TERM_POLL_INTERVAL, Duration::from_millis(50));
    assert_eq!(BATCH_TERM_WAIT, Duration::from_secs(2));

    let mut sleeps = Vec::new();
    drive_term_wait(
        BATCH_TERM_WAIT,
        TERM_POLL_INTERVAL,
        || 3,
        |_, _| {},
        |slice| sleeps.push(slice),
    );
    assert!(
        sleeps
            .iter()
            .all(|slice| *slice == Duration::from_millis(50)),
        "poll interval drifted: {sleeps:?}"
    );
    assert_eq!(
        sleeps.iter().copied().sum::<Duration>(),
        Duration::from_secs(2)
    );

    let mut partial = Vec::new();
    drive_term_wait(
        Duration::from_millis(120),
        TERM_POLL_INTERVAL,
        || 1,
        |_, _| {},
        |slice| partial.push(slice),
    );
    assert_eq!(
        partial,
        vec![
            Duration::from_millis(50),
            Duration::from_millis(50),
            Duration::from_millis(20),
        ]
    );
}

#[test]
fn term_wait_returns_as_soon_as_every_target_has_exited() {
    let mut slept = false;
    drive_term_wait(
        BATCH_TERM_WAIT,
        TERM_POLL_INTERVAL,
        || 0,
        |_, _| {},
        |_| slept = true,
    );
    assert!(!slept, "a batch that is already gone must not sleep");

    let mut checks = 0;
    let mut sleeps = Vec::new();
    drive_term_wait(
        BATCH_TERM_WAIT,
        TERM_POLL_INTERVAL,
        || {
            checks += 1;
            usize::from(checks < 3)
        },
        |_, _| {},
        |slice| sleeps.push(slice),
    );
    assert_eq!(
        sleeps,
        vec![Duration::from_millis(50), Duration::from_millis(50)]
    );
    assert!(
        sleeps.iter().copied().sum::<Duration>() < BATCH_TERM_WAIT,
        "the wait must return before the 2 second cap"
    );
}

#[test]
fn batch_returns_before_the_fixed_wait_when_targets_exit() {
    let _lock = hook_test_lock();
    let _clear = ClearHooks;
    set_kill_hook(None);
    set_process_identity_hook(None);
    set_signal_hook(None);
    set_term_wait_hook(None);

    let mut children = Vec::new();
    for _ in 0..4 {
        children.push(
            std::process::Command::new("sleep")
                .arg("60")
                .spawn()
                .expect("spawn sleep"),
        );
    }
    struct Reap(Vec<std::process::Child>);
    impl Drop for Reap {
        fn drop(&mut self) {
            for child in &mut self.0 {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
    let mut reap = Reap(children);

    let mut targets: Vec<(u32, String, u64)> = Vec::new();
    for child in &reap.0 {
        let pid = child.id();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let identity = loop {
            if let Some(identity) = read_live_process(pid) {
                break identity;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "sleep pid {pid} never became visible"
            );
            thread::sleep(Duration::from_millis(10));
        };
        targets.push((pid, identity.name, identity.start_time));
    }
    let refs: Vec<(u32, &str, u64)> = targets
        .iter()
        .map(|(pid, name, start)| (*pid, name.as_str(), *start))
        .collect();

    let started = std::time::Instant::now();
    let results = kill_pids_batch(&refs, opts(false)).expect("batch kill");
    let elapsed = started.elapsed();
    for child in &mut reap.0 {
        let _ = child.wait();
    }

    assert!(
        elapsed < Duration::from_millis(1500),
        "4 processes that exit immediately took {elapsed:?}; a fixed 2s wait would be slower"
    );
    assert!(
        results.iter().all(|(_, outcome)| {
            matches!(
                outcome,
                KillOutcome::Terminated | KillOutcome::AlreadyExited
            )
        }),
        "expected every sleep to exit, got {results:?}"
    );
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
        let pid_arg = pid.to_string();
        let Ok(output) = crate::external::output(
            crate::external::Tool::Ps,
            &["-o", "stat=", "-p", &pid_arg],
        ) else {
            return false;
        };
        String::from_utf8_lossy(&output.stdout)
            .trim()
            .starts_with('Z')
    }
}
