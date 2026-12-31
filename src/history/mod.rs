use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

use directories::ProjectDirs;
use nix::fcntl::{Flock, FlockArg};
use serde::{Deserialize, Serialize};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use crate::error::{Result, SweeperError};

const MAX_ENTRIES: usize = 200;

/// Serializes history updates inside this process. macOS `flock` is per
/// process, so threads need their own lock; `flock` still covers other processes.
static HISTORY_PROCESS_LOCK: Mutex<()> = Mutex::new(());
/// First failed history write in this process prints a warning; later ones stay quiet.
static HISTORY_WRITE_WARNED: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum KillSignal {
    Term,
    Kill,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HistoryEntry {
    /// RFC3339 timestamp
    pub time: String,
    pub pid: u32,
    pub name: String,
    pub ports: Vec<u16>,
    pub signal: KillSignal,
    pub result: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
}

impl HistoryEntry {
    pub fn new(
        pid: u32,
        name: impl Into<String>,
        ports: Vec<u16>,
        signal: KillSignal,
        result: impl Into<String>,
    ) -> Self {
        Self::with_project(pid, name, ports, signal, result, None)
    }

    pub fn with_project(
        pid: u32,
        name: impl Into<String>,
        ports: Vec<u16>,
        signal: KillSignal,
        result: impl Into<String>,
        project: Option<String>,
    ) -> Self {
        let time = OffsetDateTime::now_utc()
            .format(&Rfc3339)
            .unwrap_or_else(|_| "unknown".into());
        Self {
            time,
            pid,
            name: name.into(),
            ports,
            signal,
            result: result.into(),
            project,
        }
    }
}

pub fn history_path() -> Result<PathBuf> {
    let dirs = ProjectDirs::from("com", "sweeper", "sweeper").ok_or(SweeperError::HomeNotFound)?;
    let dir = dirs.data_dir();
    fs::create_dir_all(dir)?;
    Ok(dir.join("history.json"))
}

pub fn load_entries_at(path: &Path) -> Result<Vec<HistoryEntry>> {
    match read_history(path)? {
        HistoryRead::Entries(entries) => Ok(entries),
        HistoryRead::Corrupt => {
            let _lock = HistoryLock::acquire(path)?;
            recover_if_corrupt(path, &mut emit_warning)
        }
    }
}

pub fn append_entry_at(path: &Path, entry: HistoryEntry) -> Result<()> {
    append_entry_at_with(path, entry, &mut emit_warning)
}

pub fn append_entry(entry: HistoryEntry) -> Result<()> {
    append_entry_at(&history_path()?, entry)
}

/// Record a kill. A failed write prints one warning on stderr for this process.
pub fn record_history(entry: HistoryEntry) {
    if let Err(err) = append_entry(entry) {
        report_write_error(&err, &HISTORY_WRITE_WARNED, &mut emit_warning);
    }
}

fn append_entry_at_with(
    path: &Path,
    entry: HistoryEntry,
    warn: &mut dyn FnMut(&str),
) -> Result<()> {
    let _lock = HistoryLock::acquire(path)?;
    let mut entries = recover_if_corrupt(path, warn)?;
    entries.push(entry);
    if entries.len() > MAX_ENTRIES {
        let skip = entries.len() - MAX_ENTRIES;
        entries = entries.into_iter().skip(skip).collect();
    }
    write_atomic(path, &serde_json::to_string_pretty(&entries)?)?;
    Ok(())
}

enum HistoryRead {
    Entries(Vec<HistoryEntry>),
    Corrupt,
}

fn read_history(path: &Path) -> Result<HistoryRead> {
    let data = match fs::read_to_string(path) {
        Ok(data) => data,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(HistoryRead::Entries(Vec::new()));
        }
        Err(err) if err.kind() == io::ErrorKind::InvalidData => {
            return Ok(HistoryRead::Corrupt);
        }
        Err(err) => return Err(err.into()),
    };
    if data.trim().is_empty() {
        return Ok(HistoryRead::Entries(Vec::new()));
    }
    match serde_json::from_str::<Vec<HistoryEntry>>(&data) {
        Ok(entries) => Ok(HistoryRead::Entries(entries)),
        Err(_) => Ok(HistoryRead::Corrupt),
    }
}

fn recover_if_corrupt(path: &Path, warn: &mut dyn FnMut(&str)) -> Result<Vec<HistoryEntry>> {
    match read_history(path)? {
        HistoryRead::Entries(entries) => Ok(entries),
        HistoryRead::Corrupt => {
            quarantine_corrupt(path, warn)?;
            Ok(Vec::new())
        }
    }
}

