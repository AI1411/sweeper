use crate::process::guard::{guard_kill, KillGuard, SkipReason};
use crate::process::tree::collect_tree_pids;
use crate::process::ProcessInfo;
use crate::sanitize::sanitize_cli;
use crate::style;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedKill {
    pub pid: u32,
    pub name: String,
    pub ports: Vec<u16>,
    pub memory_bytes: u64,
    pub protected: bool,
    pub skip_reason: Option<SkipReason>,
}

pub fn plan_kills(
    procs: &[ProcessInfo],
    roots: &[u32],
    tree: bool,
    allow_other_users: bool,
) -> Vec<PlannedKill> {
    plan_kills_with_guard(procs, roots, tree, &KillGuard::live(allow_other_users))
}

fn plan_kills_with_guard(
    procs: &[ProcessInfo],
    roots: &[u32],
    tree: bool,
    guard: &KillGuard,
) -> Vec<PlannedKill> {
    let pids = if tree {
        collect_tree_pids(procs, roots)
    } else {
        roots.to_vec()
    };
    pids.into_iter()
        .map(|pid| {
            let info = procs.iter().find(|p| p.pid == pid);
            let name = info.map(|p| p.name.clone()).unwrap_or_else(|| "?".into());
            let skip_reason = guard_kill(pid, &name, guard.owner(pid), guard);
            PlannedKill {
                pid,
                name,
                ports: info.map(|p| p.ports.clone()).unwrap_or_default(),
                memory_bytes: info.map(|p| p.memory_bytes).unwrap_or(0),
                protected: skip_reason.is_some(),
                skip_reason,
            }
        })
        .collect()
}

pub fn print_dry_run(planned: &[PlannedKill], tree: bool) {
    print!("{}", format_dry_run(planned, tree));
}

