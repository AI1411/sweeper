use crate::json_output::{emit_json, ProjectJson};
use crate::memory::format_bytes;
use crate::process::list::list_processes;
use crate::process::plan::{plan_kills, print_dry_run};
use crate::process::ports::{listening_ports, merge_ports};
use crate::project::{find_projects_by_name, group_projects, ProjectGroup};
use crate::sanitize::sanitize_cli;
use crate::style;

use super::confirm::confirm;
use crate::kill_flow::{execute_cli, ForcePrompt, PlannedKill};

pub fn run_project(
    name: Option<String>,
    force: bool,
    dry_run: bool,
    json: bool,
    allow_other_users: bool,
    assume_yes: bool,
) -> anyhow::Result<()> {
    let mut procs = list_processes();
    let ports = listening_ports().unwrap_or_default();
    merge_ports(&mut procs, &ports);
    let groups = group_projects(&procs);

    if json && name.is_none() {
        return emit_json(&project_rows(&groups));
    }

    match name {
        None => list_all(&groups),
        Some(q) => kill_named(
            &groups,
            &q,
            force,
            dry_run,
            &procs,
            allow_other_users,
            assume_yes,
        ),
    }
}

fn project_rows(groups: &[ProjectGroup]) -> Vec<ProjectJson> {
    groups
        .iter()
        .map(|g| {
            let memory_bytes: u64 = g.processes.iter().map(|p| p.memory_bytes).sum();
            let mut ports: Vec<u16> = g.processes.iter().flat_map(|p| p.ports.clone()).collect();
            ports.sort_unstable();
            ports.dedup();
            ProjectJson {
                name: g.name.clone(),
                path: g.path.clone(),
                process_count: g.processes.len(),
                memory_bytes,
                ports,
                workspace_root: g.workspace_root.clone(),
                package_name: g.package_name.clone(),
                session_label: g.session_label.clone(),
                git_branch: g.git_branch.clone(),
                compose_project: g.compose_project.clone(),
                dev_script: g.dev_script.clone(),
            }
        })
        .collect()
}

fn list_all(groups: &[ProjectGroup]) -> anyhow::Result<()> {
    if groups.is_empty() {
        println!(
            "{}",
            style::warn("No projects inferred from process cwd/command.")
        );
        return Ok(());
    }
    println!("{}\n", style::header("Projects"));
    for g in groups {
        println!("{}", format_project_list_line(g));
    }
    println!(
        "\n{}",
        style::dim("Tip: sw project <name>  to inspect and kill a project")
    );
    Ok(())
}

fn kill_named(
    groups: &[ProjectGroup],
    query: &str,
    force: bool,
    dry_run: bool,
    procs: &[crate::process::ProcessInfo],
    allow_other_users: bool,
    assume_yes: bool,
) -> anyhow::Result<()> {
    let hits = find_projects_by_name(groups, query);
    if hits.is_empty() {
        println!(
            "{}",
            style::warn(format!("No project matching '{}'", sanitize_cli(query)))
        );
        return crate::exit_code::no_match();
    }
    if hits.len() > 1 {
        println!(
            "{}",
            style::warn(format!(
                "Multiple projects match '{}'; be more specific:",
                sanitize_cli(query)
            ))
        );
        for g in &hits {
            println!(
                "  {}  {}",
                style::process_name(sanitize_cli(&g.name)),
                style::dim(sanitize_cli(&g.path))
            );
        }
        return crate::exit_code::no_match();
    }
    let g = hits[0];
    println!("{}\n", format_project_heading(&g.name, &g.path));
    for p in &g.processes {
        println!("{}", format_project_process(p));
    }
    let total: u64 = g.processes.iter().map(|p| p.memory_bytes).sum();
    println!(
        "\n{}",
        format_project_memory_total(g.processes.len(), total)
    );
    if dry_run {
        let roots: Vec<u32> = g.processes.iter().map(|p| p.pid).collect();
        let planned = plan_kills(procs, &roots, false, allow_other_users);
        print_dry_run(&planned, false);
        return Ok(());
    }
    if !confirm(&project_kill_prompt(&g.name), assume_yes)? {
        println!("{}", style::warn("Cancelled."));
        return crate::exit_code::cancelled();
    }
    let planned: Vec<PlannedKill> = g.processes.iter().cloned().map(PlannedKill::new).collect();
    let results = execute_cli(
        &planned,
        force,
        allow_other_users,
        ForcePrompt::PidStillAlive,
    )?;
    crate::exit_code::finish_results(&results)
}

