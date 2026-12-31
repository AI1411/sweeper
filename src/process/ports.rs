use std::sync::{Mutex, Once, OnceLock};
use std::time::{Duration, Instant};

use std::collections::HashMap;

use crate::error::{Result, SweeperError};
use crate::external::{self, Tool};
use crate::process::ports_native;
use crate::process::ProcessInfo;

static LSOF_FALLBACK_HINT: Once = Once::new();
const PORT_CACHE_TTL: Duration = Duration::from_secs(3);

struct PortCacheEntry {
    expires: Instant,
    pairs: Vec<(u16, u32)>,
}

static PORT_CACHE: OnceLock<Mutex<Option<PortCacheEntry>>> = OnceLock::new();

pub fn clear_port_cache() {
    if let Some(lock) = PORT_CACHE.get() {
        *lock.lock().expect("port cache lock") = None;
    }
}

fn hint_lsof_fallback() {
    LSOF_FALLBACK_HINT.call_once(|| {
        eprintln!("note: native port lookup unavailable; falling back to lsof");
    });
}

/// Parse one `lsof -nP -iTCP -sTCP:LISTEN` style line → (pid, port)
pub fn parse_lsof_listen_line(line: &str) -> Option<(u32, u16)> {
    if !line.contains("(LISTEN)") {
        return None;
    }
    let parts: Vec<&str> = line.split_whitespace().collect();
    if parts.len() < 9 {
        return None;
    }
    let pid: u32 = parts[1].parse().ok()?;
    let name_field = parts
        .iter()
        .rev()
        .find(|p| p.contains(':') && !p.contains("->"))?;
    let port_str = name_field.rsplit(':').next()?;
    let port: u16 = port_str.parse().ok()?;
    Some((pid, port))
}

/// `lsof` exits 1 with empty stdout when no file matches.
fn lsof_exit_means_no_matches(status_code: Option<i32>, stdout_empty: bool) -> bool {
    stdout_empty && status_code == Some(1)
}