fn format_dry_run(planned: &[PlannedKill], tree: bool) -> String {
    use std::fmt::Write;
    let actionable = planned.iter().filter(|p| !p.protected).count();
    let tree_hint = if tree { " (+ descendants)" } else { "" };
    let mut out = String::new();
    writeln!(
        out,
        "{} would terminate {} process(es){}",
        style::header("Dry run"),
        style::process_name(actionable),
        style::dim(tree_hint)
    )
    .unwrap();
    for p in planned {
        let name = sanitize_cli(&p.name);
        if p.protected {
            let why = p
                .skip_reason
                .map(|reason| format!(" ({reason})"))
                .unwrap_or_default();
            writeln!(
                out,
                "  {} {} {} {} {}",
                style::dim("skip"),
                style::process_name(&name),
                style::dim("pid"),
                style::pid(p.pid),
                style::dim(format!("(protected){why}"))
            )
            .unwrap();
            continue;
        }
        let ports = if p.ports.is_empty() {
            String::new()
        } else {
            let list = p
                .ports
                .iter()
                .map(|port| format!(":{port}"))
                .collect::<Vec<_>>()
                .join(",");
            format!(" ports {list}")
        };
        writeln!(
            out,
            "  {} {} {} {}",
            style::process_name(&name),
            style::dim("pid"),
            style::pid(p.pid),
            ports
        )
        .unwrap();
    }
    writeln!(out, "{}", style::dim("No signals sent.")).unwrap();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::guard::SkipReason;
    use crate::process::ProcessInfo;
    use std::collections::{HashMap, HashSet};

    fn fixed_guard(allow_other_users: bool) -> KillGuard {
        KillGuard::new(
            42_424,
            HashSet::from([10_001]),
            1_000,
            allow_other_users,
            HashMap::from([(6_666, 0), (5_555, 1_000)]),
        )
    }

    fn proc(pid: u32, name: &str) -> ProcessInfo {
        ProcessInfo {
            uid: None,
            pid,
            ppid: 1,
            name: name.into(),
            cpu: 0.0,
            memory_bytes: 100,
            ports: vec![3000],
            command: None,
            argv: Vec::new(),
            cwd: None,
            run_time_secs: 0,
            start_time: 0,
            is_zombie: false,
        }
    }

    #[test]
    fn plan_marks_protected_processes() {
        #[cfg(target_os = "macos")]
        let protected_name = "launchd";
        #[cfg(target_os = "linux")]
        let protected_name = "systemd";
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        let protected_name = "init";

        let procs = vec![proc(5_555, "node"), proc(5_556, protected_name)];
        let planned = plan_kills_with_guard(&procs, &[5_555, 5_556], false, &fixed_guard(false));
        assert_eq!(planned.len(), 2);
        assert!(!planned[0].protected);
        assert!(planned[0].skip_reason.is_none());
        assert!(planned[1].protected);
        assert_eq!(planned[1].skip_reason, Some(SkipReason::ProtectedName));
    }

    #[test]
    fn plan_tree_includes_child() {
        let procs = vec![
            ProcessInfo {
                uid: None,
                pid: 10,
                ppid: 1,
                name: "node".into(),
                cpu: 0.0,
                memory_bytes: 0,
                ports: vec![],
                command: None,
                argv: Vec::new(),
                cwd: None,
                run_time_secs: 0,
                start_time: 0,
                is_zombie: false,
            },
            ProcessInfo {
                uid: None,
                pid: 11,
                ppid: 10,
                name: "worker".into(),
                cpu: 0.0,
                memory_bytes: 0,
                ports: vec![],
                command: None,
                argv: Vec::new(),
                cwd: None,
                run_time_secs: 0,
                start_time: 0,
                is_zombie: false,
            },
        ];
        let planned = plan_kills_with_guard(&procs, &[10], true, &fixed_guard(false));
        assert_eq!(planned.len(), 2);
        assert!(planned.iter().any(|p| p.pid == 11));
    }

    #[test]
    fn plan_uses_guard_for_each_skip_rule() {
        let procs = vec![
            proc(0, "node"),
            proc(1, "node"),
            proc(42_424, "sw"),
            proc(10_001, "zsh"),
            proc(6_666, "node"),
            proc(5_555, "node"),
        ];
        let roots = [0, 1, 42_424, 10_001, 7_777, 6_666, 5_555];
        let planned = plan_kills_with_guard(&procs, &roots, false, &fixed_guard(false));
        let reason = |pid| {
            planned
                .iter()
                .find(|p| p.pid == pid)
                .and_then(|p| p.skip_reason)
        };
        assert_eq!(reason(0), Some(SkipReason::PidZero));
        assert_eq!(reason(1), Some(SkipReason::PidOne));
        assert_eq!(reason(42_424), Some(SkipReason::CurrentProcess));
        assert_eq!(reason(10_001), Some(SkipReason::Ancestor));
        assert_eq!(planned.iter().find(|p| p.pid == 7_777).unwrap().name, "?");
        assert_eq!(reason(7_777), Some(SkipReason::UnknownName));
        assert_eq!(reason(6_666), Some(SkipReason::OtherUser));
        assert_eq!(reason(5_555), None);

        let allowed = plan_kills_with_guard(&procs, &[6_666], false, &fixed_guard(true));
        assert_eq!(allowed[0].skip_reason, None);
    }

    #[test]
    fn plan_kills_skips_current_process() {
        let me = std::process::id();
        let planned = plan_kills(&[proc(me, "node")], &[me], false, false);
        assert_eq!(planned[0].skip_reason, Some(SkipReason::CurrentProcess));
    }

    #[test]
    fn dry_run_replaces_clear_screen_in_process_names() {
        std::env::set_var("NO_COLOR", "1");
        let planned = [
            PlannedKill {
                pid: 9,
                name: "\u{1b}[2J".into(),
                ports: vec![3000],
                memory_bytes: 1,
                protected: false,
                skip_reason: None,
            },
            PlannedKill {
                pid: 10,
                name: "skip\u{1b}[2J".into(),
                ports: vec![],
                memory_bytes: 1,
                protected: true,
                skip_reason: Some(SkipReason::ProtectedName),
            },
        ];
        let text = format_dry_run(&planned, false);
        assert!(!text.contains('\u{1b}'));
        assert!(text.contains("?[2J"));
        assert!(text.contains("skip?[2J"));
        assert!(text.contains("ports :3000"));
    }
}
