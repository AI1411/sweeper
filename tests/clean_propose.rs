use sweeper::clean::{
    apply_excludes, confidence_level, propose_leftovers, propose_leftovers_for,
    propose_leftovers_for_with_stale_policies, zombie_notices, zombie_notices_for, CleanCandidate,
    InitProcess, Reason, StalePolicy, IDLE_LISTENER_SECS, STALE_SERVER_SECS,
};
use sweeper::commands::clean::format_candidate_block;
use sweeper::ProcessInfo;

fn proc(
    pid: u32,
    ppid: u32,
    name: &str,
    cpu: f32,
    run_time_secs: u64,
    ports: Vec<u16>,
    command: Option<&str>,
) -> ProcessInfo {
    ProcessInfo {
        uid: None,
        pid,
        ppid,
        name: name.into(),
        cpu,
        memory_bytes: 0,
        ports,
        command: command.map(str::to_string),
        argv: Vec::new(),
        cwd: None,
        run_time_secs,
        start_time: 0,
        is_zombie: false,
    }
}

fn zombie(pid: u32, ppid: u32, name: &str, run_time_secs: u64) -> ProcessInfo {
    ProcessInfo {
        uid: None,
        pid,
        ppid,
        name: name.into(),
        cpu: 0.0,
        memory_bytes: 0,
        ports: vec![],
        command: None,
        argv: Vec::new(),
        cwd: None,
        run_time_secs,
        start_time: 0,
        is_zombie: true,
    }
}

#[test]
fn proposes_stale_dev_server_on_listen_port() {
    let procs = vec![proc(
        100,
        50,
        "node",
        0.0,
        STALE_SERVER_SECS,
        vec![3000],
        None,
    )];
    let listening = vec![(3000, 100)];
    let out = propose_leftovers(&procs, &listening);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].process.pid, 100);
    assert!(out[0].reasons.iter().any(|r| r == "listening"));
    assert!(out[0].reasons.iter().any(|r| r == "stale-server"));
    assert!(out[0].reasons.iter().any(|r| r == "name:node"));
}

#[test]
fn custom_stale_threshold_can_make_listener_stale_earlier() {
    let procs = vec![
        proc(50, 1, "zsh", 0.0, 7200, vec![], None),
        proc(101, 50, "node", 1.0, 3600, vec![3000], None),
    ];
    let listening = vec![(3000, 101)];
    assert!(propose_leftovers_for(&procs, &listening, InitProcess::Launchd, &|_| false).is_empty());
    let policies = std::collections::HashMap::from([(
        101,
        StalePolicy {
            never_stale: false,
            stale_after_secs: Some(30 * 60),
        },
    )]);
    let out = propose_leftovers_for_with_stale_policies(
        &procs,
        &listening,
        InitProcess::Launchd,
        &|_| false,
        &policies,
    );
    assert_eq!(out.len(), 1);
    assert!(out[0].reasons.iter().any(|r| r == "stale-server"));
}

#[test]
fn never_stale_suppresses_stale_only_candidate() {
    let procs = vec![
        proc(50, 1, "zsh", 0.0, STALE_SERVER_SECS + 60, vec![], None),
        proc(102, 50, "node", 1.0, STALE_SERVER_SECS, vec![3000], None),
    ];
    let listening = vec![(3000, 102)];
    assert_eq!(
        propose_leftovers_for(&procs, &listening, InitProcess::Launchd, &|_| false).len(),
        1
    );
    let policies = std::collections::HashMap::from([(
        102,
        StalePolicy {
            never_stale: true,
            stale_after_secs: None,
        },
    )]);
    assert!(propose_leftovers_for_with_stale_policies(
        &procs,
        &listening,
        InitProcess::Launchd,
        &|_| false,
        &policies,
    )
    .is_empty());
}

#[test]
fn reaper_ppid1_name_hint_is_low_confidence() {
    let procs = vec![proc(200, 1, "vite", 0.0, 60, vec![], None)];
    let out = propose_leftovers_for(&procs, &[], InitProcess::Reaper, &|_| false);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].process.name, "vite");
    assert!(out[0].reasons.iter().any(|r| r == "orphan-ppid"));
    assert_eq!(confidence_level(&out[0]), "low");
}

#[test]
fn skips_dev_process_without_orphan_or_listen() {
    let procs = vec![
        proc(42, 1, "bash", 0.0, 3600, vec![], None),
        proc(300, 42, "node", 0.0, 60, vec![], None),
    ];
    let out = propose_leftovers(&procs, &[]);
    assert!(out.is_empty());
}