fn format_project_list_line(g: &ProjectGroup) -> String {
    let mem: u64 = g.processes.iter().map(|p| p.memory_bytes).sum();
    let mut ports: Vec<u16> = g.processes.iter().flat_map(|p| p.ports.clone()).collect();
    ports.sort_unstable();
    ports.dedup();
    let port_str = if ports.is_empty() {
        "-".into()
    } else {
        ports
            .iter()
            .map(|p| format!(":{p}"))
            .collect::<Vec<_>>()
            .join(",")
    };
    let session = g
        .session_label
        .as_deref()
        .map(|s| format!("  {}", sanitize_cli(s)))
        .unwrap_or_default();
    let branch = g
        .git_branch
        .as_deref()
        .map(|b| format!("  branch:{}", sanitize_cli(b)))
        .unwrap_or_default();
    let compose = g
        .compose_project
        .as_deref()
        .map(|c| format!("  compose:{}", sanitize_cli(c)))
        .unwrap_or_default();
    let script = g
        .dev_script
        .as_deref()
        .map(|s| format!("  script:{}", sanitize_cli(s)))
        .unwrap_or_default();
    let name = sanitize_cli(&g.name);
    let path = sanitize_cli(&g.path);
    format!(
        "{}  {}  {}  {}  {}{}{}{}{}",
        style::process_name(format!("{name:<24}")),
        style::dim(path),
        style::dim(format!("{} procs", g.processes.len())),
        style::mem(format_bytes(mem)),
        style::port(port_str),
        style::dim(session),
        style::dim(branch),
        style::dim(compose),
        style::dim(script)
    )
}

fn format_project_heading(name: &str, path: &str) -> String {
    format!(
        "{} {}  {}",
        style::header("Project"),
        style::process_name(sanitize_cli(name)),
        style::dim(sanitize_cli(path))
    )
}

fn format_project_process(p: &crate::process::ProcessInfo) -> String {
    let ports = if p.ports.is_empty() {
        "-".into()
    } else {
        p.ports
            .iter()
            .map(|port| format!(":{port}"))
            .collect::<Vec<_>>()
            .join(",")
    };
    let name = sanitize_cli(&p.name);
    format!(
        "  {}  {}  {}  {}",
        style::pid(format!("{:>6}", p.pid)),
        style::process_name(format!("{name:<16}")),
        style::port(format!("{ports:<12}")),
        style::mem(format_bytes(p.memory_bytes))
    )
}

fn format_project_memory_total(process_count: usize, total: u64) -> String {
    format!(
        "{} {}  {} {}",
        style::dim("Total:"),
        style::process_name(format!("{process_count} processes")),
        style::dim("memory"),
        style::mem(format_bytes(total))
    )
}

fn project_kill_prompt(name: &str) -> String {
    format!("Kill all processes in project '{}'?", sanitize_cli(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn group() -> ProjectGroup {
        ProjectGroup {
            name: "\u{1b}[2J".into(),
            path: "/work/\u{1b}[2J".into(),
            processes: vec![],
            session_label: Some("tmux:\u{1b}[2J".into()),
            workspace_root: None,
            package_name: None,
            git_branch: Some("feat/\u{1b}[2J".into()),
            compose_project: Some("\u{1b}[2J".into()),
            dev_script: Some("pnpm dev".into()),
        }
    }

    #[test]
    fn project_text_replaces_clear_screen_in_name_and_working_directory() {
        std::env::set_var("NO_COLOR", "1");
        let line = format_project_list_line(&group());
        let heading = format_project_heading(&group().name, &group().path);
        let prompt = project_kill_prompt(&group().name);
        for text in [&line, &heading, &prompt] {
            assert!(!text.contains('\u{1b}'), "{text:?}");
            assert!(text.contains("?[2J"), "{text:?}");
        }
        assert!(line.contains("/work/?[2J"), "{line:?}");
        assert!(line.contains("tmux:?[2J"), "{line:?}");
        assert!(line.contains("branch:feat/?[2J"), "{line:?}");
        assert!(line.contains("compose:?[2J"), "{line:?}");
        assert!(line.contains("script:pnpm dev"), "{line:?}");
        assert_eq!(prompt, "Kill all processes in project '?[2J'?");
    }

    fn proc(bytes: u64) -> crate::process::ProcessInfo {
        crate::process::ProcessInfo {
            uid: None,
            pid: 4812,
            ppid: 1,
            name: "node".into(),
            cpu: 1.0,
            memory_bytes: bytes,
            ports: vec![3000],
            argv: Vec::new(),
            command: None,
            cwd: None,
            run_time_secs: 0,
            start_time: 0,
            is_zombie: false,
        }
    }

    #[test]
    fn project_memory_picks_unit_by_size() {
        std::env::set_var("NO_COLOR", "1");
        let mut small = group();
        small.processes = vec![proc(19 * 1024 * 1024)];
        let list = format_project_list_line(&small);
        let row = format_project_process(&small.processes[0]);
        let total = format_project_memory_total(small.processes.len(), 19 * 1024 * 1024);
        assert!(list.contains("19 MB"), "{list}");
        assert!(!list.contains("GB"), "{list}");
        assert!(row.contains("19 MB"), "{row}");
        assert!(total.contains("19 MB"), "{total}");
        assert!(!total.contains("0.0 GB"), "{total}");

        let mut large = group();
        large.processes = vec![proc(2 * 1024 * 1024 * 1024)];
        let list = format_project_list_line(&large);
        let total = format_project_memory_total(1, 2 * 1024 * 1024 * 1024);
        assert!(list.contains("2.0 GB"), "{list}");
        assert!(!list.contains("2048"), "{list}");
        assert!(total.contains("2.0 GB"), "{total}");
        assert!(!total.contains("2.1 GB"), "{total}");
    }
}
