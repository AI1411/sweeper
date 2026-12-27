use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

static CLEAN_RULE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct ChildCleanup(u32);

impl Drop for ChildCleanup {
    fn drop(&mut self) {
        let _ = Command::new("kill")
            .arg("-TERM")
            .arg(self.0.to_string())
            .output();
    }
}

fn project_fixture(config: &str) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().expect("tempdir");
    let project = dir.path().join("repo");
    std::fs::create_dir_all(&project).expect("project");
    std::fs::write(project.join("package.json"), "{}").expect("package");
    std::fs::write(project.join(".sweeper.toml"), config).expect("config");
    (dir, project)
}

fn spawn_orphan_node(project: &Path) -> (u32, ChildCleanup) {
    let script = format!(
        "mkdir -p '{}/node_modules/.bin'; printf '#!/bin/sh\\nsleep 30\\n' > '{}/node_modules/.bin/vite'; chmod +x '{}/node_modules/.bin/vite'; cd '{}'; ./node_modules/.bin/vite dev >/dev/null 2>&1 & echo $!",
        project.display(),
        project.display(),
        project.display(),
        project.display()
    );
    let output = Command::new("sh")
        .arg("-c")
        .arg(script)
        .output()
        .expect("spawn orphan");
    assert!(output.status.success());
    let pid = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse::<u32>()
        .expect("child pid");
    (pid, ChildCleanup(pid))
}

