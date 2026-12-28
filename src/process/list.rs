use std::collections::{HashMap, HashSet};

use sysinfo::{ProcessRefreshKind, ProcessStatus, ProcessesToUpdate, System, UpdateKind};

use super::types::ProcessInfo;

/// Reusable sysinfo session for incremental TUI refresh.
pub struct ProcessSnapshot {
    sys: System,
}

impl ProcessSnapshot {
    pub fn new() -> Self {
        let sys = System::new_all().expect("sysinfo failed to initialize");
        Self { sys }
    }

    pub fn list_processes(&mut self) -> Vec<ProcessInfo> {
        self.refresh();
        sorted_process_list(&self.sys)
    }

    pub fn refresh_process_list(&mut self, procs: &mut Vec<ProcessInfo>) {
        self.refresh();
        reconcile_process_list(procs, &self.sys);
    }

    /// Incremental refresh matching the default kind, plus one-time capture of
    /// user/cwd/cmd for processes that appear after the initial scan so clean
    /// rule evaluation sees the same data as the one-shot CLI scan.
    fn refresh(&mut self) {
        self.sys.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing()
                .with_memory()
                .with_cpu()
                .with_disk_usage()
                .with_exe(UpdateKind::OnlyIfNotSet)
                .with_tasks()
                .with_user(UpdateKind::OnlyIfNotSet)
                .with_cwd(UpdateKind::OnlyIfNotSet)
                .with_cmd(UpdateKind::OnlyIfNotSet),
        );
    }
}

impl Default for ProcessSnapshot {
    fn default() -> Self {
        Self::new()
    }
}

fn process_info_from_sys(pid: sysinfo::Pid, proc_: &sysinfo::Process) -> ProcessInfo {
    let name = proc_.name().to_string_lossy().into_owned();
    let argv: Vec<String> = proc_
        .cmd()
        .iter()
        .map(|s| s.to_string_lossy().into_owned())
        .collect();
    let command = if argv.is_empty() {
        None
    } else {
        Some(argv.join(" "))
    };
    ProcessInfo {
        pid: pid.as_u32(),
        ppid: proc_.parent().map(|p| p.as_u32()).unwrap_or(0),
        name,
        cpu: proc_.cpu_usage(),
        memory_bytes: proc_.memory(),
        ports: Vec::new(),
        argv,
        command,
        cwd: proc_.cwd().map(|p| p.to_string_lossy().into_owned()),
        run_time_secs: proc_.run_time(),
        start_time: proc_.start_time(),
        is_zombie: matches!(proc_.status(), ProcessStatus::Zombie),
        uid: proc_.user_id().map(|uid| **uid),
    }
}

fn collect_processes(sys: &System) -> Vec<ProcessInfo> {
    sys.processes()
        .iter()
        .map(|(pid, proc_)| process_info_from_sys(*pid, proc_))
        .collect()
}

fn reconcile_process_list(procs: &mut Vec<ProcessInfo>, sys: &System) {
    let mut fresh_map: HashMap<u32, ProcessInfo> = HashMap::new();
    for (pid, proc_) in sys.processes() {
        fresh_map.insert(pid.as_u32(), process_info_from_sys(*pid, proc_));
    }

    for p in procs.iter_mut() {
        if let Some(fresh) = fresh_map.get(&p.pid) {
            p.ppid = fresh.ppid;
            p.name.clone_from(&fresh.name);
            p.cpu = fresh.cpu;
            p.memory_bytes = fresh.memory_bytes;
            p.argv.clone_from(&fresh.argv);
            p.command.clone_from(&fresh.command);
            p.cwd.clone_from(&fresh.cwd);
            p.run_time_secs = fresh.run_time_secs;
            p.start_time = fresh.start_time;
            p.is_zombie = fresh.is_zombie;
            p.uid = fresh.uid;
        }
    }

    let alive: HashSet<u32> = fresh_map.keys().copied().collect();
    let existing: HashSet<u32> = procs.iter().map(|p| p.pid).collect();
    for (pid, fresh) in fresh_map {
        if !existing.contains(&pid) {
            procs.push(fresh);
        }
    }
    procs.retain(|p| alive.contains(&p.pid));
}

