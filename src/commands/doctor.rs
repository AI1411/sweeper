use std::path::Path;

use serde::Serialize;

use crate::external::{self, Resolution, Tool};
use crate::history::history_path;
use crate::json_output::emit_json;
use crate::process::ports_native;
use crate::process::protect::protect_config_path;
use crate::style;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckStatus {
    Pass,
    Warn,
    Fail,
}

#[derive(Debug, Clone, Serialize)]
pub struct DiagnosticCheck {
    pub name: String,
    pub status: CheckStatus,
    pub message: String,
}

#[derive(Debug, Serialize)]
struct DoctorJson {
    checks: Vec<DiagnosticCheck>,
}

pub fn run_doctor(json: bool) -> anyhow::Result<()> {
    let checks = collect_checks();
    let failures = checks
        .iter()
        .filter(|c| c.status == CheckStatus::Fail)
        .count();
    let warnings = checks
        .iter()
        .filter(|c| c.status == CheckStatus::Warn)
        .count();

    if json {
        emit_json(&DoctorJson { checks })?;
    } else {
        println!("{}\n", style::header("Sweeper doctor"));
        for check in &checks {
            let icon = match check.status {
                CheckStatus::Pass => style::success("✓"),
                CheckStatus::Warn => style::warn("⚠"),
                CheckStatus::Fail => style::error("✗"),
            };
            println!("  {}  {}  {}", icon, check.name, check.message);
        }
        println!();
        if failures == 0 && warnings == 0 {
            println!("{}", style::success("All checks passed"));
        } else {
            println!(
                "{} warning{}, {} failure{}",
                warnings,
                if warnings == 1 { "" } else { "s" },
                failures,
                if failures == 1 { "" } else { "s" }
            );
        }
    }

    if failures > 0 {
        std::process::exit(1);
    }
    Ok(())
}

pub fn collect_checks() -> Vec<DiagnosticCheck> {
    vec![
        check_binary(),
        check_native_ports(),
        check_lsof(),
        check_history_path(),
        check_protect_config(),
        check_user_config(),
        check_orb_cli(),
        check_docker_cli(),
        check_tty_color(),
    ]
}

fn check_binary() -> DiagnosticCheck {
    let version = env!("CARGO_PKG_VERSION");
    DiagnosticCheck {
        name: "sw binary".into(),
        status: CheckStatus::Pass,
        message: version.into(),
    }
}

fn check_native_ports() -> DiagnosticCheck {
    // Hold a listener open, then ask the native lookup (not the lsof fallback)
    // whether it can see this process. A static pass on `Ok` hid the macOS bug
    // where libproc returned an empty list.
    let probe = std::net::TcpListener::bind("127.0.0.1:0").ok();
    let probe_port = probe
        .as_ref()
        .and_then(|listener| listener.local_addr().ok())
        .map(|addr| addr.port());
    let pid = std::process::id();

    match ports_native::try_listening_ports() {
        None => DiagnosticCheck {
            name: "native port lookup".into(),
            status: CheckStatus::Warn,
            message: "unavailable on this platform; relies on lsof fallback".into(),
        },
        Some(Err(e)) => DiagnosticCheck {
            name: "native port lookup".into(),
            status: CheckStatus::Warn,
            message: format!("native lookup failed ({e}); lsof fallback may be used"),
        },
        Some(Ok(pairs)) => match probe_port {
            Some(port) if pairs.iter().any(|(p, proc)| *p == port && *proc == pid) => {
                DiagnosticCheck {
                    name: "native port lookup".into(),
                    status: CheckStatus::Pass,
                    message: format!(
                        "{}; self-check saw listener {port}",
                        native_port_message()
                    ),
                }
            }
            Some(port) => DiagnosticCheck {
                name: "native port lookup".into(),
                status: CheckStatus::Fail,
                message: format!(
                    "self-check did not see this process listening on {port}; lsof fallback may be used"
                ),
            },
            None => DiagnosticCheck {
                name: "native port lookup".into(),
                status: CheckStatus::Warn,
                message: "could not bind a port for the native lookup self-check".into(),
            },
        },
    }
}