fn wait_for_orphan(pid: u32) {
    for _ in 0..30 {
        let output = Command::new("ps")
            .args(["-o", "ppid=", "-p", &pid.to_string()])
            .output()
            .expect("ps");
        if String::from_utf8_lossy(&output.stdout).trim() == "1" {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    panic!("child did not become an orphan");
}

fn run_clean_json(home: &Path, extra_args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_sw"))
        .arg("clean")
        .args(extra_args)
        .arg("--json")
        .env("HOME", home)
        .env_remove("SWEEPER_CLEAN_EXCLUDE")
        .env_remove("SWEEPER_CLEAN_HIGH_ONLY")
        .output()
        .expect("run sw")
}

fn clean_json(output: &std::process::Output) -> Value {
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_str(&String::from_utf8_lossy(&output.stdout)).expect("valid json")
}

#[test]
fn project_rule_excludes_orphan_candidate_and_reports_reason_json() {
    let _lock = CLEAN_RULE_TEST_LOCK.lock().unwrap();
    let (home, project) = project_fixture(
        "[[clean.project_rules]]\nproject = \"repo\"\nexclude_commands = [\"vite\"]\n",
    );
    let (pid, _cleanup) = spawn_orphan_node(&project);
    wait_for_orphan(pid);
    let output = run_clean_json(home.path(), &[]);
    let json = clean_json(&output);
    assert!(!json["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .any(|candidate| candidate["pid"] == pid));
    let decisions = json["rule_decisions"].as_array().unwrap();
    assert!(decisions.iter().any(|decision| {
        decision["pid"] == pid
            && decision["action"] == "excluded_command"
            && decision["detail"] == "'vite'"
            && decision["source"]
                .as_str()
                .unwrap()
                .ends_with(".sweeper.toml")
    }));
}

#[test]
fn json_candidate_includes_applied_scalar_rule() {
    let _lock = CLEAN_RULE_TEST_LOCK.lock().unwrap();
    let (home, project) =
        project_fixture("[[clean.project_rules]]\nproject = \"repo\"\nstale_after_minutes = 360\n");
    let (pid, _cleanup) = spawn_orphan_node(&project);
    wait_for_orphan(pid);
    let output = run_clean_json(home.path(), &[]);
    let json = clean_json(&output);
    let candidate = json["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .find(|candidate| candidate["pid"] == pid)
        .expect("orphan candidate");
    assert!(candidate["applied_rules"]
        .as_array()
        .unwrap()
        .iter()
        .any(|rule| rule.as_str().unwrap().contains("stale_after_minutes 360")));
}

#[test]
fn invalid_project_config_is_a_clear_error() {
    let _lock = CLEAN_RULE_TEST_LOCK.lock().unwrap();
    let (home, project) = project_fixture("[clean\n");
    let (_pid, _cleanup) = spawn_orphan_node(&project);
    let output = run_clean_json(home.path(), &[]);
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("invalid project config"));
    assert!(stderr.contains(".sweeper.toml"));
    assert!(stderr.contains("no processes were evaluated or killed"));
}

#[test]
fn explain_rules_prints_exclusion_decision() {
    let _lock = CLEAN_RULE_TEST_LOCK.lock().unwrap();
    let (home, project) = project_fixture(
        "[[clean.project_rules]]\nproject = \"repo\"\nexclude_commands = [\"vite\"]\n",
    );
    let (pid, _cleanup) = spawn_orphan_node(&project);
    wait_for_orphan(pid);
    let output = Command::new(env!("CARGO_BIN_EXE_sw"))
        .args(["clean", "--explain-rules", "--dry-run"])
        .env("HOME", home.path())
        .env("NO_COLOR", "1")
        .env_remove("SWEEPER_CLEAN_EXCLUDE")
        .env_remove("SWEEPER_CLEAN_HIGH_ONLY")
        .output()
        .expect("run sw");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Clean rule decisions"));
    assert!(stdout.contains(&format!("pid {pid}")));
    assert!(stdout.contains("excluded_command 'vite'"));
}

#[test]
fn workspace_root_rule_matches_nested_package_process() {
    let _lock = CLEAN_RULE_TEST_LOCK.lock().unwrap();
    let home = tempfile::tempdir().expect("home");
    let root = home.path().join("my-monorepo");
    let package = root.join("api");
    let nested = package.join("src");
    std::fs::create_dir_all(&nested).expect("nested");
    std::fs::write(root.join("pnpm-workspace.yaml"), "packages:\n  - api\n").expect("workspace");
    std::fs::write(root.join("package.json"), r#"{"name":"my-monorepo"}"#).expect("root package");
    std::fs::write(package.join("package.json"), "{}").expect("package");
    std::fs::write(
        root.join(".sweeper.toml"),
        "[[clean.project_rules]]\nproject = \"my-monorepo/api\"\nexclude_commands = [\"vite\"]\n",
    )
    .expect("config");
    let (pid, _cleanup) = spawn_orphan_node(&nested);
    wait_for_orphan(pid);
    let output = Command::new(env!("CARGO_BIN_EXE_sw"))
        .args(["clean", "--json"])
        .env("HOME", home.path())
        .env_remove("SWEEPER_CLEAN_EXCLUDE")
        .env_remove("SWEEPER_CLEAN_HIGH_ONLY")
        .output()
        .expect("run sw");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: Value = serde_json::from_slice(&output.stdout).expect("json");
    assert!(!json["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .any(|candidate| candidate["pid"] == pid));
    let decision = json["rule_decisions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|decision| decision["pid"] == pid)
        .expect("workspace rule decision");
    assert_eq!(decision["project"], "my-monorepo/api");
}

#[test]
fn explain_reflects_project_rule_exclusion() {
    let _lock = CLEAN_RULE_TEST_LOCK.lock().unwrap();
    let (home, project) = project_fixture(
        "[[clean.project_rules]]\nproject = \"repo\"\nexclude_commands = [\"vite\"]\n",
    );
    let (pid, _cleanup) = spawn_orphan_node(&project);
    wait_for_orphan(pid);
    let output = Command::new(env!("CARGO_BIN_EXE_sw"))
        .args(["explain", &pid.to_string()])
        .env("HOME", home.path())
        .env("NO_COLOR", "1")
        .output()
        .expect("run sw explain");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("not a current clean candidate"));
}

#[test]
fn explain_ignores_malformed_config_from_unrelated_process() {
    let _lock = CLEAN_RULE_TEST_LOCK.lock().unwrap();
    let home = tempfile::tempdir().expect("home");
    let bad = home.path().join("bad");
    let good = home.path().join("good");
    for project in [&bad, &good] {
        std::fs::create_dir_all(project).expect("project");
        std::fs::write(project.join("package.json"), "{}").expect("package");
    }
    std::fs::write(bad.join(".sweeper.toml"), "[clean\n").expect("bad config");
    let (_bad_pid, _bad_cleanup) = spawn_orphan_node(&bad);
    let (good_pid, _good_cleanup) = spawn_orphan_node(&good);
    wait_for_orphan(good_pid);
    let output = Command::new(env!("CARGO_BIN_EXE_sw"))
        .args(["explain", &good_pid.to_string()])
        .env("HOME", home.path())
        .env("NO_COLOR", "1")
        .output()
        .expect("run sw explain");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains(&format!("pid {good_pid}")));
}
