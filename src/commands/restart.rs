use std::fmt::Write as _;
use std::io::{BufRead, IsTerminal};

use crate::commands::confirm::confirm_read;
#[cfg(test)]
use crate::commands::select::parse_selection;
use crate::commands::select::{prompt_selection, ParseHigh};
use crate::json_output::{emit_json, RestartJson};
use crate::process::guard::KillGuard;
use crate::process::list::list_processes;
use crate::process::ports::{listening_ports, merge_ports};
use crate::process::ProcessInfo;
use crate::project::{find_projects_by_name, group_projects};
use crate::sanitize::sanitize_cli;
use crate::style;

mod exec;
mod plan;
#[cfg(test)]
mod tests;

use exec::*;
use plan::*;

#[derive(Debug, Clone, PartialEq, Eq)]
enum RestartQuery {
    Port(u16),
    Project(String),
}

impl RestartQuery {
    fn kind(&self) -> &'static str {
        match self {
            Self::Port(_) => "port",
            Self::Project(_) => "project",
        }
    }

    fn label(&self) -> String {
        match self {
            Self::Port(port) => format!(":{port}"),
            Self::Project(name) => name.clone(),
        }
    }
}

fn parse_restart_target(target: &str) -> Result<RestartQuery, String> {
    if let Some(port) = target.strip_prefix(':') {
        if port.is_empty() || !port.chars().all(|c| c.is_ascii_digit()) {
            return Err(format!("invalid port target '{target}' (use :3000)"));
        }
        let port = port
            .parse::<u16>()
            .map_err(|_| format!("invalid port target '{target}' (use :3000)"))?;
        return Ok(RestartQuery::Port(port));
    }
    if target.trim().is_empty() {
        return Err("restart target must not be empty".into());
    }
    if target.chars().all(|c| c.is_ascii_digit()) {
        return Err("restart accepts a :port or project name, not a PID".into());
    }
    Ok(RestartQuery::Project(target.to_string()))
}

pub fn run_restart(
    target: &str,
    force: bool,
    dry_run: bool,
    json: bool,
    allow_other_users: bool,
    assume_yes: bool,
) -> anyhow::Result<()> {
    let query = match parse_restart_target(target) {
        Ok(query) => query,
        Err(err) => {
            eprintln!("{}", style::warn(err));
            return crate::exit_code::finish(crate::exit_code::USAGE);
        }
    };

    let mut procs = list_processes();
    let ports = listening_ports()
        .map_err(|err| anyhow::anyhow!("port lookup unavailable; cannot restart safely: {err}"))?;
    merge_ports(&mut procs, &ports);
    let groups = group_projects(&procs);
    let stdin = std::io::stdin();
    let is_terminal = stdin.is_terminal();
    let mut reader = stdin.lock();
    let process = match resolve_restart_process(
        &procs,
        &groups,
        &query,
        json,
        assume_yes,
        is_terminal,
        &mut reader,
    )? {
        RestartResolution::Process(process) => process,
        RestartResolution::NoMatch => return crate::exit_code::no_match(),
        RestartResolution::Cancelled => {
            println!("{}", style::warn("Cancelled."));
            return crate::exit_code::cancelled();
        }
    };

    if let Err(reason) = ensure_restart_owner(&process) {
        output_unrestartable(&query, &process, dry_run, force, reason, json)?;
        return crate::exit_code::finish(crate::exit_code::INCOMPLETE);
    }

    let plan = match build_restart_plan(&process) {
        Ok(plan) => plan,
        Err(reason) => {
            output_unrestartable(&query, &process, dry_run, force, reason, json)?;
            return crate::exit_code::finish(crate::exit_code::INCOMPLETE);
        }
    };

    if !json {
        println!("{}", format_restart_plan(&query, &plan, force, dry_run));
    }
    if dry_run {
        let execution = RestartExecution::simple(RestartStatus::DryRun);
        output_result(
            &query,
            &process,
            Some(&plan),
            dry_run,
            force,
            execution,
            json,
        )?;
        if !json {
            println!(
                "{}",
                style::dim("Dry run; no signals sent and nothing restarted.")
            );
        }
        return Ok(());
    }

    let confirmed = confirm_read(
        "Restart this process?",
        assume_yes,
        is_terminal,
        &mut reader,
    )?;
    let kill_process = plan.process.clone();
    let execution = execute_restart_plan(
        &plan,
        false,
        force,
        |_| Ok(confirmed),
        move |_, force| {
            kill_for_restart(
                &kill_process,
                force,
                allow_other_users,
                is_terminal,
                &mut reader,
            )
        },
        wait_for_ports_free,
        spawn_restart,
    )?;
    let status = execution.status;
    output_result(&query, &process, Some(&plan), false, force, execution, json)?;
    match status {
        RestartStatus::Restarted => Ok(()),
        RestartStatus::Cancelled => crate::exit_code::cancelled(),
        RestartStatus::DryRun => Ok(()),
        RestartStatus::KillFailed | RestartStatus::RestartFailed | RestartStatus::Unrestartable => {
            crate::exit_code::finish(crate::exit_code::INCOMPLETE)
        }
    }
}

