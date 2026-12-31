use std::process::Command;

use sweeper::cli::{Cli, SubCommand, Target};

#[test]
fn growth_accepts_units_and_rejects_invalid_durations() {
    let cli = Cli::parse_from(["sw", "t", "--growth", "10m"]);
    assert_eq!(
        cli.target,
        Target::Sub(SubCommand::Growth(std::time::Duration::from_secs(600)))
    );
    for bad in ["0s", "1", "-1m", "10秒", "nan", "18446744073709551615d"] {
        assert_eq!(run_sw(&["top", "--growth", bad]).status.code(), Some(2));
    }
}

#[test]
fn growth_json_reports_bytes_for_a_surviving_process_without_prompting() {
    let result = run_sw(&["top", "--growth", "1s", "--json"]);
    assert!(result.status.success(), "{result:?}");
    let value: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert!(value["elapsed_secs"].as_f64().unwrap() >= 1.0);
    let rows = value["processes"].as_array().unwrap();
    #[cfg(target_os = "linux")]
    {
        let worker = std::fs::read_link("/proc/thread-self").unwrap();
        let tid: u32 = worker
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        assert_ne!(tid, std::process::id());
        assert!(!rows.iter().any(|r| r["pid"] == tid));
    }
    let row = rows
        .iter()
        .find(|r| r["pid"] == std::process::id())
        .unwrap();
    assert_eq!(
        row["delta_bytes"].as_i64().unwrap(),
        row["end_bytes"].as_i64().unwrap() - row["start_bytes"].as_i64().unwrap()
    );
}

fn run_sw(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_sw"))
        .args(args)
        .output()
        .expect("run sw")
}

#[test]
fn bare_sw_is_tui() {
    let cli = Cli::parse_from(["sw"]);
    assert_eq!(cli.target, Target::Tui);
    assert!(!cli.force);
}

#[test]
fn name_search() {
    let cli = Cli::parse_from(["sw", "node"]);
    assert_eq!(cli.target, Target::Name("node".into()));
}

#[test]
fn single_port() {
    let cli = Cli::parse_from(["sw", ":3000"]);
    assert_eq!(cli.target, Target::Ports(vec![3000]));
}

#[test]
fn multiple_ports() {
    let cli = Cli::parse_from(["sw", ":3000", ":3001"]);
    assert_eq!(cli.target, Target::Ports(vec![3000, 3001]));
}

#[test]
fn port_range() {
    let cli = Cli::parse_from(["sw", ":3000-3002"]);
    assert_eq!(cli.target, Target::Ports(vec![3000, 3001, 3002]));
}

#[test]
fn port_range_with_single() {
    let cli = Cli::parse_from(["sw", ":3000-3002", ":5173"]);
    assert_eq!(cli.target, Target::Ports(vec![3000, 3001, 3002, 5173]));
}

#[test]
fn subcommand_top() {
    let cli = Cli::parse_from(["sw", "top"]);
    assert_eq!(cli.target, Target::Sub(SubCommand::Top));
}

#[test]
fn subcommand_history_last() {
    let cli = Cli::parse_from(["sw", "history", "--last"]);
    assert_eq!(
        cli.target,
        Target::Sub(SubCommand::History {
            last: true,
            project: None,
            since: None,
            limit: None,
        })
    );
}

#[test]
fn short_alias_ports() {
    let cli = Cli::parse_from(["sw", "p"]);
    assert_eq!(cli.target, Target::Sub(SubCommand::Ports));
}

#[test]
fn short_alias_top() {
    let cli = Cli::parse_from(["sw", "t"]);
    assert_eq!(cli.target, Target::Sub(SubCommand::Top));
}

#[test]
fn short_alias_clean() {
    let cli = Cli::parse_from(["sw", "c"]);
    assert_eq!(
        cli.target,
        Target::Sub(SubCommand::Clean {
            exclude: Vec::new(),
            explain_rules: false
        })
    );
}

#[test]
fn clean_exclude_flag() {
    let cli = Cli::parse_from(["sw", "clean", "--exclude", "python", "--exclude", "1513"]);
    assert_eq!(
        cli.target,
        Target::Sub(SubCommand::Clean {
            exclude: vec!["python".into(), "1513".into()],
            explain_rules: false
        })
    );
}

#[test]
fn clean_explain_rules_flag() {
    let cli = Cli::parse_from(["sw", "clean", "--explain-rules"]);
    assert_eq!(
        cli.target,
        Target::Sub(SubCommand::Clean {
            exclude: Vec::new(),
            explain_rules: true
        })
    );
}

#[test]
fn short_alias_history_last() {
    let cli = Cli::parse_from(["sw", "h", "--last"]);
    assert_eq!(
        cli.target,
        Target::Sub(SubCommand::History {
            last: true,
            project: None,
            since: None,
            limit: None,
        })
    );
}

