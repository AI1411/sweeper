use std::collections::{HashMap, HashSet};

use crate::process::protect::is_protected;
use crate::process::tty::has_controlling_tty;
use crate::process::ProcessInfo;
use crate::sanitize::sanitize_cli;

/// A listener running longer than this is flagged as stale.
pub const STALE_SERVER_SECS: u64 = 4 * 60 * 60;
/// An idle listener must run at least this long before it is flagged.
pub const IDLE_LISTENER_SECS: u64 = 30 * 60;
pub const IDLE_CPU_THRESHOLD: f32 = 0.5;
/// Processes younger than this with recent CPU are treated as active dev sessions.
pub const ACTIVE_SESSION_MAX_SECS: u64 = 15 * 60;
pub const ACTIVE_CPU_THRESHOLD: f32 = 0.1;

const NAME_HINTS: &[&str] = &[
    "node",
    "bun",
    "deno",
    "vite",
    "next-server",
    "python",
    "java",
    "esbuild",
    "webpack",
    "playwright",
    "chrome",
    "chromium",
    "turbo",
    "jest",
    "vitest",
    "cargo",
    "rust-analyzer",
    "typescript-language-server",
    "pyright",
    "docker",
    "com.docker",
    "uvicorn",
    "pnpm",
    "astro",
    "eslint",
];

struct CmdPattern {
    stack: &'static str,
    patterns: &'static [&'static str],
}

const CMD_PATTERNS: &[CmdPattern] = &[
    CmdPattern {
        stack: "vite",
        patterns: &["node_modules/.bin/vite", "vite dev", "vite preview"],
    },
    CmdPattern {
        stack: "next",
        patterns: &["next dev", "next-server", "node_modules/.bin/next"],
    },
    CmdPattern {
        stack: "playwright",
        patterns: &["playwright", "ms-playwright", "--remote-debugging-port"],
    },
    CmdPattern {
        stack: "webpack",
        patterns: &["webpack-dev-server", "webpack serve"],
    },
    CmdPattern {
        stack: "esbuild",
        patterns: &["esbuild"],
    },
    CmdPattern {
        stack: "turbo",
        patterns: &["turbo run", "node_modules/.bin/turbo"],
    },
    CmdPattern {
        stack: "hono",
        patterns: &["hono"],
    },
    CmdPattern {
        stack: "jest",
        patterns: &["jest", "node_modules/.bin/jest"],
    },
    CmdPattern {
        stack: "vitest",
        patterns: &["vitest", "node_modules/.bin/vitest"],
    },
    CmdPattern {
        stack: "rust-analyzer",
        patterns: &["rust-analyzer"],
    },
    CmdPattern {
        stack: "typescript",
        patterns: &["typescript-language-server", "tsserver"],
    },
    CmdPattern {
        stack: "pyright",
        patterns: &["pyright", "pylsp", "python-language-server"],
    },
    CmdPattern {
        stack: "docker",
        patterns: &["docker-proxy", "com.docker"],
    },
    // e.g. `uvicorn main:app --reload`
    CmdPattern {
        stack: "uvicorn",
        patterns: &["uvicorn", "gunicorn"],
    },
    // e.g. `fastapi run` / uvicorn with fastapi app path
    CmdPattern {
        stack: "fastapi",
        patterns: &["fastapi", "uvicorn main:app"],
    },
    // e.g. `pnpm dev` / `node_modules/.bin/pnpm`
    CmdPattern {
        stack: "pnpm",
        patterns: &["pnpm dev", "pnpm run", "node_modules/.bin/pnpm"],
    },
    // e.g. `astro dev`
    CmdPattern {
        stack: "astro",
        patterns: &["astro dev", "node_modules/.bin/astro"],
    },
    // e.g. ESLint language server / `eslint --fix`
    CmdPattern {
        stack: "eslint",
        patterns: &["eslint", "vscode-eslint", "eslintServer"],
    },
];

/// Machine-readable reason a process was proposed for `sw clean`.
///
/// [`Display`](std::fmt::Display) is the stable tag (`stack:vite`, `orphan-ppid`,
/// `stale-server`). Human-readable text is [`format_reasons_display`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reason {
    /// `stack:<name>` from a dev-server command, or the label added for a cwd hit.
    Stack(String),
    /// `name:<hint>` from the process name.
    Name(String),
    /// Working directory is inside `node_modules` (`cwd:node_modules`).
    CwdNodeModules,
    /// Exited process waiting to be reaped (`zombie`).
    Zombie,
    /// Parent pid is init or launchd (`orphan-ppid`).
    OrphanPpid,
    /// An ancestor is missing from the snapshot (`orphan-parent`).
    OrphanParent,
    /// An ancestor is a zombie (`orphan-parent-defunct`).
    OrphanParentDefunct,
    /// Listener older than [`STALE_SERVER_SECS`] (`stale-server`).
    StaleServer,
    /// Quiet listener (`idle-listener`).
    IdleListener,
    /// Process is listening (`listening`).
    Listening,
    /// Bound to a common dev port (`dev-port`).
    DevPort,
}

