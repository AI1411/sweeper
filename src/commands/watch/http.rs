use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::time::{Duration, Instant};

const REQUEST_LIMIT: Duration = Duration::from_secs(2);

pub fn validate_path(path: &str) -> Result<(), String> {
    if !path.starts_with('/')
        || path.starts_with("//")
        || path.len() > 8192
        || !path
            .bytes()
            .all(|b| b.is_ascii_graphic() && !matches!(b, b'\\' | b'#'))
    {
        return Err("--http requires a local path (e.g. /health), not a URL".into());
    }
    Ok(())
}

fn remaining(deadline: Instant) -> io::Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or(io::ErrorKind::TimedOut.into())
}

// Connect directly to literal loopback addresses; never resolve a host, use a
// proxy, or follow a Location header.
fn probe(port: u16, path: &str, budget: Duration) -> io::Result<u16> {
    let deadline = Instant::now() + budget.min(REQUEST_LIMIT);
    let mut addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let mut stream = match TcpStream::connect_timeout(&addr, remaining(deadline)?) {
        Ok(stream) => stream,
        Err(_) => {
            addr = SocketAddr::from((Ipv6Addr::LOCALHOST, port));
            TcpStream::connect_timeout(&addr, remaining(deadline)?)?
        }
    };
    let request = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    let mut bytes = request.as_bytes();
    while !bytes.is_empty() {
        stream.set_write_timeout(Some(remaining(deadline)?))?;
        let written = stream.write(bytes)?;
        if written == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        bytes = &bytes[written..];
    }
    let mut buf = [0u8; 16384];
    let mut used = 0;
    while used < buf.len() {
        stream.set_read_timeout(Some(remaining(deadline)?))?;
        let n = stream.read(&mut buf[used..])?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        used += n;
        let mut offset = 0;
        while offset < used {
            let mut headers = [httparse::EMPTY_HEADER; 128];
            let mut response = httparse::Response::new(&mut headers);
            let httparse::Status::Complete(len) = response
                .parse(&buf[offset..used])
                .map_err(|_| io::ErrorKind::InvalidData)?
            else {
                break;
            };
            let code = response.code.ok_or(io::ErrorKind::InvalidData)?;
            // A protocol switch ends HTTP; other 1xx responses precede a final status.
            if code == 101 || !(100..200).contains(&code) {
                return Ok(code);
            }
            offset += len;
        }
        if offset > 0 {
            buf.copy_within(offset..used, 0);
            used -= offset;
        }
    }
    Err(io::ErrorKind::InvalidData.into())
}

pub fn watch(
    port: u16,
    path: &str,
    interval: Duration,
    timeout: Option<Duration>,
    quiet: bool,
    json: bool,
) -> anyhow::Result<()> {
    validate_path(path).map_err(anyhow::Error::msg)?;
    let start = Instant::now();
    let left = || timeout.map_or(Duration::MAX, |limit| limit.saturating_sub(start.elapsed()));
    let mut last = None;
    let mut error = None;
    while !left().is_zero() {
        match probe(port, path, left()) {
            Ok(code) => {
                last = Some(code);
                error = None;
                if (200..300).contains(&code) && !left().is_zero() {
                    if json {
                        return crate::json_output::emit_json(&serde_json::json!({
                            "event":"ready", "port":port, "status":code
                        }));
                    }
                    println!(":{port} ready (HTTP {code})");
                    return Ok(());
                }
            }
            Err(err) => {
                last = None;
                error = Some(err.to_string());
            }
        }
        if !quiet && !json {
            println!(":{port} waiting: {}", outcome(last, error.as_deref()));
        }
        std::thread::sleep(interval.min(left()));
    }
    let message = format!(
        "timeout waiting for :{port}: {}",
        outcome(last, error.as_deref())
    );
    if json {
        crate::json_output::emit_json(&serde_json::json!({
            "timeout":true, "port":port, "error":message, "status":last
        }))?;
    } else {
        eprintln!("{message}");
    }
    crate::exit_code::no_match()
}

fn outcome(status: Option<u16>, error: Option<&str>) -> String {
    status.map_or_else(
        || error.unwrap_or("no response").to_string(),
        |code| format!("HTTP {code}"),
    )
}
