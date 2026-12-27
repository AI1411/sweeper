//! Single kill guard shared by every signal path and by dry-run planning.
//!
//! Name checks alone miss PID 0 (the caller's process group), PID 1, this
//! process, its ancestors, snapshot misses named `"?"`, and other users' processes.

use std::collections::{HashMap, HashSet};
use std::fmt;

use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

use super::protect::is_protected;

/// Why a target was not signaled. Shown with [`crate::process::kill::KillOutcome::SkippedProtected`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    PidZero,
    PidOne,
    CurrentProcess,
    Ancestor,
    InvalidPid,
    UnknownName,
    OtherUser,
    ProtectedName,
}

impl SkipReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PidZero => "pid 0",
            Self::PidOne => "pid 1",
            Self::CurrentProcess => "current process",
            Self::Ancestor => "ancestor",
            Self::InvalidPid => "invalid pid",
            Self::UnknownName => "unknown name",
            Self::OtherUser => "another user",
            Self::ProtectedName => "protected name",
        }
    }
}

impl fmt::Display for SkipReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Identity of the sweeper process plus the owners it is allowed to signal.
#[derive(Debug, Clone)]
pub struct KillGuard {
    pub current_pid: u32,
    pub ancestors: HashSet<u32>,
    pub current_uid: u32,
    pub allow_other_users: bool,
    /// Real uid of processes visible at guard-construction time.
    pub owners: HashMap<u32, u32>,
}

impl KillGuard {
    pub fn new(
        current_pid: u32,
        ancestors: HashSet<u32>,
        current_uid: u32,
        allow_other_users: bool,
        owners: HashMap<u32, u32>,
    ) -> Self {
        Self {
            current_pid,
            ancestors,
            current_uid,
            allow_other_users,
            owners,
        }
    }

    /// Snapshot parents and owners once, then walk this process's ancestors.
    pub fn live(allow_other_users: bool) -> Self {
        let (parents, owners) = process_index();
        let current_pid = std::process::id();
        let ancestors = ancestors_from(current_pid, |pid| parents.get(&pid).copied());
        Self {
            current_pid,
            ancestors,
            current_uid: current_euid(),
            allow_other_users,
            owners,
        }
    }

    pub fn owner(&self, pid: u32) -> Option<u32> {
        self.owners.get(&pid).copied()
    }
}

/// `None` means the target may be signaled.
///
/// PIDs are converted with [`i32::try_from`] and rejected when that fails or the
/// value is not positive. `Pid::from_raw` takes an `i32`; a truncating cast of a
/// value above [`i32::MAX`] becomes a negative process-group id, and PID 0 signals
/// the caller's whole process group.
pub fn guard_kill(
    pid: u32,
    name: &str,
    owner: Option<u32>,
    guard: &KillGuard,
) -> Option<SkipReason> {
    let raw = match i32::try_from(pid) {
        Ok(raw) => raw,
        Err(_) => return Some(SkipReason::InvalidPid),
    };
    if raw <= 0 {
        return Some(SkipReason::PidZero);
    }
    if pid == 1 {
        return Some(SkipReason::PidOne);
    }
    if pid == guard.current_pid {
        return Some(SkipReason::CurrentProcess);
    }
    if guard.ancestors.contains(&pid) {
        return Some(SkipReason::Ancestor);
    }
    if name == "?" {
        return Some(SkipReason::UnknownName);
    }
    if is_protected(name) {
        return Some(SkipReason::ProtectedName);
    }
    if let Some(owner) = owner {
        if owner != guard.current_uid && !guard.allow_other_users {
            return Some(SkipReason::OtherUser);
        }
    }
    None
}

/// Walk parents of `start`, not including `start`. Stops at 0, a cycle, or a missing parent.
pub fn ancestors_from(start: u32, parent_of: impl Fn(u32) -> Option<u32>) -> HashSet<u32> {
    let mut ancestors = HashSet::new();
    let mut current = parent_of(start);
    for _ in 0..64 {
        let Some(ppid) = current else {
            break;
        };
        if ppid == 0 || !ancestors.insert(ppid) {
            break;
        }
        current = parent_of(ppid);
    }
    ancestors
}

pub(crate) fn process_index() -> (HashMap<u32, u32>, HashMap<u32, u32>) {
    let mut system = System::new().expect("sysinfo failed to initialize");
    system.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing().with_user(UpdateKind::Always),
    );
    let mut parents = HashMap::new();
    let mut owners = HashMap::new();
    for (pid, proc_) in system.processes() {
        let pid = pid.as_u32();
        if let Some(ppid) = proc_.parent() {
            parents.insert(pid, ppid.as_u32());
        }
        if let Some(uid) = proc_.user_id() {
            owners.insert(pid, numeric_uid(uid));
        }
    }
    (parents, owners)
}

fn numeric_uid(uid: &sysinfo::Uid) -> u32 {
    // `Uid` derefs to the platform uid (`u32` on Linux and macOS).
    **uid
}