fn quarantine_corrupt(path: &Path, warn: &mut dyn FnMut(&str)) -> Result<()> {
    let dest = sidecar(path, ".corrupt");
    fs::rename(path, &dest)?;
    write_atomic(path, "[]")?;
    warn(&format!(
        "warning: history file {} is corrupt; moved it to {} and started a new history",
        path.display(),
        dest.display()
    ));
    Ok(())
}

fn report_write_error(
    err: &impl std::fmt::Display,
    already: &AtomicBool,
    warn: &mut dyn FnMut(&str),
) {
    if already.swap(true, Ordering::SeqCst) {
        return;
    }
    warn(&format!("warning: failed to record history: {err}"));
}

fn emit_warning(msg: &str) {
    let mut stderr = io::stderr();
    let _ = writeln!(stderr, "{msg}");
    let _ = stderr.flush();
}

struct HistoryLock {
    _file: Flock<File>,
    _guard: MutexGuard<'static, ()>,
}

impl HistoryLock {
    fn acquire(path: &Path) -> Result<Self> {
        let guard = HISTORY_PROCESS_LOCK
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let lock_path = sidecar(path, ".lock");
        ensure_parent(&lock_path)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&lock_path)?;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        let file =
            Flock::lock(file, FlockArg::LockExclusive).map_err(|(_, err)| io::Error::from(err))?;
        Ok(Self {
            _file: file,
            _guard: guard,
        })
    }
}

fn write_atomic(path: &Path, contents: &str) -> Result<()> {
    ensure_parent(path)?;
    let tmp_path = temp_path_for(path);
    let result = (|| -> Result<()> {
        let mut file = create_private(&tmp_path)?;
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp_path, path)?;
        sync_parent(path);
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    result
}

fn create_private(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    Ok(file)
}

fn temp_path_for(path: &Path) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let stem = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("history.json");
    let file_name = format!(".{stem}.{}.{n}.tmp", std::process::id());
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(file_name),
        _ => PathBuf::from(file_name),
    }
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path
        .file_name()
        .unwrap_or_else(|| OsStr::new("history.json"))
        .to_os_string();
    name.push(suffix);
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(name),
        _ => PathBuf::from(name),
    }
}

fn ensure_parent(path: &Path) -> Result<()> {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => {
            fs::create_dir_all(parent)?;
            Ok(())
        }
        _ => Ok(()),
    }
}

fn sync_parent(path: &Path) {
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    if let Ok(dir) = File::open(parent) {
        let _ = dir.sync_all();
    }
}

/// Build a history entry with optional project name from process metadata.
pub fn entry_for_process(
    pid: u32,
    name: &str,
    ports: Vec<u16>,
    signal: KillSignal,
    result: impl Into<String>,
    proc: Option<&crate::process::ProcessInfo>,
) -> HistoryEntry {
    let project = proc.and_then(|p| crate::project::infer_project(p).map(|(n, _)| n));
    HistoryEntry::with_project(pid, name, ports, signal, result, project)
}

pub fn load_entries() -> Result<Vec<HistoryEntry>> {
    load_entries_at(&history_path()?)
}

pub fn last_entry() -> Result<Option<HistoryEntry>> {
    Ok(load_entries()?.into_iter().next_back())
}

/// Parse duration strings like `1h`, `30m`, `2d` into seconds.
pub fn parse_since_duration(input: &str) -> Option<u64> {
    let input = input.trim();
    if input.is_empty() {
        return None;
    }
    let (num, unit) = input.split_at_checked(input.len().saturating_sub(1))?;
    let value: u64 = num.parse().ok()?;
    match unit {
        "s" => Some(value),
        "m" => value.checked_mul(60),
        "h" => value.checked_mul(3600),
        "d" => value.checked_mul(86400),
        _ => {
            let value: u64 = input.parse().ok()?;
            value.checked_mul(3600)
        }
    }
}

