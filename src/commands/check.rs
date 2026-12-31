use std::collections::HashMap;
use std::path::Path;

use crate::config::{load_config_from_path, CheckConfig};
use crate::exit_code;
use crate::json_output::{emit_json, CheckListener, PortCheck};
use crate::process::{list::list_processes, ports::observe_ports};
use crate::sanitize::sanitize_cli;

fn load_rules() -> Result<CheckConfig, String> {
    let loaded = load_config_from_path(Path::new(".sweeper.toml"));
    if let Some(error) = loaded.parse_error {
        return Err(error);
    }
    loaded.config.check.validate()?;
    Ok(loaded.config.check)
}

fn evaluate(config: &CheckConfig) -> anyhow::Result<Vec<PortCheck>> {
    let ports: Vec<_> = config.free.iter().chain(&config.listen).copied().collect();
    let observed = observe_ports(&ports)?;
    let names: HashMap<_, _> = list_processes()
        .into_iter()
        .map(|p| (p.pid, p.name))
        .collect();
    let mut checks = vec![];
    for (expected, targets) in [("free", &config.free), ("listen", &config.listen)] {
        for &port in targets {
            let pids = &observed[&port];
            let actual = if pids.is_empty() { "free" } else { "listen" };
            let listeners = pids
                .iter()
                .map(|&pid| CheckListener {
                    pid,
                    process: pid.and_then(|id| names.get(&id).cloned()),
                })
                .collect();
            checks.push(PortCheck {
                port,
                expected,
                actual,
                passed: expected == actual,
                listeners,
            });
        }
    }
    Ok(checks)
}

fn failure(json: bool, code: u8, message: String) -> anyhow::Result<()> {
    if json {
        emit_json(&serde_json::json!({"passed":false, "error":message, "exit_code":code}))?;
    } else {
        eprintln!("{}", sanitize_cli(&message));
    }
    exit_code::finish(code)
}

pub fn run_check(json: bool) -> anyhow::Result<()> {
    let config = match load_rules() {
        Ok(config) => config,
        Err(err) => return failure(json, exit_code::USAGE, format!(".sweeper.toml: {err}")),
    };
    let checks = match evaluate(&config) {
        Ok(checks) => checks,
        Err(err) => {
            return failure(
                json,
                exit_code::INCOMPLETE,
                format!("port lookup failed: {err}"),
            )
        }
    };
    let passed = checks.iter().all(|check| check.passed);
    if json {
        emit_json(&serde_json::json!({"passed":passed, "checks":checks}))?;
    } else {
        for check in checks {
            let status = if check.passed { "PASS" } else { "FAIL" };
            print!(
                "{status} :{} expected {} actual {}",
                check.port, check.expected, check.actual
            );
            for listener in check.listeners {
                let name = sanitize_cli(listener.process.as_deref().unwrap_or("?"));
                let pid = listener.pid.map_or_else(|| "?".into(), |id| id.to_string());
                print!("  {name} (PID {pid})");
            }
            println!();
        }
    }
    if passed {
        Ok(())
    } else {
        exit_code::no_match()
    }
}
