//! Supply-chain checks for the GitHub Actions workflows.
//!
//! These tests lock the acceptance criteria for issue #189: third-party
//! actions are pinned to full commit SHAs, CI tokens are read-only, Dependabot
//! covers Cargo and Actions, Cargo invocations use the lockfile, and the audit
//! job runs a prebuilt advisory action instead of `cargo install`.

use std::fs;
use std::path::PathBuf;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn read_repo(path: &str) -> String {
    let full = repo_root().join(path);
    fs::read_to_string(&full).unwrap_or_else(|err| panic!("read {}: {err}", full.display()))
}

fn workflow_texts() -> Vec<(String, String)> {
    let dir = repo_root().join(".github/workflows");
    let mut paths: Vec<_> = fs::read_dir(&dir)
        .unwrap_or_else(|err| panic!("read {}: {err}", dir.display()))
        .map(|entry| entry.expect("workflow entry").path())
        .filter(|path| {
            matches!(
                path.extension().and_then(|ext| ext.to_str()),
                Some("yml" | "yaml")
            )
        })
        .collect();
    paths.sort();
    assert!(
        !paths.is_empty(),
        "expected workflow files in {}",
        dir.display()
    );
    paths
        .into_iter()
        .map(|path| {
            let text = fs::read_to_string(&path)
                .unwrap_or_else(|err| panic!("read {}: {err}", path.display()));
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .expect("workflow file name")
                .to_string();
            (name, text)
        })
        .collect()
}

fn uses_specs(text: &str) -> Vec<(usize, String)> {
    text.lines()
        .enumerate()
        .filter_map(|(idx, line)| {
            let trimmed = line.trim();
            let rest = trimmed
                .strip_prefix("- uses:")
                .or_else(|| trimmed.strip_prefix("uses:"))?;
            Some((idx + 1, rest.trim().to_string()))
        })
        .collect()
}

fn is_full_sha(sha: &str) -> bool {
    sha.len() == 40
        && sha
            .chars()
            .all(|ch| ch.is_ascii_hexdigit() && !ch.is_ascii_uppercase())
}

fn is_version_comment(comment: &str) -> bool {
    let Some(token) = comment.split_whitespace().next() else {
        return false;
    };
    if token == "master" || token == "stable" {
        return true;
    }
    let Some(rest) = token.strip_prefix('v') else {
        return false;
    };
    let mut parts = rest.split('.');
    match parts.next() {
        Some(major) if !major.is_empty() && major.chars().all(|ch| ch.is_ascii_digit()) => {
            parts.all(|part| !part.is_empty() && part.chars().all(|ch| ch.is_ascii_digit()))
        }
        _ => false,
    }
}

fn is_prebuilt_audit_action(repo: &str) -> bool {
    let name = repo.rsplit('/').next().unwrap_or(repo);
    name == "cargo-deny-action" || name == "audit-check" || name.contains("cargo-audit")
}

#[test]
fn third_party_actions_are_pinned_to_full_shas() {
    let mut pinned = 0;
    for (name, text) in workflow_texts() {
        let specs = uses_specs(&text);
        assert!(!specs.is_empty(), "{name} has no actions");
        for (line_no, spec) in specs {
            let (action, comment) = spec.split_once('#').unwrap_or_else(|| {
                panic!("{name}:{line_no} action `{spec}` is missing a version comment")
            });
            let action = action.trim();
            let comment = comment.trim();
            let (repo, sha) = action
                .split_once('@')
                .unwrap_or_else(|| panic!("{name}:{line_no} action `{action}` is missing a ref"));
            assert!(
                repo.contains('/') && !repo.contains(' '),
                "{name}:{line_no} action repo `{repo}` is not owner/name"
            );
            assert!(
                is_full_sha(sha),
                "{name}:{line_no} action `{repo}` must be pinned to a full lowercase commit SHA, found `{sha}`"
            );
            assert!(
                is_version_comment(comment),
                "{name}:{line_no} pin comment `{comment}` must name the version"
            );
            pinned += 1;
        }
    }
    assert!(pinned > 0, "no pinned actions found");
}

