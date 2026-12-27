use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use directories::{ProjectDirs, UserDirs};
use nix::dir::Dir;
use nix::fcntl::{AtFlags, OFlag};
use nix::sys::stat::{fstat, fstatat, Mode, SFlag};
use nix::unistd::{unlinkat, UnlinkatFlags};
use serde::{Deserialize, Serialize};
use std::ffi::CString;
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;

use crate::external::{self, Tool};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheEntry {
    pub name: String,
    pub path: PathBuf,
    pub size_bytes: u64,
    pub approximate: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheScanResult {
    pub entries: Vec<CacheEntry>,
    pub scan_duration_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheProviderSpec {
    pub name: String,
    pub path: PathBuf,
}

impl CacheProviderSpec {
    pub fn direct_delete_method(&self) -> &'static str {
        "direct file deletion"
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheCleanStatus {
    Deleted,
    Partial,
    Skipped,
    Failed,
}

impl CacheCleanStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Deleted => "deleted",
            Self::Partial => "partial",
            Self::Skipped => "skipped",
            Self::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheCleanResult {
    pub name: String,
    pub path: PathBuf,
    pub method: String,
    pub status: CacheCleanStatus,
    pub size_before_bytes: u64,
    pub size_after_bytes: u64,
    pub freed_bytes: u64,
    pub skipped_count: usize,
    pub skipped_samples: Vec<String>,
    pub errors: Vec<String>,
}

const SCAN_CACHE_TTL: Duration = Duration::from_secs(3600);

#[derive(Debug, Serialize, Deserialize)]
struct CachedScan {
    scanned_at_ms: u128,
    entries: Vec<CachedEntry>,
}

#[derive(Debug, Serialize, Deserialize)]
struct CachedEntry {
    name: String,
    path: String,
    size_bytes: u64,
    approximate: bool,
}

pub fn collect_caches() -> Vec<CacheEntry> {
    collect_caches_scanned().entries
}

pub fn collect_caches_scanned() -> CacheScanResult {
    if let Some(cached) = load_cached_scan() {
        return cached;
    }

    let result = collect_caches_fresh();
    store_cached_scan(&result);
    result
}

pub fn collect_caches_fresh() -> CacheScanResult {
    eprintln!("Scanning dev caches…");
    let start = Instant::now();
    let mut entries: Vec<CacheEntry> = cache_providers().into_iter().flatten().collect();
    entries.sort_by_key(|e| std::cmp::Reverse(e.size_bytes));
    CacheScanResult {
        scan_duration_ms: start.elapsed().as_millis() as u64,
        entries,
    }
}

pub fn invalidate_scan_cache() {
    if let Some(path) = scan_cache_path() {
        let _ = fs::remove_file(path);
    }
}

fn cache_providers() -> Vec<Option<CacheEntry>> {
    cache_provider_specs()
        .into_iter()
        .map(|spec| {
            if spec.path.exists() {
                Some(cache_entry(&spec.name, spec.path))
            } else {
                None
            }
        })
        .collect()
}

pub fn cache_provider_specs() -> Vec<CacheProviderSpec> {
    let Some(configured_home) = home_dir() else {
        return Vec::new();
    };
    let home = configured_home
        .canonicalize()
        .unwrap_or_else(|_| configured_home.clone());
    cache_provider_specs_for_home(&home, &configured_home)
}

fn cache_provider_specs_for_home(home: &Path, configured_home: &Path) -> Vec<CacheProviderSpec> {
    let cargo_home = provider_env_path("CARGO_HOME", home, configured_home)
        .unwrap_or_else(|| home.join(".cargo"));
    let pnpm_store = provider_env_path("PNPM_HOME", home, configured_home)
        .map(|pnpm_home| pnpm_home.join("store"))
        .or_else(|| {
            provider_env_path("XDG_DATA_HOME", home, configured_home)
                .map(|data_home| data_home.join("pnpm/store"))
        })
        .unwrap_or_else(|| {
            if cfg!(target_os = "macos") {
                home.join("Library/pnpm/store")
            } else {
                home.join(".local/share/pnpm/store")
            }
        });
    let pnpm_cache = provider_env_path("XDG_CACHE_HOME", home, configured_home)
        .map(|cache_home| cache_home.join("pnpm"))
        .unwrap_or_else(|| {
            if cfg!(target_os = "macos") {
                home.join("Library/Caches/pnpm")
            } else {
                home.join(".cache/pnpm")
            }
        });
    let mut specs = vec![
        CacheProviderSpec {
            name: "npm".into(),
            path: home.join(".npm/_cacache"),
        },
        CacheProviderSpec {
            name: "npm".into(),
            path: home.join(".npm/_npx"),
        },
        CacheProviderSpec {
            name: "cargo".into(),
            path: cargo_home.join("registry"),
        },
        CacheProviderSpec {
            name: "pnpm".into(),
            path: pnpm_store,
        },
    ];
    if !specs.iter().any(|spec| spec.path == pnpm_cache) {
        specs.push(CacheProviderSpec {
            name: "pnpm".into(),
            path: pnpm_cache,
        });
    }
    specs
}

fn absolute_env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}

fn provider_env_path(name: &str, home: &Path, configured_home: &Path) -> Option<PathBuf> {
    let path = absolute_env_path(name)?;
    if configured_home != home {
        if let Ok(suffix) = path.strip_prefix(configured_home) {
            return Some(home.join(suffix));
        }
    }
    Some(path)
}

fn home_dir() -> Option<PathBuf> {
    UserDirs::new().map(|d| d.home_dir().to_path_buf())
}

fn scan_cache_path() -> Option<PathBuf> {
    ProjectDirs::from("com", "sweeper", "sweeper").map(|d| d.cache_dir().join("cache-scan.json"))
}

fn load_cached_scan() -> Option<CacheScanResult> {
    let path = scan_cache_path()?;
    let data = fs::read_to_string(&path).ok()?;
    let cached: CachedScan = serde_json::from_str(&data).ok()?;
    let age_ms = now_ms().saturating_sub(cached.scanned_at_ms);
    if age_ms > SCAN_CACHE_TTL.as_millis() {
        return None;
    }
    Some(CacheScanResult {
        scan_duration_ms: 0,
        entries: cached
            .entries
            .into_iter()
            .map(|e| CacheEntry {
                name: e.name,
                path: PathBuf::from(e.path),
                size_bytes: e.size_bytes,
                approximate: e.approximate,
            })
            .collect(),
    })
}

fn store_cached_scan(result: &CacheScanResult) {
    let Some(path) = scan_cache_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let cached = CachedScan {
        scanned_at_ms: now_ms(),
        entries: result
            .entries
            .iter()
            .map(|e| CachedEntry {
                name: e.name.clone(),
                path: e.path.display().to_string(),
                size_bytes: e.size_bytes,
                approximate: e.approximate,
            })
            .collect(),
    };
    if let Ok(json) = serde_json::to_string_pretty(&cached) {
        let _ = fs::write(path, json);
    }
}

fn now_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

fn dir_size_du(path: &Path) -> Option<u64> {
    let path_str = path.to_str()?;
    let output = external::output(Tool::Du, &["-sk", path_str]).ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let kb: u64 = text.split_whitespace().next()?.parse().ok()?;
    Some(kb.saturating_mul(1024))
}

pub fn dir_size(path: &Path) -> u64 {
    if !path.exists() {
        return 0;
    }
    if path.is_file() {
        return fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    }
    if let Some(size) = dir_size_du(path) {
        return size;
    }
    dir_size_walk(path)
}

fn dir_size_walk(path: &Path) -> u64 {
    let mut total = 0u64;
    if let Ok(entries) = fs::read_dir(path) {
        for entry in entries.flatten() {
            let child = entry.path();
            if child.is_dir() {
                total += dir_size_walk(&child);
            } else {
                total += entry.metadata().map(|m| m.len()).unwrap_or(0);
            }
        }
    }
    total
}

fn cache_entry(name: &str, path: PathBuf) -> CacheEntry {
    let approximate = path.is_dir();
    let size_bytes = dir_size(&path);
    CacheEntry {
        name: name.into(),
        path,
        size_bytes,
        approximate,
    }
}

pub fn clean_cache_entry(entry: &CacheEntry, specs: &[CacheProviderSpec]) -> CacheCleanResult {
    let method = specs
        .iter()
        .find(|spec| spec.name == entry.name)
        .map(|spec| spec.direct_delete_method())
        .unwrap_or("direct file deletion")
        .to_string();
    let validation = validate_clean_root_metadata(entry, specs);
    let root_invalid = validation.is_err();
    let size_before_bytes = if root_invalid {
        0
    } else {
        dir_size(&entry.path)
    };
    let mut stats = CleanStats::default();
    match validation {
        Ok(metadata) => remove_cache_contents(&entry.path, &metadata, &mut stats),
        Err(reason) => record_skip(&mut stats, &entry.path, &reason),
    }
    let size_after_bytes = if root_invalid {
        size_before_bytes
    } else if validate_clean_root_metadata(entry, specs).is_ok() {
        dir_size(&entry.path)
    } else {
        size_before_bytes
    };
    let freed_bytes = size_before_bytes.saturating_sub(size_after_bytes);
    let status = if root_invalid {
        CacheCleanStatus::Skipped
    } else if !stats.errors.is_empty() && freed_bytes == 0 {
        CacheCleanStatus::Failed
    } else if !stats.errors.is_empty() || stats.skipped_count > 0 {
        CacheCleanStatus::Partial
    } else {
        CacheCleanStatus::Deleted
    };
    CacheCleanResult {
        name: entry.name.clone(),
        path: entry.path.clone(),
        method,
        status,
        size_before_bytes,
        size_after_bytes,
        freed_bytes,
        skipped_count: stats.skipped_count,
        skipped_samples: stats.skipped_samples,
        errors: stats.errors,
    }
}

pub(crate) fn validate_clean_root(
    entry: &CacheEntry,
    specs: &[CacheProviderSpec],
) -> Option<String> {
    validate_clean_root_metadata(entry, specs).err()
}

fn validate_clean_root_metadata(
    entry: &CacheEntry,
    specs: &[CacheProviderSpec],
) -> Result<fs::Metadata, String> {
    let allowed = specs
        .iter()
        .any(|spec| spec.name == entry.name && spec.path == entry.path);
    if !allowed {
        return Err("path is not an allowlisted cache root for this provider".into());
    }
    let metadata = match fs::symlink_metadata(&entry.path) {
        Ok(metadata) => metadata,
        Err(_) => return Err("cache root no longer exists".into()),
    };
    if metadata.file_type().is_symlink() {
        return Err("cache root is a symbolic link".into());
    }
    if !metadata.is_dir() {
        return Err("cache root is not a directory".into());
    }
    match fs::canonicalize(&entry.path) {
        Ok(canonical) if canonical == entry.path => Ok(metadata),
        Ok(_) => Err("cache root contains symbolic links or path indirection".into()),
        Err(_) => Err("cache root cannot be resolved".into()),
    }
}

#[derive(Default)]
struct CleanStats {
    skipped_count: usize,
    skipped_samples: Vec<String>,
    errors: Vec<String>,
}

fn record_skip(stats: &mut CleanStats, path: &Path, reason: &str) {
    stats.skipped_count += 1;
    if stats.skipped_samples.len() < 10 {
        stats
            .skipped_samples
            .push(format!("{} ({reason})", path.display()));
    }
}

fn record_error_message(stats: &mut CleanStats, path: &Path, error: impl std::fmt::Display) {
    if stats.errors.len() < 10 {
        stats.errors.push(format!("{}: {error}", path.display()));
    }
}

enum SecureOpenError {
    Changed,
    Io(String),
}

fn secure_open_flags() -> OFlag {
    OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW
}

fn open_validated_root(
    root: &Path,
    metadata: &fs::Metadata,
) -> Result<(Dir, nix::sys::stat::FileStat), SecureOpenError> {
    let dir = Dir::open(root, secure_open_flags(), Mode::empty())
        .map_err(|error| SecureOpenError::Io(error.to_string()))?;
    let stat = fstat(dir.as_fd()).map_err(|error| SecureOpenError::Io(error.to_string()))?;
    if stat.st_dev != metadata.dev() as nix::sys::stat::dev_t || stat.st_ino != metadata.ino() {
        return Err(SecureOpenError::Changed);
    }
    Ok((dir, stat))
}

fn remove_cache_contents(root: &Path, metadata: &fs::Metadata, stats: &mut CleanStats) {
    match open_validated_root(root, metadata) {
        Ok((mut dir, root_stat)) => {
            remove_dir_contents_at(&mut dir, root, root_stat.st_dev, stats);
        }
        Err(SecureOpenError::Changed) => {
            record_skip(stats, root, "cache root changed during validation");
        }
        Err(SecureOpenError::Io(error)) => {
            record_error_message(stats, root, error);
        }
    }
}

fn child_display_path(dir: &Path, name: &CString) -> PathBuf {
    dir.join(std::ffi::OsStr::from_bytes(name.to_bytes()))
}

fn collect_dir_entries(
    dir: &mut Dir,
    display_path: &Path,
    stats: &mut CleanStats,
) -> (Vec<CString>, bool) {
    let mut names = Vec::new();
    let mut complete = true;
    for entry in dir.iter() {
        match entry {
            Ok(entry) => {
                let name = entry.file_name();
                if name.to_bytes() == b"." || name.to_bytes() == b".." {
                    continue;
                }
                names.push(name.to_owned());
            }
            Err(error) => {
                record_error_message(stats, display_path, error);
                complete = false;
            }
        }
    }
    (names, complete)
}

fn remove_dir_contents_at(
    dir: &mut Dir,
    display_path: &Path,
    root_dev: nix::sys::stat::dev_t,
    stats: &mut CleanStats,
) -> bool {
    let (names, read_complete) = collect_dir_entries(dir, display_path, stats);
    let mut complete = read_complete;
    for name in names {
        let path = child_display_path(display_path, &name);
        let stat = match fstatat(dir.as_fd(), name.as_c_str(), AtFlags::AT_SYMLINK_NOFOLLOW) {
            Ok(stat) => stat,
            Err(error) => {
                record_error_message(stats, &path, error);
                complete = false;
                continue;
            }
        };
        let file_type = SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT;
        if file_type == SFlag::S_IFLNK {
            record_skip(stats, &path, "symbolic link");
            complete = false;
        } else if file_type == SFlag::S_IFDIR {
            if stat.st_dev != root_dev {
                record_skip(stats, &path, "different filesystem");
                complete = false;
                continue;
            }
            let child = match Dir::openat(
                dir.as_fd(),
                name.as_c_str(),
                secure_open_flags(),
                Mode::empty(),
            ) {
                Ok(child) => child,
                Err(error) => {
                    record_error_message(stats, &path, error);
                    complete = false;
                    continue;
                }
            };
            let child_stat = match fstat(child.as_fd()) {
                Ok(child_stat) => child_stat,
                Err(error) => {
                    record_error_message(stats, &path, error);
                    complete = false;
                    continue;
                }
            };
            if child_stat.st_dev != stat.st_dev || child_stat.st_ino != stat.st_ino {
                record_skip(stats, &path, "directory changed during cleanup");
                complete = false;
                continue;
            }
            let mut child = child;
            let children_removed = remove_dir_contents_at(&mut child, &path, root_dev, stats);
            drop(child);
            if children_removed {
                if let Err(error) = unlinkat(dir.as_fd(), name.as_c_str(), UnlinkatFlags::RemoveDir)
                {
                    record_error_message(stats, &path, error);
                    complete = false;
                }
            } else {
                complete = false;
            }
        } else if file_type == SFlag::S_IFREG {
            if let Err(error) = unlinkat(dir.as_fd(), name.as_c_str(), UnlinkatFlags::NoRemoveDir) {
                record_error_message(stats, &path, error);
                complete = false;
            }
        } else {
            record_skip(stats, &path, "unsupported file type");
            complete = false;
        }
    }
    complete
}

pub fn format_cache_report(entries: &[CacheEntry]) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    writeln!(out, "{}", crate::style::header("Dev Caches")).unwrap();
    writeln!(
        out,
        "{}",
        crate::style::dim("────────────────────────────────")
    )
    .unwrap();
    if entries.is_empty() {
        writeln!(out, "{}", crate::style::dim("No known dev caches found.")).unwrap();
        return out;
    }
    for entry in entries {
        let size = crate::memory::format_bytes(entry.size_bytes);
        let prefix = if entry.approximate { "~" } else { "" };
        writeln!(
            out,
            "{:<20} {}{}   {}",
            entry.name,
            prefix,
            size,
            entry.path.display()
        )
        .unwrap();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn dir_size_counts_nested_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("a.txt"), vec![0u8; 100]).unwrap();
        let sub = root.join("sub");
        fs::create_dir(&sub).unwrap();
        fs::write(sub.join("b.txt"), vec![0u8; 250]).unwrap();
        assert_eq!(dir_size_walk(root), 350);
    }

    #[test]
    fn collect_from_temp_npm_layout() {
        let dir = tempfile::tempdir().unwrap();
        let npm = dir.path().join(".npm");
        fs::create_dir_all(&npm).unwrap();
        let mut file = fs::File::create(npm.join("cache.bin")).unwrap();
        file.write_all(&vec![0u8; 1024]).unwrap();

        let entry = CacheEntry {
            name: "npm".into(),
            path: npm.clone(),
            size_bytes: dir_size_walk(&npm),
            approximate: true,
        };
        assert_eq!(entry.size_bytes, 1024);
        let text = format_cache_report(&[entry]);
        assert!(text.contains("npm"));
        assert!(text.contains("Dev Caches"));
    }

    #[test]
    fn opened_cache_root_must_match_validated_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("cache");
        let moved = dir.path().join("moved");
        fs::create_dir(&root).unwrap();
        let metadata = fs::symlink_metadata(&root).unwrap();
        fs::rename(&root, &moved).unwrap();
        fs::create_dir(&root).unwrap();
        assert!(matches!(
            open_validated_root(&root, &metadata),
            Err(SecureOpenError::Changed)
        ));
    }

    #[test]
    fn scan_result_records_duration() {
        let result = CacheScanResult {
            entries: vec![],
            scan_duration_ms: 42,
        };
        assert_eq!(result.scan_duration_ms, 42);
    }
}
