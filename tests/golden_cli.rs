use sweeper::clean::{
    confidence_level, format_reasons_display, CleanCandidate, CleanSummary, Reason,
};
use sweeper::commands::clean::{format_candidate_block, format_summary_lines};
use sweeper::commands::explain::format_process_explanation;
use sweeper::commands::ports_list::format_ports_table;
use sweeper::json_output::{
    ExplainCleanJson, ExplainProcessJson, ExplainProcessRefJson, ExplainProjectJson,
    ExplainSafetyJson,
};
use sweeper::process::kill::KillOutcome;
use sweeper::process::ProcessInfo;
use sweeper::report::{format_kill_summary, KillResult};

const GOLDEN_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/golden");

fn setup_no_color() {
    std::env::set_var("NO_COLOR", "1");
}

fn golden_compare(name: &str, actual: &str) {
    let path = format!("{GOLDEN_DIR}/{name}.txt");
    if std::env::var("UPDATE_GOLDEN").ok().as_deref() == Some("1") {
        std::fs::write(&path, actual).expect("write golden");
        return;
    }
    let expected = std::fs::read_to_string(&path).expect("read golden");
    assert_eq!(actual, expected, "golden mismatch for {name}");
}

fn fixture_proc() -> ProcessInfo {
    ProcessInfo {
        uid: None,
        pid: 48291,
        ppid: 4701,
        name: "node".into(),
        cpu: 0.2,
        memory_bytes: 128 * 1024 * 1024,
        ports: vec![3000],
        command: Some("./node_modules/.bin/vite".into()),
        argv: Vec::new(),
        cwd: Some("/Users/dev/my-app".into()),
        run_time_secs: 8040,
        start_time: 0,
        is_zombie: false,
    }
}

#[test]
fn golden_explain_process() {
    setup_no_color();
    let process = ExplainProcessJson {
        pid: 4812,
        ppid: 4301,
        name: "node".into(),
        command: Some("node ./node_modules/.bin/vite --port 3000".into()),
        cwd: Some("/Users/dev/my-app/apps/web".into()),
        cpu: 0.2,
        memory_bytes: 210 * 1024 * 1024,
        age_secs: Some(5 * 3600 + 12 * 60),
        ports: vec![3000],
        parent_chain: vec![ExplainProcessRefJson {
            pid: 4301,
            name: "zsh".into(),
        }],
        project: Some(ExplainProjectJson {
            name: "my-app/web".into(),
            path: "/Users/dev/my-app/apps/web".into(),
            workspace_root: Some("/Users/dev/my-app".into()),
            package_name: Some("web".into()),
            session_label: None,
            git_branch: Some("main".into()),
            compose_project: None,
            dev_script: Some("vite dev".into()),
        }),
        safety: ExplainSafetyJson {
            protected: false,
            owner_uid: Some(501),
            owned_by_current_user: Some(true),
            kill_blocker: None,
        },
        clean: Some(ExplainCleanJson {
            confidence: "high".into(),
            reasons: vec!["stale-server (5h on :3000)".into()],
        }),
    };
    golden_compare("explain_process", &format_process_explanation(&process));
}

#[test]
fn golden_clean_confidence_sorted_blocks() {
    setup_no_color();
    let stale = CleanCandidate {
        process: fixture_proc(),
        reasons: vec![Reason::Stack("vite".into()), Reason::StaleServer],
    };
    let mut idle = fixture_proc();
    idle.pid = 2201;
    idle.name = "bun".into();
    idle.ports = vec![8787];
    idle.run_time_secs = 45 * 60;
    let idle = CleanCandidate {
        process: idle,
        reasons: vec![Reason::Stack("bun".into()), Reason::IdleListener],
    };
    assert_eq!(confidence_level(&stale), "high");
    assert_eq!(confidence_level(&idle), "medium");
    let actual = format!(
        "{}{}",
        format_candidate_block(&stale),
        format_candidate_block(&idle)
    );
    golden_compare("clean_confidence_blocks", &actual);
}

#[test]
fn golden_clean_reasons_display() {
    setup_no_color();
    let candidate = CleanCandidate {
        process: fixture_proc(),
        reasons: vec![Reason::StaleServer, Reason::OrphanParent],
    };
    let lines = format_reasons_display(&candidate);
    golden_compare("clean_reasons", &lines.join("\n"));
}

#[test]
fn golden_clean_summary_lines() {
    setup_no_color();
    let summary = CleanSummary {
        stale_servers: 2,
        orphans: 1,
        zombies: 0,
        idle_listeners: 1,
        listening: 3,
        estimated_bytes: 256 * 1024 * 1024,
    };
    let out = format_summary_lines(&summary, 4, None);
    golden_compare("clean_summary", &out);
}

#[test]
fn golden_kill_summary() {
    setup_no_color();
    let results = [
        KillResult::new(100 * 1024 * 1024, vec![3000, 5173], KillOutcome::Terminated),
        KillResult::new(50 * 1024 * 1024, vec![8080], KillOutcome::StillAlive),
        KillResult::new(25 * 1024 * 1024, vec![3000], KillOutcome::ForceKilled),
    ];
    let out = format_kill_summary(&results);
    golden_compare("kill_summary", &out);
}

#[test]
fn golden_ports_table() {
    setup_no_color();
    let procs = vec![
        ProcessInfo {
            uid: None,
            pid: 100,
            ppid: 1,
            name: "node".into(),
            cpu: 0.0,
            memory_bytes: 0,
            ports: vec![3000],
            command: None,
            argv: Vec::new(),
            cwd: None,
            run_time_secs: 0,
            start_time: 0,
            is_zombie: false,
        },
        ProcessInfo {
            uid: None,
            pid: 200,
            ppid: 1,
            name: "python3".into(),
            cpu: 0.0,
            memory_bytes: 0,
            ports: vec![8080],
            command: None,
            argv: Vec::new(),
            cwd: None,
            run_time_secs: 0,
            start_time: 0,
            is_zombie: false,
        },
    ];
    let rows = vec![(8080, 200), (3000, 100)];
    let out = format_ports_table(&rows, &procs);
    golden_compare("ports_table", &out);
}

#[test]
fn golden_memory_units() {
    setup_no_color();
    use sweeper::commands::select::format_process_row;
    use sweeper::memory::format_bytes;

    let units = [
        format_bytes(19 * 1024 * 1024),
        format_bytes(1_000_000_000),
        format_bytes(1024 * 1024 * 1024),
        format_bytes(1_200_000_000),
        format_bytes(18_400_000_000),
        format_bytes(512 * 1024),
        format_bytes(0),
    ];
    let kill = format_kill_summary(&[KillResult::new(
        19 * 1024 * 1024,
        vec![],
        KillOutcome::Terminated,
    )]);
    let summary = CleanSummary {
        stale_servers: 0,
        orphans: 0,
        zombies: 0,
        idle_listeners: 0,
        listening: 0,
        estimated_bytes: 19 * 1024 * 1024,
    };
    let clean = format_summary_lines(&summary, 1, None);
    let mut small = fixture_proc();
    small.memory_bytes = 19 * 1024 * 1024;
    let mut large = fixture_proc();
    large.memory_bytes = 2 * 1024 * 1024 * 1024;
    let actual = format!(
        "{}\n{}\n{}\n{}\n{}\n",
        units.join("\n"),
        kill.trim_end(),
        clean.trim_end(),
        format_process_row(1, &small),
        format_process_row(2, &large)
    );
    golden_compare("memory_units", &actual);
}
