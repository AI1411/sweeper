use crate::kill_flow::{execute_cli, ForcePrompt, PlannedKill};
use crate::memory::format_bytes;
use crate::process::list::list_processes_with_cpu;
use crate::process::tree::collect_tree_pids;
use crate::process::ProcessInfo;
use crate::sanitize::sanitize_cli;
use crate::style;

use super::confirm::{confirm, read_terminal_line};

pub mod growth;

const TOP_NEEDS_TTY: &str = "\
sw top kill selection requires a terminal. --yes does not pick a rank. \
Use --dry-run or --json to list without a prompt. Piped stdin is not accepted";

pub fn run_top(
    force: bool,
    tree: bool,
    dry_run: bool,
    json: bool,
    allow_other_users: bool,
    assume_yes: bool,
) -> anyhow::Result<()> {
    let procs = without_current_process(list_processes_with_cpu());
    let cpu_leaders = top_by_cpu(&procs, 10);
    let mem_leaders = top_by_memory(&procs, 10);

    if json {
        return crate::json_output::emit_json(&crate::json_output::TopJson::from_leaders(
            &cpu_leaders,
            &mem_leaders,
        ));
    }

    println!("{}\n", style::header("CPU"));
    for (i, p) in cpu_leaders.iter().enumerate() {
        print_leader(i + 1, p, false);
    }
    println!("\n{}\n", style::header("MEMORY"));
    for (i, p) in mem_leaders.iter().enumerate() {
        print_leader(i + 1, p, true);
    }

    if dry_run {
        println!(
            "{}",
            style::dim("Dry run: omit --dry-run to kill by rank or PID interactively.")
        );
        return Ok(());
    }

    let prompt = style::dim("Kill by CPU rank [1-10], memory rank [m1-m10], PID, or q:");
    let buf = read_terminal_line(&prompt, TOP_NEEDS_TTY)?;
    let choice = buf.trim();
    if choice.eq_ignore_ascii_case("q") || choice.is_empty() {
        println!("{}", style::warn("Skipped."));
        return crate::exit_code::cancelled();
    }

    let pick = resolve_selection(choice, &cpu_leaders, &mem_leaders, &procs);
    let p = match pick {
        Some(p) => p,
        None => {
            println!("{}", style::warn("Invalid selection."));
            return crate::exit_code::no_match();
        }
    };

    let targets = expand_targets(&procs, p, tree);
    if targets.is_empty() {
        println!("{}", style::warn("No kill targets."));
        return crate::exit_code::no_match();
    }

    let detail = if tree && targets.len() > 1 {
        format!(" tree ({} processes)", targets.len())
    } else {
        format!(" (pid {})", p.pid)
    };
    if !confirm(&kill_confirm_prompt(&p.name, &detail), assume_yes)? {
        println!("{}", style::warn("Cancelled."));
        return crate::exit_code::cancelled();
    }

    let planned: Vec<PlannedKill> = targets.into_iter().map(PlannedKill::new).collect();
    let results = execute_cli(
        &planned,
        force,
        allow_other_users,
        ForcePrompt::PidStillAlive,
    )?;
    crate::exit_code::finish_results(&results)
}

/// Drop this `sw` process so the measurement itself does not rank first.
fn without_current_process(procs: Vec<ProcessInfo>) -> Vec<ProcessInfo> {
    let self_pid = std::process::id();
    procs.into_iter().filter(|p| p.pid != self_pid).collect()
}

