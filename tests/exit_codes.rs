//! Each documented exit status, exercised through the `sw` binary.

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const STATUS_LINES: &[&str] = &[
    "  0    all targets terminated",
    "  1    no match",
    "  2    usage error",
    "  3    at least one target still alive or skipped",
    "  130  cancelled",
];

const LISTEN_AND_SLEEP: &str = "\
import socket, time\n\
s = socket.socket()\n\
s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)\n\
s.bind(('127.0.0.1', 0))\n\
s.listen(1)\n\
print(s.getsockname()[1], flush=True)\n\
time.sleep(120)\n";

const IGNORE_SIGTERM: &str = "\
import signal, socket, time\n\
signal.signal(signal.SIGTERM, signal.SIG_IGN)\n\
s = socket.socket()\n\
s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)\n\
s.bind(('127.0.0.1', 0))\n\
s.listen(1)\n\
print(s.getsockname()[1], flush=True)\n\
time.sleep(120)\n";

/// Drive `sw` with a terminal stdin so a typed answer is a real confirmation.
const PTY_DRIVER: &str = r#"
import os, pty, select, subprocess, sys
master, slave = pty.openpty()
proc = subprocess.Popen(
    sys.argv[1:],
    stdin=slave,
    stdout=slave,
    stderr=slave,
    close_fds=True,
)
os.close(slave)
payload = sys.stdin.buffer.read()
if payload:
    os.write(master, payload)
out = bytearray()
while True:
    exited = proc.poll() is not None
    timeout = 0 if exited else 0.2
    ready, _, _ = select.select([master], [], [], timeout)
    if ready:
        try:
            chunk = os.read(master, 4096)
        except OSError:
            chunk = b""
        if chunk:
            out += chunk
            continue
        if exited:
            break
    elif exited:
        break
rc = proc.wait()
sys.stdout.buffer.write(out)
raise SystemExit(rc if 0 <= rc <= 255 else 1)
"#;

fn run_sw(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_sw"))
        .args(args)
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .output()
        .unwrap_or_else(|err| panic!("run sw {args:?}: {err}"))
}

fn run_sw_on_terminal(args: &[&str], typed: &str) -> std::process::Output {
    let mut child = Command::new("python3")
        .arg("-c")
        .arg(PTY_DRIVER)
        .arg(env!("CARGO_BIN_EXE_sw"))
        .args(args)
        .env("NO_COLOR", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|err| panic!("spawn pty driver: {err}"));
    {
        let mut stdin = child.stdin.take().expect("pty stdin");
        stdin
            .write_all(typed.as_bytes())
            .unwrap_or_else(|err| panic!("write pty stdin: {err}"));
    }
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if started.elapsed() > Duration::from_secs(20) => {
                let _ = child.kill();
                panic!("sw on a terminal did not exit");
            }
            Ok(None) => thread::sleep(Duration::from_millis(30)),
            Err(err) => panic!("wait for pty sw: {err}"),
        }
    }
    child
        .wait_with_output()
        .unwrap_or_else(|err| panic!("pty output: {err}"))
}

struct Listener {
    child: Child,
    port: u16,
}

impl Listener {
    fn spawn(script: &str) -> Self {
        let mut child = Command::new("python3")
            .args(["-c", script])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn listener");
        let mut stdout = BufReader::new(child.stdout.take().expect("listener stdout"));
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

fn dry_run_pids(port_arg: &str) -> (i32, String, Vec<u32>) {
    let output = run_sw(&[port_arg, "--dry-run"]);
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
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
    (output.status.code().unwrap_or(-1), stdout, pids)
}

fn wait_until_listed(listener: &Listener) {
    let port_arg = listener.port_arg();
    for _ in 0..50 {
        let (code, _stdout, pids) = dry_run_pids(&port_arg);
        if code == 0 && pids == vec![listener.pid()] {
            return;
        }
        thread::sleep(Duration::from_millis(100));
    }
    let (code, stdout, pids) = dry_run_pids(&port_arg);
    panic!(
        "listener pid {} on {port_arg} was not listed (code={code}, pids={pids:?})\n{stdout}",
        listener.pid()
    );
}

fn process_comm(pid: u32) -> String {
    let output = Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "comm="])
        .output()
        .expect("ps");
    let text = String::from_utf8_lossy(&output.stdout);
    let name = text.trim().rsplit('/').next().unwrap_or("").to_string();
    assert!(!name.is_empty(), "ps comm for {pid} was empty: {text:?}");
    name
}

