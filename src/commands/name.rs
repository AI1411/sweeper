use crate::history::{append_entry, entry_for_process, KillSignal};
use crate::process::kill::{kill_pid, KillOptions, KillOutcome};
use crate::process::list::{list_processes_with_cpu, select_name_matches_from};
use crate::process::plan::{plan_kills, print_dry_run};
use crate::process::tree::collect_tree_pids;
use crate::process::ProcessInfo;
use crate::report;
use crate::style;

use super::confirm::confirm;
use super::select::{confirm_or_pick, print_name_match_table, ParseHigh};

pub fn run_name(
    query: &str,
    force: bool,
    tree: bool,
    dry_run: bool,
    allow_other_users: bool,
) -> anyhow::Result<()> {
    let all = list_processes_with_cpu();
    let mut matches = select_name_matches_from(query, all.clone(), std::process::id());
    if matches.is_empty() {
        println!(
            "{}",
            style::warn(format!("No processes matching '{query}'"))
        );
        return Ok(());
    }
    let listen = crate::process::ports::listening_ports().unwrap_or_default();
    crate::process::ports::merge_ports(&mut matches, &listen);

    let targets = expand_targets(&all, &matches, tree);

    println!(
        "{} {} processes{}\n",
        style::header("Found"),
        style::process_name(targets.len()),
        if tree {
            style::dim(" (including tree)")
        } else {
            String::new()
        }
    );
    print_name_match_table(query, &targets);
    let total: u64 = targets.iter().map(|p| p.memory_bytes).sum();
    println!(
        "\n{} {}",
        style::dim("Total memory:"),
        style::mem(format!("{:.1} GB", total as f64 / 1e9))
    );

    if dry_run {
        let roots: Vec<u32> = targets.iter().map(|p| p.pid).collect();
        let planned = plan_kills(&all, &roots, tree, allow_other_users);
        print_dry_run(&planned, tree);
        return Ok(());
    }

    let label = if targets.len() == 1 {
        "Kill this process?".to_string()
    } else {
        format!("Kill all {} processes?", targets.len())
    };
    let chosen = confirm_or_pick(targets.len(), &label, ParseHigh::None)?;
    if chosen.is_empty() {
        println!("{}", style::warn("Cancelled."));
        return Ok(());
    }
    let mut outcomes = Vec::new();
    for idx in chosen {
        let p = &targets[idx];
        let outcome = kill_one(p, force, allow_other_users)?;
        outcomes.push(report::KillResult::new(
            p.memory_bytes,
            p.ports.clone(),
            outcome,
        ));
    }
    report::print_kill_summary(&outcomes);
    Ok(())
}

fn expand_targets(all: &[ProcessInfo], matches: &[ProcessInfo], tree: bool) -> Vec<ProcessInfo> {
    if !tree {
        return matches.to_vec();
    }
    let roots: Vec<u32> = matches.iter().map(|p| p.pid).collect();
    let pids = collect_tree_pids(all, &roots);
    pids.iter()
        .filter_map(|pid| {
            all.iter()
                .find(|p| p.pid == *pid)
                .cloned()
                .or_else(|| matches.iter().find(|p| p.pid == *pid).cloned())
        })
        .collect()
}

fn kill_one(p: &ProcessInfo, force: bool, allow_other_users: bool) -> anyhow::Result<KillOutcome> {
    let mut use_force = force;
    let mut outcome = kill_pid(
        p.pid,
        &p.name,
        p.start_time,
        KillOptions::new(use_force, allow_other_users),
    )?;
    if outcome == KillOutcome::StillAlive
        && !use_force
        && confirm(&format!("PID {} still alive. Force kill?", p.pid))?
    {
        use_force = true;
        outcome = kill_pid(
            p.pid,
            &p.name,
            p.start_time,
            KillOptions::new(true, allow_other_users),
        )?;
    }
    let signal = if use_force && outcome == KillOutcome::ForceKilled {
        KillSignal::Kill
    } else {
        KillSignal::Term
    };
    let _ = append_entry(entry_for_process(
        p.pid,
        &p.name,
        p.ports.clone(),
        signal,
        outcome.to_string(),
        Some(p),
    ));
    println!(
        "{} {} {}: {}",
        style::process_name(&p.name),
        style::dim("pid"),
        style::pid(p.pid),
        style::kill_outcome(outcome)
    );
    Ok(outcome)
}
