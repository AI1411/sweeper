//! A reader that closes early must not make a listing command panic.
//!
//! Rust ignores `SIGPIPE`, so `println!` turns `EPIPE` into
//! `failed printing to stdout: Broken pipe`. These tests close the read end
//! before the process writes. Stderr must be empty aside from the optional
//! lsof fallback note, which is printed when native port lookup is unavailable
//! and is not a panic.

use std::process::{Command, Stdio};

use nix::unistd::pipe;

const LSOF_FALLBACK_NOTE: &str = "note: native port lookup unavailable; falling back to lsof";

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

fn stderr_without_port_note(stderr: &str) -> String {
    stderr
        .lines()
        .filter(|line| *line != LSOF_FALLBACK_NOTE)
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn listing_commands_closed_pipe_has_empty_stderr() {
    for args in [
        &["history"][..],
        &["ports"][..],
        &["top", "--dry-run"][..],
        &["project"][..],
    ] {
        let output = run_with_closed_stdout(args);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !stderr.contains("panicked") && !stderr.contains("Broken pipe"),
            "sw {} with stdout closed early should not panic\nstderr:\n{stderr}",
            args.join(" ")
        );
        let rest = stderr_without_port_note(&stderr);
        assert!(
            rest.is_empty(),
            "sw {} with stdout closed early should not panic\nstderr:\n{stderr}",
            args.join(" ")
        );
    }
}
