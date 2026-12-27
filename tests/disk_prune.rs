use std::fs;
use std::process::Command;

fn write_mock_docker(dir: &tempfile::TempDir) -> std::path::PathBuf {
    let bin = dir.path().join("bin");
    fs::create_dir_all(&bin).unwrap();
    let docker = bin.join("docker");
    fs::write(&docker, include_str!("disk_prune_mock_docker.py")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = fs::metadata(&docker).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&docker, permissions).unwrap();
    }
    bin
}

fn run_sw(args: &[&str], bin: &std::path::Path, state: &std::path::Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_sw"))
        .args(args)
        .env("PATH", bin)
        .env("MOCK_DOCKER_STATE", state)
        .env("MOCK_DOCKER_LOG", state.join("invocations.log"))
        .output()
        .expect("run sw")
}

fn fixture() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let bin = write_mock_docker(&dir);
    let state = dir.path().join("state");
    (dir, bin, state)
}

fn invocations(state: &std::path::Path) -> String {
    fs::read_to_string(state.join("invocations.log")).unwrap_or_default()
}

#[test]
fn disk_prune_dry_run_json_excludes_volumes_by_default() {
    let (_dir, bin, state) = fixture();
    let output = run_sw(&["disk", "prune", "--dry-run", "--json"], &bin, &state);
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&output.stdout)).expect("valid json");
    assert_eq!(json["status"], "dry_run");
    let categories = json["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|candidate| candidate["category"].as_str().unwrap().to_string())
        .collect::<Vec<_>>();
    assert_eq!(
        categories,
        vec!["dangling_images", "build_cache", "stopped_containers"]
    );
    let candidates = json["candidates"].as_array().unwrap();
    assert_eq!(candidates[0]["target_count"], 1);
    assert_eq!(
        candidates[0]["estimated_reclaimable_bytes"],
        10 * 1024 * 1024
    );
    assert_eq!(candidates[0]["command"], "docker image prune -f");
    assert_eq!(candidates[1]["target_count"], 1);
    assert_eq!(candidates[1]["count_approximate"], true);
    assert_eq!(candidates[2]["target_count"], 1);
    assert_eq!(
        candidates[2]["estimated_reclaimable_bytes"],
        5 * 1024 * 1024
    );
    assert!(invocations(&state).is_empty());
}

#[test]
fn disk_prune_yes_json_prunes_default_categories_without_volumes() {
    let (_dir, bin, state) = fixture();
    let output = run_sw(&["disk", "prune", "--yes", "--json"], &bin, &state);
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&output.stdout)).expect("valid json");
    assert_eq!(json["status"], "completed");
    assert!(
        json["after_total_bytes"].as_u64().unwrap() < json["before_total_bytes"].as_u64().unwrap()
    );
    let calls = invocations(&state);
    assert!(calls.contains("image prune -f"));
    assert!(calls.contains("builder prune -f -a"));
    assert!(calls.contains("container prune -f"));
    assert!(!calls.contains("volume rm"));
}

#[test]
fn disk_prune_explicit_unused_volumes_prunes_only_volumes() {
    let (_dir, bin, state) = fixture();
    let output = run_sw(
        &["disk", "prune", "--unused-volumes", "--yes", "--json"],
        &bin,
        &state,
    );
    assert!(output.status.success());
    let json: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&output.stdout)).expect("valid json");
    let categories = json["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|candidate| candidate["category"].as_str().unwrap().to_string())
        .collect::<Vec<_>>();
    assert_eq!(categories, vec!["unused_volumes"]);
    assert_eq!(
        invocations(&state),
        "volume rm 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\n"
    );
    assert_eq!(json["candidates"][0]["target_count"], 1);
    assert_eq!(
        json["candidates"][0]["estimated_reclaimable_bytes"],
        10 * 1024 * 1024
    );
}

#[test]
fn disk_prune_json_without_yes_requires_confirmation() {
    let (_dir, bin, state) = fixture();
    let output = run_sw(&["disk", "prune", "--json"], &bin, &state);
    assert!(output.status.success());
    let json: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&output.stdout)).expect("valid json");
    assert_eq!(json["status"], "confirmation_required");
    assert!(invocations(&state).is_empty());
}