impl Reason {
    /// Stack name without the `stack:` prefix.
    pub fn stack_name(&self) -> Option<&str> {
        match self {
            Reason::Stack(name) => Some(name.as_str()),
            Reason::Name(_)
            | Reason::CwdNodeModules
            | Reason::Zombie
            | Reason::OrphanPpid
            | Reason::OrphanParent
            | Reason::OrphanParentDefunct
            | Reason::StaleServer
            | Reason::IdleListener
            | Reason::Listening
            | Reason::DevPort => None,
        }
    }

    fn is_stack_or_name(&self) -> bool {
        match self {
            Reason::Stack(_) | Reason::Name(_) => true,
            Reason::CwdNodeModules
            | Reason::Zombie
            | Reason::OrphanPpid
            | Reason::OrphanParent
            | Reason::OrphanParentDefunct
            | Reason::StaleServer
            | Reason::IdleListener
            | Reason::Listening
            | Reason::DevPort => false,
        }
    }
}

impl std::fmt::Display for Reason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Reason::Stack(name) => write!(f, "stack:{name}"),
            Reason::Name(hint) => write!(f, "name:{hint}"),
            Reason::CwdNodeModules => f.write_str("cwd:node_modules"),
            Reason::Zombie => f.write_str("zombie"),
            Reason::OrphanPpid => f.write_str("orphan-ppid"),
            Reason::OrphanParent => f.write_str("orphan-parent"),
            Reason::OrphanParentDefunct => f.write_str("orphan-parent-defunct"),
            Reason::StaleServer => f.write_str("stale-server"),
            Reason::IdleListener => f.write_str("idle-listener"),
            Reason::Listening => f.write_str("listening"),
            Reason::DevPort => f.write_str("dev-port"),
        }
    }
}