fn native_port_message() -> String {
    #[cfg(target_os = "linux")]
    {
        "/proc/net/tcp".into()
    }
    #[cfg(target_os = "macos")]
    {
        "libproc".into()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        "available".into()
    }
}

fn check_lsof() -> DiagnosticCheck {
    match external::resolution(Tool::Lsof) {
        Resolution::Found(path) => DiagnosticCheck {
            name: "lsof fallback".into(),
            status: CheckStatus::Pass,
            message: path.display().to_string(),
        },
        Resolution::NotFound => DiagnosticCheck {
            name: "lsof fallback".into(),
            status: CheckStatus::Warn,
            message: "not found (fallback unavailable if native lookup fails)".into(),
        },
        Resolution::Refused(path) => DiagnosticCheck {
            name: "lsof fallback".into(),
            status: CheckStatus::Warn,
            message: format!(
                "refusing {} (user-writable directory); fallback unavailable",
                path.display()
            ),
        },
    }
}

fn check_history_path() -> DiagnosticCheck {
    match history_path() {
        Ok(path) => path_access_check("history writable", &path, true),
        Err(e) => DiagnosticCheck {
            name: "history writable".into(),
            status: CheckStatus::Fail,
            message: format!("cannot resolve history path: {e}"),
        },
    }
}

fn check_protect_config() -> DiagnosticCheck {
    let path = match protect_config_path() {
        Ok(path) => path,
        Err(err) => {
            return DiagnosticCheck {
                name: "protect config readable".into(),
                status: CheckStatus::Fail,
                message: format!("cannot resolve protect config path: {err}"),
            };
        }
    };
    if !path.exists() {
        return DiagnosticCheck {
            name: "protect config readable".into(),
            status: CheckStatus::Pass,
            message: format!("{} (optional file not present)", display_path(&path)),
        };
    }
    path_access_check("protect config readable", &path, false)
}

fn check_user_config() -> DiagnosticCheck {
    let loaded = crate::config::load_config();
    let display = display_path(&loaded.path);
    if let Some(err) = &loaded.parse_error {
        DiagnosticCheck {
            name: "user config".into(),
            status: CheckStatus::Warn,
            message: format!("{display} invalid: {err}"),
        }
    } else if loaded.path.exists() {
        DiagnosticCheck {
            name: "user config".into(),
            status: CheckStatus::Pass,
            message: display,
        }
    } else {
        DiagnosticCheck {
            name: "user config".into(),
            status: CheckStatus::Pass,
            message: format!("{display} (optional file not present)"),
        }
    }
}

fn path_access_check(name: &str, path: &Path, needs_write: bool) -> DiagnosticCheck {
    let display = display_path(path);
    if needs_write {
        if let Some(parent) = path.parent() {
            if std::fs::create_dir_all(parent).is_err() {
                return DiagnosticCheck {
                    name: name.into(),
                    status: CheckStatus::Fail,
                    message: format!("cannot create parent directory for {display}"),
                };
            }
        }
        match open_private(path) {
            Ok(()) => DiagnosticCheck {
                name: name.into(),
                status: CheckStatus::Pass,
                message: display,
            },
            Err(e) => DiagnosticCheck {
                name: name.into(),
                status: CheckStatus::Fail,
                message: format!("{display} not writable ({e})"),
            },
        }
    } else {
        match std::fs::read_to_string(path) {
            Ok(_) => DiagnosticCheck {
                name: name.into(),
                status: CheckStatus::Pass,
                message: display,
            },
            Err(e) => DiagnosticCheck {
                name: name.into(),
                status: CheckStatus::Fail,
                message: format!("{display} not readable ({e})"),
            },
        }
    }
}

fn open_private(path: &Path) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

fn check_orb_cli() -> DiagnosticCheck {
    cli_from_resolution("orb CLI", "orb", external::resolution(Tool::Orb))
}

fn check_docker_cli() -> DiagnosticCheck {
    cli_from_resolution("docker CLI", "docker", external::resolution(Tool::Docker))
}

