use std::io::BufRead;
use std::os::unix::process::CommandExt;
use std::thread;
use std::time::Duration;

use crate::kill_flow::{self, ForcePrompt, KillUi, PlannedKill};
use crate::process::kill::KillOutcome;
use crate::process::ports::{clear_port_cache, pids_for_port};
use crate::process::ProcessInfo;

use super::plan::RestartPlan;

const PORT_WAIT_ATTEMPTS: usize = 50;
const PORT_WAIT_INTERVAL: Duration = Duration::from_millis(200);
const STARTUP_CHECK_INTERVAL: Duration = Duration::from_millis(100);
const STARTUP_CHECK_ATTEMPTS: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RestartStatus {
    DryRun,
    Cancelled,
    Restarted,
    KillFailed,
    RestartFailed,
    Unrestartable,
}

impl RestartStatus {
    pub(super) fn as_str(self) -> &'static str {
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
pub(super) struct RestartExecution {
    pub(super) status: RestartStatus,
    pub(super) kill_outcome: Option<KillOutcome>,
    pub(super) new_pid: Option<u32>,
    pub(super) error: Option<String>,
}

impl RestartExecution {
    pub(super) fn simple(status: RestartStatus) -> Self {
        Self {
            status,
            kill_outcome: None,
            new_pid: None,
            error: None,
        }
    }
}

pub(super) fn execute_restart_plan(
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

pub(super) fn kill_outcome_success(outcome: KillOutcome) -> bool {
    matches!(
        outcome,
        KillOutcome::Terminated | KillOutcome::ForceKilled | KillOutcome::AlreadyExited
    )
}

pub(super) struct RestartKillUi<'a> {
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

pub(super) fn kill_for_restart(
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

pub(super) fn wait_for_ports_free(ports: &[u16]) -> anyhow::Result<()> {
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

pub(super) fn wait_for_ports_free_with(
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

pub(super) fn spawn_restart(plan: &RestartPlan) -> anyhow::Result<u32> {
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

pub(super) fn ensure_process_stays_running(child: &mut std::process::Child) -> anyhow::Result<()> {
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
