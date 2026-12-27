use std::net::TcpListener;
use std::process::Command;

fn run_sw(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_sw"))
        .args(args)
        .output()
        .expect("run sw")
}

#[test]
fn restart_dry_run_json_plans_without_signalling() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind test listener");
    let port = listener.local_addr().unwrap().port().to_string();
    let target = format!(":{port}");
    let output = run_sw(&["restart", &target, "--dry-run", "--json"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "status {:?}\nstdout:\n{stdout}\nstderr:\n{stderr}",
        output.status.code()
    );
    let json: serde_json::Value = serde_json::from_str(&stdout).expect("valid json");
    assert_eq!(json["query"], target);
    assert_eq!(json["kind"], "port");
    assert_eq!(json["status"], "dry_run");
    assert_eq!(json["pid"], std::process::id());
    assert!(json["command"].as_str().is_some_and(|s| !s.is_empty()));
    assert!(json["cwd"].as_str().is_some_and(|s| !s.is_empty()));
    assert!(json["ports"]
        .as_array()
        .unwrap()
        .contains(&serde_json::json!(port.parse::<u16>().unwrap())));
    drop(listener);
}

#[test]
fn restart_no_match_exits_one() {
    let output = run_sw(&[
        "restart",
        "definitely-no-such-restart-project-xyz",
        "--dry-run",
    ]);
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("No restartable process"));
}

#[test]
fn restart_invalid_target_is_usage_error() {
    for target in [":notaport", "123"] {
        let output = run_sw(&["restart", target, "--dry-run"]);
        assert_eq!(output.status.code(), Some(2), "target {target}");
    }
}
