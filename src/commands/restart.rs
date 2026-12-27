use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::io::{BufRead, IsTerminal, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use serde::Serialize;

use crate::commands::confirm::confirm_read;
use crate::commands::select::{parse_selection, ParseHigh};
use crate::kill_flow::{self, ForcePrompt, KillUi, PlannedKill};
use crate::process::guard::KillGuard;
use crate::process::kill::KillOutcome;
use crate::process::list::list_processes;
use crate::process::ports::{clear_port_cache, listening_ports, merge_ports, pids_for_port};
use crate::process::ProcessInfo;
use crate::project::{find_projects_by_name, group_projects};
use crate::sanitize::sanitize_cli;
use crate::style;

const PORT_WAIT_ATTEMPTS: usize = 50;
const PORT_WAIT_INTERVAL: Duration = Duration::from_millis(200);
const STARTUP_CHECK_INTERVAL: Duration = Duration::from_millis(100);
const STARTUP_CHECK_ATTEMPTS: usize = 5;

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

#[derive(Debug, Clone)]
pub struct RestartPlan {
    process: ProcessInfo,
    argv: Vec<String>,
    command: String,
    cwd: String,
    program: PathBuf,
    environment: Vec<(OsString, OsString)>,
}

impl RestartPlan {
    fn pid(&self) -> u32 {
        self.process.pid
    }
}

fn build_restart_plan(process: &ProcessInfo) -> Result<RestartPlan, String> {
    if process.argv.is_empty() || process.argv[0].trim().is_empty() {
        return Err("original command line is unavailable".into());
    }
    let cwd = process
        .cwd
        .as_deref()
        .filter(|cwd| !cwd.trim().is_empty())
        .ok_or_else(|| "original working directory is unavailable".to_string())?;
    if !Path::new(cwd).is_dir() {
        return Err(format!(
            "original working directory no longer exists: {cwd}"
        ));
    }
    let environment = capture_process_environment(process.pid);
    let program = resolve_restart_program(&process.argv[0], cwd, &environment)?;
    Ok(RestartPlan {
        process: process.clone(),
        argv: process.argv.clone(),
        command: shell_join(&process.argv),
        cwd: cwd.to_string(),
        program,
        environment,
    })
}

fn capture_process_environment(pid: u32) -> Vec<(OsString, OsString)> {
    let pid = sysinfo::Pid::from_u32(pid);
    let pids = [pid];
    let Ok(mut system) = sysinfo::System::new() else {
        return Vec::new();
    };
    system.refresh_processes_specifics(
        sysinfo::ProcessesToUpdate::Some(&pids),
        true,
        sysinfo::ProcessRefreshKind::nothing().with_environ(sysinfo::UpdateKind::Always),
    );
    system
        .process(pid)
        .map(|process| {
            process
                .environ()
                .iter()
                .filter_map(|entry| split_environment_entry(entry))
                .collect()
        })
        .unwrap_or_default()
}

fn split_environment_entry(entry: &OsStr) -> Option<(OsString, OsString)> {
    let bytes = entry.as_bytes();
    let equals = bytes.iter().position(|byte| *byte == b'=')?;
    if equals == 0 {
        return None;
    }
    Some((
        OsStr::from_bytes(&bytes[..equals]).to_os_string(),
        OsStr::from_bytes(&bytes[equals + 1..]).to_os_string(),
    ))
}

fn environment_value<'a>(environment: &'a [(OsString, OsString)], key: &str) -> Option<&'a OsStr> {
    environment
        .iter()
        .find(|(name, _)| name.as_bytes() == key.as_bytes())
        .map(|(_, value)| value.as_os_str())
}

fn resolve_restart_program(
    argv0: &str,
    cwd: &str,
    environment: &[(OsString, OsString)],
) -> Result<PathBuf, String> {
    let program = Path::new(argv0);
    if argv0.contains(std::path::MAIN_SEPARATOR) {
        let candidate = if program.is_relative() {
            Path::new(cwd).join(program)
        } else {
            program.to_path_buf()
        };
        if is_executable_file(&candidate) {
            return Ok(candidate);
        }
        return Err(format!(
            "original executable is unavailable or not executable: {}",
            candidate.display()
        ));
    }

    let path = environment_value(environment, "PATH")
        .map(|path| path.to_os_string())
        .or_else(|| std::env::var_os("PATH"));
    if let Some(path) = path {
        for directory in std::env::split_paths(&path) {
            let directory = if directory.is_relative() {
                Path::new(cwd).join(directory)
            } else {
                directory
            };
            let candidate = directory.join(program);
            if is_executable_file(&candidate) {
                return Ok(candidate);
            }
        }
    }
    Err(format!(
        "original executable is not available on the restart PATH: {argv0}"
    ))
}