#[test]
fn short_alias_project() {
    let cli = Cli::parse_from(["sw", "proj", "my-app"]);
    assert_eq!(
        cli.target,
        Target::Sub(SubCommand::Project {
            name: Some("my-app".into())
        })
    );
}

#[test]
fn subcommand_explain() {
    for target in ["4812", ":3000", "my-app"] {
        let cli = Cli::parse_from(["sw", "explain", target]);
        assert_eq!(
            cli.target,
            Target::Sub(SubCommand::Explain {
                target: target.into()
            })
        );
    }
}

#[test]
fn subcommand_restart() {
    for target in [":3000", "my-app"] {
        let cli = Cli::parse_from(["sw", "restart", target]);
        assert_eq!(
            cli.target,
            Target::Sub(SubCommand::Restart {
                target: target.into()
            })
        );
    }
}

#[test]
fn subcommand_cache_clean() {
    let cli = Cli::parse_from(["sw", "cache", "clean", "cargo", "npm"]);
    assert_eq!(
        cli.target,
        Target::Sub(SubCommand::Cache {
            action: Some(sweeper::cli::CacheAction::Clean {
                providers: vec!["cargo".into(), "npm".into()]
            })
        })
    );

    let cli = Cli::parse_from(["sw", "cache"]);
    assert_eq!(cli.target, Target::Sub(SubCommand::Cache { action: None }));
}

#[test]
fn subcommand_disk_prune() {
    let cli = Cli::parse_from([
        "sw",
        "disk",
        "prune",
        "--build-cache",
        "--dangling-images",
        "--stopped-containers",
    ]);
    assert_eq!(
        cli.target,
        Target::Sub(SubCommand::Disk {
            top: None,
            action: Some(sweeper::cli::DiskAction::Prune {
                build_cache: true,
                dangling_images: true,
                stopped_containers: true,
                unused_volumes: false,
            })
        })
    );

    let cli = Cli::parse_from(["sw", "disk", "--top", "2"]);
    assert_eq!(
        cli.target,
        Target::Sub(SubCommand::Disk {
            top: Some(2),
            action: None
        })
    );
}

#[test]
fn allow_other_users_flag_after_target() {
    let cli = Cli::parse_from(["sw", "node", "--allow-other-users"]);
    assert!(cli.allow_other_users);
    assert_eq!(cli.target, Target::Name("node".into()));
}

#[test]
fn allow_other_users_flag_before_target() {
    let cli = Cli::parse_from(["sw", "--allow-other-users", ":3000"]);
    assert!(cli.allow_other_users);
    assert!(!cli.force);
    assert_eq!(cli.target, Target::Ports(vec![3000]));
}

#[test]
fn force_flag() {
    let cli = Cli::parse_from(["sw", ":3000", "--force"]);
    assert!(cli.force);
    assert_eq!(cli.target, Target::Ports(vec![3000]));
}

#[test]
fn force_flag_before_target() {
    let cli = Cli::parse_from(["sw", "--force", "node"]);
    assert!(cli.force);
    assert_eq!(cli.target, Target::Name("node".into()));
}

#[test]
fn tree_flag() {
    let cli = Cli::parse_from(["sw", "node", "--tree"]);
    assert!(cli.tree);
    assert_eq!(cli.target, Target::Name("node".into()));
}

#[test]
fn yes_flag_after_target() {
    let cli = Cli::parse_from(["sw", "node", "--yes"]);
    assert!(cli.assume_yes);
    assert!(!cli.force);
    assert_eq!(cli.target, Target::Name("node".into()));
}

#[test]
fn yes_flag_before_target_does_not_imply_force() {
    let cli = Cli::parse_from(["sw", "--yes", "--force", ":3000"]);
    assert!(cli.assume_yes);
    assert!(cli.force);
    assert_eq!(cli.target, Target::Ports(vec![3000]));
}

#[test]
fn dry_run_flag() {
    let cli = Cli::parse_from(["sw", ":3000", "--dry-run"]);
    assert!(cli.dry_run);
    assert_eq!(cli.target, Target::Ports(vec![3000]));
}

#[test]
fn subcommand_ports() {
    let cli = Cli::parse_from(["sw", "ports"]);
    assert_eq!(cli.target, Target::Sub(SubCommand::Ports));
}

#[test]
fn subcommand_clean() {
    let cli = Cli::parse_from(["sw", "clean"]);
    assert_eq!(
        cli.target,
        Target::Sub(SubCommand::Clean {
            exclude: Vec::new(),
            explain_rules: false
        })
    );
}

#[test]
fn subcommand_history_default() {
    let cli = Cli::parse_from(["sw", "history"]);
    assert_eq!(
        cli.target,
        Target::Sub(SubCommand::History {
            last: false,
            project: None,
            since: None,
            limit: None,
        })
    );
}

