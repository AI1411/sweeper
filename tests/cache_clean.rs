use std::fs;
use std::process::Command;

fn run_sw_with_home(args: &[&str], home: &std::path::Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_sw"))
        .args(args)
        .env("HOME", home)
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .output()
        .expect("run sw")
}

fn npm_fixture(home: &std::path::Path) -> std::path::PathBuf {
    let npm = home.join(".npm");
    fs::create_dir_all(&npm).unwrap();
    fs::write(npm.join("cache.bin"), vec![0u8; 128]).unwrap();
    npm
}

#[test]
fn cache_clean_dry_run_json_lists_temp_cache_without_deleting() {
    let dir = tempfile::tempdir().unwrap();
    let npm = npm_fixture(dir.path());
    let output = run_sw_with_home(&["cache", "clean", "--dry-run", "--json"], dir.path());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "status {:?}\nstdout:\n{stdout}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value = serde_json::from_str(&stdout).expect("valid json");
    assert_eq!(json["status"], "dry_run");
    assert_eq!(json["candidates"][0]["name"], "npm");
    assert_eq!(json["candidates"][0]["method"], "direct file deletion");
    assert!(json["total_size_bytes"].as_u64().unwrap() >= 128);
    assert!(npm.join("cache.bin").exists());
}

#[test]
fn cache_clean_json_yes_deletes_temp_cache_contents() {
    let dir = tempfile::tempdir().unwrap();
    let npm = npm_fixture(dir.path());
    let output = run_sw_with_home(&["cache", "clean", "npm", "--yes", "--json"], dir.path());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "status {:?}\nstdout:\n{stdout}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value = serde_json::from_str(&stdout).expect("valid json");
    assert_eq!(json["status"], "completed");
    assert_eq!(json["results"][0]["name"], "npm");
    assert_eq!(json["results"][0]["status"], "deleted");
    assert!(json["freed_bytes"].as_u64().unwrap() >= 128);
    assert!(npm.exists());
    assert!(!npm.join("cache.bin").exists());
}

#[test]
fn cache_clean_json_without_yes_only_reports_confirmation_required() {
    let dir = tempfile::tempdir().unwrap();
    let npm = npm_fixture(dir.path());
    let output = run_sw_with_home(&["cache", "clean", "npm", "--json"], dir.path());
    assert!(output.status.success());
    let json: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&output.stdout)).expect("valid json");
    assert_eq!(json["status"], "confirmation_required");
    assert!(npm.join("cache.bin").exists());
}

#[test]
fn cache_clean_unknown_provider_is_usage_error() {
    let dir = tempfile::tempdir().unwrap();
    let output = run_sw_with_home(&["cache", "clean", "unknown", "--dry-run"], dir.path());
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("unknown cache provider"));
}