/// Sort processes by CPU descending and take the top `n`.
pub fn top_by_cpu(procs: &[ProcessInfo], n: usize) -> Vec<ProcessInfo> {
    let mut sorted = procs.to_vec();
    sorted.sort_by(|a, b| {
        b.cpu
            .partial_cmp(&a.cpu)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    sorted.into_iter().take(n).collect()
}

/// Sort processes by memory descending and take the top `n`.
pub fn top_by_memory(procs: &[ProcessInfo], n: usize) -> Vec<ProcessInfo> {
    let mut sorted = procs.to_vec();
    sorted.sort_by_key(|p| std::cmp::Reverse(p.memory_bytes));
    sorted.into_iter().take(n).collect()
}

/// Resolve interactive selection: CPU rank `1-10`, memory rank `m1-m10`, or PID.
pub fn resolve_selection<'a>(
    choice: &str,
    cpu_leaders: &'a [ProcessInfo],
    mem_leaders: &'a [ProcessInfo],
    all: &'a [ProcessInfo],
) -> Option<&'a ProcessInfo> {
    let lower = choice.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix('m') {
        let rank: usize = rest.parse().ok()?;
        return mem_leaders.get(rank.checked_sub(1)?);
    }
    if let Ok(rank) = lower.parse::<usize>() {
        if (1..=10).contains(&rank) {
            return cpu_leaders.get(rank - 1);
        }
        return all.iter().find(|p| p.pid == rank as u32);
    }
    None
}

fn expand_targets(all: &[ProcessInfo], root: &ProcessInfo, tree: bool) -> Vec<ProcessInfo> {
    if !tree {
        return vec![root.clone()];
    }
    let pids = collect_tree_pids(all, &[root.pid]);
    pids.iter()
        .filter_map(|pid| all.iter().find(|p| p.pid == *pid).cloned())
        .collect()
}

fn print_leader(rank: usize, p: &ProcessInfo, memory_list: bool) {
    println!("{}", format_leader(rank, p, memory_list));
}

fn kill_confirm_prompt(name: &str, detail: &str) -> String {
    format!("Kill {}{}?", sanitize_cli(name), detail)
}

