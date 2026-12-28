use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use crate::process::ProcessInfo;

#[derive(Debug, Clone)]
pub struct RestartPlan {
    pub(super) process: ProcessInfo,
    pub(super) argv: Vec<String>,
    pub(super) command: String,
    pub(super) cwd: String,
    pub(super) program: PathBuf,
    pub(super) environment: Vec<(OsString, OsString)>,
}

impl RestartPlan {
    pub(super) fn pid(&self) -> u32 {
        self.process.pid
    }
}

pub(super) fn build_restart_plan(process: &ProcessInfo) -> Result<RestartPlan, String> {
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

pub(super) fn capture_process_environment(pid: u32) -> Vec<(OsString, OsString)> {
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

pub(super) fn split_environment_entry(entry: &OsStr) -> Option<(OsString, OsString)> {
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

pub(super) fn environment_value<'a>(
    environment: &'a [(OsString, OsString)],
    key: &str,
) -> Option<&'a OsStr> {
    environment
        .iter()
        .find(|(name, _)| name.as_bytes() == key.as_bytes())
        .map(|(_, value)| value.as_os_str())
}

pub(super) fn resolve_restart_program(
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

pub(super) fn is_executable_file(path: &Path) -> bool {
    path.is_file() && nix::unistd::access(path, nix::unistd::AccessFlags::X_OK).is_ok()
}

pub(super) fn shell_join(argv: &[String]) -> String {
    argv.iter()
        .map(|arg| shell_quote(arg))
        .collect::<Vec<_>>()
        .join(" ")
}

pub(super) fn shell_quote(value: &str) -> String {
    if !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "@%_+=:,./-".contains(c))
    {
        return value.to_string();
    }
    format!("'{}'", value.replace('\'', "'\\''"))
}