impl PartialEq<str> for Reason {
    fn eq(&self, other: &str) -> bool {
        match self {
            Reason::Stack(name) => other
                .strip_prefix("stack:")
                .is_some_and(|rest| rest == name),
            Reason::Name(hint) => other.strip_prefix("name:").is_some_and(|rest| rest == hint),
            Reason::CwdNodeModules => other == "cwd:node_modules",
            Reason::Zombie => other == "zombie",
            Reason::OrphanPpid => other == "orphan-ppid",
            Reason::OrphanParent => other == "orphan-parent",
            Reason::OrphanParentDefunct => other == "orphan-parent-defunct",
            Reason::StaleServer => other == "stale-server",
            Reason::IdleListener => other == "idle-listener",
            Reason::Listening => other == "listening",
            Reason::DevPort => other == "dev-port",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct CleanCandidate {
    pub process: ProcessInfo,
    pub reasons: Vec<Reason>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CleanSummary {
    pub stale_servers: usize,
    pub orphans: usize,
    pub zombies: usize,
    pub idle_listeners: usize,
    pub listening: usize,
    pub estimated_bytes: u64,
}

/// Per-process override for stale-server detection, normally from clean rules.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StalePolicy {
    pub never_stale: bool,
    pub stale_after_secs: Option<u64>,
}

/// What PID 1 is on the host that produced the process snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InitProcess {
    /// PID 1 reparents orphans after their parent exits (Linux init/systemd).
    Reaper,
    /// PID 1 is launchd, the parent of GUI apps and user agents.
    Launchd,
}

/// Init process for the OS this binary was built for.
pub fn host_init_process() -> InitProcess {
    if cfg!(target_os = "macos") {
        InitProcess::Launchd
    } else {
        InitProcess::Reaper
    }
}

pub fn propose_leftovers(procs: &[ProcessInfo], listening: &[(u16, u32)]) -> Vec<CleanCandidate> {
    propose_leftovers_for(procs, listening, host_init_process(), &has_controlling_tty)
}

pub fn propose_leftovers_with_stale_policies(
    procs: &[ProcessInfo],
    listening: &[(u16, u32)],
    stale_policies: &HashMap<u32, StalePolicy>,
) -> Vec<CleanCandidate> {
    propose_leftovers_for_with_stale_policies(
        procs,
        listening,
        host_init_process(),
        &has_controlling_tty,
        stale_policies,
    )
}

/// Propose leftovers with an explicit init process and controlling-TTY probe.
///
/// Tests pass [`InitProcess::Launchd`] to model macOS on any host. `has_tty`
/// reports whether a pid has a controlling terminal.
pub fn propose_leftovers_for(
    procs: &[ProcessInfo],
    listening: &[(u16, u32)],
    init: InitProcess,
    has_tty: &dyn Fn(u32) -> bool,
) -> Vec<CleanCandidate> {
    propose_leftovers_for_with_stale_policies(procs, listening, init, has_tty, &HashMap::new())
}

/// Like [`propose_leftovers_for`], with per-process stale-rule overrides.
pub fn propose_leftovers_for_with_stale_policies(
    procs: &[ProcessInfo],
    listening: &[(u16, u32)],
    init: InitProcess,
    has_tty: &dyn Fn(u32) -> bool,
    stale_policies: &HashMap<u32, StalePolicy>,
) -> Vec<CleanCandidate> {
    let listen_pids: HashSet<u32> = listening.iter().map(|(_, pid)| *pid).collect();
    let pid_set: HashSet<u32> = procs.iter().map(|p| p.pid).collect();
    let ports_by_pid: HashMap<u32, Vec<u16>> =
        listening
            .iter()
            .fold(HashMap::new(), |mut acc, (port, pid)| {
                acc.entry(*pid).or_default().push(*port);
                acc
            });
    let by_pid: HashMap<u32, &ProcessInfo> = procs.iter().map(|p| (p.pid, p)).collect();
    let ctx = ReasonCtx {
        by_pid: &by_pid,
        listen_pids: &listen_pids,
        pid_set: &pid_set,
        ports_by_pid: &ports_by_pid,
        init,
        has_tty,
        stale_policies,
    };

    let mut out: Vec<CleanCandidate> = procs
        .iter()
        // A zombie has already exited and ignores signals, so it is never a kill target.
        .filter(|p| !is_protected(&p.name) && !p.is_zombie)
        .filter_map(|p| {
            let (stack, stack_reason) = detect_dev_stack(p)?;
            let parent = by_pid.get(&p.ppid).copied();
            let reasons = collect_reasons(p, parent, stack_reason, &ctx);
            if reasons.is_empty() {
                return None;
            }
            if !is_candidate(&reasons) || app_bundle_without_stronger_signal(p, &reasons) {
                return None;
            }
            let mut tagged = reasons;
            if !tagged.iter().any(Reason::is_stack_or_name) {
                tagged.insert(0, Reason::Stack(stack));
            }
            Some(CleanCandidate {
                process: p.clone(),
                reasons: tagged,
            })
        })
        .collect();

    out.sort_by(compare_candidates);
    out
}

/// Sort clean candidates by confidence (high first), then score, then name/pid.
pub fn compare_candidates(a: &CleanCandidate, b: &CleanCandidate) -> std::cmp::Ordering {
    confidence_rank(confidence_level(b))
        .cmp(&confidence_rank(confidence_level(a)))
        .then_with(|| score_candidate(b).cmp(&score_candidate(a)))
        .then_with(|| a.process.name.cmp(&b.process.name))
        .then_with(|| a.process.pid.cmp(&b.process.pid))
}

fn confidence_rank(level: &str) -> u8 {
    match level {
        "high" => 3,
        "medium" => 2,
        _ => 1,
    }
}

/// An exited process still waiting to be reaped. Shown as information, not a kill target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZombieNotice {
    pub pid: u32,
    pub name: String,
    pub parent_pid: u32,
    pub parent_name: String,
    /// Names the parent process that has to reap this zombie.
    pub suggested_action: String,
}

impl ZombieNotice {
    /// One informational line: process, parent pid, and parent name.
    pub fn listing_line(&self) -> String {
        format!(
            "{} pid {} parent {} (pid {})",
            self.name, self.pid, self.parent_name, self.parent_pid
        )
    }
}

pub fn zombie_notices(procs: &[ProcessInfo]) -> Vec<ZombieNotice> {
    zombie_notices_for(procs, host_init_process())
}

/// Like [`zombie_notices`], with an explicit init process for a missing PID 1.
pub fn zombie_notices_for(procs: &[ProcessInfo], init: InitProcess) -> Vec<ZombieNotice> {
    let by_pid: HashMap<u32, &ProcessInfo> = procs.iter().map(|p| (p.pid, p)).collect();
    let mut notices: Vec<ZombieNotice> = procs
        .iter()
        .filter(|p| p.is_zombie && !is_protected(&p.name))
        .map(|p| {
            let parent_name = parent_display_name(p.ppid, &by_pid, init);
            let suggested_action = format!(
                "This zombie ignores signals. Parent {parent_name} (pid {}) must reap it",
                p.ppid
            );
            ZombieNotice {
                pid: p.pid,
                name: p.name.clone(),
                parent_pid: p.ppid,
                parent_name,
                suggested_action,
            }
        })
        .collect();
    notices.sort_by(|a, b| a.pid.cmp(&b.pid).then_with(|| a.name.cmp(&b.name)));
    notices
}

fn parent_display_name(
    ppid: u32,
    by_pid: &HashMap<u32, &ProcessInfo>,
    init: InitProcess,
) -> String {
    if let Some(parent) = by_pid.get(&ppid) {
        return parent.name.clone();
    }
    match ppid {
        0 => "kernel".into(),
        1 => match init {
            InitProcess::Launchd => "launchd".into(),
            InitProcess::Reaper => "init".into(),
        },
        _ => "unknown".into(),
    }
}

pub fn summarize(candidates: &[CleanCandidate]) -> CleanSummary {
    let mut summary = CleanSummary::default();
    for c in candidates {
        summary.estimated_bytes += c.process.memory_bytes;
        let mut saw_stale = false;
        let mut saw_orphan = false;
        let mut saw_zombie = false;
        let mut saw_idle = false;
        let mut saw_listening = false;
        for reason in &c.reasons {
            match reason {
                Reason::StaleServer => saw_stale = true,
                Reason::OrphanPpid | Reason::OrphanParent | Reason::OrphanParentDefunct => {
                    saw_orphan = true;
                }
                Reason::Zombie => saw_zombie = true,
                Reason::IdleListener => saw_idle = true,
                Reason::Listening => saw_listening = true,
                Reason::Stack(_) | Reason::Name(_) | Reason::CwdNodeModules | Reason::DevPort => {}
            }
        }
        if saw_stale {
            summary.stale_servers += 1;
        }
        if saw_orphan {
            summary.orphans += 1;
        }
        if saw_zombie {
            summary.zombies += 1;
        }
        if saw_idle {
            summary.idle_listeners += 1;
        }
        if saw_listening {
            summary.listening += 1;
        }
    }
    summary
}

pub fn score_candidate(c: &CleanCandidate) -> u32 {
    let mut score = 0;
    for reason in &c.reasons {
        score += match reason {
            Reason::OrphanParent | Reason::OrphanParentDefunct => 80,
            // Under the medium cutoff (30) so this tag alone stays low confidence.
            Reason::OrphanPpid => 20,
            Reason::StaleServer => 60,
            Reason::IdleListener => 50,
            Reason::Listening => 20,
            Reason::DevPort => 15,
            Reason::Stack(_) | Reason::Name(_) | Reason::CwdNodeModules | Reason::Zombie => 0,
        };
    }
    score
}

/// Confidence hint for CLI display derived from `score_candidate`.
pub fn confidence_level(c: &CleanCandidate) -> &'static str {
    match score_candidate(c) {
        60.. => "high",
        30..60 => "medium",
        0..30 => "low",
    }
}

