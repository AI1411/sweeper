//! Kill prompts must ignore piped stdin. `--dry-run` and listings still run.

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::Duration;

fn run_sw(args: &[&str], piped: Option<&[u8]>) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_sw"));
    command.args(args).env("NO_COLOR", "1");
    let output = match piped {
        None => command.stdin(Stdio::null()).output(),
        Some(bytes) => {
            command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let mut child = command
                .spawn()
                .unwrap_or_else(|err| panic!("spawn sw: {err}"));
            // Listings exit without reading stdin, so the pipe can close
            // before this write finishes. That is the command ignoring stdin.
            let mut stdin = child.stdin.take().expect("stdin");
            match stdin.write_all(bytes) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::BrokenPipe => {}
                Err(err) => panic!("write stdin: {err}"),
            }
            drop(stdin);
            child.wait_with_output()
        }
    };
    output.unwrap_or_else(|err| panic!("run sw {args:?}: {err}"))
}

/// A process that listens on an ephemeral port. Port search does not treat
/// `sw`'s own threads as targets the way a name query does (the query string
/// is also on those threads' command lines).
struct Listener {
    child: Child,
    port: u16,
}

impl Listener {
    fn spawn() -> Self {
        let mut child = Command::new("python3")
            .args([
                "-c",
                "import socket, time\n\
                 s = socket.socket()\n\
                 s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)\n\
                 s.bind(('127.0.0.1', 0))\n\
                 s.listen(1)\n\
                 print(s.getsockname()[1], flush=True)\n\
                 time.sleep(120)\n",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn python listener");
        let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));
        let mut line = String::new();
        stdout.read_line(&mut line).expect("read listener port");
        let port: u16 = line
            .trim()
            .parse()
            .unwrap_or_else(|_| panic!("listener port line: {line:?}"));
        Self { child, port }
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn port_arg(&self) -> String {
        format!(":{}", self.port)
    }

    /// `kill(pid, 0)` still succeeds for a zombie, so reap the child instead.
    fn has_exited(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(Some(_)) | Err(_))
    }

    fn wait_until_exited(&mut self) -> bool {
        for _ in 0..40 {
            if self.has_exited() {
                return true;
            }
            thread::sleep(Duration::from_millis(25));
        }
        false
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn dry_run_pids(port_arg: &str) -> (bool, String, String, Vec<u32>) {
    let output = run_sw(&[port_arg, "--dry-run"], None);
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let mut pids = Vec::new();
    for line in stdout.lines() {
        if line.contains("skip") {
            continue;
        }
        let Some((_, rest)) = line.split_once(" pid ") else {
            continue;
        };
        let digits: String = rest
            .trim()
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        if let Ok(pid) = digits.parse::<u32>() {
            if !digits.is_empty() {
                pids.push(pid);
            }
        }
    }
    (output.status.success(), stdout, stderr, pids)
}

fn wait_until_listed(listener: &Listener) {
    let port_arg = listener.port_arg();
    for _ in 0..50 {
        let (ok, _stdout, _stderr, pids) = dry_run_pids(&port_arg);
        if ok && pids == vec![listener.pid()] {
            return;
        }
        thread::sleep(Duration::from_millis(100));
    }
    let (ok, stdout, stderr, pids) = dry_run_pids(&port_arg);
    panic!(
        "listener pid {} on {} was not the only dry-run target (ok={ok}, pids={pids:?})\nstdout={stdout}\nstderr={stderr}",
        listener.pid(),
        port_arg
    );
}

#[test]
fn piped_yes_does_not_kill_and_exits_nonzero() {
    let mut listener = Listener::spawn();
    wait_until_listed(&listener);
    let port_arg = listener.port_arg();

    let output = run_sw(&[&port_arg], Some(b"y\ny\n"));
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "piped y should refuse the kill\nstdout={stdout}\nstderr={stderr}"
    );
    assert!(
        stderr.contains("non-terminal") && stderr.contains("--yes"),
        "stderr should explain the refusal\n{stderr}"
    );
    assert!(
        !listener.has_exited(),
        "piped y must not signal pid {}\nstdout={stdout}\nstderr={stderr}",
        listener.pid()
    );
}

#[test]
fn yes_flag_kills_without_reading_stdin() {
    let mut listener = Listener::spawn();
    wait_until_listed(&listener);
    let port_arg = listener.port_arg();

    let output = run_sw(&[&port_arg, "--yes"], None);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "--yes should confirm the kill\nstdout={stdout}\nstderr={stderr}"
    );
    assert!(
        listener.wait_until_exited(),
        "--yes should have signaled pid {}\nstdout={stdout}\nstderr={stderr}",
        listener.pid()
    );
}

#[test]
fn dry_run_with_piped_yes_sends_no_signal() {
    let mut listener = Listener::spawn();
    wait_until_listed(&listener);

    let output = run_sw(&[&listener.port_arg(), "--dry-run"], Some(b"y\n"));
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "dry-run should succeed without a terminal\nstdout={stdout}\nstderr={stderr}"
    );
    assert!(
        stdout.contains("No signals sent."),
        "dry-run should say no signals were sent\n{stdout}"
    );
    assert!(
        !listener.has_exited(),
        "dry-run must leave the process alive"
    );
}

#[test]
fn listing_commands_run_without_a_terminal() {
    for args in [
        &["ports"][..],
        &["history"],
        &["project"],
        &["top", "--dry-run"],
        &["top", "--json"],
        &["clean", "--json"],
        &["clean", "--dry-run"],
        &["completions", "bash"],
        &[":1", "--dry-run"],
    ] {
        let output = run_sw(args, Some(b"y\n"));
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        if args == [":1", "--dry-run"].as_slice()
            && (stdout.contains("not in use") || stdout.contains("No listening"))
        {
            assert_eq!(
                output.status.code(),
                Some(1),
                "an unused port is no match\nstdout={stdout}\nstderr={stderr}"
            );
        } else {
            assert!(
                output.status.success(),
                "sw {} should work without a terminal\nstdout={stdout}\nstderr={stderr}",
                args.join(" ")
            );
        }
        assert!(
            !stderr.contains("non-terminal"),
            "listing command should not refuse stdin\nstderr={stderr}"
        );
    }
}

#[test]
fn top_kill_prompt_refuses_piped_stdin() {
    let output = run_sw(&["top"], Some(b"1\ny\n"));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "sw top should refuse a piped rank\nstderr={stderr}"
    );
    assert!(
        stderr.contains("terminal"),
        "stderr should explain the refusal\n{stderr}"
    );
}
