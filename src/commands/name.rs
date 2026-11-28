use crate::memory::format_bytes;
use crate::process::list::{list_processes_with_cpu, select_name_matches_from};
use crate::process::plan::{plan_kills, print_dry_run};
use crate::process::tree::collect_tree_pids;
use crate::process::ProcessInfo;
use crate::sanitize::sanitize_cli;
use crate::style;

use super::select::{print_name_match_table, ParseHigh};
use crate::kill_flow::{run_kill_confirmation, ForcePrompt, KillConfirm};

pub fn run_name(
    query: &str,
    force: bool,
    tree: bool,
    dry_run: bool,
    allow_other_users: bool,
    assume_yes: bool,
) -> anyhow::Result<()> {
    let all = list_processes_with_cpu();
    let mut matches = select_name_matches_from(query, all.clone(), std::process::id());
    if matches.is_empty() {
        println!(
            "{}",
            style::warn(format!("No processes matching '{}'", sanitize_cli(query)))
        );
        return crate::exit_code::no_match();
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
    println!("\n{}", format_total_memory_line(total));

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
    // One stdin lock covers the kill prompt and any Force kill? follow-up.
    let stdin = std::io::stdin();
    let is_terminal = std::io::IsTerminal::is_terminal(&stdin);
    let mut reader = stdin.lock();
    run_kill_confirmation(
        &targets,
        &label,
        ParseHigh::None,
        &KillConfirm {
            force,
            allow_other_users,
            assume_yes,
            is_terminal,
            force_prompt: ForcePrompt::PidStillAlive,
        },
        &mut reader,
    )
}

fn format_total_memory_line(total: u64) -> String {
    format!(
        "{} {}",
        style::dim("Total memory:"),
        style::mem(format_bytes(total))
    )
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

#[cfg(test)]
mod tests {
    use super::format_total_memory_line;

    #[test]
    fn small_total_memory_is_megabytes() {
        std::env::set_var("NO_COLOR", "1");
        let line = format_total_memory_line(19 * 1024 * 1024);
        assert!(line.contains("Total memory:"), "{line}");
        assert!(line.contains("19 MB"), "{line}");
        assert!(!line.contains("GB"), "{line}");
    }

    #[test]
    fn large_total_memory_uses_binary_gigabytes() {
        std::env::set_var("NO_COLOR", "1");
        let line = format_total_memory_line(2 * 1024 * 1024 * 1024);
        assert!(line.contains("2.0 GB"), "{line}");
        assert!(!line.contains("2.1 GB"), "{line}");
    }
}