fn output_text(output: &std::process::Output) -> (String, String) {
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[test]
fn help_readme_and_man_page_list_every_status() {
    let output = run_sw(&["--help"]);
    let (stdout, stderr) = output_text(&output);
    assert!(
        output.status.success(),
        "sw --help failed\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    for line in STATUS_LINES {
        assert!(
            stdout.contains(line),
            "--help is missing {line:?}\n{stdout}"
        );
    }
    let root = env!("CARGO_MANIFEST_DIR");
    for relative in ["README.md", "docs/sw.1.md"] {
        let text = std::fs::read_to_string(format!("{root}/{relative}"))
            .unwrap_or_else(|err| panic!("read {relative}: {err}"));
        for line in STATUS_LINES {
            assert!(text.contains(line), "{relative} is missing {line:?}");
        }
    }
}

#[test]
fn no_match_exits_1() {
    let output = run_sw(&["zzzzzzqqqqqqxxxxxx9999"]);
    let (stdout, stderr) = output_text(&output);
    assert_eq!(
        output.status.code(),
        Some(1),
        "name with no match\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("No processes matching"),
        "stdout:\n{stdout}"
    );

    let dry = run_sw(&["zzzzzzqqqqqqxxxxxx9999", "--dry-run"]);
    assert_eq!(
        dry.status.code(),
        Some(1),
        "--dry-run with no match still exits 1\n{}",
        String::from_utf8_lossy(&dry.stdout)
    );

    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    drop(listener);
    let port_arg = format!(":{port}");
    let output = run_sw(&[&port_arg]);
    let (stdout, stderr) = output_text(&output);
    assert_eq!(
        output.status.code(),
        Some(1),
        "unused port\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("not in use") || stdout.contains("No listening"),
        "stdout:\n{stdout}"
    );
}

#[test]
fn usage_error_exits_2() {
    let output = run_sw(&["node", "python"]);
    let (stdout, stderr) = output_text(&output);
    assert_eq!(
        output.status.code(),
        Some(2),
        "two names\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
}

#[test]
fn terminated_targets_exit_0() {
    let mut listener = Listener::spawn(LISTEN_AND_SLEEP);
    wait_until_listed(&listener);
    let port_arg = listener.port_arg();
    let output = run_sw(&[&port_arg, "--yes"]);
    let (stdout, stderr) = output_text(&output);
    assert_eq!(
        output.status.code(),
        Some(0),
        "kill should succeed\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        listener.wait_until_exited(),
        "pid {} should have exited\nstdout:\n{stdout}",
        listener.pid()
    );
}

#[test]
fn still_alive_exits_3() {
    let mut listener = Listener::spawn(IGNORE_SIGTERM);
    wait_until_listed(&listener);
    let port_arg = listener.port_arg();
    let output = run_sw(&[&port_arg, "--yes"]);
    let (stdout, stderr) = output_text(&output);
    assert_eq!(
        output.status.code(),
        Some(3),
        "survivor should not be success\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("StillAlive"),
        "stdout should name StillAlive\n{stdout}"
    );
    assert!(
        !listener.has_exited(),
        "SIGTERM was ignored; pid {} must still be alive",
        listener.pid()
    );
}

#[test]
fn skipped_protected_target_exits_3() {
    let mut listener = Listener::spawn(LISTEN_AND_SLEEP);
    wait_until_listed(&listener);
    let name = process_comm(listener.pid());
    let home = tempfile::tempdir().expect("home");
    for relative in [
        ".config/sweeper/protect.toml",
        "Library/Application Support/com.sweeper.sweeper/protect.toml",
    ] {
        let path = home.path().join(relative);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("config dir");
        std::fs::write(&path, format!("{name}\n")).expect("protect.toml");
    }
    let port_arg = listener.port_arg();
    let output = Command::new(env!("CARGO_BIN_EXE_sw"))
        .args([&port_arg, "--yes"])
        .env("NO_COLOR", "1")
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path().join(".config"))
        .env("XDG_DATA_HOME", home.path().join(".local/share"))
        .stdin(Stdio::null())
        .output()
        .expect("run protected sw");
    let (stdout, stderr) = output_text(&output);
    assert_eq!(
        output.status.code(),
        Some(3),
        "protected {name} should be skipped\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("SkippedProtected"),
        "stdout should name the skip\n{stdout}"
    );
    assert!(
        !listener.has_exited(),
        "protected pid {} must stay alive",
        listener.pid()
    );
}

#[test]
fn cancelled_prompt_exits_130() {
    let mut listener = Listener::spawn(LISTEN_AND_SLEEP);
    wait_until_listed(&listener);
    let port_arg = listener.port_arg();
    let output = run_sw_on_terminal(&[&port_arg], "n\n");
    let (stdout, stderr) = output_text(&output);
    assert_eq!(
        output.status.code(),
        Some(130),
        "declined prompt\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("Cancelled"),
        "stdout should say the prompt was cancelled\n{stdout}"
    );
    assert!(
        !listener.has_exited(),
        "cancelling must not signal pid {}",
        listener.pid()
    );
}