#[test]
fn disk_prune_dry_run_human_shows_counts_sizes_and_commands() {
    let (_dir, bin, state) = fixture();
    let output = run_sw(&["disk", "prune", "--dry-run"], &bin, &state);
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("dangling images"));
    assert!(stdout.contains("1 target"));
    assert!(stdout.contains("~10 MB"));
    assert!(stdout.contains("docker image prune -f"));
    assert!(stdout.contains("docker builder prune -f -a"));
    assert!(stdout.contains("docker container prune -f"));
    assert!(!stdout.contains("unused volumes"));
    assert!(invocations(&state).is_empty());
}

#[test]
fn disk_prune_docker_unavailable_does_not_modify_data() {
    let dir = tempfile::tempdir().unwrap();
    let empty_bin = dir.path().join("empty-bin");
    let state = dir.path().join("state");
    fs::create_dir_all(&empty_bin).unwrap();
    let output = run_sw(&["disk", "prune", "--yes", "--json"], &empty_bin, &state);
    assert_eq!(output.status.code(), Some(1));
    let json: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&output.stdout)).expect("valid json");
    assert_eq!(json["status"], "docker_unavailable");
    assert!(invocations(&state).is_empty());
}

#[test]
fn disk_prune_failed_category_is_incomplete() {
    let (_dir, bin, state) = fixture();
    let output = Command::new(env!("CARGO_BIN_EXE_sw"))
        .args(["disk", "prune", "--yes", "--json"])
        .env("PATH", &bin)
        .env("MOCK_DOCKER_STATE", &state)
        .env("MOCK_DOCKER_LOG", state.join("invocations.log"))
        .env("MOCK_FAIL_BUILD", "1")
        .output()
        .expect("run sw");
    assert_eq!(output.status.code(), Some(3));
    let json: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&output.stdout)).expect("valid json");
    assert_eq!(json["status"], "incomplete");
    assert!(json["results"]
        .as_array()
        .unwrap()
        .iter()
        .any(|result| { result["category"] == "build_cache" && result["status"] == "failed" }));
}

#[test]
fn disk_prune_volume_list_failure_does_not_delete_or_report_completed() {
    let (_dir, bin, state) = fixture();
    let output = Command::new(env!("CARGO_BIN_EXE_sw"))
        .args(["disk", "prune", "--unused-volumes", "--yes", "--json"])
        .env("PATH", &bin)
        .env("MOCK_DOCKER_STATE", &state)
        .env("MOCK_DOCKER_LOG", state.join("invocations.log"))
        .env("MOCK_FAIL_VOLUME_LIST", "1")
        .output()
        .expect("run sw");
    assert_eq!(output.status.code(), Some(3));
    let json: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&output.stdout)).expect("valid json");
    assert_eq!(json["status"], "incomplete");
    assert_eq!(json["results"][0]["category"], "unused_volumes");
    assert_eq!(json["results"][0]["status"], "failed");
    assert!(invocations(&state).is_empty());
}

#[test]
fn disk_prune_engine_change_after_preview_blocks_deletion() {
    let (_dir, bin, state) = fixture();
    let output = Command::new(env!("CARGO_BIN_EXE_sw"))
        .args(["disk", "prune", "--yes", "--json"])
        .env("PATH", &bin)
        .env("MOCK_DOCKER_STATE", &state)
        .env("MOCK_DOCKER_LOG", state.join("invocations.log"))
        .env("MOCK_SWITCH_ENGINE_AFTER_SCAN", "1")
        .output()
        .expect("run sw");
    assert_eq!(output.status.code(), Some(3));
    let json: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&output.stdout)).expect("valid json");
    assert_eq!(json["status"], "incomplete");
    assert!(json["results"]
        .as_array()
        .unwrap()
        .iter()
        .all(|result| result["status"] == "failed"));
    assert!(invocations(&state).is_empty());
}