/// List processes without sampling CPU.
///
/// `cpu` stays `0.0`, and this does not wait. Commands that display CPU or
/// branch on it (`sw top`, `sw clean`, and the name and port tables) use
/// [`list_processes_with_cpu`].
pub fn list_processes() -> Vec<ProcessInfo> {
    sorted_process_list(&sample_system(false))
}

/// List processes with CPU usage sampled across a baseline and a later refresh.
///
/// The refresh before the gap only records CPU times. The measured refreshes
/// are at least [`sysinfo::MINIMUM_CPU_UPDATE_INTERVAL`] apart, which is the
/// shortest gap sysinfo can turn into a usage percentage.
pub fn list_processes_with_cpu() -> Vec<ProcessInfo> {
    sorted_process_list(&sample_system(true))
}

fn sample_system(measure_cpu: bool) -> System {
    sample_system_with(measure_cpu, std::thread::sleep)
}

/// Gap between the CPU baseline and the sample that reads it.
///
/// sysinfo ignores a gap that is not strictly longer than
/// [`sysinfo::MINIMUM_CPU_UPDATE_INTERVAL`].
fn cpu_sample_interval() -> std::time::Duration {
    sysinfo::MINIMUM_CPU_UPDATE_INTERVAL + std::time::Duration::from_millis(1)
}

fn sample_system_with(measure_cpu: bool, pause: impl FnOnce(std::time::Duration)) -> System {
    let mut sys = System::new().expect("sysinfo failed to initialize");
    let kind = ProcessRefreshKind::everything();
    sys.refresh_processes_specifics(ProcessesToUpdate::All, true, kind);
    if measure_cpu {
        // The first refresh only records CPU times. sysinfo leaves usage at 0
        // until a later refresh has a previous sample, and it ignores a gap
        // that is not strictly longer than `MINIMUM_CPU_UPDATE_INTERVAL`.
        // Take that baseline, wait, then read the percentage.
        sys.refresh_processes_specifics(ProcessesToUpdate::All, true, kind);
        pause(cpu_sample_interval());
        sys.refresh_processes_specifics(ProcessesToUpdate::All, true, kind);
    }
    sys
}

fn sorted_process_list(sys: &System) -> Vec<ProcessInfo> {
    let mut out = collect_processes(sys);
    out.sort_by_key(|a| a.name.to_lowercase());
    sort_processes_for_display(&mut out);
    out
}