#[test]
fn skips_active_dev_listener_with_healthy_parent() {
    let procs = vec![
        proc(42, 1, "bash", 0.0, 3600, vec![], None),
        proc(400, 42, "node", 5.0, 120, vec![3000], None),
    ];
    let listening = vec![(3000, 400)];
    let out = propose_leftovers(&procs, &listening);
    assert!(out.is_empty());
}

#[test]
fn skips_non_dev_even_if_listening() {
    let procs = vec![proc(
        500,
        1,
        "nginx",
        0.0,
        STALE_SERVER_SECS,
        vec![80],
        None,
    )];
    let listening = vec![(80, 500)];
    let out = propose_leftovers(&procs, &listening);
    assert!(out.is_empty());
}

#[test]
fn matches_dev_name_case_insensitively() {
    let procs = vec![proc(600, 9999, "Node", 0.0, 60, vec![], None)];
    let out = propose_leftovers(&procs, &[]);
    assert_eq!(out.len(), 1);
    assert!(out[0].reasons.iter().any(|r| r == "name:node"));
}

#[test]
fn detects_vite_from_command_line() {
    let procs = vec![proc(
        700,
        9999,
        "node",
        0.0,
        60,
        vec![5173],
        Some("/usr/bin/node ./node_modules/.bin/vite"),
    )];
    let listening = vec![(5173, 700)];
    let out = propose_leftovers(&procs, &listening);
    assert_eq!(out.len(), 1);
    assert!(out[0].reasons.iter().any(|r| r == "stack:vite"));
}

#[test]
fn proposes_idle_listener() {
    let procs = vec![proc(
        800,
        50,
        "node",
        0.0,
        IDLE_LISTENER_SECS,
        vec![3000],
        None,
    )];
    let listening = vec![(3000, 800)];
    let out = propose_leftovers(&procs, &listening);
    assert_eq!(out.len(), 1);
    assert!(out[0].reasons.iter().any(|r| r == "idle-listener"));
}

#[test]
fn exclude_filters_by_name() {
    let cands = vec![
        CleanCandidate {
            process: proc(1, 1, "node", 0.0, 60, vec![], None),
            reasons: vec![Reason::OrphanPpid],
        },
        CleanCandidate {
            process: proc(2, 1, "python3", 0.0, 60, vec![], None),
            reasons: vec![Reason::OrphanPpid],
        },
    ];
    let out = apply_excludes(cands, &["python".into()]);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].process.name, "node");
}

#[test]
fn exclude_filters_by_pid() {
    let cands = vec![CleanCandidate {
        process: proc(1513, 1, "node", 0.0, 60, vec![3000], None),
        reasons: vec![Reason::Listening],
    }];
    let out = apply_excludes(cands, &["1513".into()]);
    assert!(out.is_empty());
}

#[test]
fn exclude_filters_by_command() {
    let cands = vec![CleanCandidate {
        process: proc(
            1,
            1,
            "node",
            0.0,
            60,
            vec![],
            Some("node ./node_modules/.bin/vite"),
        ),
        reasons: vec![Reason::OrphanPpid],
    }];
    let out = apply_excludes(cands, &["vite".into()]);
    assert!(out.is_empty());
}

#[test]
fn detects_uvicorn_from_command_line() {
    let procs = vec![proc(
        900,
        9999,
        "python",
        0.0,
        60,
        vec![8000],
        Some("uvicorn main:app --reload --port 8000"),
    )];
    let listening = vec![(8000, 900)];
    let out = propose_leftovers(&procs, &listening);
    assert_eq!(out.len(), 1);
    assert!(out[0].reasons.iter().any(|r| r == "stack:uvicorn"));
}

#[test]
fn detects_fastapi_from_command_line() {
    let procs = vec![proc(
        901,
        9999,
        "python",
        0.0,
        60,
        vec![8000],
        Some("fastapi run app/main.py"),
    )];
    let listening = vec![(8000, 901)];
    let out = propose_leftovers(&procs, &listening);
    assert_eq!(out.len(), 1);
    assert!(out[0].reasons.iter().any(|r| r == "stack:fastapi"));
}

#[test]
fn detects_pnpm_from_command_line() {
    let procs = vec![proc(902, 9999, "node", 0.0, 60, vec![], Some("pnpm dev"))];
    let out = propose_leftovers(&procs, &[]);
    assert_eq!(out.len(), 1);
    assert!(out[0].reasons.iter().any(|r| r == "stack:pnpm"));
    assert!(out[0].reasons.iter().any(|r| r == "orphan-parent"));
}