pub fn filter_entries(
    entries: Vec<HistoryEntry>,
    project: Option<&str>,
    since_secs: Option<u64>,
    limit: Option<usize>,
) -> Vec<HistoryEntry> {
    let now = OffsetDateTime::now_utc();
    let mut out: Vec<HistoryEntry> = entries
        .into_iter()
        .filter(|e| {
            if let Some(q) = project {
                let q = q.to_lowercase();
                let name_match = e.name.to_lowercase().contains(&q);
                let project_match = e
                    .project
                    .as_ref()
                    .map(|p| p.to_lowercase().contains(&q))
                    .unwrap_or(false);
                if !name_match && !project_match {
                    return false;
                }
            }
            if let Some(secs) = since_secs {
                if let Ok(ts) = OffsetDateTime::parse(&e.time, &Rfc3339) {
                    let age = (now - ts).whole_seconds().max(0) as u64;
                    if age > secs {
                        return false;
                    }
                }
            }
            true
        })
        .collect();
    if let Some(n) = limit {
        if out.len() > n {
            let skip = out.len() - n;
            out = out.into_iter().skip(skip).collect();
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::sync::atomic::AtomicBool;

    use super::*;
    use crate::error::SweeperError;

    #[test]
    fn parse_since_duration_units() {
        assert_eq!(parse_since_duration("1h"), Some(3600));
        assert_eq!(parse_since_duration("30m"), Some(1800));
        assert_eq!(parse_since_duration("2d"), Some(172800));
    }

    #[test]
    fn filter_by_project_name() {
        let entries = vec![
            HistoryEntry::with_project(
                1,
                "node",
                vec![],
                KillSignal::Term,
                "ok",
                Some("my-app".into()),
            ),
            HistoryEntry::with_project(
                2,
                "vite",
                vec![],
                KillSignal::Term,
                "ok",
                Some("other".into()),
            ),
        ];
        let filtered = filter_entries(entries, Some("my-app"), None, None);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].pid, 1);
    }

    #[test]
    fn legacy_entries_deserialize_without_project() {
        let json = r#"[{"time":"2026-01-01T00:00:00Z","pid":1,"name":"node","ports":[],"signal":"term","result":"Terminated"}]"#;
        let entries: Vec<HistoryEntry> = serde_json::from_str(json).unwrap();
        assert_eq!(entries.len(), 1);
        assert!(entries[0].project.is_none());
    }

    #[test]
    fn corrupt_file_is_moved_aside_with_one_warning() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.json");
        let original = "{not-json";
        std::fs::write(&path, original).unwrap();
        let mut warnings = Vec::new();
        let entry = HistoryEntry::new(7, "node", vec![], KillSignal::Term, "ok");
        append_entry_at_with(&path, entry, &mut |msg| warnings.push(msg.to_string())).unwrap();
        append_entry_at_with(
            &path,
            HistoryEntry::new(8, "node", vec![], KillSignal::Term, "ok"),
            &mut |msg| warnings.push(msg.to_string()),
        )
        .unwrap();

        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].starts_with("warning: "));
        assert!(warnings[0].contains("history.json.corrupt"));
        assert!(warnings[0].contains("started a new history"));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("history.json.corrupt")).unwrap(),
            original
        );
        let entries = load_entries_at(&path).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].pid, 7);
        assert_eq!(entries[1].pid, 8);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(dir_has_no_temp_files(dir.path()));
    }

    #[test]
    fn second_corruption_warns_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.json");
        std::fs::write(&path, "bad").unwrap();
        let mut warnings = Vec::new();
        append_entry_at_with(
            &path,
            HistoryEntry::new(1, "node", vec![], KillSignal::Term, "ok"),
            &mut |msg| warnings.push(msg.to_string()),
        )
        .unwrap();
        std::fs::write(&path, "still bad").unwrap();
        append_entry_at_with(
            &path,
            HistoryEntry::new(2, "node", vec![], KillSignal::Term, "ok"),
            &mut |msg| warnings.push(msg.to_string()),
        )
        .unwrap();
        assert_eq!(warnings.len(), 2);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("history.json.corrupt")).unwrap(),
            "still bad"
        );
        assert_eq!(load_entries_at(&path).unwrap().len(), 1);
        assert_eq!(load_entries_at(&path).unwrap()[0].pid, 2);
    }

    #[test]
    fn failed_history_write_warns_once_per_run() {
        let already = AtomicBool::new(false);
        let mut lines = Vec::new();
        let err = SweeperError::Io(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "permission denied",
        ));
        report_write_error(&err, &already, &mut |msg| lines.push(msg.to_string()));
        report_write_error(&err, &already, &mut |msg| lines.push(msg.to_string()));
        assert_eq!(
            lines,
            vec!["warning: failed to record history: io error: permission denied".to_string()]
        );
    }

    fn dir_has_no_temp_files(dir: &Path) -> bool {
        std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .all(|entry| !entry.file_name().to_string_lossy().contains(".tmp"))
    }
}
