use std::collections::BTreeMap;

use crate::process::list::list_processes_with_cpu;
use crate::process::plan::{plan_kills, print_dry_run};
use crate::process::ports::{pids_for_port, pids_for_ports};
use crate::process::tree::collect_tree_pids;
use crate::process::ProcessInfo;
use crate::style;

use super::kill_flow::{confirm_force, kill_outcomes, record_and_print, ForcePrompt};
use super::select::{confirm_or_pick, format_process_header, format_process_row, ParseHigh};

#[derive(Debug, Clone)]
struct PortTarget {
    pid: u32,
    ports: Vec<u16>,
    info: Option<ProcessInfo>,
}

fn process_for_port_kill(pid: u32, procs: &[ProcessInfo], targets: &[PortTarget]) -> ProcessInfo {
    let target = targets.iter().find(|candidate| candidate.pid == pid);
    if let Some(info) = procs.iter().find(|process| process.pid == pid) {
        let mut owned = info.clone();
        if let Some(target) = target {
            owned.ports.clone_from(&target.ports);
        }
        return owned;
    }
    target
        .map(target_as_process)
        .unwrap_or_else(|| unknown_process(pid))
}

fn unknown_process(pid: u32) -> ProcessInfo {
    ProcessInfo {
        pid,
        ppid: 0,
        name: "?".into(),
        cpu: 0.0,
        memory_bytes: 0,
        ports: Vec::new(),
        command: None,
        argv: Vec::new(),
        cwd: None,
        run_time_secs: 0,
        start_time: 0,
        is_zombie: false,
    }
}

fn target_as_process(t: &PortTarget) -> ProcessInfo {
    let mut p = t.info.clone().unwrap_or_else(|| ProcessInfo {
        pid: t.pid,
        ppid: 0,
        name: "?".into(),
        cpu: 0.0,
        memory_bytes: 0,
        ports: t.ports.clone(),
        command: None,
        argv: Vec::new(),
        cwd: None,
        run_time_secs: 0,
        start_time: 0,
        is_zombie: false,
    });
    p.pid = t.pid;
    p.ports.clone_from(&t.ports);
    p
}

/// Deduplicate PIDs across port bindings, merging the port list per PID.
pub fn merge_port_bindings(rows: &[(u16, u32)]) -> BTreeMap<u32, Vec<u16>> {
    let mut map: BTreeMap<u32, Vec<u16>> = BTreeMap::new();
    for &(port, pid) in rows {
        let e = map.entry(pid).or_default();
        if !e.contains(&port) {
            e.push(port);
        }
    }
    map
}

fn collect_unique_targets(
    procs: &[ProcessInfo],
    ports: &[u16],
) -> anyhow::Result<(Vec<PortTarget>, Vec<u16>)> {
    let mut rows = Vec::new();
    let mut unused = Vec::new();
    if ports.len() <= 1 {
        for &port in ports {
            let pids = pids_for_port(port)?;
            if pids.is_empty() {
                unused.push(port);
                continue;
            }
            for pid in pids {
                rows.push((port, pid));
            }
        }
    } else {
        let map = pids_for_ports(ports)?;
        for &port in ports {
            let pids = map.get(&port).cloned().unwrap_or_default();
            if pids.is_empty() {
                unused.push(port);
                continue;
            }
            for pid in pids {
                rows.push((port, pid));
            }
        }
    }
    let merged = merge_port_bindings(&rows);
    let targets = merged
        .into_iter()
        .map(|(pid, ports)| PortTarget {
            pid,
            ports,
            info: procs.iter().find(|p| p.pid == pid).cloned(),
        })
        .collect();
    Ok((targets, unused))
}

pub fn run_ports(
    ports: &[u16],
    force: bool,
    tree: bool,
    dry_run: bool,
    allow_other_users: bool,
    assume_yes: bool,
) -> anyhow::Result<()> {
    let procs = list_processes_with_cpu();
    let (targets, unused) = collect_unique_targets(&procs, ports)?;

    for port in &unused {
        println!(
            "{} {}: {}",
            style::header("PORT"),
            style::port(port),
            style::warn("not in use")
        );
    }

    if targets.is_empty() {
        if unused.len() == ports.len() {
            println!("{}", style::warn("No listening processes found."));
        }
        return Ok(());
    }

    println!("{}", format_process_header());
    for (i, t) in targets.iter().enumerate() {
        println!("{}", format_process_row(i + 1, &target_as_process(t)));
    }

    let root_pids: Vec<u32> = targets.iter().map(|t| t.pid).collect();

    if dry_run {
        let planned = plan_kills(&procs, &root_pids, tree, allow_other_users);
        print_dry_run(&planned, tree);
        return Ok(());
    }

    let label = if targets.len() == 1 {
        "Kill this process?".to_string()
    } else if tree {
        format!("Kill all {} process trees?", targets.len())
    } else {
        format!("Kill all {} processes?", targets.len())
    };
    let chosen = confirm_or_pick(targets.len(), &label, ParseHigh::None, assume_yes)?;
    if chosen.is_empty() {
        println!("{}", style::warn("Cancelled."));
        return Ok(());
    }
    let root_pids: Vec<u32> = chosen.iter().map(|&i| targets[i].pid).collect();
    let kill_pids = if tree {
        collect_tree_pids(&procs, &root_pids)
    } else {
        root_pids
    };

    let processes: Vec<ProcessInfo> = kill_pids
        .iter()
        .map(|&pid| process_for_port_kill(pid, &procs, &targets))
        .collect();
    let specs: Vec<(u32, &str, u64)> = processes
        .iter()
        .map(|process| (process.pid, process.name.as_str(), process.start_time))
        .collect();
    let kills = kill_outcomes(&specs, force, allow_other_users, |pid| {
        confirm_force(ForcePrompt::Short, pid)
    })?;
    let outcomes: Vec<_> = processes
        .iter()
        .zip(&kills)
        .map(|(process, kill)| record_and_print(process, kill))
        .collect();
    crate::report::print_kill_summary(&outcomes);
    Ok(())
}
