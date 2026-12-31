use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

fn watch(port: u16, timeout: &str, interval: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_sw"))
        .args([
            "watch",
            &format!(":{port}"),
            "--http",
            "/health",
            "--interval",
            interval,
            "--timeout",
            timeout,
            "--quiet",
            "--json",
        ])
        .env("HTTP_PROXY", "http://127.0.0.1:1")
        .output()
        .unwrap()
}

fn serve(server: TcpListener, responses: Vec<String>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        for response in responses {
            let (mut stream, _) = server.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut lines = BufReader::new(&stream).lines();
            assert_eq!(lines.next().unwrap().unwrap(), "GET /health HTTP/1.1");
            for line in lines {
                if line.unwrap().is_empty() {
                    break;
                }
            }
            if response.is_empty() {
                std::thread::sleep(Duration::from_secs(3));
            } else {
                stream.write_all(response.as_bytes()).unwrap();
            }
        }
    })
}

#[test]
fn retries_until_ready_without_logging_body() {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = server.local_addr().unwrap().port();
    let worker = serve(
        server,
        vec![
            "HTTP/1.1 503 Starting\r\nContent-Length: 0\r\n\r\n".into(),
            "HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nsecret".into(),
        ],
    );
    let out = watch(port, "5", "0.5");
    assert!(out.status.success(), "{out:?}");
    worker.join().unwrap();
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["status"], 200);
    assert!(!json.to_string().contains("secret"));
    assert!(out.stderr.is_empty());
}

#[test]
fn waits_for_final_status_after_early_hints() {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = server.local_addr().unwrap().port();
    let padding = "x".repeat(10_000);
    let worker = serve(
        server,
        vec![format!(
            "HTTP/1.1 103 Early Hints\r\nX-Pad: {padding}\r\n\r\n\
             HTTP/1.1 204 No Content\r\nX-Pad: {padding}\r\n\r\n"
        )],
    );
    let out = watch(port, "2", "5");
    assert!(out.status.success(), "{out:?}");
    worker.join().unwrap();
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["status"], 204);
}

#[test]
fn redirects_are_not_followed_and_last_status_is_reported() {
    let target = TcpListener::bind("127.0.0.1:0").unwrap();
    target.set_nonblocking(true).unwrap();
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = server.local_addr().unwrap().port();
    let worker = serve(
        server,
        vec![format!(
            "HTTP/1.1 302 Found\r\nLocation: http://{}/\r\n\r\n",
            target.local_addr().unwrap()
        )],
    );
    let out = watch(port, "1", "5");
    assert_eq!(out.status.code(), Some(1));
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["status"], 302);
    worker.join().unwrap();
    assert_eq!(
        target.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn hanging_request_respects_global_deadline() {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = server.local_addr().unwrap().port();
    let _worker = serve(server, vec![String::new()]);
    let start = Instant::now();
    let out = watch(port, "1", "5");
    assert_eq!(out.status.code(), Some(1));
    assert!(start.elapsed() < Duration::from_millis(2500));
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["timeout"], true);
}

#[test]
fn rejects_non_local_paths_and_incompatible_options() {
    for args in [
        vec!["--http", "//example.org"],
        vec!["--http", "http://example.org"],
        vec!["--http", "/health\r\nHost: x"],
        vec!["--http", "/", "--free"],
        vec!["--http", "/", "--until", "free"],
        vec![":3001", "--http", "/"],
        vec!["--http", "/", "--interval", "NaN"],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_sw"))
            .args(["watch", ":3000", "--timeout", "1"])
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2));
    }
}