fn is_executable_file(path: &Path) -> bool {
    path.is_file() && nix::unistd::access(path, nix::unistd::AccessFlags::X_OK).is_ok()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RestartStatus {
    DryRun,
    Cancelled,
    Restarted,
    KillFailed,
    RestartFailed,
    Unrestartable,
}

impl RestartStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::DryRun => "dry_run",
            Self::Cancelled => "cancelled",
            Self::Restarted => "restarted",
            Self::KillFailed => "kill_failed",
            Self::RestartFailed => "restart_failed",
            Self::Unrestartable => "unrestartable",
        }
    }
}

#[derive(Debug, Clone)]
struct RestartExecution {
    status: RestartStatus,
    kill_outcome: Option<KillOutcome>,
    new_pid: Option<u32>,
    error: Option<String>,
}

impl RestartExecution {
    fn simple(status: RestartStatus) -> Self {
        Self {
            status,
            kill_outcome: None,
            new_pid: None,
            error: None,
        }
    }
}

fn execute_restart_plan(
    plan: &RestartPlan,
    dry_run: bool,
    force: bool,
    confirm_restart: impl FnOnce(&str) -> anyhow::Result<bool>,
    kill: impl FnOnce(&RestartPlan, bool) -> anyhow::Result<KillOutcome>,
    wait_for_ports: impl FnOnce(&[u16]) -> anyhow::Result<()>,
    spawn: impl FnOnce(&RestartPlan) -> anyhow::Result<u32>,
) -> anyhow::Result<RestartExecution> {
    if dry_run {
        return Ok(RestartExecution::simple(RestartStatus::DryRun));
    }
    if !confirm_restart("Restart this process?")? {
        return Ok(RestartExecution::simple(RestartStatus::Cancelled));
    }
    let outcome = kill(plan, force)?;
    if !kill_outcome_success(outcome) {
        return Ok(RestartExecution {
            status: RestartStatus::KillFailed,
            kill_outcome: Some(outcome),
            new_pid: None,
            error: Some(format!("not restarting because kill outcome was {outcome}")),
        });
    }
    if let Err(err) = wait_for_ports(&plan.process.ports) {
        return Ok(RestartExecution {
            status: RestartStatus::RestartFailed,
            kill_outcome: Some(outcome),
            new_pid: None,
            error: Some(format!("process was killed, but restart failed: {err}")),
        });
    }
    match spawn(plan) {
        Ok(new_pid) => Ok(RestartExecution {
            status: RestartStatus::Restarted,
            kill_outcome: Some(outcome),
            new_pid: Some(new_pid),
            error: None,
        }),
        Err(err) => Ok(RestartExecution {
            status: RestartStatus::RestartFailed,
            kill_outcome: Some(outcome),
            new_pid: None,
            error: Some(format!("process was killed, but restart failed: {err}")),
        }),
    }
}

fn kill_outcome_success(outcome: KillOutcome) -> bool {
    matches!(
        outcome,
        KillOutcome::Terminated | KillOutcome::ForceKilled | KillOutcome::AlreadyExited
    )
}

struct RestartKillUi<'a> {
    is_terminal: bool,
    reader: &'a mut dyn BufRead,
}

impl KillUi for RestartKillUi<'_> {
    fn confirm_force(&mut self, pid: u32) -> anyhow::Result<bool> {
        kill_flow::confirm_force_from(
            ForcePrompt::PidStillAlive,
            pid,
            self.is_terminal,
            self.reader,
        )
    }
}

fn kill_for_restart(
    process: &ProcessInfo,
    force: bool,
    allow_other_users: bool,
    is_terminal: bool,
    reader: &mut dyn BufRead,
) -> anyhow::Result<KillOutcome> {
    let planned = [PlannedKill::new(process.clone())];
    let mut ui = RestartKillUi {
        is_terminal,
        reader,
    };
    let results = kill_flow::execute_planned_kills(&planned, force, allow_other_users, &mut ui)?;
    Ok(results
        .first()
        .map(|result| result.outcome)
        .unwrap_or(KillOutcome::AlreadyGone))
}

