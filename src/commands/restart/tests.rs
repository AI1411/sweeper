use super::*;
use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::time::Duration;

use crate::process::kill::KillOutcome;
use std::cell::RefCell;
use std::os::unix::fs::PermissionsExt;
use std::rc::Rc;

fn proc(argv: Vec<String>, cwd: Option<String>) -> ProcessInfo {
    ProcessInfo {
        uid: None,
        pid: 123,
        ppid: 1,
        name: "python3".into(),
        cpu: 0.0,
        memory_bytes: 1024,
        ports: vec![3000],
        command: argv.first().map(|_| argv.join(" ")),
        argv,
        cwd,
        run_time_secs: 10,
        start_time: 1,
        is_zombie: false,
    }
}

#[test]
fn parses_restart_targets() {
    assert_eq!(parse_restart_target(":3000"), Ok(RestartQuery::Port(3000)));
    assert_eq!(
        parse_restart_target("web"),
        Ok(RestartQuery::Project("web".into()))
    );
    assert!(parse_restart_target("123").is_err());
    assert!(parse_restart_target(":bad").is_err());
}

#[test]
fn rejects_unknown_command_or_cwd_before_killing() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_string_lossy().into_owned();
    let no_command = build_restart_plan(&proc(Vec::new(), Some(cwd.clone()))).unwrap_err();
    assert!(no_command.contains("command line"), "{no_command}");
    let no_cwd = build_restart_plan(&proc(vec!["sh".into()], None)).unwrap_err();
    assert!(no_cwd.contains("working directory"), "{no_cwd}");
    let missing = build_restart_plan(&proc(
        vec!["sh".into()],
        Some(dir.path().join("missing").to_string_lossy().into_owned()),
    ))
    .unwrap_err();
    assert!(missing.contains("no longer exists"), "{missing}");
}

#[test]
fn rejects_executable_missing_from_restart_path_before_killing() {
    let dir = tempfile::tempdir().unwrap();
    let process = proc(
        vec!["sweeper-definitely-missing".into()],
        Some(dir.path().to_string_lossy().into_owned()),
    );
    let err = build_restart_plan(&process).unwrap_err();
    assert!(err.contains("not available on the restart PATH"), "{err}");
}

#[test]
fn skips_path_candidate_current_user_cannot_execute() {
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("first");
    let second = dir.path().join("second");
    std::fs::create_dir_all(&first).unwrap();
    std::fs::create_dir_all(&second).unwrap();
    for directory in [&first, &second] {
        let executable = directory.join("sweeper-custom-dev");
        std::fs::write(&executable, "#!/bin/sh\nexit 0\n").unwrap();
    }
    let mut denied_permissions = first
        .join("sweeper-custom-dev")
        .metadata()
        .unwrap()
        .permissions();
    denied_permissions.set_mode(0o011);
    std::fs::set_permissions(first.join("sweeper-custom-dev"), denied_permissions).unwrap();
    let mut allowed_permissions = second
        .join("sweeper-custom-dev")
        .metadata()
        .unwrap()
        .permissions();
    allowed_permissions.set_mode(0o755);
    std::fs::set_permissions(second.join("sweeper-custom-dev"), allowed_permissions).unwrap();
    let path = OsString::from(format!("PATH={}:{}", first.display(), second.display()));
    let environment = vec![split_environment_entry(&path).unwrap()];
    let resolved = resolve_restart_program(
        "sweeper-custom-dev",
        &dir.path().to_string_lossy(),
        &environment,
    )
    .unwrap();
    assert_eq!(resolved, second.join("sweeper-custom-dev"));
}

#[test]
fn resolves_executable_with_captured_process_path() {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let executable = bin.join("sweeper-custom-dev");
    std::fs::write(&executable, "#!/bin/sh\nexit 0\n").unwrap();
    let mut permissions = executable.metadata().unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&executable, permissions).unwrap();
    let path = OsString::from(format!("PATH={}", bin.display()));
    let environment = vec![split_environment_entry(&path).unwrap()];
    let resolved = resolve_restart_program(
        "sweeper-custom-dev",
        &dir.path().to_string_lossy(),
        &environment,
    )
    .unwrap();
    assert_eq!(resolved, executable);
}

#[test]
fn captures_current_process_environment() {
    let environment = capture_process_environment(std::process::id());
    assert!(
        environment.iter().any(|(key, _)| key.as_bytes() == b"PATH"),
        "expected PATH in captured environment"
    );
}

#[test]
fn normal_flow_kills_waits_and_spawns() {
    let dir = tempfile::tempdir().unwrap();
    let process = proc(
        vec!["sh".into(), "-c".into(), "sleep 60".into()],
        Some(dir.path().to_string_lossy().into_owned()),
    );
    let plan = build_restart_plan(&process).unwrap();
    let events = Rc::new(RefCell::new(Vec::new()));
    let kill_events = Rc::clone(&events);
    let wait_events = Rc::clone(&events);
    let spawn_events = Rc::clone(&events);
    let execution = execute_restart_plan(
        &plan,
        false,
        false,
        |_| Ok(true),
        move |_, _| {
            kill_events.borrow_mut().push("kill");
            Ok(KillOutcome::Terminated)
        },
        move |_| {
            wait_events.borrow_mut().push("wait");
            Ok(())
        },
        move |_| {
            spawn_events.borrow_mut().push("spawn");
            Ok(456)
        },
    )
    .unwrap();
    assert_eq!(execution.status, RestartStatus::Restarted);
    assert_eq!(execution.new_pid, Some(456));
    assert_eq!(events.borrow().as_slice(), ["kill", "wait", "spawn"]);
}