/// Developer-centric ordering: listeners first, then memory, CPU, name.
pub fn sort_processes_for_display(procs: &mut [ProcessInfo]) {
    sort_processes(procs, SortMode::Default);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortMode {
    Default,
    CpuDesc,
    MemoryDesc,
    NameAsc,
    PortFirst,
}

impl SortMode {
    pub fn cycle(self) -> Self {
        match self {
            SortMode::Default => SortMode::CpuDesc,
            SortMode::CpuDesc => SortMode::MemoryDesc,
            SortMode::MemoryDesc => SortMode::NameAsc,
            SortMode::NameAsc => SortMode::PortFirst,
            SortMode::PortFirst => SortMode::Default,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            SortMode::Default => "default",
            SortMode::CpuDesc => "CPU",
            SortMode::MemoryDesc => "memory",
            SortMode::NameAsc => "name",
            SortMode::PortFirst => "port",
        }
    }
}

pub fn sort_processes(procs: &mut [ProcessInfo], mode: SortMode) {
    procs.sort_by(|a, b| compare_processes(a, b, mode));
}

pub fn compare_processes(a: &ProcessInfo, b: &ProcessInfo, mode: SortMode) -> std::cmp::Ordering {
    match mode {
        SortMode::Default => {
            let a_listen = !a.ports.is_empty();
            let b_listen = !b.ports.is_empty();
            b_listen
                .cmp(&a_listen)
                .then_with(|| b.memory_bytes.cmp(&a.memory_bytes))
                .then_with(|| b.cpu.total_cmp(&a.cpu))
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                .then_with(|| a.pid.cmp(&b.pid))
        }
        SortMode::CpuDesc => b
            .cpu
            .total_cmp(&a.cpu)
            .then_with(|| b.memory_bytes.cmp(&a.memory_bytes))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.pid.cmp(&b.pid)),
        SortMode::MemoryDesc => b
            .memory_bytes
            .cmp(&a.memory_bytes)
            .then_with(|| b.cpu.total_cmp(&a.cpu))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.pid.cmp(&b.pid)),
        SortMode::NameAsc => a
            .name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.pid.cmp(&b.pid)),
        SortMode::PortFirst => {
            let a_port = a.ports.first().copied().unwrap_or(u16::MAX);
            let b_port = b.ports.first().copied().unwrap_or(u16::MAX);
            a_port
                .cmp(&b_port)
                .then_with(|| b.memory_bytes.cmp(&a.memory_bytes))
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                .then_with(|| a.pid.cmp(&b.pid))
        }
    }
}

/// Refresh CPU, memory, and liveness for an existing snapshot; add new PIDs and drop exited ones.
pub fn refresh_process_list(procs: &mut Vec<ProcessInfo>) {
    ProcessSnapshot::new().refresh_process_list(procs);
}

/// Why `sw <name>` selected a process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameMatchReason {
    /// Exact, prefix, or substring match on the process name.
    Name,
    /// Substring match on the command line, and not on the process name.
    Command,
    /// Not selected by the kill path.
    None,
}

/// Classify a kill-path query. Subsequence hits are [`NameMatchReason::None`].
pub fn name_match_reason(query: &str, name: &str, command: Option<&str>) -> NameMatchReason {
    if query.is_empty() {
        return NameMatchReason::Name;
    }
    let q = query.to_lowercase();
    let n = name.to_lowercase();
    if n == q || n.starts_with(&q) || n.contains(&q) {
        return NameMatchReason::Name;
    }
    if let Some(cmd) = command {
        if cmd.to_lowercase().contains(&q) {
            return NameMatchReason::Command;
        }
    }
    NameMatchReason::None
}

/// Score a query for the kill path (`sw <name>`). Higher is better; 0 means no match.
///
/// Accepts an exact, prefix, or substring match on the process name, and a
/// substring match on the command line. Subsequence matches score 0. Interactive
/// filtering uses [`score_name_match_interactive`].
pub fn score_name_match(query: &str, name: &str, command: Option<&str>) -> u32 {
    if query.is_empty() {
        return 1;
    }
    match name_match_reason(query, name, command) {
        NameMatchReason::Name => {
            let q = query.to_lowercase();
            let n = name.to_lowercase();
            if n == q {
                1000
            } else if n.starts_with(&q) {
                800
            } else {
                600
            }
        }
        NameMatchReason::Command => 400,
        NameMatchReason::None => 0,
    }
}

/// Score a query for interactive TUI filtering.
///
/// Same ranking as [`score_name_match`], then a subsequence match on the name
/// (300) or the command line (200).
pub fn score_name_match_interactive(query: &str, name: &str, command: Option<&str>) -> u32 {
    let strict = score_name_match(query, name, command);
    if strict > 0 {
        return strict;
    }
    let q = query.to_lowercase();
    if subsequence_match(&q, &name.to_lowercase()) {
        return 300;
    }
    if let Some(cmd) = command {
        if subsequence_match(&q, &cmd.to_lowercase()) {
            return 200;
        }
    }
    0
}

