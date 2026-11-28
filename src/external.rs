//! Absolute paths for external programs.
//!
//! `sw` starts `lsof`, `ps`, `du`, `docker`, and `orb` by absolute path so an
//! inherited `PATH` cannot select a different binary of the same name.
//!
//! # Fixed paths
//!
//! Where the operating system guarantees a location, that path is used:
//!
//! | Tool | macOS | Linux and other Unix |
//! | --- | --- | --- |
//! | `lsof` | `/usr/sbin/lsof` | `/usr/bin/lsof` |
//! | `ps` | `/bin/ps` | `/bin/ps` |
//! | `du` | `/usr/bin/du` | `/usr/bin/du` |
//!
//! `docker` and `orb` have no platform location. Each name is resolved at most
//! once per process, and `sw doctor` prints that absolute path.
//!
//! # PATH fallback
//!
//! If a fixed path is missing, is not an executable file, or is rejected by the
//! root check below, `sw` searches `PATH`. Only absolute directories are
//! considered (a relative or empty entry is ignored). The first acceptable
//! executable is kept.
//!
//! # Root
//!
//! When the effective UID is 0, a candidate is refused if the binary, a
//! directory on the way to it, or the path after symlinks are resolved is
//! writable by a non-root user. Symlink mode bits are ignored, because they
//! are not a write permission; a symlink owned by a non-root user is refused.
//! A non-root owner can `chmod` a path they own, so any component not owned by
//! root is treated as user-writable. A root-owned path is also refused when
//! other users can write it, or when a group other than gid 0 can write it.
//!
//! Refused candidates are skipped. A later fixed path or `PATH` entry is used
//! when it is safe. When every candidate is refused, the command is not started.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;

use std::os::unix::fs::MetadataExt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tool {
    Lsof,
    Ps,
    Du,
    Docker,
    Orb,
}

impl Tool {
    fn as_str(self) -> &'static str {
        match self {
            Tool::Lsof => "lsof",
            Tool::Ps => "ps",
            Tool::Du => "du",
            Tool::Docker => "docker",
            Tool::Orb => "orb",
        }
    }

    fn fixed_paths(self) -> &'static [&'static str] {
        match self {
            Tool::Lsof => lsof_fixed_paths(),
            Tool::Ps => &["/bin/ps"],
            Tool::Du => &["/usr/bin/du"],
            Tool::Docker | Tool::Orb => &[],
        }
    }
}

#[cfg(target_os = "macos")]
fn lsof_fixed_paths() -> &'static [&'static str] {
    &["/usr/sbin/lsof"]
}

#[cfg(not(target_os = "macos"))]
fn lsof_fixed_paths() -> &'static [&'static str] {
    &["/usr/bin/lsof"]
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolution {
    Found(PathBuf),
    NotFound,
    Refused(PathBuf),
}

/// Resolved location of `tool`, computed at most once per process.
pub fn resolution(tool: Tool) -> &'static Resolution {
    slot(tool).get_or_init(|| {
        let fixed: Vec<&Path> = tool.fixed_paths().iter().copied().map(Path::new).collect();
        resolve_command(
            tool.as_str(),
            &fixed,
            std::env::var_os("PATH").as_deref(),
            current_euid(),
        )
    })
}

/// `Command` whose program is the absolute path from [`resolution`].
pub fn command(tool: Tool) -> io::Result<Command> {
    match resolution(tool) {
        Resolution::Found(path) => Ok(Command::new(path)),
        Resolution::NotFound => Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{} not found", tool.as_str()),
        )),
        Resolution::Refused(path) => Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "refusing to run {} from user-writable path {}",
                tool.as_str(),
                path.display()
            ),
        )),
    }
}

pub fn output(tool: Tool, args: &[&str]) -> io::Result<Output> {
    let mut cmd = command(tool)?;
    cmd.args(args);
    cmd.output()
}