fn assert_targets_rejected(args: &[&str], must_mention: &[&str]) {
    let output = run_sw(args);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(2),
        "args {args:?} should exit 2\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    for token in must_mention {
        assert!(
            stderr.contains(token),
            "stderr should mention {token:?} so it is not dropped\nargs {args:?}\nstderr:\n{stderr}"
        );
    }
    assert!(
        !stdout.contains("Found") && !stdout.contains("Kill all"),
        "rejected targets must not start a kill flow\nargs {args:?}\nstdout:\n{stdout}"
    );
}

#[test]
fn mixed_name_and_port_is_usage_error() {
    assert_targets_rejected(&["node", ":3000", "--dry-run"], &["node", ":3000"]);
    assert_targets_rejected(&[":3000", "node", "--dry-run"], &[":3000", "node"]);
    assert_targets_rejected(&["--dry-run", "node", ":3000"], &["node", ":3000"]);
    assert_targets_rejected(
        &["node", ":3000-3002", "--dry-run"],
        &["node", ":3000-3002"],
    );
    assert_targets_rejected(
        &["node", ":3000", "python", "--dry-run"],
        &["node", ":3000", "python"],
    );
}

#[test]
fn multiple_names_are_usage_error() {
    assert_targets_rejected(&["node", "python", "--dry-run"], &["node", "python"]);
    assert_targets_rejected(&["node", "--dry-run", "python"], &["node", "python"]);
    assert_targets_rejected(
        &["python", "node", "ruby", "--dry-run"],
        &["python", "node", "ruby"],
    );
    assert_targets_rejected(&["node", ":notaport", "--dry-run"], &["node", ":notaport"]);
}

#[test]
fn help_documents_mixed_and_multiple_targets() {
    let output = run_sw(&["--help"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "sw --help failed\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains(
            "A name together with a port, or more than one name, is a usage error (exit 2)."
        ),
        "help should document the target rule\n{stdout}"
    );
}

#[test]
fn invalid_port_like_token_treated_as_name() {
    let cli = Cli::parse_from(["sw", ":notaport"]);
    assert_eq!(cli.target, Target::Name(":notaport".into()));
}

#[test]
fn subcommand_doctor() {
    let cli = Cli::parse_from(["sw", "doctor"]);
    assert_eq!(cli.target, Target::Sub(SubCommand::Doctor));
}

#[test]
fn subcommand_completions() {
    let cli = Cli::parse_from(["sw", "completions", "zsh"]);
    assert_eq!(
        cli.target,
        Target::Sub(SubCommand::Completions {
            shell: "zsh".into()
        })
    );
}

#[test]
fn subcommand_watch_ports() {
    let cli = Cli::parse_from(["sw", "watch", ":3000", ":3001"]);
    assert_eq!(
        cli.target,
        Target::Sub(SubCommand::Watch {
            ports: vec![3000, 3001],
            http: None,
            until: "listen".into(),
            interval: 1.0,
            timeout: None,
            quiet: false,
        })
    );
}

#[test]
fn unknown_flag_is_usage_error() {
    for args in [
        &["node", "--froce", "--dry-run"][..],
        &["--froce", "--dry-run"][..],
    ] {
        let output = run_sw(args);
        assert_eq!(
            output.status.code(),
            Some(2),
            "{args:?}\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("--froce"),
            "usage error should name the unknown flag, stderr:\n{stderr}"
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            !stdout.contains("Found"),
            "unknown flag must not start a kill flow, stdout:\n{stdout}"
        );
    }
}

#[test]
fn version_flags_print_version() {
    let expected = format!("sw {}", env!("CARGO_PKG_VERSION"));
    for args in [
        &["--version"][..],
        &["-V"][..],
        &["--version", "--dry-run"][..],
    ] {
        let output = run_sw(args);
        assert!(
            output.status.success(),
            "{args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert_eq!(stdout.trim(), expected, "{args:?} stdout:\n{stdout}");
        assert!(
            !stdout.contains("Found"),
            "{args:?} must not start a kill flow"
        );
    }
}

#[test]
fn double_dash_allows_hyphen_prefixed_name() {
    let cli = Cli::parse_from(["sw", "--", "-weird-name"]);
    assert_eq!(cli.target, Target::Name("-weird-name".into()));
    assert!(!cli.force);
    assert!(!cli.dry_run);

    let with_dry_run = Cli::parse_from(["sw", "--dry-run", "--", "-weird-name"]);
    assert_eq!(with_dry_run.target, Target::Name("-weird-name".into()));
    assert!(with_dry_run.dry_run);
}

#[test]
fn subcommand_watch_free_flag() {
    let cli = Cli::parse_from(["sw", "watch", ":3000", "--free"]);
    assert_eq!(
        cli.target,
        Target::Sub(SubCommand::Watch {
            ports: vec![3000],
            http: None,
            until: "free".into(),
            interval: 1.0,
            timeout: None,
            quiet: false,
        })
    );
}