fn current_euid() -> u32 {
    nix::unistd::geteuid().as_raw()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn guard() -> KillGuard {
        KillGuard::new(
            42_424,
            HashSet::from([10_001, 10_002]),
            1_000,
            false,
            HashMap::new(),
        )
    }

    #[test]
    fn rejects_pid_zero() {
        assert_eq!(
            guard_kill(0, "node", None, &guard()),
            Some(SkipReason::PidZero)
        );
    }

    #[test]
    fn rejects_non_positive_pid() {
        // Successful `i32` conversion of a `u32` is non-positive only for 0.
        assert_eq!(
            guard_kill(0, "node", Some(1_000), &guard()),
            Some(SkipReason::PidZero)
        );
    }

    #[test]
    fn rejects_pid_one() {
        assert_eq!(
            guard_kill(1, "node", None, &guard()),
            Some(SkipReason::PidOne)
        );
    }

    #[test]
    fn rejects_current_process() {
        assert_eq!(
            guard_kill(42_424, "sw", Some(1_000), &guard()),
            Some(SkipReason::CurrentProcess)
        );
    }

    #[test]
    fn rejects_every_ancestor() {
        let guard = guard();
        assert_eq!(
            guard_kill(10_001, "zsh", Some(1_000), &guard),
            Some(SkipReason::Ancestor)
        );
        assert_eq!(
            guard_kill(10_002, "tmux", Some(1_000), &guard),
            Some(SkipReason::Ancestor)
        );
    }

    #[test]
    fn rejects_pid_that_does_not_fit_in_i32() {
        let too_big = u32::try_from(i32::MAX).unwrap().saturating_add(1);
        assert_eq!(
            guard_kill(too_big, "node", Some(1_000), &guard()),
            Some(SkipReason::InvalidPid)
        );
        assert_eq!(
            guard_kill(u32::MAX, "node", None, &guard()),
            Some(SkipReason::InvalidPid)
        );
    }

    #[test]
    fn rejects_unknown_name() {
        assert_eq!(
            guard_kill(5_000, "?", Some(1_000), &guard()),
            Some(SkipReason::UnknownName)
        );
    }

    #[test]
    fn rejects_other_user_without_flag() {
        assert_eq!(
            guard_kill(5_000, "node", Some(0), &guard()),
            Some(SkipReason::OtherUser)
        );
    }

    #[test]
    fn allows_other_user_with_explicit_flag() {
        let mut guard = guard();
        guard.allow_other_users = true;
        assert_eq!(guard_kill(5_000, "node", Some(0), &guard), None);
    }

    #[test]
    fn allows_same_user_without_flag() {
        assert_eq!(guard_kill(5_000, "node", Some(1_000), &guard()), None);
    }

    #[test]
    fn unknown_owner_is_not_an_other_user_skip() {
        assert_eq!(guard_kill(5_000, "node", None, &guard()), None);
    }

    #[test]
    fn flag_does_not_override_pid_or_name_guards() {
        let mut guard = guard();
        guard.allow_other_users = true;
        assert_eq!(
            guard_kill(0, "node", Some(0), &guard),
            Some(SkipReason::PidZero)
        );
        assert_eq!(
            guard_kill(1, "node", Some(0), &guard),
            Some(SkipReason::PidOne)
        );
        assert_eq!(
            guard_kill(5_000, "?", Some(0), &guard),
            Some(SkipReason::UnknownName)
        );
    }

    #[test]
    fn rejects_protected_name() {
        #[cfg(target_os = "linux")]
        let name = "sshd";
        #[cfg(target_os = "macos")]
        let name = "launchd";
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let name = "systemd";

        assert_eq!(
            guard_kill(5_000, name, Some(1_000), &guard()),
            Some(SkipReason::ProtectedName)
        );
    }

    #[test]
    fn ancestor_walk_includes_the_chain_and_stops_at_zero() {
        let parents = HashMap::from([(200, 100), (100, 50), (50, 1), (1, 0)]);
        let ancestors = ancestors_from(200, |pid| parents.get(&pid).copied());
        assert_eq!(ancestors, HashSet::from([100, 50, 1]));
        assert!(!ancestors.contains(&200));
        assert!(!ancestors.contains(&0));
    }

    #[test]
    fn ancestor_walk_stops_on_a_cycle() {
        let parents = HashMap::from([(2, 1), (1, 2)]);
        let ancestors = ancestors_from(2, |pid| parents.get(&pid).copied());
        assert_eq!(ancestors, HashSet::from([1, 2]));
    }

    #[test]
    fn live_guard_sees_parent_and_own_uid() {
        let guard = KillGuard::live(false);
        assert_eq!(guard.current_pid, std::process::id());
        assert_eq!(guard.current_uid, current_euid());

        let ppid = nix::unistd::getppid().as_raw();
        let ppid = u32::try_from(ppid).unwrap_or(0);
        if ppid > 0 {
            assert!(
                guard.ancestors.contains(&ppid),
                "parent {ppid} missing from {:?}",
                guard.ancestors
            );
        }
        assert_eq!(guard.owner(guard.current_pid), Some(guard.current_uid));
        assert!(!guard.ancestors.contains(&guard.current_pid));
    }
}