fn slot(tool: Tool) -> &'static OnceLock<Resolution> {
    match tool {
        Tool::Lsof => &LSOF,
        Tool::Ps => &PS,
        Tool::Du => &DU,
        Tool::Docker => &DOCKER,
        Tool::Orb => &ORB,
    }
}

static LSOF: OnceLock<Resolution> = OnceLock::new();
static PS: OnceLock<Resolution> = OnceLock::new();
static DU: OnceLock<Resolution> = OnceLock::new();
static DOCKER: OnceLock<Resolution> = OnceLock::new();
static ORB: OnceLock<Resolution> = OnceLock::new();

fn current_euid() -> u32 {
    nix::unistd::geteuid().as_raw()
}

fn resolve_command(
    name: &str,
    fixed_paths: &[&Path],
    path_env: Option<&OsStr>,
    euid: u32,
) -> Resolution {
    let mut refused = None;
    for fixed in fixed_paths {
        match consider(fixed, euid) {
            Consider::Accept(path) => return Resolution::Found(path),
            Consider::Refuse(path) => {
                if refused.is_none() {
                    refused = Some(path);
                }
            }
            Consider::Skip => {}
        }
    }
    if let Some(path_env) = path_env {
        match search_path(name, path_env, euid) {
            Search::Found(path) => return Resolution::Found(path),
            Search::Refused(path) => {
                if refused.is_none() {
                    refused = Some(path);
                }
            }
            Search::None => {}
        }
    }
    match refused {
        Some(path) => Resolution::Refused(path),
        None => Resolution::NotFound,
    }
}

enum Consider {
    Accept(PathBuf),
    Refuse(PathBuf),
    Skip,
}

enum Search {
    Found(PathBuf),
    Refused(PathBuf),
    None,
}

fn search_path(name: &str, path_env: &OsStr, euid: u32) -> Search {
    let mut refused = None;
    for dir in std::env::split_paths(path_env) {
        if !dir.is_absolute() {
            continue;
        }
        match consider(&dir.join(name), euid) {
            Consider::Accept(path) => return Search::Found(path),
            Consider::Refuse(path) => {
                if refused.is_none() {
                    refused = Some(path);
                }
            }
            Consider::Skip => {}
        }
    }
    match refused {
        Some(path) => Search::Refused(path),
        None => Search::None,
    }
}

fn consider(candidate: &Path, euid: u32) -> Consider {
    if !candidate.is_absolute() {
        return Consider::Skip;
    }
    let meta = match fs::metadata(candidate) {
        Ok(meta) => meta,
        Err(_) => return Consider::Skip,
    };
    if !meta.is_file() || meta.mode() & 0o111 == 0 {
        return Consider::Skip;
    }
    if euid == 0 && !trusted_for_root(candidate) {
        return Consider::Refuse(candidate.to_path_buf());
    }
    Consider::Accept(candidate.to_path_buf())
}

fn trusted_for_root(path: &Path) -> bool {
    if !components_trusted(path) {
        return false;
    }
    match fs::canonicalize(path) {
        Ok(canonical) => components_trusted(&canonical),
        Err(_) => false,
    }
}

fn components_trusted(path: &Path) -> bool {
    if !path.is_absolute() {
        return false;
    }
    let mut current = PathBuf::new();
    for component in path.components() {
        match component {
            Component::RootDir | Component::Normal(_) => current.push(component),
            Component::CurDir | Component::ParentDir | Component::Prefix(_) => return false,
        }
        let meta = match fs::symlink_metadata(&current) {
            Ok(meta) => meta,
            Err(_) => return false,
        };
        if user_controls(&meta) {
            return false;
        }
    }
    true
}

fn user_controls(meta: &fs::Metadata) -> bool {
    user_controls_perms(
        meta.uid(),
        meta.gid(),
        meta.mode(),
        meta.file_type().is_symlink(),
    )
}