fn format_leader(rank: usize, p: &ProcessInfo, memory_list: bool) -> String {
    let label = if memory_list {
        format!("m{rank}.")
    } else {
        format!("{rank}.")
    };
    if memory_list {
        format!(
            "{} {}  pid {}  {}",
            style::dim(label),
            style::process_name(sanitize_cli(&p.name)),
            style::pid(p.pid),
            style::mem(format_bytes(p.memory_bytes))
        )
    } else {
        format!(
            "{} {}  pid {}  {}  {}",
            style::dim(label),
            style::process_name(sanitize_cli(&p.name)),
            style::pid(p.pid),
            style::cpu(p.cpu),
            style::mem(format_bytes(p.memory_bytes))
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proc(pid: u32, cpu: f32, mem: u64) -> ProcessInfo {
        ProcessInfo {
            uid: None,
            pid,
            ppid: 1,
            name: format!("p{pid}"),
            cpu,
            memory_bytes: mem,
            ports: vec![],
            command: None,
            argv: Vec::new(),
            cwd: None,
            run_time_secs: 0,
            start_time: 0,
            is_zombie: false,
        }
    }

    #[test]
    fn top_json_shape() {
        let procs = vec![proc(1, 5.0, 100), proc(2, 1.0, 500)];
        let cpu = top_by_cpu(&procs, 10);
        let mem = top_by_memory(&procs, 10);
        let json = crate::json_output::TopJson::from_leaders(&cpu, &mem);
        let text = serde_json::to_string(&json).expect("serialize");
        let parsed: serde_json::Value = serde_json::from_str(&text).expect("parse");
        assert_eq!(parsed["cpu"][0]["rank"], 1);
        assert_eq!(parsed["cpu"][0]["pid"], 1);
        assert_eq!(parsed["memory"][0]["pid"], 2);
    }

    #[test]
    fn cpu_section_prints_percentage_and_memory_section_does_not() {
        std::env::set_var("NO_COLOR", "1");
        let p = proc(7, 42.5, 16 * 1024 * 1024);
        let cpu_line = format_leader(1, &p, false);
        let mem_line = format_leader(1, &p, true);
        assert!(
            cpu_line.contains("42.5%"),
            "CPU section should print the percentage: {cpu_line}"
        );
        assert!(
            !mem_line.contains('%'),
            "memory section keeps its existing columns: {mem_line}"
        );
        assert!(mem_line.contains("16 MB"), "{mem_line}");
    }

    #[test]
    fn leader_memory_picks_unit_by_size() {
        std::env::set_var("NO_COLOR", "1");
        let small = format_leader(1, &proc(1, 1.0, 19 * 1024 * 1024), true);
        let large = format_leader(1, &proc(2, 1.0, 2 * 1024 * 1024 * 1024), true);
        assert!(small.contains("19 MB"), "{small}");
        assert!(!small.contains("GB"), "{small}");
        assert!(large.contains("2.0 GB"), "{large}");
    }

    #[test]
    fn top_excludes_the_running_sw_process() {
        let self_pid = std::process::id();
        let procs = vec![proc(self_pid, 99.0, 50_000), proc(2, 10.0, 100)];
        let visible = without_current_process(procs);
        assert!(visible.iter().all(|p| p.pid != self_pid));
        assert_eq!(top_by_cpu(&visible, 10)[0].pid, 2);
    }

    #[test]
    fn top_by_cpu_orders_descending() {
        let procs = vec![proc(1, 1.0, 100), proc(2, 5.0, 100), proc(3, 3.0, 100)];
        let top = top_by_cpu(&procs, 2);
        assert_eq!(top.len(), 2);
        assert_eq!(top[0].pid, 2);
        assert_eq!(top[1].pid, 3);
    }

    #[test]
    fn top_by_memory_orders_descending() {
        let procs = vec![proc(1, 0.0, 100), proc(2, 0.0, 500), proc(3, 0.0, 300)];
        let top = top_by_memory(&procs, 2);
        assert_eq!(top[0].pid, 2);
        assert_eq!(top[1].pid, 3);
    }

    #[test]
    fn resolve_cpu_rank() {
        let procs = vec![proc(10, 1.0, 100), proc(20, 2.0, 200)];
        let cpu = top_by_cpu(&procs, 10);
        let mem = top_by_memory(&procs, 10);
        assert_eq!(resolve_selection("2", &cpu, &mem, &procs).unwrap().pid, 10);
    }

    #[test]
    fn resolve_memory_rank() {
        let procs = vec![proc(10, 1.0, 100), proc(20, 2.0, 200)];
        let cpu = top_by_cpu(&procs, 10);
        let mem = top_by_memory(&procs, 10);
        assert_eq!(resolve_selection("m1", &cpu, &mem, &procs).unwrap().pid, 20);
    }

    #[test]
    fn resolve_pid() {
        let procs = vec![proc(42, 1.0, 100)];
        let cpu = top_by_cpu(&procs, 10);
        let mem = top_by_memory(&procs, 10);
        assert_eq!(resolve_selection("42", &cpu, &mem, &procs).unwrap().pid, 42);
    }

    #[test]
    fn resolve_invalid_returns_none() {
        let procs = vec![proc(1, 1.0, 100)];
        let cpu = top_by_cpu(&procs, 10);
        let mem = top_by_memory(&procs, 10);
        assert!(resolve_selection("q", &cpu, &mem, &procs).is_none());
        assert!(resolve_selection("m99", &cpu, &mem, &procs).is_none());
    }

    #[test]
    fn leader_and_kill_prompt_replace_clear_screen() {
        std::env::set_var("NO_COLOR", "1");
        let mut leader = proc(4, 1.0, 1024);
        leader.name = "\u{1b}[2J".into();
        let cpu = format_leader(1, &leader, false);
        let memory = format_leader(1, &leader, true);
        let prompt = kill_confirm_prompt(&leader.name, " (pid 4)");
        for text in [&cpu, &memory, &prompt] {
            assert!(!text.contains('\u{1b}'), "{text:?}");
            assert!(text.contains("?[2J"), "{text:?}");
        }
    }
}
