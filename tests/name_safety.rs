use std::collections::{HashMap, HashSet};
use std::process::{Command, Stdio};

use sweeper::process::list::list_processes;

fn run_sw(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_sw"))
        .args(args)
        .env("NO_COLOR", "1")
        .output()
        .expect("spawn sw")
}

fn assert_blank_query_usage(args: &[&str]) {
    let output = run_sw(args);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(2),
        "args {args:?} should exit 2\nstdout={stdout}\nstderr={stderr}"
    );
    let err = stderr.to_lowercase();
    assert!(
        err.contains("empty") || err.contains("whitespace"),
        "stderr should explain the blank query: {stderr}"
    );
    assert!(
        !stdout.contains("Found") && !stdout.contains("Kill all"),
        "blank query must not offer processes to kill\nstdout={stdout}"
    );
}

#[test]
fn blank_name_queries_exit_with_usage_error() {
    assert_blank_query_usage(&[""]);
    assert_blank_query_usage(&["", "--dry-run"]);
    assert_blank_query_usage(&["--dry-run", ""]);
    assert_blank_query_usage(&["   ", "--dry-run"]);
    assert_blank_query_usage(&["\t", "--dry-run"]);
    assert_blank_query_usage(&[" \n\t ", "--dry-run"]);
}

fn listed_pids(stdout: &str) -> Vec<u32> {
    let mut pids = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim_start();
        let Some((idx, rest)) = trimmed.split_once('.') else {
            continue;
        };
        if idx.is_empty() || !idx.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let rest = rest.trim_start();
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if let Ok(pid) = digits.parse::<u32>() {
            if !digits.is_empty() {
                pids.push(pid);
            }
        }
    }
    pids
}

fn ancestor_chain(start: u32) -> HashSet<u32> {
    let procs = list_processes();
    let parents: HashMap<u32, u32> = procs.iter().map(|p| (p.pid, p.ppid)).collect();
    let mut chain = HashSet::new();
    let mut pid = start;
    let mut steps = 0;
    while pid != 0 && chain.insert(pid) {
        steps += 1;
        if steps > procs.len().saturating_add(2) {
            break;
        }
        pid = parents.get(&pid).copied().unwrap_or(0);
    }
    chain
}

#[test]
fn name_search_does_not_list_self_or_ancestors() {
    let token = "zzqqxx_nomatch_self_172";
    let child = Command::new(env!("CARGO_BIN_EXE_sw"))
        .args([token, "--dry-run"])
        .env("NO_COLOR", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn sw");
    let sw_pid = child.id();
    let output = child.wait_with_output().expect("wait sw");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if stdout.contains("No processes matching") {
        assert_eq!(
            output.status.code(),
            Some(1),
            "a name with no match exits 1\nstdout={stdout}\nstderr={stderr}"
        );
    } else {
        assert!(
            output.status.success(),
            "name search failed\nstdout={stdout}\nstderr={stderr}"
        );
    }
    let listed = listed_pids(&stdout);
    let mut banned = ancestor_chain(std::process::id());
    banned.insert(sw_pid);
    for pid in &banned {
        assert!(
            !listed.contains(pid),
            "pid {pid} is sw or an ancestor and must not be a kill target\nlisted={listed:?}\nstdout={stdout}"
        );
    }
}
