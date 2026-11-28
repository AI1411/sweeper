//! A reader that closes early must not make a listing command panic.
//!
//! Rust ignores `SIGPIPE`, so `println!` turns `EPIPE` into
//! `failed printing to stdout: Broken pipe`. These tests close the read end
//! before the process writes and require stderr to stay empty.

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
            stderr.is_empty(),
            "sw {} with stdout closed early should not panic\nstderr:\n{stderr}",
            args.join(" ")
        );
    }
}
