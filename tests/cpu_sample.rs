use std::process::{Command, Stdio};
use std::time::Instant;

use sweeper::process::list::{list_processes, list_processes_with_cpu};

/// A tight shell loop. `sh` is running before either sample, so the second
/// refresh has a real CPU delta instead of a first sighting.
struct BusyLoop {
    child: std::process::Child,
}

impl BusyLoop {
    fn spawn() -> Self {
        let child = Command::new("sh")
            .arg("-c")
            .arg("while :; do :; done")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn busy loop");
        Self { child }
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }
}

impl Drop for BusyLoop {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn cpu_of(procs: &[sweeper::process::ProcessInfo], pid: u32) -> f32 {
    procs
        .iter()
        .find(|p| p.pid == pid)
        .unwrap_or_else(|| panic!("pid {pid} missing from process list"))
        .cpu
}

/// One sample has no interval, so CPU stays unset. Two samples at least
/// `MINIMUM_CPU_UPDATE_INTERVAL` apart report the busy child.
#[test]
fn busy_child_cpu_needs_a_sample_interval() {
    let busy = BusyLoop::spawn();
    let pid = busy.pid();

    let quick = list_processes();
    assert_eq!(
        cpu_of(&quick, pid),
        0.0,
        "listing without a CPU sample must not invent usage"
    );

    let measured_started = Instant::now();
    let measured = list_processes_with_cpu();
    let measured_elapsed = measured_started.elapsed();
    let cpu = cpu_of(&measured, pid);
    assert!(
        measured_elapsed >= sysinfo::MINIMUM_CPU_UPDATE_INTERVAL,
        "CPU sampling waited only {measured_elapsed:?}"
    );
    assert!(cpu > 10.0, "busy-loop child pid {pid} reported {cpu}% CPU");
}

fn run_sw(args: &[&str]) -> (u32, std::process::Output) {
    let child = Command::new(env!("CARGO_BIN_EXE_sw"))
        .args(args)
        .env("NO_COLOR", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn sw");
    let pid = child.id();
    let output = child.wait_with_output().expect("wait sw");
    (pid, output)
}

fn cpu_section(stdout: &str) -> &str {
    let after = stdout
        .split_once("CPU")
        .map(|(_, rest)| rest)
        .unwrap_or(stdout);
    after.split("MEMORY").next().unwrap_or(after)
}

#[test]
fn top_dry_run_prints_cpu_percentage_and_omits_itself() {
    let (pid, output) = run_sw(&["top", "--dry-run"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "sw top --dry-run failed\nstdout={stdout}\nstderr={stderr}"
    );

    let section = cpu_section(&stdout);
    let mut leaders = 0;
    for line in section.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let rank = trimmed
            .split_once('.')
            .and_then(|(n, _)| n.parse::<usize>().ok());
        if rank.is_none() {
            continue;
        }
        leaders += 1;
        assert!(
            trimmed.contains('%'),
            "CPU leader is missing a percentage: {trimmed}\n{stdout}"
        );
        assert!(
            !trimmed.split_whitespace().any(|tok| tok == pid.to_string()),
            "sw pid {pid} should be excluded from top\n{trimmed}"
        );
    }
    assert!(leaders > 0, "CPU section had no leaders\n{stdout}");
}

#[test]
fn top_json_omits_the_sw_process() {
    let (pid, output) = run_sw(&["top", "--json"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "sw top --json failed\nstdout={stdout}\nstderr={stderr}"
    );
    let parsed: serde_json::Value = serde_json::from_str(&stdout).expect("top json");
    for section in ["cpu", "memory"] {
        let rows = parsed[section]
            .as_array()
            .unwrap_or_else(|| panic!("missing {section}"));
        assert!(!rows.is_empty(), "{section} leaders empty\n{stdout}");
        for row in rows {
            assert_ne!(
                row["pid"].as_u64(),
                Some(u64::from(pid)),
                "sw pid {pid} listed under {section}\n{stdout}"
            );
            assert!(row["cpu"].is_number(), "missing cpu field: {row}");
        }
    }
}
