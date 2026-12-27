use std::process::Command;

fn run_sw(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_sw"))
        .args(args)
        .output()
        .expect("run sw")
}

#[test]
fn explain_current_process_json() {
    let pid = std::process::id().to_string();
    let output = run_sw(&["explain", &pid, "--json"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "status {:?}\nstdout:\n{stdout}\nstderr:\n{stderr}",
        output.status.code()
    );
    let json: serde_json::Value = serde_json::from_str(&stdout).expect("valid json");
    assert_eq!(json["query"], pid);
    assert_eq!(json["kind"], "pid");
    assert_eq!(json["processes"][0]["pid"], std::process::id());
    assert!(json["processes"][0]["name"].is_string());
    assert!(json["processes"][0]["safety"].is_object());
    assert!(json["processes"][0]["parent_chain"].is_array());
}

#[test]
fn explain_current_process_text_is_read_only_context() {
    let pid = std::process::id().to_string();
    let output = run_sw(&["explain", &pid]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "stdout:\n{stdout}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    for expected in [
        "pid", "parent", "ports", "cpu", "memory", "age", "safety", "clean",
    ] {
        assert!(stdout.contains(expected), "missing {expected} in\n{stdout}");
    }
    assert!(!stdout.contains("Kill all"), "{stdout}");
}

#[test]
fn explain_no_match_exits_one() {
    let output = run_sw(&["explain", "definitely-no-such-sweeper-project-xyz"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("No process or project"));
}

#[test]
fn explain_invalid_port_is_usage_error() {
    let output = run_sw(&["explain", ":notaport"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("invalid port target"));
}