fn ensure_restart_owner(process: &ProcessInfo) -> Result<(), String> {
    let guard = KillGuard::live(false);
    match guard.owner(process.pid) {
        Some(owner) if owner == guard.current_uid => Ok(()),
        Some(_) => Err(
            "processes owned by another user cannot be restarted because their code would run as the current user"
                .into(),
        ),
        None => Err("process owner is unavailable, so restart ownership cannot be verified".into()),
    }
}

fn output_unrestartable(
    query: &RestartQuery,
    process: &ProcessInfo,
    dry_run: bool,
    force: bool,
    reason: String,
    json: bool,
) -> anyhow::Result<()> {
    let error = format!("cannot restart safely: {reason}; no signal was sent");
    output_result(
        query,
        process,
        None,
        dry_run,
        force,
        RestartExecution {
            status: RestartStatus::Unrestartable,
            kill_outcome: None,
            new_pid: None,
            error: Some(error),
        },
        json,
    )
}

enum RestartResolution {
    Process(ProcessInfo),
    NoMatch,
    Cancelled,
}

fn resolve_restart_process(
    procs: &[ProcessInfo],
    groups: &[crate::project::ProjectGroup],
    query: &RestartQuery,
    json: bool,
    assume_yes: bool,
    is_terminal: bool,
    reader: &mut dyn BufRead,
) -> anyhow::Result<RestartResolution> {
    let matches = match query {
        RestartQuery::Port(port) => procs
            .iter()
            .filter(|process| process.ports.contains(port))
            .cloned()
            .collect::<Vec<_>>(),
        RestartQuery::Project(name) => {
            let hits = find_projects_by_name(groups, name);
            if hits.len() > 1 {
                eprintln!(
                    "{}",
                    style::warn(format!(
                        "Multiple projects match '{}'; be more specific:",
                        sanitize_cli(name)
                    ))
                );
                for group in hits {
                    eprintln!(
                        "  {}  {}",
                        sanitize_cli(&group.name),
                        sanitize_cli(&group.path)
                    );
                }
                return Ok(RestartResolution::NoMatch);
            }
            hits.first()
                .map(|group| group.processes.clone())
                .unwrap_or_default()
        }
    };
    if matches.is_empty() {
        eprintln!(
            "{}",
            style::warn(format!(
                "No restartable process matching '{}'",
                sanitize_cli(&query.label())
            ))
        );
        return Ok(RestartResolution::NoMatch);
    }
    if matches.len() == 1 {
        return Ok(matches
            .into_iter()
            .next()
            .map(RestartResolution::Process)
            .unwrap_or(RestartResolution::NoMatch));
    }

    print_restart_matches(&matches);
    if json || assume_yes || !is_terminal {
        eprintln!(
            "{}",
            style::warn(
                "Restart is ambiguous; use a unique :port or run interactively to choose one process"
            )
        );
        return Ok(RestartResolution::NoMatch);
    }
    let indices = prompt_selection(
        &format!("Restart which process? (1-{}, q)", matches.len()),
        matches.len(),
        ParseHigh::None,
        reader,
    )?;
    match indices.as_deref() {
        Some([index]) => Ok(RestartResolution::Process(matches[*index].clone())),
        Some([]) => Ok(RestartResolution::Cancelled),
        Some(_) | None => {
            eprintln!("{}", style::warn("Invalid selection; nothing restarted."));
            Ok(RestartResolution::NoMatch)
        }
    }
}