fn detect_dev_stack(p: &ProcessInfo) -> Option<(String, Reason)> {
    if let Some(cmd) = p.command.as_deref() {
        let cmd_l = cmd.to_lowercase();
        for pat in CMD_PATTERNS {
            for needle in pat.patterns {
                if cmd_l.contains(needle) {
                    return Some((pat.stack.to_string(), Reason::Stack(pat.stack.to_string())));
                }
            }
        }
    }

    if let Some(cwd) = p.cwd.as_deref() {
        let cwd_l = cwd.to_lowercase();
        if cwd_l.contains("node_modules") {
            return Some(("node".into(), Reason::CwdNodeModules));
        }
    }

    let name = p.name.to_lowercase();
    for hint in NAME_HINTS {
        if name.contains(hint) {
            return Some((hint.to_string(), Reason::Name(hint.to_string())));
        }
    }
    None
}

/// Heuristics for an in-progress dev session (not a leftover).
///
/// Documented rules (all require a young process unless noted):
///
/// 1. **Recent CPU** — `run_time < 15m` and `CPU >= 0.1%` → active.
///    Example: vite started 2m ago at 2% CPU → excluded from stale/orphan rules.
///
/// 2. **Interactive shell parent** — parent is `zsh`/`bash`/`fish`/… and process is young.
///    Example: `bash` → `node :3000` started 5m ago → excluded.
///
/// 3. **IDE-launched** — parent chain includes `Cursor`, `Code Helper`, `idea`, etc. and process is young.
///    Example: `Cursor Helper` → `node` vite 3m ago → excluded.
///
/// 4. **TTY-attached listener** — process is LISTEN, has a controlling TTY, and an interactive-shell ancestor.
///    Example: dev server in a terminal tab with `zsh` ancestor → excluded even past 15m if still TTY-bound.
///
/// Deferred: restart detection via history (same cwd + command hash within N minutes).
pub fn is_likely_active_session(
    p: &ProcessInfo,
    parent: Option<&ProcessInfo>,
    by_pid: &HashMap<u32, &ProcessInfo>,
    listening: bool,
) -> bool {
    let young = p.run_time_secs < ACTIVE_SESSION_MAX_SECS;
    if young && p.cpu >= ACTIVE_CPU_THRESHOLD {
        return true;
    }
    if young {
        if let Some(parent) = parent {
            if !parent.is_zombie && is_interactive_shell(&parent.name) {
                return true;
            }
        }
        if has_ide_ancestor(p, by_pid) {
            return true;
        }
    }
    listening && has_controlling_tty(p.pid) && has_interactive_shell_ancestor(p, by_pid)
}

const IDE_LAUNCHERS: &[&str] = &[
    "cursor",
    "code helper",
    "code",
    "electron",
    "idea",
    "webstorm",
    "pycharm",
    "goland",
    "clion",
    "rider",
    "fleet",
    "zed",
    "windsurf",
];

fn is_ide_launcher(name: &str) -> bool {
    let n = name.to_lowercase();
    IDE_LAUNCHERS.iter().any(|hint| n.contains(hint))
}

fn has_ide_ancestor(p: &ProcessInfo, by_pid: &HashMap<u32, &ProcessInfo>) -> bool {
    let mut current_ppid = p.ppid;
    let mut seen = HashSet::new();
    while current_ppid != 0 && seen.insert(current_ppid) {
        let Some(parent) = by_pid.get(&current_ppid) else {
            break;
        };
        if is_ide_launcher(&parent.name) {
            return true;
        }
        current_ppid = parent.ppid;
    }
    false
}

fn has_interactive_shell_ancestor(p: &ProcessInfo, by_pid: &HashMap<u32, &ProcessInfo>) -> bool {
    let mut current_ppid = p.ppid;
    let mut seen = HashSet::new();
    while current_ppid != 0 && seen.insert(current_ppid) {
        let Some(parent) = by_pid.get(&current_ppid) else {
            break;
        };
        if !parent.is_zombie && is_interactive_shell(&parent.name) {
            return true;
        }
        current_ppid = parent.ppid;
    }
    false
}