#[test]
fn detects_astro_from_command_line() {
    let procs = vec![proc(
        903,
        9999,
        "node",
        0.0,
        60,
        vec![4321],
        Some("node_modules/.bin/astro dev"),
    )];
    let listening = vec![(4321, 903)];
    let out = propose_leftovers(&procs, &listening);
    assert_eq!(out.len(), 1);
    assert!(out[0].reasons.iter().any(|r| r == "stack:astro"));
}

#[test]
fn detects_eslint_server_from_command_line() {
    let procs = vec![proc(
        904,
        9999,
        "node",
        0.0,
        60,
        vec![],
        Some("node eslintServer.js --stdio"),
    )];
    let out = propose_leftovers(&procs, &[]);
    assert_eq!(out.len(), 1);
    assert!(out[0].reasons.iter().any(|r| r == "stack:eslint"));
}

#[test]
fn skips_young_active_launchd_orphan() {
    let procs = vec![proc(410, 1, "node", 5.0, 120, vec![3000], None)];
    let listening = vec![(3000, 410)];
    let out = propose_leftovers(&procs, &listening);
    assert!(out.is_empty());
}

#[test]
fn still_proposes_stale_launchd_orphan() {
    let procs = vec![proc(
        420,
        1,
        "node",
        0.0,
        STALE_SERVER_SECS,
        vec![3000],
        None,
    )];
    let listening = vec![(3000, 420)];
    let out = propose_leftovers(&procs, &listening);
    assert_eq!(out.len(), 1);
    assert!(out[0].reasons.iter().any(|r| r == "stale-server"));
}

#[test]
fn proposes_orphan_when_parent_shell_is_zombie() {
    let procs = vec![
        zombie(50, 1, "bash", 3600),
        proc(430, 50, "node", 0.0, 120, vec![3000], None),
    ];
    let listening = vec![(3000, 430)];
    let out = propose_leftovers(&procs, &listening);
    assert_eq!(out.len(), 1);
    assert!(out[0].reasons.iter().any(|r| r == "orphan-parent-defunct"));
    assert!(out.iter().all(|c| !c.process.is_zombie));

    let notices = zombie_notices(&procs);
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].pid, 50);
    assert_eq!(notices[0].name, "bash");
    assert_eq!(notices[0].parent_pid, 1);
    assert!(notices[0]
        .suggested_action
        .contains(&notices[0].parent_name));
    assert!(notices[0].listing_line().contains("bash pid 50"));
    assert!(notices[0]
        .listing_line()
        .contains(&format!("parent {} (pid 1)", notices[0].parent_name)));
}

#[test]
fn proposes_nested_worker_under_orphan_node() {
    let procs = vec![
        proc(500, 9999, "node", 0.0, 60, vec![3000], None),
        proc(501, 500, "vite", 0.0, 60, vec![], None),
    ];
    let listening = vec![(3000, 500)];
    let out = propose_leftovers(&procs, &listening);
    assert_eq!(out.len(), 2);
    assert!(out.iter().any(|c| c.process.pid == 500));
    assert!(out.iter().any(|c| c.process.pid == 501));
    let worker = out.iter().find(|c| c.process.pid == 501).unwrap();
    assert!(worker.reasons.iter().any(|r| r == "orphan-parent"));
}

#[test]
fn skips_young_listener_under_ide_parent() {
    let procs = vec![
        proc(10, 1, "Cursor Helper", 0.0, 3600, vec![], None),
        proc(400, 10, "node", 0.0, 120, vec![3000], None),
    ];
    let listening = vec![(3000, 400)];
    let out = propose_leftovers(&procs, &listening);
    assert!(out.is_empty());
}

#[test]
fn proposals_sorted_high_before_medium() {
    let procs = vec![
        proc(100, 50, "node", 0.0, STALE_SERVER_SECS, vec![3000], None),
        proc(200, 50, "bun", 0.0, IDLE_LISTENER_SECS, vec![8787], None),
    ];
    let listening = vec![(3000, 100), (8787, 200)];
    let out = propose_leftovers(&procs, &listening);
    assert_eq!(out.len(), 2);
    assert_eq!(out[0].process.pid, 100);
    assert_eq!(out[1].process.pid, 200);
}