#[test]
fn cancellation_happens_before_kill() {
    let dir = tempfile::tempdir().unwrap();
    let process = proc(
        vec!["sh".into()],
        Some(dir.path().to_string_lossy().into_owned()),
    );
    let plan = build_restart_plan(&process).unwrap();
    let execution = execute_restart_plan(
        &plan,
        false,
        false,
        |_| Ok(false),
        |_, _| panic!("must not kill after cancellation"),
        |_| panic!("must not wait after cancellation"),
        |_| panic!("must not spawn after cancellation"),
    )
    .unwrap();
    assert_eq!(execution.status, RestartStatus::Cancelled);
}

#[test]
fn dry_run_happens_before_confirmation_and_kill() {
    let dir = tempfile::tempdir().unwrap();
    let process = proc(
        vec!["sh".into()],
        Some(dir.path().to_string_lossy().into_owned()),
    );
    let plan = build_restart_plan(&process).unwrap();
    let execution = execute_restart_plan(
        &plan,
        true,
        false,
        |_| panic!("must not confirm during dry run"),
        |_, _| panic!("must not kill during dry run"),
        |_| panic!("must not wait during dry run"),
        |_| panic!("must not spawn during dry run"),
    )
    .unwrap();
    assert_eq!(execution.status, RestartStatus::DryRun);
}

#[test]
fn port_wait_times_out() {
    let err = wait_for_ports_free_with(&[3000], |_| Ok(vec![123]), 3, Duration::ZERO).unwrap_err();
    assert!(err.to_string().contains("timed out"), "{err}");
    assert!(err.to_string().contains(":3000"), "{err}");
}

#[test]
fn restart_failure_after_kill_says_process_was_killed() {
    let dir = tempfile::tempdir().unwrap();
    let process = proc(
        vec!["sh".into()],
        Some(dir.path().to_string_lossy().into_owned()),
    );
    let plan = build_restart_plan(&process).unwrap();
    let execution = execute_restart_plan(
        &plan,
        false,
        false,
        |_| Ok(true),
        |_, _| Ok(KillOutcome::Terminated),
        |_| anyhow::bail!("timed out waiting for port :3000 to be free"),
        |_| panic!("must not spawn after wait failure"),
    )
    .unwrap();
    assert_eq!(execution.status, RestartStatus::RestartFailed);
    assert!(execution
        .error
        .as_deref()
        .unwrap()
        .contains("process was killed"));
}

#[test]
fn selection_requires_exactly_one_process() {
    let one = parse_selection("2", 3, ParseHigh::None).unwrap();
    assert_eq!(one, vec![1]);
    assert_eq!(parse_selection("q", 3, ParseHigh::None), Some(vec![]));
    assert_ne!(parse_selection("1,2", 3, ParseHigh::None).unwrap().len(), 1);
}

#[test]
fn shared_reader_preserves_confirmation_after_selection() {
    let mut input = std::io::Cursor::new(&b"1\ny\n"[..]);
    let mut first = String::new();
    input.read_line(&mut first).unwrap();
    assert_eq!(first, "1\n");
    assert!(confirm_read("Restart?", false, true, &mut input).unwrap());
}

#[test]
fn relative_executable_resolves_against_original_cwd() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_string_lossy().into_owned();
    std::fs::create_dir_all(dir.path().join("bin")).unwrap();
    let executable = dir.path().join("bin/dev");
    std::fs::write(&executable, "#!/bin/sh\nexit 0\n").unwrap();
    let mut permissions = executable.metadata().unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&executable, permissions).unwrap();
    let process = proc(vec!["./bin/dev".into()], Some(cwd.clone()));
    let plan = build_restart_plan(&process).unwrap();
    assert_eq!(plan.program, Path::new(&cwd).join("./bin/dev"));
}

#[test]
fn shell_join_quotes_spaces() {
    assert_eq!(
        shell_join(&["node".into(), "my app.js".into()]),
        "node 'my app.js'"
    );
}

#[test]
fn invalid_interactive_selection_is_no_match_not_cancelled() {
    let mut first = proc(vec!["sh".into()], Some("/tmp".into()));
    first.pid = 111;
    let mut second = first.clone();
    second.pid = 222;
    let procs = vec![first, second];

    let mut invalid = &b"9\n"[..];
    let resolution = resolve_restart_process(
        &procs,
        &[],
        &RestartQuery::Port(3000),
        false,
        false,
        true,
        &mut invalid,
    )
    .unwrap();
    assert!(matches!(resolution, RestartResolution::NoMatch));

    let mut cancel = &b"q\n"[..];
    let resolution = resolve_restart_process(
        &procs,
        &[],
        &RestartQuery::Port(3000),
        false,
        false,
        true,
        &mut cancel,
    )
    .unwrap();
    assert!(matches!(resolution, RestartResolution::Cancelled));
}