fn is_interactive_shell(name: &str) -> bool {
    let n = name.to_lowercase();
    matches!(
        n.as_str(),
        "zsh" | "bash" | "fish" | "sh" | "dash" | "tmux" | "screen"
    )
}

/// Walk the parent chain; flag when an ancestor is missing from the snapshot or is zombie.
fn detect_orphan_chain(
    p: &ProcessInfo,
    by_pid: &HashMap<u32, &ProcessInfo>,
    pid_set: &HashSet<u32>,
    init: InitProcess,
) -> Option<Reason> {
    let mut current_ppid = p.ppid;
    let mut seen = HashSet::new();
    while current_ppid != 0 && seen.insert(current_ppid) {
        // launchd is PID 1 even when the snapshot omits it. A missing PID 1 is
        // not a vanished shell.
        if init == InitProcess::Launchd && current_ppid == 1 {
            return None;
        }
        if !pid_set.contains(&current_ppid) {
            return Some(Reason::OrphanParent);
        }
        let parent = by_pid.get(&current_ppid)?;
        if parent.is_zombie {
            return Some(Reason::OrphanParentDefunct);
        }
        current_ppid = parent.ppid;
    }
    None
}

struct ReasonCtx<'a> {
    by_pid: &'a HashMap<u32, &'a ProcessInfo>,
    listen_pids: &'a HashSet<u32>,
    pid_set: &'a HashSet<u32>,
    ports_by_pid: &'a HashMap<u32, Vec<u16>>,
    init: InitProcess,
    has_tty: &'a dyn Fn(u32) -> bool,
    stale_policies: &'a HashMap<u32, StalePolicy>,
}

fn collect_reasons(
    p: &ProcessInfo,
    parent: Option<&ProcessInfo>,
    stack_reason: Reason,
    ctx: &ReasonCtx<'_>,
) -> Vec<Reason> {
    let mut reasons = vec![stack_reason];
    let listening = ctx.listen_pids.contains(&p.pid);
    let active_session = is_likely_active_session(p, parent, ctx.by_pid, listening);
    let orphan_ppid = ppid_is_orphan(p, active_session, ctx.init, ctx.has_tty);
    let chain_orphan = if !active_session && !orphan_ppid {
        detect_orphan_chain(p, ctx.by_pid, ctx.pid_set, ctx.init)
    } else {
        None
    };
    let stale_policy = ctx.stale_policies.get(&p.pid).copied().unwrap_or_default();
    let stale_after_secs = stale_policy.stale_after_secs.unwrap_or(STALE_SERVER_SECS);
    let stale = !stale_policy.never_stale
        && !active_session
        && listening
        && p.run_time_secs >= stale_after_secs;
    let idle_listener = !active_session
        && listening
        && p.run_time_secs >= IDLE_LISTENER_SECS
        && p.cpu < IDLE_CPU_THRESHOLD;
    let listen_ports = ctx.ports_by_pid.get(&p.pid).cloned().unwrap_or_default();
    let dev_port = p
        .ports
        .iter()
        .chain(listen_ports.iter())
        .any(|port| is_dev_port(*port));

    if orphan_ppid {
        reasons.push(Reason::OrphanPpid);
    }
    if let Some(tag) = chain_orphan {
        reasons.push(tag);
    }
    if stale {
        reasons.push(Reason::StaleServer);
    }
    if idle_listener {
        reasons.push(Reason::IdleListener);
    }
    if listening {
        reasons.push(Reason::Listening);
    }
    if dev_port {
        reasons.push(Reason::DevPort);
    }
    reasons
}

/// PID 1 is an orphan signal when init reparents dead parents.
///
/// On macOS, launchd is PID 1 for every GUI app, so PPID 1 counts only with a
/// second signal: no controlling TTY, and either a project working directory
/// (or a command path inside one) or a dev-server command whose shell exited.
fn ppid_is_orphan(
    p: &ProcessInfo,
    active_session: bool,
    init: InitProcess,
    has_tty: &dyn Fn(u32) -> bool,
) -> bool {
    if active_session {
        return false;
    }
    if p.ppid == 0 {
        return true;
    }
    if p.ppid != 1 {
        return false;
    }
    match init {
        InitProcess::Reaper => true,
        InitProcess::Launchd => launchd_ppid1_has_second_signal(p, has_tty),
    }
}

fn launchd_ppid1_has_second_signal(p: &ProcessInfo, has_tty: &dyn Fn(u32) -> bool) -> bool {
    if executable_in_app_bundle(p) || has_tty(p.pid) {
        return false;
    }
    cwd_inside_project(p) || command_inside_project(p) || command_matches_dev_server(p)
}

fn executable_in_app_bundle(p: &ProcessInfo) -> bool {
    p.argv.iter().any(|arg| path_in_app_bundle(arg))
        || p.command.as_deref().is_some_and(path_in_app_bundle)
        || path_in_app_bundle(&p.name)
}

fn path_in_app_bundle(path: &str) -> bool {
    path.split(['/', '\\']).any(|segment| {
        let segment = segment.trim_matches(|c: char| matches!(c, '"' | '\''));
        let lower = segment.to_ascii_lowercase();
        lower.ends_with(".app") && lower.len() > ".app".len()
    })
}