#[test]
fn zombie_is_listed_with_parent_and_not_a_kill_target() {
    let procs = vec![
        proc(
            42,
            1,
            "vite",
            0.0,
            3600,
            vec![],
            Some("node_modules/.bin/vite dev"),
        ),
        zombie(900, 42, "node", 30),
        proc(100, 7, "bun", 0.0, STALE_SERVER_SECS, vec![3000], None),
    ];
    let listening = vec![(3000, 100)];
    let out = propose_leftovers(&procs, &listening);
    assert!(out.iter().all(|c| c.process.pid != 900));
    assert!(out.iter().all(|c| !c.process.is_zombie));
    assert!(out.iter().any(|c| c.process.pid == 100));

    let notices = zombie_notices(&procs);
    assert_eq!(notices.len(), 1);
    let z = &notices[0];
    assert_eq!(z.pid, 900);
    assert_eq!(z.name, "node");
    assert_eq!(z.parent_pid, 42);
    assert_eq!(z.parent_name, "vite");
    assert!(z.suggested_action.contains("vite"));
    assert!(z.suggested_action.contains("42"));
    assert_eq!(z.listing_line(), "node pid 900 parent vite (pid 42)");
}

#[test]
fn zombie_stale_listener_is_not_a_kill_target() {
    let mut z = zombie(901, 42, "node", STALE_SERVER_SECS);
    z.ports = vec![3000];
    let procs = vec![proc(42, 1, "zsh", 0.0, 3600, vec![], None), z];
    let out = propose_leftovers(&procs, &[(3000, 901)]);
    assert!(out.iter().all(|c| c.process.pid != 901));
    let notices = zombie_notices(&procs);
    assert_eq!(notices[0].parent_name, "zsh");
    assert!(notices[0].suggested_action.contains("zsh"));
}

#[test]
fn missing_zombie_parent_is_named_for_the_init_process() {
    let procs = vec![zombie(77, 1, "node", 10)];
    let launchd = zombie_notices_for(&procs, InitProcess::Launchd);
    assert_eq!(launchd[0].parent_pid, 1);
    assert_eq!(launchd[0].parent_name, "launchd");
    assert!(launchd[0].suggested_action.contains("launchd"));
    assert!(launchd[0].listing_line().contains("parent launchd (pid 1)"));

    let reaper = zombie_notices_for(&procs, InitProcess::Reaper);
    assert_eq!(reaper[0].parent_name, "init");
    assert!(reaper[0].suggested_action.contains("init"));
    assert!(reaper[0].listing_line().contains("parent init (pid 1)"));
}

#[test]
fn protected_zombie_is_not_listed_or_proposed() {
    let name = if cfg!(target_os = "linux") {
        "systemd"
    } else {
        "launchd"
    };
    let procs = vec![zombie(9, 1, name, 10)];
    assert!(zombie_notices(&procs).is_empty());
    assert!(propose_leftovers(&procs, &[]).is_empty());
}

#[test]
fn skips_postgres_and_redis_without_stale_signals() {
    let procs = vec![
        proc(905, 1, "postgres", 2.0, 3600, vec![5432], None),
        proc(906, 1, "redis-server", 1.0, 3600, vec![6379], None),
    ];
    let listening = vec![(5432, 905), (6379, 906)];
    let out = propose_leftovers(&procs, &listening);
    assert!(out.is_empty());
}

fn with_cwd(mut info: ProcessInfo, cwd: &str) -> ProcessInfo {
    info.cwd = Some(cwd.to_string());
    info
}

fn launchd(procs: &[ProcessInfo], listening: &[(u16, u32)], has_tty: bool) -> Vec<CleanCandidate> {
    propose_leftovers_for(procs, listening, InitProcess::Launchd, &move |_| has_tty)
}

#[test]
fn host_init_process_matches_target_os() {
    if cfg!(target_os = "macos") {
        assert_eq!(sweeper::clean::host_init_process(), InitProcess::Launchd);
    } else {
        assert_eq!(sweeper::clean::host_init_process(), InitProcess::Reaper);
    }
}

#[test]
fn launchd_ppid1_name_hint_alone_is_not_a_leftover() {
    let procs = vec![proc(7701, 1, "chrome", 0.2, 86_400, vec![], None)];
    let out = launchd(&procs, &[], false);
    assert!(out.is_empty());
}

