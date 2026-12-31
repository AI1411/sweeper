use std::{fs, net::TcpListener, process::Command};

fn check(text: Option<&str>, code: i32) -> serde_json::Value {
    let dir = tempfile::tempdir().unwrap();
    if let Some(config) = text {
        fs::write(dir.path().join(".sweeper.toml"), config).unwrap();
    }
    let result = Command::new(env!("CARGO_BIN_EXE_sw"))
        .current_dir(dir.path())
        .args(["check", "--json"])
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(code), "{result:?}");
    serde_json::from_slice(&result.stdout).unwrap()
}

#[test]
fn evaluates_all_requirements_and_reports_conflicts() {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let listen = server.local_addr().unwrap().port();
    let free = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let rules = |a, b| format!("[clean]\nnever_stale=true\n[check]\nfree=[{a}]\nlisten=[{b}]");
    assert_eq!(check(Some(&rules(free, listen)), 0)["passed"], true);
    let result = check(Some(&rules(listen, free)), 1);
    assert_eq!(result["passed"], false);
    let rows = result["checks"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["actual"], "listen");
    assert!(rows[0]["listeners"]
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p["pid"] == std::process::id()));
    assert_eq!(rows[1]["actual"], "free");
    assert_eq!(rows[1]["passed"], false);
}

#[test]
fn invalid_or_missing_rules_never_pass() {
    for text in [
        None,
        Some("[check]"),
        Some("[check]\nfree=[0]"),
        Some("[check]\nlisten=[65536]"),
        Some("[check]\nlisten=[3000]\nfree=[3000]"),
        Some("[check"),
    ] {
        let result = check(text, 2);
        assert_eq!(result["passed"], false);
        assert!(result["error"].as_str().unwrap().contains(".sweeper.toml"));
    }
}