fn subsequence_match(query: &str, text: &str) -> bool {
    let mut qi = query.chars();
    let mut next = qi.next();
    for ch in text.chars() {
        if Some(ch) == next {
            next = qi.next();
            if next.is_none() {
                return true;
            }
        }
    }
    next.is_none()
}

/// Case-insensitive substring match against process name or command line.
pub fn name_matches(query: &str, name: &str, command: Option<&str>) -> bool {
    score_name_match(query, name, command) > 0
}

/// Kill-path selection for `sw <name>`, sorted best match first.
///
/// Keeps exact, prefix, and substring name matches, plus command-line substrings.
/// Subsequence-only rows are dropped.
pub fn select_name_matches(query: &str, procs: Vec<ProcessInfo>) -> Vec<ProcessInfo> {
    let mut matches: Vec<(u32, ProcessInfo)> = procs
        .into_iter()
        .filter_map(|p| {
            let score = score_name_match(query, &p.name, p.command.as_deref());
            (score > 0).then_some((score, p))
        })
        .collect();
    matches.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.1.name.to_lowercase().cmp(&b.1.name.to_lowercase()))
            .then_with(|| a.1.pid.cmp(&b.1.pid))
    });
    matches.into_iter().map(|(_, p)| p).collect()
}

pub fn find_by_name_fuzzy(query: &str) -> Vec<ProcessInfo> {
    select_name_matches_from(query, list_processes_with_cpu(), std::process::id())
}

/// `self_pid` plus every parent reached through `ppid`. The walk stops at pid 0,
/// a missing parent, or a cycle.
fn self_and_ancestor_pids(procs: &[ProcessInfo], self_pid: u32) -> HashSet<u32> {
    let parents: HashMap<u32, u32> = procs.iter().map(|p| (p.pid, p.ppid)).collect();
    let mut excluded = HashSet::new();
    let mut pid = self_pid;
    let limit = procs.len().saturating_add(2);
    let mut steps = 0usize;
    while pid != 0 && excluded.insert(pid) {
        steps += 1;
        if steps > limit {
            break;
        }
        pid = parents.get(&pid).copied().unwrap_or(0);
    }
    excluded
}

/// Thread ids of this process. Linux lists each thread as its own pid, and
/// every thread's command line contains the search query.
fn current_process_threads() -> HashSet<u32> {
    #[cfg(target_os = "linux")]
    {
        let mut threads = HashSet::from([std::process::id()]);
        if let Ok(entries) = std::fs::read_dir("/proc/self/task") {
            for entry in entries.flatten() {
                if let Ok(tid) = entry.file_name().to_string_lossy().parse() {
                    threads.insert(tid);
                }
            }
        }
        threads
    }
    #[cfg(not(target_os = "linux"))]
    {
        HashSet::from([std::process::id()])
    }
}