fn cli_from_resolution(name: &str, bin: &str, resolution: &Resolution) -> DiagnosticCheck {
    match resolution {
        Resolution::Found(path) => DiagnosticCheck {
            name: name.into(),
            status: CheckStatus::Pass,
            message: path.display().to_string(),
        },
        Resolution::NotFound => DiagnosticCheck {
            name: name.into(),
            status: CheckStatus::Warn,
            message: format!("{bin} not on PATH (OrbStack/Docker features limited)"),
        },
        Resolution::Refused(path) => DiagnosticCheck {
            name: name.into(),
            status: CheckStatus::Warn,
            message: format!(
                "refusing {} (user-writable directory); {bin} features limited",
                path.display()
            ),
        },
    }
}

fn check_tty_color() -> DiagnosticCheck {
    let tty = atty::is(atty::Stream::Stdout);
    if tty {
        DiagnosticCheck {
            name: "stdout TTY".into(),
            status: CheckStatus::Pass,
            message: "terminal detected; colors enabled unless NO_COLOR is set".into(),
        }
    } else {
        DiagnosticCheck {
            name: "stdout TTY".into(),
            status: CheckStatus::Warn,
            message: "stdout is not a terminal; colors disabled for scripting".into(),
        }
    }
}

fn display_path(path: &Path) -> String {
    if let Ok(home) = std::env::var("HOME") {
        let home_path = Path::new(&home);
        if let Ok(stripped) = path.strip_prefix(home_path) {
            return format!("~/{}", stripped.display());
        }
    }
    path.display().to_string()
}

mod atty {
    pub enum Stream {
        Stdout,
    }

    pub fn is(stream: Stream) -> bool {
        match stream {
            Stream::Stdout => std::io::IsTerminal::is_terminal(&std::io::stdout()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn collect_checks_non_empty() {
        let checks = collect_checks();
        assert!(checks.len() >= 7);
        assert!(checks.iter().any(|c| c.name == "sw binary"));
        assert!(checks.iter().any(|c| c.name == "user config"));
    }

    #[test]
    fn binary_check_passes() {
        let check = check_binary();
        assert_eq!(check.status, CheckStatus::Pass);
        assert!(!check.message.is_empty());
    }

    #[test]
    fn docker_and_orb_checks_print_the_resolved_path() {
        let docker = cli_from_resolution(
            "docker CLI",
            "docker",
            &Resolution::Found(PathBuf::from("/usr/bin/docker")),
        );
        assert_eq!(docker.status, CheckStatus::Pass);
        assert_eq!(docker.message, "/usr/bin/docker");

        let orb = cli_from_resolution(
            "orb CLI",
            "orb",
            &Resolution::Found(PathBuf::from("/usr/local/bin/orb")),
        );
        assert_eq!(orb.status, CheckStatus::Pass);
        assert_eq!(orb.message, "/usr/local/bin/orb");
    }

    #[test]
    fn cli_check_warns_when_the_tool_is_missing_or_refused() {
        let missing = cli_from_resolution("docker CLI", "docker", &Resolution::NotFound);
        assert_eq!(missing.status, CheckStatus::Warn);
        assert!(missing.message.contains("docker"));
        assert!(missing.message.contains("not on PATH"));

        let refused = cli_from_resolution(
            "orb CLI",
            "orb",
            &Resolution::Refused(PathBuf::from("/tmp/bin/orb")),
        );
        assert_eq!(refused.status, CheckStatus::Warn);
        assert!(refused.message.contains("/tmp/bin/orb"));
        assert!(refused.message.contains("user-writable"));
    }

    #[test]
    fn lsof_check_prints_an_absolute_path_when_resolved() {
        let check = check_lsof();
        if check.status == CheckStatus::Pass {
            assert!(Path::new(&check.message).is_absolute(), "{}", check.message);
        }
    }

    #[test]
    fn native_port_check_runs_listener_self_check() {
        let check = check_native_ports();
        assert_ne!(check.message, "libproc");
        assert_ne!(check.message, "/proc/net/tcp");
        match check.status {
            CheckStatus::Pass => {
                assert!(
                    check.message.contains("self-check saw listener"),
                    "{}",
                    check.message
                );
            }
            CheckStatus::Fail => {
                assert!(
                    check.message.contains("self-check did not see"),
                    "{}",
                    check.message
                );
            }
            CheckStatus::Warn => {
                assert!(!check.message.is_empty());
            }
        }
    }
}