#[test]
fn ci_workflow_grants_contents_read_only() {
    let text = read_repo(".github/workflows/ci.yml");
    let header = text
        .split_once("\njobs:")
        .map(|(header, _)| header)
        .expect("ci.yml is missing a jobs block");
    let mut in_permissions = false;
    let mut saw_contents_read = false;
    for line in header.lines() {
        if line == "permissions:" {
            in_permissions = true;
            continue;
        }
        if !in_permissions {
            continue;
        }
        if line.starts_with(' ') || line.starts_with('\t') {
            assert_eq!(
                line.trim(),
                "contents: read",
                "ci.yml workflow permissions must be contents: read, found `{line}`"
            );
            saw_contents_read = true;
        } else if !line.is_empty() {
            in_permissions = false;
        }
    }
    assert!(
        saw_contents_read,
        "ci.yml must set workflow permissions: contents: read"
    );
    assert!(
        !text.contains("contents: write"),
        "ci.yml must not grant contents: write"
    );
}

#[test]
fn dependabot_updates_cargo_and_github_actions() {
    let text = read_repo(".github/dependabot.yml");
    assert!(
        text.lines().any(|line| line.trim() == "version: 2"),
        "dependabot.yml must use version 2"
    );
    let ecosystems: Vec<&str> = text
        .lines()
        .filter_map(|line| {
            line.trim()
                .trim_start_matches("- ")
                .strip_prefix("package-ecosystem:")
        })
        .map(|value| value.trim().trim_matches('"').trim_matches('\''))
        .collect();
    assert!(
        ecosystems.contains(&"cargo"),
        "dependabot.yml must update cargo, found {ecosystems:?}"
    );
    assert!(
        ecosystems.contains(&"github-actions"),
        "dependabot.yml must update github-actions, found {ecosystems:?}"
    );
}

#[test]
fn ci_and_release_builds_use_locked() {
    let workflows = workflow_texts();
    let mut saw_test = false;
    let mut saw_clippy = false;
    let mut saw_doc = false;
    let mut saw_release_build = false;
    for (name, text) in &workflows {
        for (line_no, line) in text.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.starts_with('#') {
                continue;
            }
            let is_cargo = trimmed.contains("cargo test")
                || trimmed.contains("cargo clippy")
                || trimmed.contains("cargo build")
                || trimmed.contains("cargo doc");
            if !is_cargo {
                continue;
            }
            assert!(
                trimmed.contains("--locked"),
                "{name}:{} `{trimmed}` must pass --locked",
                line_no + 1
            );
            saw_test |= trimmed.contains("cargo test");
            saw_clippy |= trimmed.contains("cargo clippy");
            saw_doc |= trimmed.contains("cargo doc");
            saw_release_build |= name == "release.yml" && trimmed.contains("cargo build");
        }
    }
    assert!(saw_test, "ci.yml must run cargo test --locked");
    assert!(saw_clippy, "ci.yml must run cargo clippy --locked");
    assert!(saw_doc, "ci.yml must run cargo doc --locked");
    assert!(
        saw_release_build,
        "release.yml must run cargo build --locked"
    );
}

#[test]
fn audit_job_uses_prebuilt_action() {
    let workflows = workflow_texts();
    for (name, text) in &workflows {
        assert!(
            !text.contains("cargo install"),
            "{name} must not install tools with cargo install"
        );
    }
    let ci = read_repo(".github/workflows/ci.yml");
    let audit_actions: Vec<_> = uses_specs(&ci)
        .into_iter()
        .filter_map(|(_, spec)| {
            let action = spec.split_once('#').map(|(action, _)| action.trim())?;
            let repo = action.split_once('@').map(|(repo, _)| repo)?;
            is_prebuilt_audit_action(repo).then_some(repo.to_string())
        })
        .collect();
    assert!(
        !audit_actions.is_empty(),
        "ci.yml audit job must use a prebuilt cargo-audit or cargo-deny action"
    );
    if audit_actions
        .iter()
        .any(|repo| repo.ends_with("cargo-deny-action"))
    {
        let deny = repo_root().join("deny.toml");
        assert!(
            deny.is_file(),
            "cargo-deny-action requires {}",
            deny.display()
        );
        let config = fs::read_to_string(&deny)
            .unwrap_or_else(|err| panic!("read {}: {err}", deny.display()));
        assert!(
            config.contains("[advisories]"),
            "deny.toml must configure advisories"
        );
    }
}
