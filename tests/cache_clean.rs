use std::fs;
use std::process::Command;

fn run_sw_with_home(args: &[&str], home: &std::path::Path) -> std::process::Output {
    let home = home.canonicalize().unwrap_or_else(|_| home.to_path_buf());
    Command::new(env!("CARGO_BIN_EXE_sw"))
        .args(args)
        .env("HOME", &home)
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .env_remove("CARGO_HOME")
        .env_remove("PNPM_HOME")
        .env_remove("XDG_DATA_HOME")
        .output()
        .expect("run sw")
}

fn npm_fixture(home: &std::path::Path) -> std::path::PathBuf {
    let npm = home.join(".npm/_cacache");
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
fn cache_clean_npm_preserves_debug_logs() {
    let dir = tempfile::tempdir().unwrap();
    let npm = npm_fixture(dir.path());
    let logs = dir.path().join(".npm/_logs");
    fs::create_dir_all(&logs).unwrap();
    fs::write(logs.join("debug.log"), b"log").unwrap();
    let output = run_sw_with_home(&["cache", "clean", "npm", "--yes", "--json"], dir.path());
    assert!(output.status.success());
    assert!(!npm.join("cache.bin").exists());
    assert!(logs.join("debug.log").exists());
}

#[test]
fn cache_clean_includes_default_pnpm_package_store() {
    let dir = tempfile::tempdir().unwrap();
    let store = if cfg!(target_os = "macos") {
        dir.path().join("Library/pnpm/store")
    } else {
        dir.path().join(".local/share/pnpm/store")
    };
    fs::create_dir_all(&store).unwrap();
    fs::write(store.join("package.bin"), vec![0u8; 128]).unwrap();
    let output = run_sw_with_home(
        &["cache", "clean", "pnpm", "--dry-run", "--json"],
        dir.path(),
    );
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    let json: serde_json::Value = serde_json::from_str(&stdout).expect("valid json");
    assert!(json["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .any(|candidate| {
            candidate["name"] == "pnpm"
                && candidate["path"] == store.canonicalize().unwrap().display().to_string()
        }));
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

#[test]
fn cache_clean_symlink_root_is_excluded_before_confirmation() {
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real-cache");
    fs::create_dir_all(&real).unwrap();
    fs::write(real.join("cache.bin"), b"cache").unwrap();
    fs::create_dir_all(dir.path().join(".npm")).unwrap();
    std::os::unix::fs::symlink(&real, dir.path().join(".npm/_cacache")).unwrap();
    let output = run_sw_with_home(
        &["cache", "clean", "npm", "--dry-run", "--json"],
        dir.path(),
    );
    assert_eq!(output.status.code(), Some(1));
    let json: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&output.stdout)).expect("valid json");
    assert_eq!(json["status"], "no_match");
    assert_eq!(json["candidates"].as_array().unwrap().len(), 0);
    assert!(String::from_utf8_lossy(&output.stdout).contains("symbolic link"));
    assert!(real.join("cache.bin").exists());
}

#[test]
fn cache_clean_symlinked_provider_parent_is_excluded() {
    let dir = tempfile::tempdir().unwrap();
    let real_npm = dir.path().join("real-npm");
    fs::create_dir_all(real_npm.join("_cacache")).unwrap();
    fs::write(real_npm.join("_cacache/cache.bin"), b"cache").unwrap();
    std::os::unix::fs::symlink(&real_npm, dir.path().join(".npm")).unwrap();
    let output = run_sw_with_home(
        &["cache", "clean", "npm", "--dry-run", "--json"],
        dir.path(),
    );
    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&output.stdout);
    let json: serde_json::Value = serde_json::from_str(&stdout).expect("valid json");
    assert_eq!(json["status"], "no_match");
    assert_eq!(json["candidates"].as_array().unwrap().len(), 0);
    assert!(stdout.contains("path indirection"));
    assert!(real_npm.join("_cacache/cache.bin").exists());
}