fn print_restart_matches(matches: &[ProcessInfo]) {
    eprintln!(
        "{}",
        style::warn("Restart requires exactly one process; these matched:")
    );
    for (index, process) in matches.iter().enumerate() {
        let ports = if process.ports.is_empty() {
            "-".into()
        } else {
            process
                .ports
                .iter()
                .map(|port| format!(":{port}"))
                .collect::<Vec<_>>()
                .join(",")
        };
        eprintln!(
            "  {}. {} pid {} ports {} {}",
            index + 1,
            sanitize_cli(&process.name),
            process.pid,
            ports,
            process
                .command
                .as_deref()
                .map(sanitize_cli)
                .unwrap_or_default()
        );
    }
}

fn signal_policy(force: bool) -> String {
    if force {
        "SIGTERM first; SIGKILL if still alive (--force)".into()
    } else {
        "SIGTERM first; SIGKILL only with --force or an explicit force confirmation".into()
    }
}

fn format_restart_plan(
    query: &RestartQuery,
    plan: &RestartPlan,
    force: bool,
    dry_run: bool,
) -> String {
    let mut out = String::new();
    let title = if dry_run {
        "Restart plan (dry run)"
    } else {
        "Restart plan"
    };
    writeln!(out, "{}", style::header(title)).unwrap();
    writeln!(
        out,
        "  {:<8} {}",
        style::dim("target"),
        sanitize_cli(&query.label())
    )
    .unwrap();
    writeln!(
        out,
        "  {:<8} {} {} {}",
        style::dim("process"),
        style::process_name(sanitize_cli(&plan.process.name)),
        style::dim("pid"),
        style::pid(plan.pid())
    )
    .unwrap();
    writeln!(
        out,
        "  {:<8} {}",
        style::dim("command"),
        sanitize_cli(&plan.command)
    )
    .unwrap();
    writeln!(
        out,
        "  {:<8} {}",
        style::dim("cwd"),
        sanitize_cli(&plan.cwd)
    )
    .unwrap();
    let ports = if plan.process.ports.is_empty() {
        "-".into()
    } else {
        plan.process
            .ports
            .iter()
            .map(|port| format!(":{port}"))
            .collect::<Vec<_>>()
            .join(",")
    };
    writeln!(out, "  {:<8} {}", style::dim("ports"), ports).unwrap();
    writeln!(
        out,
        "  {:<8} {}",
        style::dim("signal"),
        signal_policy(force)
    )
    .unwrap();
    out
}

fn output_result(
    query: &RestartQuery,
    process: &ProcessInfo,
    plan: Option<&RestartPlan>,
    dry_run: bool,
    force: bool,
    execution: RestartExecution,
    json: bool,
) -> anyhow::Result<()> {
    if json {
        let payload = RestartJson {
            query: query.label(),
            kind: query.kind().into(),
            dry_run,
            status: execution.status.as_str().into(),
            pid: process.pid,
            name: process.name.clone(),
            ports: process.ports.clone(),
            signal: signal_policy(force),
            command: plan.map(|plan| plan.command.clone()),
            cwd: plan.map(|plan| plan.cwd.clone()),
            kill_outcome: execution.kill_outcome.map(|outcome| outcome.to_string()),
            new_pid: execution.new_pid,
            error: execution.error.clone(),
        };
        return emit_json(&payload);
    }

    match execution.status {
        RestartStatus::DryRun => {}
        RestartStatus::Cancelled => println!("{}", style::warn("Cancelled.")),
        RestartStatus::Restarted => {
            println!(
                "{} {} pid {} -> {}",
                style::success("Restarted"),
                style::process_name(sanitize_cli(&process.name)),
                style::pid(process.pid),
                style::pid(execution.new_pid.unwrap_or(0))
            );
        }
        RestartStatus::KillFailed => {
            eprintln!(
                "{}",
                style::error(sanitize_cli(
                    execution
                        .error
                        .as_deref()
                        .unwrap_or("kill failed; process was not restarted")
                ))
            );
        }
        RestartStatus::Unrestartable => {
            eprintln!(
                "{}",
                style::error(sanitize_cli(
                    execution
                        .error
                        .as_deref()
                        .unwrap_or("cannot restart safely; no signal was sent")
                ))
            );
        }
        RestartStatus::RestartFailed => {
            eprintln!(
                "{}",
                style::error(sanitize_cli(
                    execution
                        .error
                        .as_deref()
                        .unwrap_or("process was killed, but restart failed")
                ))
            );
            if let Some(plan) = plan {
                eprintln!(
                    "Start it manually with:\n  cd {} && {}",
                    shell_quote(&sanitize_cli(&plan.cwd)),
                    sanitize_cli(&plan.command)
                );
            }
        }
    }
    Ok(())
}
