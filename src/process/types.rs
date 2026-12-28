#[derive(Debug, Clone, PartialEq)]
pub struct ProcessInfo {
    pub pid: u32,
    pub ppid: u32,
    pub name: String,
    pub cpu: f32,
    pub memory_bytes: u64,
    pub ports: Vec<u16>,
    /// Full argv from the kernel. Empty when it was not exposed.
    ///
    /// Project inference reads these elements directly so a path that contains
    /// spaces stays one argument.
    pub argv: Vec<String>,
    /// `argv` joined with spaces for display and substring search.
    pub command: Option<String>,
    pub cwd: Option<String>,
    /// Process uptime in seconds (from sysinfo snapshot).
    pub run_time_secs: u64,
    /// UNIX start time in seconds (`sysinfo` `Process::start_time`).
    ///
    /// Compared again immediately before each signal so a reused PID is not signaled.
    pub start_time: u64,
    /// True when the kernel reports the process as zombie.
    pub is_zombie: bool,
    /// Numeric owner uid when the scan captured it; `None` when unknown.
    pub uid: Option<u32>,
}

impl ProcessInfo {
    /// Binary megabytes (`bytes / 1024²`).
    ///
    /// Display paths use [`crate::memory::format_bytes`], which keeps this base
    /// and picks MB, GB, or a smaller unit from the size.
    pub fn memory_mb(&self) -> f64 {
        self.memory_bytes as f64 / (1024.0 * 1024.0)
    }
}