#[test]
fn launchd_detached_project_cwd_is_orphan_at_low_confidence() {
    let tmp = tempfile::tempdir().unwrap();
    let app = tmp.path().join("my-app");
    std::fs::create_dir_all(&app).unwrap();
    std::fs::write(app.join("package.json"), "{}\n").unwrap();
    let procs = vec![with_cwd(
        proc(7703, 1, "node", 0.0, 3600, vec![], None),
        app.to_str().unwrap(),
    )];
    let detached = launchd(&procs, &[], false);
    assert_eq!(detached.len(), 1);
    assert!(detached[0].reasons.iter().any(|r| r == "orphan-ppid"));
    assert_eq!(confidence_level(&detached[0]), "low");

    let attached = launchd(&procs, &[], true);
    assert!(
        attached.is_empty(),
        "a controlling TTY means PPID 1 is not an orphan signal"
    );
}

#[test]
fn launchd_flags_dev_command_after_shell_exit() {
    let procs = vec![proc(7702, 1, "node", 0.0, 3600, vec![], Some("pnpm dev"))];
    let detached = launchd(&procs, &[], false);
    assert_eq!(detached.len(), 1);
    assert!(detached[0].reasons.iter().any(|r| r == "stack:pnpm"));
    assert!(detached[0].reasons.iter().any(|r| r == "orphan-ppid"));
    assert_eq!(confidence_level(&detached[0]), "low");

    let attached = launchd(&procs, &[], true);
    assert!(attached.is_empty());
}

#[test]
fn app_bundle_excluded_without_another_signal() {
    let procs = vec![with_cwd(
        proc(
            501,
            1,
            "Google Chrome",
            1.2,
            86_400,
            vec![],
            Some("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"),
        ),
        "/",
    )];
    for init in [InitProcess::Launchd, InitProcess::Reaper] {
        let out = propose_leftovers_for(&procs, &[], init, &|_| false);
        assert!(
            out.is_empty(),
            "{init:?} must not propose an .app executable on PPID 1 alone"
        );
    }
}

#[test]
fn app_bundle_stale_listener_is_still_proposed() {
    let procs = vec![with_cwd(
        proc(
            7704,
            1,
            "node",
            0.0,
            STALE_SERVER_SECS,
            vec![3000],
            Some("/Applications/DevHelper.app/Contents/MacOS/node"),
        ),
        "/Users/dev/my-app",
    )];
    let listening = vec![(3000, 7704)];
    let out = launchd(&procs, &listening, false);
    assert_eq!(out.len(), 1);
    assert!(out[0].reasons.iter().any(|r| r == "stale-server"));
}

#[test]
fn launchd_skips_docker_app_bundle() {
    let procs = vec![with_cwd(
        proc(
            8801,
            1,
            "com.docker.backend",
            0.4,
            86_400,
            vec![],
            Some("/Applications/Docker.app/Contents/MacOS/com.docker.backend"),
        ),
        "/",
    )];
    let out = launchd(&procs, &[], false);
    assert!(out.is_empty());
}

/// GUI browser, its crashpad handler, and a dev server reparented to launchd.
fn macos_ppid1_fixture() -> Vec<ProcessInfo> {
    vec![
        with_cwd(
            proc(
                501,
                1,
                "Google Chrome",
                1.2,
                86_400,
                vec![],
                Some("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"),
            ),
            "/",
        ),
        proc(
            502,
            1,
            "chrome_crashpad_handler",
            0.0,
            86_400,
            vec![],
            Some(
                "/Applications/Google Chrome.app/Contents/Frameworks/Google Chrome Framework.framework/Helpers/chrome_crashpad_handler",
            ),
        ),
        with_cwd(
            proc(
                503,
                1,
                "node",
                0.0,
                7_200,
                vec![],
                Some("node ./node_modules/.bin/vite"),
            ),
            "/Users/dev/my-app",
        ),
    ]
}

#[test]
fn golden_launchd_skips_gui_apps_and_keeps_orphaned_dev_server() {
    std::env::set_var("NO_COLOR", "1");
    let out = launchd(&macos_ppid1_fixture(), &[], false);
    assert_eq!(out.len(), 1, "only the orphaned dev server is a leftover");
    assert_eq!(out[0].process.pid, 503);
    assert!(out[0].reasons.iter().any(|r| r == "orphan-ppid"));
    assert_eq!(confidence_level(&out[0]), "low");

    let actual = format_candidate_block(&out[0]);
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/golden/clean_macos_launchd.txt"
    );
    if std::env::var("UPDATE_GOLDEN").ok().as_deref() == Some("1") {
        std::fs::write(path, &actual).expect("write golden");
        return;
    }
    let expected = std::fs::read_to_string(path).expect("read golden");
    assert_eq!(actual, expected);
}