#[test]
fn cache_clean_explicit_provider_with_blocked_root_is_incomplete() {
    let dir = tempfile::tempdir().unwrap();
    let npm = npm_fixture(dir.path());
    let real_npx = dir.path().join("real-npx");
    fs::create_dir_all(&real_npx).unwrap();
    fs::write(real_npx.join("keep.bin"), b"keep").unwrap();
    std::os::unix::fs::symlink(&real_npx, dir.path().join(".npm/_npx")).unwrap();
    let output = run_sw_with_home(&["cache", "clean", "npm", "--yes", "--json"], dir.path());
    assert_eq!(output.status.code(), Some(3));
    let json: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&output.stdout)).expect("valid json");
    assert_eq!(json["status"], "incomplete");
    assert_eq!(json["results"][0]["status"], "deleted");
    assert!(json["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .any(|skipped| { skipped["path"].as_str().unwrap().ends_with(".npm/_npx") }));
    assert!(!npm.join("cache.bin").exists());
    assert!(real_npx.join("keep.bin").exists());
}

#[test]
fn cache_clean_accepts_provider_env_path_aliases() {
    let dir = tempfile::tempdir().unwrap();
    let actual_home = dir.path().join("actual-home");
    let cargo_registry = actual_home.join(".cargo/registry");
    fs::create_dir_all(&cargo_registry).unwrap();
    fs::write(cargo_registry.join("cache.bin"), b"cache").unwrap();
    let alias_home = dir.path().join("alias-home");
    std::os::unix::fs::symlink(&actual_home, &alias_home).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_sw"))
        .args(["cache", "clean", "cargo", "--dry-run", "--json"])
        .env("HOME", &alias_home)
        .env("CARGO_HOME", alias_home.join(".cargo"))
        .env("XDG_CACHE_HOME", actual_home.join(".cache"))
        .env_remove("PNPM_HOME")
        .env_remove("XDG_DATA_HOME")
        .output()
        .expect("run sw");
    assert!(output.status.success());
    let json: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&output.stdout)).expect("valid json");
    assert!(json["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .any(|candidate| candidate["name"] == "cargo"));
}

#[test]
fn cache_clean_rejects_symlinked_provider_env_path() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let actual_cargo = dir.path().join("actual-cargo");
    let registry = actual_cargo.join("registry");
    fs::create_dir_all(&registry).unwrap();
    fs::write(registry.join("cache.bin"), b"cache").unwrap();
    let linked_cargo = dir.path().join("linked-cargo");
    std::os::unix::fs::symlink(&actual_cargo, &linked_cargo).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_sw"))
        .args(["cache", "clean", "cargo", "--dry-run", "--json"])
        .env("HOME", &home)
        .env("CARGO_HOME", &linked_cargo)
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .env_remove("PNPM_HOME")
        .env_remove("XDG_DATA_HOME")
        .output()
        .expect("run sw");
    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&output.stdout);
    let json: serde_json::Value = serde_json::from_str(&stdout).expect("valid json");
    assert_eq!(json["status"], "no_match");
    assert_eq!(json["candidates"].as_array().unwrap().len(), 0);
    assert!(stdout.contains("path indirection"));
    assert!(registry.join("cache.bin").exists());
}

#[test]
fn cache_clean_accepts_pnpm_env_paths_through_home_alias() {
    let dir = tempfile::tempdir().unwrap();
    let actual_home = dir.path().join("actual-home");
    let pnpm_home = actual_home.join(".local/share/pnpm");
    let store = pnpm_home.join("store");
    let metadata = actual_home.join(".cache/pnpm");
    fs::create_dir_all(&store).unwrap();
    fs::create_dir_all(&metadata).unwrap();
    fs::write(store.join("package.bin"), b"store").unwrap();
    fs::write(metadata.join("metadata.bin"), b"meta").unwrap();
    let alias_home = dir.path().join("alias-home");
    std::os::unix::fs::symlink(&actual_home, &alias_home).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_sw"))
        .args(["cache", "clean", "pnpm", "--dry-run", "--json"])
        .env("HOME", &alias_home)
        .env("PNPM_HOME", alias_home.join(".local/share/pnpm"))
        .env("XDG_CACHE_HOME", alias_home.join(".cache"))
        .env_remove("CARGO_HOME")
        .env_remove("XDG_DATA_HOME")
        .output()
        .expect("run sw");
    assert!(output.status.success());
    let json: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&output.stdout)).expect("valid json");
    let pnpm_candidates = json["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|candidate| candidate["name"] == "pnpm")
        .count();
    assert_eq!(pnpm_candidates, 2);
}