/// `.app` executables are leftovers only with a signal other than `orphan-ppid`.
fn app_bundle_without_stronger_signal(p: &ProcessInfo, reasons: &[Reason]) -> bool {
    executable_in_app_bundle(p) && !has_stronger_leftover_signal(reasons)
}

fn has_stronger_leftover_signal(reasons: &[Reason]) -> bool {
    reasons.iter().any(|reason| match reason {
        Reason::OrphanParent
        | Reason::OrphanParentDefunct
        | Reason::StaleServer
        | Reason::IdleListener => true,
        Reason::Stack(_)
        | Reason::Name(_)
        | Reason::CwdNodeModules
        | Reason::Zombie
        | Reason::OrphanPpid
        | Reason::Listening
        | Reason::DevPort => false,
    })
}

fn cwd_inside_project(p: &ProcessInfo) -> bool {
    let Some(cwd) = p.cwd.as_deref() else {
        return false;
    };
    crate::project::infer_project(&project_probe(Some(cwd), &[])).is_some()
}

fn command_inside_project(p: &ProcessInfo) -> bool {
    if p.argv.is_empty() {
        return false;
    }
    crate::project::infer_project(&project_probe(None, &p.argv)).is_some()
}

fn project_probe(cwd: Option<&str>, argv: &[String]) -> ProcessInfo {
    ProcessInfo {
        pid: 0,
        ppid: 0,
        name: String::new(),
        cpu: 0.0,
        memory_bytes: 0,
        ports: Vec::new(),
        argv: argv.to_vec(),
        command: if argv.is_empty() {
            None
        } else {
            Some(argv.join(" "))
        },
        cwd: cwd.map(str::to_string),
        run_time_secs: 0,
        start_time: 0,
        is_zombie: false,
    }
}

fn command_matches_dev_server(p: &ProcessInfo) -> bool {
    let Some(cmd) = p.command.as_deref() else {
        return false;
    };
    let cmd_l = cmd.to_lowercase();
    CMD_PATTERNS
        .iter()
        .any(|pat| pat.patterns.iter().any(|needle| cmd_l.contains(needle)))
}

fn is_candidate(reasons: &[Reason]) -> bool {
    reasons.iter().any(|reason| match reason {
        Reason::OrphanPpid
        | Reason::OrphanParent
        | Reason::OrphanParentDefunct
        | Reason::StaleServer
        | Reason::IdleListener => true,
        Reason::Stack(_)
        | Reason::Name(_)
        | Reason::CwdNodeModules
        | Reason::Zombie
        | Reason::Listening
        | Reason::DevPort => false,
    })
}

fn is_dev_port(port: u16) -> bool {
    matches!(
        port,
        3000 | 3001 | 3002 | 3003 | 4200 | 4321 | 5000 | 5173 | 8000 | 8080 | 8888 | 9000
    ) || (3000..=9999).contains(&port)
}

/// Drop candidates whose name, command, or pid string contains any exclude pattern (case-insensitive).
pub fn apply_excludes(cands: Vec<CleanCandidate>, excludes: &[String]) -> Vec<CleanCandidate> {
    if excludes.is_empty() {
        return cands;
    }
    let pats: Vec<String> = excludes.iter().map(|e| e.to_lowercase()).collect();
    cands
        .into_iter()
        .filter(|c| {
            let name = c.process.name.to_lowercase();
            let pid = c.process.pid.to_string();
            let cmd = c.process.command.as_deref().unwrap_or("").to_lowercase();
            !pats
                .iter()
                .any(|p| name.contains(p) || pid.contains(p.as_str()) || cmd.contains(p))
        })
        .collect()
}