/// Kill-path selection for `sw <name>`, omitting `self_pid`, its ancestors,
/// and the other threads of this process.
///
/// The running `sw <query>` process, and a shell whose arguments contain that
/// query, would otherwise match their own command line.
pub(crate) fn select_name_matches_from(
    query: &str,
    procs: Vec<ProcessInfo>,
    self_pid: u32,
) -> Vec<ProcessInfo> {
    let mut excluded = self_and_ancestor_pids(&procs, self_pid);
    if self_pid == std::process::id() {
        excluded.extend(current_process_threads());
    }
    let procs = procs
        .into_iter()
        .filter(|p| !excluded.contains(&p.pid))
        .collect();
    select_name_matches(query, procs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn score_exact_name_beats_prefix() {
        assert!(score_name_match("node", "node", None) > score_name_match("node", "nodejs", None));
    }

    #[test]
    fn score_prefix_beats_substring() {
        assert!(score_name_match("nod", "node", None) > score_name_match("nod", "bin/node", None));
    }

    #[test]
    fn score_command_match_is_lowest() {
        assert!(score_name_match("vite", "node", Some("vite dev")) > 0);
        assert!(
            score_name_match("vite", "node", Some("vite dev"))
                < score_name_match("vite", "vite", None)
        );
    }

    #[test]
    fn score_empty_query_matches_all() {
        assert_eq!(score_name_match("", "anything", None), 1);
    }

    #[test]
    fn score_is_case_insensitive() {
        assert_eq!(
            score_name_match("NODE", "node", None),
            score_name_match("node", "node", None)
        );
    }

    #[test]
    fn fuzzy_subsequence_matches_next_server() {
        assert_eq!(score_name_match("nxt", "next-server", None), 0);
        assert!(score_name_match_interactive("nxt", "next-server", None) > 0);
        assert!(
            score_name_match_interactive("nxt", "next-server", None)
                > score_name_match_interactive("nxt", "nginx", None)
        );
    }

    #[test]
    fn fuzzy_search_sorts_by_score() {
        assert!(score_name_match("node", "node", None) > score_name_match("node", "nodejs", None));
        assert!(
            score_name_match_interactive("nxt", "next-server", None)
                > score_name_match_interactive("nxt", "nginx", None)
        );
    }

    #[test]
    fn name_matches_process_name() {
        assert!(name_matches("node", "node", None));
        assert!(name_matches("NOD", "node", None));
        assert!(!name_matches("python", "node", None));
    }

    #[test]
    fn name_matches_command_line() {
        assert!(name_matches(
            "vite",
            "node",
            Some("/usr/bin/node ./node_modules/.bin/vite")
        ));
        assert!(!name_matches("vite", "node", Some("node server.js")));
    }

    #[test]
    fn sort_cpu_desc_orders_by_cpu() {
        let mut procs = vec![
            ProcessInfo {
                uid: None,
                pid: 1,
                ppid: 0,
                name: "a".into(),
                cpu: 1.0,
                memory_bytes: 500,
                ports: vec![],
                command: None,
                argv: Vec::new(),
                cwd: None,
                run_time_secs: 0,
                start_time: 0,
                is_zombie: false,
            },
            ProcessInfo {
                uid: None,
                pid: 2,
                ppid: 1,
                name: "b".into(),
                cpu: 5.0,
                memory_bytes: 1000,
                ports: vec![],
                command: None,
                argv: Vec::new(),
                cwd: None,
                run_time_secs: 0,
                start_time: 0,
                is_zombie: false,
            },
        ];
        sort_processes(&mut procs, SortMode::CpuDesc);
        assert_eq!(procs[0].pid, 2);
    }

    #[test]
    fn sort_memory_desc_orders_by_memory() {
        let mut procs = vec![
            ProcessInfo {
                uid: None,
                pid: 1,
                ppid: 0,
                name: "a".into(),
                cpu: 1.0,
                memory_bytes: 500,
                ports: vec![],
                command: None,
                argv: Vec::new(),
                cwd: None,
                run_time_secs: 0,
                start_time: 0,
                is_zombie: false,
            },
            ProcessInfo {
                uid: None,
                pid: 2,
                ppid: 1,
                name: "b".into(),
                cpu: 0.1,
                memory_bytes: 9000,
                ports: vec![],
                command: None,
                argv: Vec::new(),
                cwd: None,
                run_time_secs: 0,
                start_time: 0,
                is_zombie: false,
            },
        ];
        sort_processes(&mut procs, SortMode::MemoryDesc);
        assert_eq!(procs[0].pid, 2);
    }

    #[test]
    fn sort_name_asc_orders_alphabetically() {
        let mut procs = vec![
            ProcessInfo {
                uid: None,
                pid: 1,
                ppid: 0,
                name: "zebra".into(),
                cpu: 0.0,
                memory_bytes: 0,
                ports: vec![],
                command: None,
                argv: Vec::new(),
                cwd: None,
                run_time_secs: 0,
                start_time: 0,
                is_zombie: false,
            },
            ProcessInfo {
                uid: None,
                pid: 2,
                ppid: 1,
                name: "alpha".into(),
                cpu: 0.0,
                memory_bytes: 0,
                ports: vec![],
                command: None,
                argv: Vec::new(),
                cwd: None,
                run_time_secs: 0,
                start_time: 0,
                is_zombie: false,
            },
        ];
        sort_processes(&mut procs, SortMode::NameAsc);
        assert_eq!(procs[0].name, "alpha");
    }

    #[test]
    fn sort_port_first_orders_by_lowest_port() {
        let mut procs = vec![
            ProcessInfo {
                uid: None,
                pid: 1,
                ppid: 0,
                name: "a".into(),
                cpu: 0.0,
                memory_bytes: 0,
                ports: vec![8080],
                command: None,
                argv: Vec::new(),
                cwd: None,
                run_time_secs: 0,
                start_time: 0,
                is_zombie: false,
            },
            ProcessInfo {
                uid: None,
                pid: 2,
                ppid: 1,
                name: "b".into(),
                cpu: 0.0,
                memory_bytes: 0,
                ports: vec![3000],
                command: None,
                argv: Vec::new(),
                cwd: None,
                run_time_secs: 0,
                start_time: 0,
                is_zombie: false,
            },
        ];
        sort_processes(&mut procs, SortMode::PortFirst);
        assert_eq!(procs[0].pid, 2);
    }

    #[test]
    fn sort_mode_cycles() {
        assert_eq!(SortMode::Default.cycle(), SortMode::CpuDesc);
        assert_eq!(SortMode::PortFirst.cycle(), SortMode::Default);
    }

    #[test]
    fn sort_processes_for_display_orders_listeners_first() {
        let mut procs = vec![
            ProcessInfo {
                uid: None,
                pid: 1,
                ppid: 0,
                name: "bash".into(),
                cpu: 1.0,
                memory_bytes: 500,
                ports: vec![],
                command: None,
                argv: Vec::new(),
                cwd: None,
                run_time_secs: 0,
                start_time: 0,
                is_zombie: false,
            },
            ProcessInfo {
                uid: None,
                pid: 2,
                ppid: 1,
                name: "node".into(),
                cpu: 0.1,
                memory_bytes: 1000,
                ports: vec![3000],
                command: None,
                argv: Vec::new(),
                cwd: None,
                run_time_secs: 0,
                start_time: 0,
                is_zombie: false,
            },
        ];
        sort_processes_for_display(&mut procs);
        assert_eq!(procs[0].pid, 2);
    }

    #[test]
    fn process_snapshot_reuses_system_for_refresh() {
        let mut snap = ProcessSnapshot::new();
        let mut procs = snap.list_processes();
        if procs.is_empty() {
            return;
        }
        let pid = procs[0].pid;
        snap.refresh_process_list(&mut procs);
        assert!(procs.iter().any(|p| p.pid == pid));
    }

    #[test]
    fn refresh_process_list_keeps_known_pid() {
        let mut procs = list_processes();
        if procs.is_empty() {
            return;
        }
        let pid = procs[0].pid;
        refresh_process_list(&mut procs);
        assert!(procs.iter().any(|p| p.pid == pid));
    }

    #[test]
    fn list_processes_returns_something() {
        assert!(!list_processes().is_empty());
    }

    #[test]
    fn cpu_sampling_skips_the_wait_when_cpu_is_not_needed() {
        let mut waits = Vec::new();
        let _ = sample_system_with(false, |delay| waits.push(delay));
        assert!(
            waits.is_empty(),
            "commands that do not need CPU should not wait, paused {waits:?}"
        );
    }

    #[test]
    fn cpu_sampling_waits_at_least_the_minimum_interval() {
        let mut waits = Vec::new();
        let _ = sample_system_with(true, |delay| waits.push(delay));
        assert_eq!(waits, vec![cpu_sample_interval()]);
    }

    fn fixture_proc(pid: u32, name: &str, command: Option<&str>) -> ProcessInfo {
        ProcessInfo {
            uid: None,
            pid,
            ppid: 1,
            name: name.into(),
            cpu: 0.0,
            memory_bytes: 0,
            ports: vec![],
            command: command.map(str::to_string),
            argv: Vec::new(),
            cwd: None,
            run_time_secs: 0,
            start_time: 0,
            is_zombie: false,
        }
    }

    /// Kill-path score: a framework path that only contains the query as a
    /// subsequence must not match. See issue #171.
    #[test]
    fn kill_path_score_ignores_framework_subsequence() {
        assert_eq!(
            score_name_match(
                "vite",
                "launchd",
                Some("/System/Library/PrivateFrameworks/AVKit.framework/Versions/A/AVKit")
            ),
            0
        );
    }

    /// Fixture sized like the #171 report: real `node` hits plus subsequence-only decoys.
    /// Kill path keeps exact, prefix, and substring name matches, and command substrings.
    #[test]
    fn kill_path_node_fixture_match_count_excludes_subsequence() {
        let noticeboard = "/System/Library/PrivateFrameworks/Noticeboard.framework/Versions/A/XPCServices/Noticeboard.xpc";
        let skylight =
            "/System/Library/PrivateFrameworks/SkyLight.framework/Versions/A/Resources/WindowServer";
        let procs = vec![
            fixture_proc(1, "node", Some("node server.js")),
            fixture_proc(2, "node", Some("node --inspect")),
            fixture_proc(3, "Node", None),
            fixture_proc(4, "nodejs", None),
            fixture_proc(5, "node_exporter", None),
            fixture_proc(6, "my-node-app", None),
            fixture_proc(7, "ruby", Some("/Users/dev/app/node_modules/.bin/webpack")),
            fixture_proc(8, "bash", Some("bash -c 'npm run node-dev'")),
            fixture_proc(9, "launchd", Some(noticeboard)),
            fixture_proc(10, "WindowServer", Some(skylight)),
            fixture_proc(11, "knowledge-agent", None),
            fixture_proc(12, "python", Some("python manage.py")),
            fixture_proc(13, "vite", Some("vite")),
        ];
        let matched = select_name_matches("node", procs);
        let mut pids: Vec<u32> = matched.iter().map(|p| p.pid).collect();
        pids.sort_unstable();
        assert_eq!(
            matched.len(),
            8,
            "kill path matched {} processes ({pids:?})",
            matched.len()
        );
        assert_eq!(pids, vec![1, 2, 3, 4, 5, 6, 7, 8]);
    }

    #[test]
    fn interactive_filter_still_scores_framework_subsequence() {
        let cmd = "/System/Library/PrivateFrameworks/AVKit.framework/Versions/A/AVKit";
        assert_eq!(score_name_match("vite", "launchd", Some(cmd)), 0);
        assert!(score_name_match_interactive("vite", "launchd", Some(cmd)) > 0);
        assert!(score_name_match_interactive("nxt", "next-server", None) > 0);
    }

    fn linked_proc(pid: u32, ppid: u32, name: &str, command: Option<&str>) -> ProcessInfo {
        let mut proc = fixture_proc(pid, name, command);
        proc.ppid = ppid;
        proc
    }

    fn matched_pids(query: &str, procs: Vec<ProcessInfo>, self_pid: u32) -> Vec<u32> {
        select_name_matches_from(query, procs, self_pid)
            .into_iter()
            .map(|p| p.pid)
            .collect()
    }

    /// `sw <query>` and the shell that launched it contain the query, but the user
    /// did not ask to kill them. See issue #172.
    #[test]
    fn name_search_excludes_self_and_ancestors() {
        let procs = vec![
            linked_proc(1, 0, "launchd", None),
            linked_proc(100, 1, "zsh", Some("-zsh sw zzqqxx")),
            linked_proc(200, 100, "sw", Some("target/debug/sw zzqqxx --dry-run")),
            linked_proc(300, 100, "node", Some("node server.js zzqqxx")),
            linked_proc(400, 1, "other", Some("unrelated")),
        ];
        assert_eq!(matched_pids("zzqqxx", procs, 200), vec![300]);
    }

    /// Tid of the calling thread. Linux lists each thread as its own pid.
    #[cfg(target_os = "linux")]
    fn current_thread_id() -> u32 {
        let path = std::fs::read_link("/proc/thread-self").expect("read /proc/thread-self");
        path.file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.parse().ok())
            .expect("thread id from /proc/thread-self")
    }

    #[cfg(not(target_os = "linux"))]
    fn current_thread_id() -> u32 {
        std::process::id()
    }

    #[test]
    fn name_search_excludes_other_threads_of_this_process() {
        let self_pid = std::process::id();
        // Hold the worker until selection finishes. Scanning /proc/self/task twice
        // races with the test harness: a thread can exit between the two reads
        // and then show up as a kill target.
        let (tid_tx, tid_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let worker = std::thread::spawn(move || {
            let _ = tid_tx.send(current_thread_id());
            let _ = release_rx.recv();
        });
        let tid = tid_rx.recv().expect("worker reports its thread id");
        #[cfg(target_os = "linux")]
        assert_ne!(tid, self_pid, "spawned thread must have its own tid");

        let command = "target/debug/sw zzqqxx-thread --dry-run";
        let mut procs = vec![linked_proc(self_pid, 1, "sw", Some(command))];
        if tid != self_pid {
            procs.push(linked_proc(tid, self_pid, "sw", Some(command)));
        }
        let pids = matched_pids("zzqqxx-thread", procs, self_pid);
        let _ = release_tx.send(());
        worker.join().expect("worker thread");
        assert!(
            pids.is_empty(),
            "this process's threads must not be kill targets: {pids:?}"
        );
    }

    #[test]
    fn name_search_excludes_ancestor_whose_name_matches() {
        let procs = vec![
            linked_proc(1, 0, "init", None),
            linked_proc(10, 1, "node", Some("node")),
            linked_proc(20, 10, "sw", Some("sw node")),
            linked_proc(30, 1, "node", Some("node app.js")),
        ];
        let pids = matched_pids("node", procs, 20);
        assert!(pids.contains(&30), "{pids:?}");
        assert!(!pids.contains(&10), "{pids:?}");
        assert!(!pids.contains(&20), "{pids:?}");
    }

    #[test]
    fn name_search_keeps_descendants_of_self() {
        let procs = vec![
            linked_proc(10, 1, "zsh", Some("zsh -c sw zzqqxx")),
            linked_proc(20, 10, "sw", Some("sw zzqqxx")),
            linked_proc(21, 20, "helper", Some("helper zzqqxx")),
            linked_proc(30, 1, "node", Some("node zzqqxx")),
        ];
        let pids = matched_pids("zzqqxx", procs, 20);
        assert!(pids.contains(&21), "{pids:?}");
        assert!(pids.contains(&30), "{pids:?}");
        assert!(!pids.contains(&20), "{pids:?}");
        assert!(!pids.contains(&10), "{pids:?}");
    }

    #[test]
    fn snapshot_records_process_start_time() {
        let procs = list_processes();
        let me = procs
            .iter()
            .find(|p| p.pid == std::process::id())
            .expect("current process is in the snapshot");
        assert!(
            me.start_time > 0,
            "start time should be seconds since the epoch, got {}",
            me.start_time
        );
    }

    #[test]
    fn ancestor_walk_stops_on_parent_cycle() {
        let procs = vec![
            linked_proc(5, 6, "a", Some("zzqqxx")),
            linked_proc(6, 5, "b", Some("zzqqxx")),
            linked_proc(7, 1, "node", Some("node zzqqxx")),
        ];
        assert_eq!(matched_pids("zzqqxx", procs, 5), vec![7]);
    }
}