fn wait_for_ports_free(ports: &[u16]) -> anyhow::Result<()> {
    wait_for_ports_free_with(
        ports,
        |port| {
            clear_port_cache();
            pids_for_port(port).map_err(|err| anyhow::anyhow!("{err}"))
        },
        PORT_WAIT_ATTEMPTS,
        PORT_WAIT_INTERVAL,
    )
}

fn wait_for_ports_free_with(
    ports: &[u16],
    mut pids_on_port: impl FnMut(u16) -> anyhow::Result<Vec<u32>>,
    attempts: usize,
    interval: Duration,
) -> anyhow::Result<()> {
    if ports.is_empty() {
        return Ok(());
    }
    for attempt in 0..attempts {
        let mut occupied = Vec::new();
        for &port in ports {
            if !pids_on_port(port)?.is_empty() {
                occupied.push(port);
            }
        }
        if occupied.is_empty() {
            return Ok(());
        }
        if attempt + 1 < attempts {
            thread::sleep(interval);
        }
    }
    anyhow::bail!(
        "timed out waiting for port{} {} to be free",
        if ports.len() == 1 { "" } else { "s" },
        ports
            .iter()
            .map(|port| format!(":{port}"))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

fn spawn_restart(plan: &RestartPlan) -> anyhow::Result<u32> {
    let mut command = std::process::Command::new(&plan.program);
    command.arg0(&plan.argv[0]);
    if !plan.environment.is_empty() {
        command.env_clear();
        for (key, value) in &plan.environment {
            command.env(key, value);
        }
    }
    command
        .args(&plan.argv[1..])
        .current_dir(&plan.cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0);
    let mut child = command.spawn().map_err(|err| {
        anyhow::anyhow!(
            "could not start '{}' in '{}': {err}",
            plan.command,
            plan.cwd
        )
    })?;
    let pid = child.id();
    ensure_process_stays_running(&mut child)?;
    Ok(pid)
}

fn ensure_process_stays_running(child: &mut std::process::Child) -> anyhow::Result<()> {
    for attempt in 0..STARTUP_CHECK_ATTEMPTS {
        if let Some(status) = child.try_wait()? {
            anyhow::bail!("restarted process exited immediately with {status}");
        }
        if attempt + 1 < STARTUP_CHECK_ATTEMPTS {
            thread::sleep(STARTUP_CHECK_INTERVAL);
        }
    }
    Ok(())
}

fn shell_join(argv: &[String]) -> String {
    argv.iter()
        .map(|arg| shell_quote(arg))
        .collect::<Vec<_>>()
        .join(" ")
}

fn shell_quote(value: &str) -> String {
    if !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "@%_+=:,./-".contains(c))
    {
        return value.to_string();
    }
    format!("'{}'", value.replace('\'', "'\\''"))
}

#[derive(Debug, Serialize)]
struct RestartJson {
    query: String,
    kind: String,
    dry_run: bool,
    status: String,
    pid: u32,
    name: String,
    ports: Vec<u16>,
    signal: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cwd: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    kill_outcome: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    new_pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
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
    print!("Restart which process? (1-{}, q) ", matches.len());
    std::io::stdout().flush()?;
    let mut input = String::new();
    reader.read_line(&mut input)?;
    match parse_selection(&input, matches.len(), ParseHigh::None) {
        Some(indices) if indices.len() == 1 => {
            Ok(RestartResolution::Process(matches[indices[0]].clone()))
        }
        Some(indices) if indices.is_empty() => Ok(RestartResolution::Cancelled),
        _ => {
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
        return crate::json_output::emit_json(&payload);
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::os::unix::fs::PermissionsExt;
    use std::rc::Rc;

    fn proc(argv: Vec<String>, cwd: Option<String>) -> ProcessInfo {
        ProcessInfo {
            pid: 123,
            ppid: 1,
            name: "python3".into(),
            cpu: 0.0,
            memory_bytes: 1024,
            ports: vec![3000],
            command: argv.first().map(|_| argv.join(" ")),
            argv,
            cwd,
            run_time_secs: 10,
            start_time: 1,
            is_zombie: false,
        }
    }

    #[test]
    fn parses_restart_targets() {
        assert_eq!(parse_restart_target(":3000"), Ok(RestartQuery::Port(3000)));
        assert_eq!(
            parse_restart_target("web"),
            Ok(RestartQuery::Project("web".into()))
        );
        assert!(parse_restart_target("123").is_err());
        assert!(parse_restart_target(":bad").is_err());
    }

    #[test]
    fn rejects_unknown_command_or_cwd_before_killing() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().to_string_lossy().into_owned();
        let no_command = build_restart_plan(&proc(Vec::new(), Some(cwd.clone()))).unwrap_err();
        assert!(no_command.contains("command line"), "{no_command}");
        let no_cwd = build_restart_plan(&proc(vec!["sh".into()], None)).unwrap_err();
        assert!(no_cwd.contains("working directory"), "{no_cwd}");
        let missing = build_restart_plan(&proc(
            vec!["sh".into()],
            Some(dir.path().join("missing").to_string_lossy().into_owned()),
        ))
        .unwrap_err();
        assert!(missing.contains("no longer exists"), "{missing}");
    }

    #[test]
    fn rejects_executable_missing_from_restart_path_before_killing() {
        let dir = tempfile::tempdir().unwrap();
        let process = proc(
            vec!["sweeper-definitely-missing".into()],
            Some(dir.path().to_string_lossy().into_owned()),
        );
        let err = build_restart_plan(&process).unwrap_err();
        assert!(err.contains("not available on the restart PATH"), "{err}");
    }

    #[test]
    fn skips_path_candidate_current_user_cannot_execute() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first");
        let second = dir.path().join("second");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        for directory in [&first, &second] {
            let executable = directory.join("sweeper-custom-dev");
            std::fs::write(&executable, "#!/bin/sh\nexit 0\n").unwrap();
        }
        let mut denied_permissions = first
            .join("sweeper-custom-dev")
            .metadata()
            .unwrap()
            .permissions();
        denied_permissions.set_mode(0o011);
        std::fs::set_permissions(first.join("sweeper-custom-dev"), denied_permissions).unwrap();
        let mut allowed_permissions = second
            .join("sweeper-custom-dev")
            .metadata()
            .unwrap()
            .permissions();
        allowed_permissions.set_mode(0o755);
        std::fs::set_permissions(second.join("sweeper-custom-dev"), allowed_permissions).unwrap();
        let path = OsString::from(format!("PATH={}:{}", first.display(), second.display()));
        let environment = vec![split_environment_entry(&path).unwrap()];
        let resolved = resolve_restart_program(
            "sweeper-custom-dev",
            &dir.path().to_string_lossy(),
            &environment,
        )
        .unwrap();
        assert_eq!(resolved, second.join("sweeper-custom-dev"));
    }

    #[test]
    fn resolves_executable_with_captured_process_path() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let executable = bin.join("sweeper-custom-dev");
        std::fs::write(&executable, "#!/bin/sh\nexit 0\n").unwrap();
        let mut permissions = executable.metadata().unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&executable, permissions).unwrap();
        let path = OsString::from(format!("PATH={}", bin.display()));
        let environment = vec![split_environment_entry(&path).unwrap()];
        let resolved = resolve_restart_program(
            "sweeper-custom-dev",
            &dir.path().to_string_lossy(),
            &environment,
        )
        .unwrap();
        assert_eq!(resolved, executable);
    }

    #[test]
    fn captures_current_process_environment() {
        let environment = capture_process_environment(std::process::id());
        assert!(
            environment.iter().any(|(key, _)| key.as_bytes() == b"PATH"),
            "expected PATH in captured environment"
        );
    }

    #[test]
    fn normal_flow_kills_waits_and_spawns() {
        let dir = tempfile::tempdir().unwrap();
        let process = proc(
            vec!["sh".into(), "-c".into(), "sleep 60".into()],
            Some(dir.path().to_string_lossy().into_owned()),
        );
        let plan = build_restart_plan(&process).unwrap();
        let events = Rc::new(RefCell::new(Vec::new()));
        let kill_events = Rc::clone(&events);
        let wait_events = Rc::clone(&events);
        let spawn_events = Rc::clone(&events);
        let execution = execute_restart_plan(
            &plan,
            false,
            false,
            |_| Ok(true),
            move |_, _| {
                kill_events.borrow_mut().push("kill");
                Ok(KillOutcome::Terminated)
            },
            move |_| {
                wait_events.borrow_mut().push("wait");
                Ok(())
            },
            move |_| {
                spawn_events.borrow_mut().push("spawn");
                Ok(456)
            },
        )
        .unwrap();
        assert_eq!(execution.status, RestartStatus::Restarted);
        assert_eq!(execution.new_pid, Some(456));
        assert_eq!(events.borrow().as_slice(), ["kill", "wait", "spawn"]);
    }

    #[test]
    fn cancellation_happens_before_kill() {
        let dir = tempfile::tempdir().unwrap();
        let process = proc(
            vec!["sh".into()],
            Some(dir.path().to_string_lossy().into_owned()),
        );
        let plan = build_restart_plan(&process).unwrap();
        let execution = execute_restart_plan(
            &plan,
            false,
            false,
            |_| Ok(false),
            |_, _| panic!("must not kill after cancellation"),
            |_| panic!("must not wait after cancellation"),
            |_| panic!("must not spawn after cancellation"),
        )
        .unwrap();
        assert_eq!(execution.status, RestartStatus::Cancelled);
    }

    #[test]
    fn dry_run_happens_before_confirmation_and_kill() {
        let dir = tempfile::tempdir().unwrap();
        let process = proc(
            vec!["sh".into()],
            Some(dir.path().to_string_lossy().into_owned()),
        );
        let plan = build_restart_plan(&process).unwrap();
        let execution = execute_restart_plan(
            &plan,
            true,
            false,
            |_| panic!("must not confirm during dry run"),
            |_, _| panic!("must not kill during dry run"),
            |_| panic!("must not wait during dry run"),
            |_| panic!("must not spawn during dry run"),
        )
        .unwrap();
        assert_eq!(execution.status, RestartStatus::DryRun);
    }

    #[test]
    fn port_wait_times_out() {
        let err =
            wait_for_ports_free_with(&[3000], |_| Ok(vec![123]), 3, Duration::ZERO).unwrap_err();
        assert!(err.to_string().contains("timed out"), "{err}");
        assert!(err.to_string().contains(":3000"), "{err}");
    }

    #[test]
    fn restart_failure_after_kill_says_process_was_killed() {
        let dir = tempfile::tempdir().unwrap();
        let process = proc(
            vec!["sh".into()],
            Some(dir.path().to_string_lossy().into_owned()),
        );
        let plan = build_restart_plan(&process).unwrap();
        let execution = execute_restart_plan(
            &plan,
            false,
            false,
            |_| Ok(true),
            |_, _| Ok(KillOutcome::Terminated),
            |_| anyhow::bail!("timed out waiting for port :3000 to be free"),
            |_| panic!("must not spawn after wait failure"),
        )
        .unwrap();
        assert_eq!(execution.status, RestartStatus::RestartFailed);
        assert!(execution
            .error
            .as_deref()
            .unwrap()
            .contains("process was killed"));
    }

    #[test]
    fn selection_requires_exactly_one_process() {
        let one = parse_selection("2", 3, ParseHigh::None).unwrap();
        assert_eq!(one, vec![1]);
        assert_eq!(parse_selection("q", 3, ParseHigh::None), Some(vec![]));
        assert_ne!(parse_selection("1,2", 3, ParseHigh::None).unwrap().len(), 1);
    }

    #[test]
    fn shared_reader_preserves_confirmation_after_selection() {
        let mut input = std::io::Cursor::new(&b"1\ny\n"[..]);
        let mut first = String::new();
        input.read_line(&mut first).unwrap();
        assert_eq!(first, "1\n");
        assert!(confirm_read("Restart?", false, true, &mut input).unwrap());
    }

    #[test]
    fn relative_executable_resolves_against_original_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().to_string_lossy().into_owned();
        std::fs::create_dir_all(dir.path().join("bin")).unwrap();
        let executable = dir.path().join("bin/dev");
        std::fs::write(&executable, "#!/bin/sh\nexit 0\n").unwrap();
        let mut permissions = executable.metadata().unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&executable, permissions).unwrap();
        let process = proc(vec!["./bin/dev".into()], Some(cwd.clone()));
        let plan = build_restart_plan(&process).unwrap();
        assert_eq!(plan.program, Path::new(&cwd).join("./bin/dev"));
    }

    #[test]
    fn shell_join_quotes_spaces() {
        assert_eq!(
            shell_join(&["node".into(), "my app.js".into()]),
            "node 'my app.js'"
        );
    }
}
