//! A reader that closes early must not make a listing command panic.
//!
//! Rust ignores `SIGPIPE`, so `println!` turns `EPIPE` into
//! `failed printing to stdout: Broken pipe`. These tests close the read end
//! before the process writes and require stderr to stay empty. `sw ports` may
//! print one lsof fallback note when native lookup is unavailable; that note
//! is not a panic.

use std::process::{Command, Stdio};

use nix::unistd::pipe;

fn run_with_closed_stdout(args: &[&str]) -> std::process::Output {
    let (read_end, write_end) = pipe().expect("open pipe");
    // Close the read end before spawn so the first stdout write is EPIPE.
    drop(read_end);
    Command::new(env!("CARGO_BIN_EXE_sw"))
        .args(args)
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::from(write_end))
        .stderr(Stdio::piped())
        .output()
        .unwrap_or_else(|err| panic!("spawn sw {args:?}: {err}"))
}

const LSOF_FALLBACK_NOTE: &str = "note: native port lookup unavailable; falling back to lsof";

fn assert_no_broken_pipe_panic(args: &[&str], stderr: &str) {
    assert!(
        !stderr.contains("panicked") && !stderr.contains("Broken pipe"),
        "sw {} with stdout closed early should not panic\nstderr:\n{stderr}",
        args.join(" ")
    );
}

#[test]
fn listing_commands_closed_pipe_has_empty_stderr() {
    for args in [
        &["history"][..],
        &["top", "--dry-run"][..],
        &["project"][..],
    ] {
        let output = run_with_closed_stdout(args);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_no_broken_pipe_panic(args, &stderr);
        assert!(
            stderr.is_empty(),
            "sw {} with stdout closed early should not panic\nstderr:\n{stderr}",
            args.join(" ")
        );
    }
}

#[test]
fn ports_closed_pipe_does_not_panic() {
    let args = &["ports"][..];
    let output = run_with_closed_stdout(args);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_no_broken_pipe_panic(args, &stderr);
    let extra: Vec<_> = stderr
        .lines()
        .filter(|line| *line != LSOF_FALLBACK_NOTE)
        .collect();
    assert!(
        extra.is_empty(),
        "sw ports stderr should only be the optional lsof note, got:\n{stderr}"
    );
}
