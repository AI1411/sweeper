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
mod detect;
mod display;
mod eval;
mod score;

pub use detect::*;
pub use display::*;
pub use eval::*;
pub use score::*;