fn user_controls_perms(uid: u32, gid: u32, mode: u32, is_symlink: bool) -> bool {
    if is_symlink {
        return uid != 0;
    }
    let other_write = mode & 0o002 != 0;
    let group_write = mode & 0o020 != 0 && gid != 0;
    let owned_by_non_root = uid != 0;
    other_write || group_write || owned_by_non_root
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    fn write_exe(path: &Path) {
        fs::write(path, b"#!/bin/sh\nexit 0\n").unwrap();
        let mut perms = fs::metadata(path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(path, perms).unwrap();
    }

    #[test]
    fn fixed_locations_match_the_platform() {
        if cfg!(target_os = "macos") {
            assert_eq!(Tool::Lsof.fixed_paths(), &["/usr/sbin/lsof"][..]);
        } else {
            assert_eq!(Tool::Lsof.fixed_paths(), &["/usr/bin/lsof"][..]);
        }
        assert_eq!(Tool::Ps.fixed_paths(), &["/bin/ps"][..]);
        assert_eq!(Tool::Du.fixed_paths(), &["/usr/bin/du"][..]);
        assert!(Tool::Docker.fixed_paths().is_empty());
        assert!(Tool::Orb.fixed_paths().is_empty());
    }

    #[test]
    fn fixed_path_beats_an_earlier_path_entry() {
        let fixed_dir = tempfile::tempdir().unwrap();
        let path_dir = tempfile::tempdir().unwrap();
        let fixed = fixed_dir.path().join("lsof");
        write_exe(&fixed);
        write_exe(&path_dir.path().join("lsof"));
        let resolved = resolve_command("lsof", &[&fixed], Some(path_dir.path().as_os_str()), 1000);
        assert_eq!(resolved, Resolution::Found(fixed));
    }

    #[test]
    fn missing_fixed_path_uses_path_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("lsof");
        write_exe(&bin);
        let resolved = resolve_command(
            "lsof",
            &[Path::new("/no/such/lsof")],
            Some(dir.path().as_os_str()),
            1000,
        );
        assert_eq!(resolved, Resolution::Found(bin));
    }

    #[test]
    fn non_executable_file_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("du");
        fs::write(&bin, b"nope").unwrap();
        let mut perms = fs::metadata(&bin).unwrap().permissions();
        perms.set_mode(0o644);
        fs::set_permissions(&bin, perms).unwrap();
        let resolved = resolve_command("du", &[&bin], None, 1000);
        assert_eq!(resolved, Resolution::NotFound);
    }

    #[test]
    fn empty_and_relative_path_entries_are_ignored() {
        let resolved = resolve_command(
            "sw-empty-path-component-test",
            &[],
            Some(OsStr::new(":relative-bin:./bin")),
            1000,
        );
        assert_eq!(resolved, Resolution::NotFound);
    }

    #[test]
    fn non_root_accepts_a_user_owned_path_binary() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("docker");
        write_exe(&bin);
        let resolved = resolve_command("docker", &[], Some(dir.path().as_os_str()), 1000);
        assert_eq!(resolved, Resolution::Found(bin));
    }

    #[test]
    fn root_refuses_a_user_owned_directory() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("docker");
        write_exe(&bin);
        let resolved = resolve_command("docker", &[&bin], None, 0);
        assert_eq!(resolved, Resolution::Refused(bin));
    }

    #[test]
    fn root_refuses_when_every_path_candidate_is_user_writable() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("orb");
        write_exe(&bin);
        let mut perms = fs::metadata(dir.path()).unwrap().permissions();
        perms.set_mode(0o777);
        fs::set_permissions(dir.path(), perms).unwrap();
        let resolved = resolve_command("orb", &[], Some(dir.path().as_os_str()), 0);
        assert_eq!(resolved, Resolution::Refused(bin));
    }

    #[test]
    fn root_skips_a_user_writable_entry_and_uses_a_later_safe_one() {
        let dir = tempfile::tempdir().unwrap();
        write_exe(&dir.path().join("du"));
        let mut path_env = OsString::from(dir.path());
        path_env.push(":/usr/bin");
        let resolved = resolve_command("du", &[], Some(&path_env), 0);
        assert_eq!(resolved, Resolution::Found(PathBuf::from("/usr/bin/du")));
    }

    #[test]
    fn root_falls_back_when_the_fixed_path_is_user_writable() {
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("du");
        write_exe(&fake);
        let resolved = resolve_command("du", &[&fake], Some(OsStr::new("/usr/bin")), 0);
        assert_eq!(resolved, Resolution::Found(PathBuf::from("/usr/bin/du")));
    }

    #[test]
    fn root_accepts_platform_ps_and_du() {
        assert_eq!(
            resolve_command("ps", &[Path::new("/bin/ps")], None, 0),
            Resolution::Found(PathBuf::from("/bin/ps"))
        );
        assert_eq!(
            resolve_command("du", &[Path::new("/usr/bin/du")], None, 0),
            Resolution::Found(PathBuf::from("/usr/bin/du"))
        );
    }

    #[test]
    fn user_controlled_permission_rules() {
        assert!(user_controls_perms(1000, 1000, 0o755, false));
        assert!(user_controls_perms(0, 0, 0o777, false));
        assert!(user_controls_perms(0, 0, 0o1777, false));
        assert!(user_controls_perms(0, 1000, 0o775, false));
        assert!(!user_controls_perms(0, 0, 0o755, false));
        assert!(!user_controls_perms(0, 0, 0o775, false));
        assert!(!user_controls_perms(0, 0, 0o777, true));
        assert!(user_controls_perms(1000, 0, 0o777, true));
    }

    #[test]
    fn resolution_is_cached_for_the_process() {
        let slot = OnceLock::new();
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("docker");
        write_exe(&bin);
        let first =
            slot.get_or_init(|| resolve_command("docker", &[], Some(dir.path().as_os_str()), 1000));
        assert_eq!(first, &Resolution::Found(bin.clone()));
        let second = slot
            .get_or_init(|| resolve_command("docker", &[], Some(OsStr::new("/nonexistent")), 1000));
        assert!(std::ptr::eq(first, second));
        assert_eq!(second, &Resolution::Found(bin));

        assert!(std::ptr::eq(
            resolution(Tool::Docker),
            resolution(Tool::Docker)
        ));
        assert!(std::ptr::eq(resolution(Tool::Orb), resolution(Tool::Orb)));
    }

    #[test]
    fn ps_and_du_commands_use_fixed_paths() {
        assert_eq!(
            resolution(Tool::Ps),
            &Resolution::Found(PathBuf::from("/bin/ps"))
        );
        assert_eq!(
            resolution(Tool::Du),
            &Resolution::Found(PathBuf::from("/usr/bin/du"))
        );
        let ps = command(Tool::Ps).unwrap();
        assert_eq!(ps.get_program(), Path::new("/bin/ps"));
        let du = command(Tool::Du).unwrap();
        assert_eq!(du.get_program(), Path::new("/usr/bin/du"));
    }

    #[test]
    fn lsof_uses_the_platform_fixed_path_when_installed() {
        let fixed = Tool::Lsof.fixed_paths()[0];
        if !Path::new(fixed).is_file() {
            return;
        }
        assert_eq!(
            resolution(Tool::Lsof),
            &Resolution::Found(PathBuf::from(fixed))
        );
        let cmd = command(Tool::Lsof).unwrap();
        assert_eq!(cmd.get_program(), Path::new(fixed));
    }

    #[test]
    fn command_reports_missing_and_refused_tools() {
        for tool in [Tool::Lsof, Tool::Ps, Tool::Du, Tool::Docker, Tool::Orb] {
            match resolution(tool) {
                Resolution::Found(path) => {
                    assert!(path.is_absolute(), "{tool:?} -> {}", path.display());
                    let cmd = command(tool).unwrap();
                    assert_eq!(cmd.get_program(), path.as_os_str());
                }
                Resolution::NotFound => {
                    let err = command(tool).unwrap_err();
                    assert_eq!(err.kind(), io::ErrorKind::NotFound);
                }
                Resolution::Refused(_) => {
                    let err = command(tool).unwrap_err();
                    assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
                }
            }
        }
    }
}
