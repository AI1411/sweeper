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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn optional_fields_and_order_preserve_legacy_output() {
        let ports = [(5000, 2), (3000, 1)];
        let legacy = serde_json::to_value(listings(&ports, &[], false)).unwrap();
        assert_eq!(
            legacy[0],
            serde_json::json!({"port":3000,"pid":1,"process":"?"})
        );
        let extended = listings(&ports, &[], true);
        assert_eq!(
            serde_json::to_value(&extended).unwrap()[0],
            serde_json::json!({
                "port":3000,"pid":1,"process":"?","project":null,"git_branch":null
            })
        );
        assert!(format_table(&extended, true)
            .lines()
            .last()
            .unwrap()
            .ends_with('-'));
    }

    #[test]
    fn same_name_different_worktrees_are_joined_by_pid() {
        let dir = tempfile::tempdir().unwrap();
        let make = |pid, branch: &str| {
            let root = dir.path().join(format!("app-{pid}"));
            std::fs::create_dir_all(root.join(".git")).unwrap();
            std::fs::write(root.join(".git/HEAD"), format!("ref: refs/heads/{branch}")).unwrap();
            ProcessInfo {
                pid,
                name: "node".into(),
                uid: Some(nix::unistd::geteuid().as_raw()),
                cwd: Some(root.to_string_lossy().into_owned()),
                command: None,
                argv: vec![],
                ports: vec![],
                ppid: 1,
                cpu: 0.0,
                memory_bytes: 0,
                run_time_secs: 0,
                start_time: 1,
                is_zombie: false,
            }
        };
        let procs = [make(10, "main"), make(20, "feat/\x1btest")];
        let rows = listings(&[(3000, 20), (3001, 10)], &procs, true);
        let first = rows[0].project.as_ref().unwrap();
        assert_eq!(first.project.as_deref(), Some("app-20"));
        assert_eq!(first.git_branch.as_deref(), Some("feat/\x1btest"));
        assert_eq!(
            rows[1].project.as_ref().unwrap().git_branch.as_deref(),
            Some("main")
        );
        assert!(format_table(&rows, true).contains("feat/?test"));
    }
}
