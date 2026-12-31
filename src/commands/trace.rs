use std::time::Duration;

use serde::Serialize;
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

use crate::process::{list::list_processes, ports::observe_ports, ProcessInfo};
use crate::sanitize::sanitize_cli;

#[derive(Clone, Debug, PartialEq, Serialize)]
struct Identity {
    pid: Option<u32>,
    start_time: Option<u64>,
    name: Option<String>,
}

impl Identity {
    fn capture(pid: Option<u32>, process: Option<&ProcessInfo>) -> Self {
        Self {
            pid,
            start_time: process.map(|p| p.start_time).filter(|&t| t != 0),
            name: process.map(|p| p.name.clone()),
        }
    }

    fn key(&self) -> Option<(u32, u64)> {
        Some((self.pid?, self.start_time?))
    }

    fn label(&self) -> String {
        let name = sanitize_cli(self.name.as_deref().unwrap_or("?"));
        let pid = self.pid.map_or_else(|| "?".into(), |pid| pid.to_string());
        format!("{name} PID {pid}")
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
struct Listener {
    #[serde(flatten)]
    process: Identity,
    parent: Option<Identity>,
}

fn snapshot(port: u16) -> anyhow::Result<Vec<Listener>> {
    let ports = observe_ports(&[port])?;
    let pids = &ports[&port];
    if pids.is_empty() {
        return Ok(vec![]);
    }
    let processes = list_processes();
    let find = |pid| processes.iter().find(|p| p.pid == pid);
    Ok(pids
        .iter()
        .map(|&pid| {
            let process = pid.and_then(find);
            let parent = process
                .map(|p| p.ppid)
                .filter(|&pid| pid != 0)
                .map(|pid| Identity::capture(Some(pid), find(pid)));
            Listener {
                process: Identity::capture(pid, process),
                parent,
            }
        })
        .collect())
}

fn common_parent(before: &Listener, after: &Listener) -> Option<Identity> {
    let old = before.parent.as_ref()?.key()?;
    let parent = after.parent.as_ref()?;
    if old.0 <= 1 || old != parent.key()? || before.process.key()? == after.process.key()? {
        return None;
    }
    Some(parent.clone())
}

type Observation = Result<Vec<Listener>, String>;

#[derive(Default)]
struct Trace {
    previous: Option<Observation>,
    last_owner: Option<Listener>,
}

impl Trace {
    fn update(&mut self, current: Observation) -> Option<Event> {
        if self.previous.as_ref() == Some(&current) {
            return None;
        }
        self.previous = Some(current.clone());
        let mut candidate = None;
        match current.as_deref() {
            Ok([]) => {}
            Ok([owner]) => {
                candidate = self
                    .last_owner
                    .as_ref()
                    .and_then(|old| common_parent(old, owner));
                self.last_owner = Some(owner.clone());
            }
            _ => self.last_owner = None,
        }
        let state = match current.as_deref() {
            Err(_) => "error",
            Ok([]) => "free",
            Ok(_) => "listen",
        };
        let (listeners, error) = match current {
            Ok(listeners) => (listeners, None),
            Err(err) => (vec![], Some(err)),
        };
        Some(Event {
            state,
            listeners,
            error,
            candidate,
        })
    }
}

#[derive(Serialize)]
struct Event {
    state: &'static str,
    listeners: Vec<Listener>,
    error: Option<String>,
    candidate: Option<Identity>,
}

pub fn run_trace(port: u16, json: bool) -> anyhow::Result<()> {
    let mut trace = Trace::default();
    loop {
        if let Some(event) = trace.update(snapshot(port).map_err(|err| err.to_string())) {
            let timestamp = OffsetDateTime::now_utc().format(&Rfc3339)?;
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "timestamp": timestamp, "port": port, "state": event.state,
                        "listeners": event.listeners, "error": event.error,
                        "restart_candidate": event.candidate,
                    })
                );
            } else {
                let mut line = format!("{timestamp} :{port} {}", event.state.to_uppercase());
                if let Some(err) = event.error {
                    line.push_str(&format!(" {}", sanitize_cli(&err)));
                }
                for listener in event.listeners {
                    line.push_str(&format!("  {}", listener.process.label()));
                    if let Some(parent) = listener.parent {
                        line.push_str(&format!(" (parent: {})", parent.label()));
                    }
                }
                if let Some(candidate) = event.candidate {
                    line.push_str(&format!("  possible restarter: {}", candidate.label()));
                }
                println!("{line}");
            }
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owner(pid: u32, start: u64, parent: u32, born: u64) -> Observation {
        let identity = |pid, start| Identity {
            pid: Some(pid),
            start_time: Some(start),
            name: None,
        };
        Ok(vec![Listener {
            process: identity(pid, start),
            parent: Some(identity(parent, born)),
        }])
    }

    #[test]
    fn reports_only_changes_and_remembers_owner_across_free() {
        let mut trace = Trace::default();
        assert_eq!(trace.update(owner(10, 4, 2, 1)).unwrap().state, "listen");
        assert!(trace.update(owner(10, 4, 2, 1)).is_none());
        assert_eq!(trace.update(Ok(vec![])).unwrap().state, "free");
        assert!(trace.update(Ok(vec![])).is_none());
        let event = trace.update(owner(11, 5, 2, 1)).unwrap();
        assert_eq!(event.candidate.unwrap().key(), Some((2, 1)));
    }

    #[test]
    fn detects_direct_replacement_and_rejects_unrelated_or_reused_parent() {
        let mut trace = Trace::default();
        trace.update(owner(10, 4, 2, 1));
        assert!(trace
            .update(owner(10, 5, 2, 1))
            .unwrap()
            .candidate
            .is_some());
        assert!(trace
            .update(owner(11, 7, 2, 6))
            .unwrap()
            .candidate
            .is_none());
        assert!(trace
            .update(owner(12, 8, 3, 6))
            .unwrap()
            .candidate
            .is_none());
    }

    #[test]
    fn losing_a_worker_on_a_shared_socket_is_not_a_restart() {
        let mut trace = Trace::default();
        let mut workers = owner(10, 4, 2, 1).unwrap();
        workers.extend(owner(11, 5, 2, 1).unwrap());
        trace.update(Ok(workers));
        assert!(trace
            .update(owner(10, 4, 2, 1))
            .unwrap()
            .candidate
            .is_none());
    }

    #[test]
    fn lookup_error_is_not_free_and_breaks_attribution() {
        let mut trace = Trace::default();
        trace.update(owner(10, 4, 2, 1));
        assert_eq!(trace.update(Err("lookup".into())).unwrap().state, "error");
        assert!(trace.update(Err("lookup".into())).is_none());
        assert!(trace
            .update(owner(11, 5, 2, 1))
            .unwrap()
            .candidate
            .is_none());
    }
}
