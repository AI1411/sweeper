use std::collections::HashMap;
use std::fmt::Write;

use crate::json_output::{emit_json, PortListing, PortProject, PortRow};
use crate::process::ProcessInfo;
use crate::project::{infer_project, metadata::infer_git_branch};
use crate::sanitize::sanitize_cli;
use crate::style;

fn project_for(process: &ProcessInfo) -> PortProject {
    if process.uid != Some(nix::unistd::geteuid().as_raw()) {
        return PortProject::default();
    }
    let Some((name, path)) = infer_project(process) else {
        return PortProject::default();
    };
    PortProject {
        project: Some(name),
        git_branch: infer_git_branch(&path),
    }
}

fn listings(ports: &[(u16, u32)], processes: &[ProcessInfo], project: bool) -> Vec<PortListing> {
    let by_pid: HashMap<_, _> = processes.iter().map(|p| (p.pid, p)).collect();
    let mut projects = HashMap::new();
    let mut rows: Vec<_> = ports
        .iter()
        .map(|&(port, pid)| {
            let proc = by_pid.get(&pid).copied();
            PortListing {
                row: PortRow {
                    port,
                    pid,
                    process: proc.map_or_else(|| "?".into(), |p| p.name.clone()),
                },
                project: project.then(|| {
                    projects
                        .entry(pid)
                        .or_insert_with(|| proc.map(project_for).unwrap_or_default())
                        .clone()
                }),
            }
        })
        .collect();
    rows.sort_by_key(|r| r.row.port);
    rows
}

pub fn format_ports_table(rows: &[(u16, u32)], procs: &[ProcessInfo]) -> String {
    format_table(&listings(rows, procs, false), false)
}

fn format_table(rows: &[PortListing], project: bool) -> String {
    let mut out = format!(
        "{}    {}       {}",
        style::header("PORT"),
        style::header("PROCESS"),
        style::header("PID")
    );
    if project {
        write!(
            out,
            "     {}               {}",
            style::header("PROJECT"),
            style::header("BRANCH")
        )
        .unwrap();
    }
    out.push('\n');
    for listing in rows {
        let PortRow { port, pid, process } = &listing.row;
        let name = sanitize_cli(process);
        write!(
            out,
            "{} {} {}",
            style::port(format!("{port:<7}")),
            style::process_name(format!("{name:<12}")),
            style::pid(pid)
        )
        .unwrap();
        if let Some(meta) = &listing.project {
            let project = sanitize_cli(meta.project.as_deref().unwrap_or("-"));
            let branch = sanitize_cli(meta.git_branch.as_deref().unwrap_or("-"));
            let pad = 8usize.saturating_sub(pid.to_string().len()).max(1);
            write!(out, "{:pad$}{project:<21} {branch}", "").unwrap();
        }
        out.push('\n');
    }
    out
}

pub fn run_ports_list(json: bool, project: bool) -> anyhow::Result<()> {
    let procs = crate::process::list::list_processes();
    let ports = crate::process::ports::listening_ports()?;
    let rows = listings(&ports, &procs, project);
    if json {
        return emit_json(&rows);
    }
    print!("{}", format_table(&rows, project));
    Ok(())
}