fn listening_ports_lsof() -> Result<Vec<(u16, u32)>> {
    let output = external::output(Tool::Lsof, &["-nP", "-iTCP", "-sTCP:LISTEN"])
        .map_err(|e| SweeperError::Lsof(e.to_string()))?;
    if !output.status.success() && output.stdout.is_empty() {
        // A machine with no TCP listeners must stay `Ok([])`. That is what the
        // native scan returned before an empty result fell back to lsof.
        if lsof_exit_means_no_matches(output.status.code(), true) {
            return Ok(Vec::new());
        }
        return Err(SweeperError::Lsof(format!(
            "exit {}",
            output.status.code().unwrap_or(-1)
        )));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut pairs = Vec::new();
    for line in text.lines().skip(1) {
        if let Some((pid, port)) = parse_lsof_listen_line(line) {
            pairs.push((port, pid));
        }
    }
    Ok(pairs)
}

fn pids_for_port_lsof(port: u16) -> Result<Vec<u32>> {
    let port_arg = format!("-iTCP:{port}");
    let output = external::output(Tool::Lsof, &["-nP", &port_arg, "-sTCP:LISTEN", "-t"])
        .map_err(|e| SweeperError::Lsof(e.to_string()))?;
    if !output.status.success()
        && !(lsof_exit_means_no_matches(output.status.code(), output.stdout.is_empty())
            && output.stderr.is_empty())
    {
        return Err(SweeperError::Lsof(output.status.to_string()));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut pids = Vec::new();
    for line in text.lines() {
        pids.push(
            line.trim()
                .parse::<u32>()
                .map_err(|_| SweeperError::Lsof("invalid PID".into()))?,
        );
    }
    Ok(pids)
}

/// Fresh, read-only observations. An unknown socket owner is not a free port.
pub(crate) fn observe_ports(ports: &[u16]) -> Result<HashMap<u16, Vec<Option<u32>>>> {
    let mut result: HashMap<_, Vec<_>> = ports.iter().map(|&port| (port, vec![])).collect();
    #[cfg(target_os = "linux")]
    for (port, pid) in ports_native::observe_listeners()? {
        if let Some(pids) = result.get_mut(&port) {
            pids.push(pid);
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let listeners = ports_native::try_listening_ports()
            .transpose()?
            .unwrap_or_default();
        for (port, pid) in listeners {
            if let Some(pids) = result.get_mut(&port) {
                pids.push(Some(pid));
            }
        }
        if ports.len() == 1 {
            if let Some(pids) = result.get_mut(&ports[0]).filter(|pids| pids.is_empty()) {
                pids.extend(pids_for_port_lsof(ports[0])?.into_iter().map(Some));
            }
        } else if result.values().any(Vec::is_empty) {
            for (port, pid) in scan_lsof_listeners()? {
                if let Some(pids) = result.get_mut(&port) {
                    pids.push(Some(pid));
                }
            }
        }
    }
    for pids in result.values_mut() {
        pids.sort_unstable();
        pids.dedup();
    }
    Ok(result)
}

#[cfg(not(target_os = "linux"))]
fn scan_lsof_listeners() -> Result<Vec<(u16, u32)>> {
    let output = external::output(Tool::Lsof, &["-nP", "-iTCP", "-sTCP:LISTEN", "-Fpn"])
        .map_err(|e| SweeperError::Lsof(e.to_string()))?;
    if !output.status.success()
        && !(lsof_exit_means_no_matches(output.status.code(), output.stdout.is_empty())
            && output.stderr.is_empty())
    {
        return Err(SweeperError::Lsof(output.status.to_string()));
    }
    let mut pid = None;
    let mut pairs = Vec::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        if let Some(text) = line.strip_prefix('p') {
            pid = text.parse().ok();
        } else if let Some(name) = line.strip_prefix('n') {
            let port = name.rsplit_once(':').and_then(|(_, p)| p.parse().ok());
            pairs.push(
                port.zip(pid)
                    .ok_or_else(|| SweeperError::Lsof("invalid listener".into()))?,
            );
        }
    }
    Ok(pairs)
}

fn select_native_or_lsof<T>(
    native: Option<Result<T>>,
    usable: impl FnOnce(&T) -> bool,
    lsof: impl FnOnce() -> Result<T>,
) -> Result<T> {
    match native {
        Some(Ok(value)) if usable(&value) => Ok(value),
        // `Ok(empty)` is not success: a broken libproc scan used to return that
        // and skip `lsof`, so every port feature reported nothing.
        _ => {
            hint_lsof_fallback();
            lsof()
        }
    }
}

fn fetch_listening_ports() -> Result<Vec<(u16, u32)>> {
    let pairs = select_native_or_lsof(
        ports_native::try_listening_ports(),
        |pairs| ports_native::native_list_usable(pairs),
        listening_ports_lsof,
    )?;
    Ok(ports_native::dedup_pairs(pairs))
}

pub fn listening_ports() -> Result<Vec<(u16, u32)>> {
    listening_ports_cached(false)
}

pub fn listening_ports_cached(bypass_cache: bool) -> Result<Vec<(u16, u32)>> {
    if bypass_cache {
        return fetch_listening_ports();
    }
    let lock = PORT_CACHE.get_or_init(|| Mutex::new(None));
    let mut guard = lock.lock().expect("port cache lock");
    if let Some(entry) = guard.as_ref() {
        if Instant::now() < entry.expires {
            return Ok(entry.pairs.clone());
        }
    }
    let pairs = fetch_listening_ports()?;
    *guard = Some(PortCacheEntry {
        expires: Instant::now() + PORT_CACHE_TTL,
        pairs: pairs.clone(),
    });
    Ok(pairs)
}

/// Resolve PIDs listening on `port`. Single-port callers may use targeted native/lsof lookup.
pub fn pids_for_port(port: u16) -> Result<Vec<u32>> {
    // `/proc/net/tcp` is authoritative on Linux: an empty answer means the
    // port is free, not that the scan failed. macOS keeps the historical
    // empty-scan fallback because libproc can return an incomplete table.
    #[cfg(target_os = "linux")]
    if let Some(Ok(pids)) = ports_native::try_pids_for_port(port) {
        let mut pids = pids;
        pids.sort_unstable();
        pids.dedup();
        return Ok(pids);
    }

    let mut pids = select_native_or_lsof(
        ports_native::try_pids_for_port(port),
        |pids| ports_native::native_list_usable(pids),
        || pids_for_port_lsof(port),
    )?;
    pids.sort_unstable();
    pids.dedup();
    Ok(pids)
}

/// Resolve multiple ports using the cached LISTEN table when possible.
pub fn pids_for_ports(ports: &[u16]) -> Result<HashMap<u16, Vec<u32>>> {
    if ports.is_empty() {
        return Ok(HashMap::new());
    }
    if ports.len() == 1 {
        let port = ports[0];
        return Ok([(port, pids_for_port(port)?)].into_iter().collect());
    }
    let listen = listening_ports_cached(false)?;
    let mut out: HashMap<u16, Vec<u32>> = HashMap::new();
    for &port in ports {
        let pids: Vec<u32> = listen
            .iter()
            .filter(|(p, _)| *p == port)
            .map(|(_, pid)| *pid)
            .collect();
        out.insert(port, pids);
    }
    Ok(out)
}

pub fn merge_ports(procs: &mut [ProcessInfo], port_map: &[(u16, u32)]) {
    if port_map.is_empty() {
        return;
    }
    let mut by_pid: HashMap<u32, &mut ProcessInfo> = HashMap::with_capacity(procs.len());
    for proc in procs.iter_mut() {
        by_pid.insert(proc.pid, proc);
    }
    for (port, pid) in port_map {
        if let Some(p) = by_pid.get_mut(pid) {
            if !p.ports.contains(port) {
                p.ports.push(*port);
            }
        }
    }
}

#[cfg(test)]
mod cache_tests {
    use super::*;

    #[test]
    fn clear_port_cache_is_safe() {
        clear_port_cache();
        let first = listening_ports_cached(false).expect("ports");
        let second = listening_ports_cached(false).expect("ports again");
        assert_eq!(first, second);
        clear_port_cache();
    }

    #[test]
    fn pids_for_ports_empty() {
        assert!(pids_for_ports(&[]).expect("empty").is_empty());
    }

    #[test]
    fn pids_for_ports_single_delegates() {
        let map = pids_for_ports(&[1]).expect("single");
        assert_eq!(map.len(), 1);
        assert!(map.contains_key(&1));
    }

    #[test]
    fn empty_native_listen_falls_back_to_lsof() {
        let selected = select_native_or_lsof(
            Some(Ok(Vec::<(u16, u32)>::new())),
            |pairs| ports_native::native_list_usable(pairs),
            || Ok(vec![(3000, 42), (3000, 42)]),
        )
        .expect("lsof pairs");
        assert_eq!(ports_native::dedup_pairs(selected), vec![(3000, 42)]);
    }

    #[test]
    fn nonempty_native_listen_skips_lsof() {
        let selected = select_native_or_lsof(
            Some(Ok(vec![(80, 1), (80, 1)])),
            |pairs| ports_native::native_list_usable(pairs),
            || panic!("lsof should not run when native lookup found listeners"),
        )
        .expect("native pairs");
        assert_eq!(ports_native::dedup_pairs(selected), vec![(80, 1)]);
    }

    #[test]
    fn native_listen_error_falls_back_to_lsof() {
        let selected = select_native_or_lsof(
            Some(Err(SweeperError::Lsof("proc_pidfdinfo failed".into()))),
            |pairs: &Vec<(u16, u32)>| ports_native::native_list_usable(pairs),
            || Ok(vec![(9, 9)]),
        )
        .expect("lsof pairs");
        assert_eq!(selected, vec![(9, 9)]);
    }

    #[test]
    fn lsof_exit_one_with_empty_stdout_is_no_listeners() {
        assert!(lsof_exit_means_no_matches(Some(1), true));
        assert!(!lsof_exit_means_no_matches(Some(1), false));
        assert!(!lsof_exit_means_no_matches(Some(2), true));
        assert!(!lsof_exit_means_no_matches(None, true));
    }

    #[test]
    fn empty_native_port_pids_fall_back_to_lsof() {
        let selected = select_native_or_lsof(
            Some(Ok(Vec::<u32>::new())),
            |pids| ports_native::native_list_usable(pids),
            || Ok(vec![7, 7]),
        )
        .expect("lsof pids");
        let mut selected = selected;
        selected.sort_unstable();
        selected.dedup();
        assert_eq!(selected, vec![7]);
    }
}