pub fn excludes_from_env() -> Vec<String> {
    std::env::var("SWEEPER_CLEAN_EXCLUDE")
        .ok()
        .map(|v| {
            v.split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

/// Human-readable reason strings for CLI display (machine tags stay in `reasons`).
pub fn format_reasons_display(c: &CleanCandidate) -> Vec<String> {
    c.reasons
        .iter()
        .map(|tag| format_reason_tag(tag, &c.process))
        .collect()
}

/// Truncate a command line for CLI display (default max 40 chars) and replace
/// terminal controls.
pub fn format_command_snippet(command: Option<&str>) -> Option<String> {
    const MAX: usize = 40;
    command.map(|cmd| {
        let cmd = sanitize_cli(cmd);
        if cmd.len() <= MAX {
            cmd
        } else {
            format!("{}…", cmd.chars().take(MAX).collect::<String>())
        }
    })
}

pub fn format_age(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else {
        format!("{}h", secs / 3600)
    }
}

fn format_reason_tag(tag: &Reason, p: &ProcessInfo) -> String {
    match tag {
        Reason::StaleServer => {
            let age = format_age(p.run_time_secs);
            match p.ports.first() {
                Some(port) => format!("stale-server ({age} on :{port})"),
                None => format!("stale-server ({age})"),
            }
        }
        Reason::IdleListener => format!(
            "idle-listener ({}m, CPU {:.1}%)",
            p.run_time_secs / 60,
            p.cpu
        ),
        Reason::OrphanParent => format!("orphan-parent (ppid {} missing)", p.ppid),
        Reason::OrphanParentDefunct => format!("orphan-parent (ppid {} defunct)", p.ppid),
        Reason::OrphanPpid => "orphan-ppid (launchd)".into(),
        Reason::Stack(_)
        | Reason::Name(_)
        | Reason::CwdNodeModules
        | Reason::Zombie
        | Reason::Listening
        | Reason::DevPort => tag.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proc_with(
        pid: u32,
        ppid: u32,
        name: &str,
        cpu: f32,
        run_time_secs: u64,
        ports: Vec<u16>,
        command: Option<&str>,
    ) -> ProcessInfo {
        ProcessInfo {
            pid,
            ppid,
            name: name.into(),
            cpu,
            memory_bytes: 0,
            ports,
            command: command.map(str::to_string),
            argv: Vec::new(),
            cwd: None,
            run_time_secs,
            start_time: 0,
            is_zombie: false,
        }
    }

    fn zombie_proc(pid: u32, ppid: u32, name: &str, run_time_secs: u64) -> ProcessInfo {
        ProcessInfo {
            pid,
            ppid,
            name: name.into(),
            cpu: 0.0,
            memory_bytes: 0,
            ports: vec![],
            command: None,
            argv: Vec::new(),
            cwd: None,
            run_time_secs,
            start_time: 0,
            is_zombie: true,
        }
    }

    #[test]
    fn detects_stack_from_command_line() {
        let p = proc_with(
            1,
            42,
            "node",
            0.0,
            60,
            vec![5173],
            Some("/usr/bin/node ./node_modules/.bin/vite --port 5173"),
        );
        let out = propose_leftovers(&[p], &[(5173, 1)]);
        assert_eq!(out.len(), 1);
        assert!(out[0].reasons.iter().any(|r| r == "stack:vite"));
        assert!(out[0].reasons.iter().any(|r| r == "dev-port"));
    }

    #[test]
    fn skips_active_listener_with_healthy_parent() {
        let procs = vec![
            proc_with(50, 1, "bash", 0.0, 3600, vec![], None),
            proc_with(100, 50, "node", 5.0, 120, vec![3000], None),
        ];
        let listening = vec![(3000, 100)];
        let out = propose_leftovers(&procs, &listening);
        assert!(out.is_empty());
    }

    #[test]
    fn proposes_stale_listener() {
        let procs = vec![proc_with(
            100,
            50,
            "node",
            0.0,
            STALE_SERVER_SECS,
            vec![3000],
            None,
        )];
        let listening = vec![(3000, 100)];
        let out = propose_leftovers(&procs, &listening);
        assert_eq!(out.len(), 1);
        assert!(out[0].reasons.iter().any(|r| r == "stale-server"));
    }

    #[test]
    fn proposes_idle_listener() {
        let procs = vec![proc_with(
            100,
            50,
            "node",
            0.0,
            IDLE_LISTENER_SECS,
            vec![3000],
            None,
        )];
        let listening = vec![(3000, 100)];
        let out = propose_leftovers(&procs, &listening);
        assert_eq!(out.len(), 1);
        assert!(out[0].reasons.iter().any(|r| r == "idle-listener"));
    }

    #[test]
    fn proposes_orphan_parent_missing_from_snapshot() {
        let procs = vec![proc_with(200, 9999, "node", 0.0, 60, vec![3000], None)];
        let listening = vec![(3000, 200)];
        let out = propose_leftovers(&procs, &listening);
        assert_eq!(out.len(), 1);
        assert!(out[0].reasons.iter().any(|r| r == "orphan-parent"));
    }

    #[test]
    fn formats_stale_server_reason_with_port() {
        let c = CleanCandidate {
            process: proc_with(1, 50, "node", 0.0, STALE_SERVER_SECS, vec![3000], None),
            reasons: vec![Reason::StaleServer],
        };
        let out = format_reasons_display(&c);
        assert_eq!(
            out[0],
            format!("stale-server ({}h on :3000)", STALE_SERVER_SECS / 3600)
        );
    }

    #[test]
    fn formats_idle_listener_reason() {
        let c = CleanCandidate {
            process: proc_with(1, 50, "node", 0.1, IDLE_LISTENER_SECS, vec![3000], None),
            reasons: vec![Reason::IdleListener],
        };
        let out = format_reasons_display(&c);
        assert_eq!(
            out[0],
            format!("idle-listener ({}m, CPU 0.1%)", IDLE_LISTENER_SECS / 60)
        );
    }

    #[test]
    fn truncates_command_snippet() {
        let long = "node ./node_modules/.bin/vite --port 3000 --host";
        let s = format_command_snippet(Some(long)).unwrap();
        assert!(s.chars().count() <= 41);
        assert!(s.ends_with('…'));
    }

    #[test]
    fn command_snippet_replaces_clear_screen() {
        assert_eq!(
            format_command_snippet(Some("node \u{1b}[2J server")).as_deref(),
            Some("node ?[2J server")
        );
    }

    #[test]
    fn confidence_high_for_stale_and_orphans() {
        let stale = CleanCandidate {
            process: proc_with(1, 50, "node", 0.0, STALE_SERVER_SECS, vec![3000], None),
            reasons: vec![Reason::StaleServer],
        };
        assert_eq!(confidence_level(&stale), "high");
        let orphan = CleanCandidate {
            process: proc_with(1, 9999, "node", 0.0, 60, vec![3000], None),
            reasons: vec![Reason::OrphanParent],
        };
        assert_eq!(confidence_level(&orphan), "high");
    }

    #[test]
    fn orphan_ppid_alone_is_at_most_low_confidence() {
        let c = CleanCandidate {
            process: proc_with(1, 1, "chrome", 0.0, 3600, vec![], None),
            reasons: vec![Reason::Name("chrome".into()), Reason::OrphanPpid],
        };
        assert_eq!(score_candidate(&c), 20);
        assert_eq!(confidence_level(&c), "low");
    }

    #[test]
    fn orphan_ppid_with_stale_server_stays_high() {
        let c = CleanCandidate {
            process: proc_with(1, 1, "node", 0.0, STALE_SERVER_SECS, vec![3000], None),
            reasons: vec![Reason::OrphanPpid, Reason::StaleServer],
        };
        assert_eq!(confidence_level(&c), "high");
    }

    #[test]
    fn confidence_medium_for_idle_listener() {
        let c = CleanCandidate {
            process: proc_with(1, 50, "node", 0.1, IDLE_LISTENER_SECS, vec![3000], None),
            reasons: vec![Reason::IdleListener],
        };
        assert_eq!(confidence_level(&c), "medium");
    }

    #[test]
    fn active_session_young_high_cpu() {
        let p = proc_with(1, 1, "node", 5.0, 120, vec![3000], None);
        let by_pid = HashMap::new();
        assert!(is_likely_active_session(&p, None, &by_pid, true));
    }

    #[test]
    fn active_session_young_shell_parent() {
        let parent = proc_with(42, 1, "zsh", 0.0, 3600, vec![], None);
        let child = proc_with(100, 42, "node", 0.0, 120, vec![3000], None);
        let by_pid: HashMap<u32, &ProcessInfo> = [(42, &parent)].into_iter().collect();
        assert!(is_likely_active_session(
            &child,
            Some(&parent),
            &by_pid,
            true
        ));
    }

    #[test]
    fn not_active_session_when_old() {
        let p = proc_with(1, 1, "node", 5.0, ACTIVE_SESSION_MAX_SECS, vec![3000], None);
        let by_pid = HashMap::new();
        assert!(!is_likely_active_session(&p, None, &by_pid, true));
    }

    #[test]
    fn active_session_ide_ancestor() {
        let ide = proc_with(10, 1, "Cursor Helper", 0.0, 3600, vec![], None);
        let child = proc_with(100, 10, "node", 0.0, 120, vec![3000], None);
        let by_pid: HashMap<u32, &ProcessInfo> = [(10, &ide)].into_iter().collect();
        assert!(is_likely_active_session(&child, Some(&ide), &by_pid, true));
    }

    #[test]
    fn candidates_sorted_by_confidence_then_score() {
        let stale = CleanCandidate {
            process: proc_with(1, 50, "node", 0.0, STALE_SERVER_SECS, vec![3000], None),
            reasons: vec![Reason::StaleServer],
        };
        let idle = CleanCandidate {
            process: proc_with(2, 50, "bun", 0.1, IDLE_LISTENER_SECS, vec![8787], None),
            reasons: vec![Reason::IdleListener],
        };
        assert_eq!(confidence_level(&stale), "high");
        assert_eq!(confidence_level(&idle), "medium");
        let mut cands = [idle.clone(), stale.clone()];
        cands.sort_by(compare_candidates);
        assert_eq!(cands[0].process.pid, 1);
        assert_eq!(cands[1].process.pid, 2);
    }

    #[test]
    fn skips_young_launchd_listener_with_cpu() {
        let procs = vec![proc_with(400, 1, "node", 5.0, 120, vec![3000], None)];
        let listening = vec![(3000, 400)];
        let out = propose_leftovers(&procs, &listening);
        assert!(out.is_empty());
    }

    #[test]
    fn skips_young_listener_under_interactive_shell() {
        let procs = vec![
            proc_with(42, 1, "bash", 0.0, 3600, vec![], None),
            proc_with(400, 42, "node", 0.0, 120, vec![3000], None),
        ];
        let listening = vec![(3000, 400)];
        let out = propose_leftovers(&procs, &listening);
        assert!(out.is_empty());
    }

    #[test]
    fn proposes_orphan_when_parent_is_zombie_in_snapshot() {
        let procs = vec![
            zombie_proc(50, 1, "bash", 3600),
            proc_with(100, 50, "node", 0.0, 120, vec![3000], None),
        ];
        let listening = vec![(3000, 100)];
        let out = propose_leftovers(&procs, &listening);
        assert_eq!(out.len(), 1);
        assert!(out[0].reasons.iter().any(|r| r == "orphan-parent-defunct"));
        let display = format_reasons_display(&out[0]);
        assert!(display
            .iter()
            .any(|s| s == "orphan-parent (ppid 50 defunct)"));
    }

    #[test]
    fn proposes_nested_worker_when_grandparent_missing() {
        let procs = vec![proc_with(101, 100, "esbuild", 0.0, 60, vec![], None)];
        let listening = vec![];
        let out = propose_leftovers(&procs, &listening);
        assert_eq!(out.len(), 1);
        assert!(out[0].reasons.iter().any(|r| r == "orphan-parent"));
    }
}
