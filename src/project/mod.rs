use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::process::ProcessInfo;

pub mod metadata;
pub mod session;
pub mod workspace;

use metadata::{enrich_project_path, infer_dev_script};
use session::infer_session_label;
use workspace::infer_workspace_package;

#[derive(Debug, Clone, PartialEq)]
pub struct ProjectGroup {
    pub name: String,
    pub path: String,
    pub processes: Vec<ProcessInfo>,
    pub session_label: Option<String>,
    pub workspace_root: Option<String>,
    pub package_name: Option<String>,
    pub git_branch: Option<String>,
    pub compose_project: Option<String>,
    pub dev_script: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectSummary {
    pub process_count: usize,
    pub memory_bytes: u64,
    pub ports: Vec<u16>,
}

pub fn summarize_group(group: &ProjectGroup) -> ProjectSummary {
    let mut ports: Vec<u16> = group
        .processes
        .iter()
        .flat_map(|p| p.ports.iter().copied())
        .collect();
    ports.sort_unstable();
    ports.dedup();
    ProjectSummary {
        process_count: group.processes.len(),
        memory_bytes: group.processes.iter().map(|p| p.memory_bytes).sum(),
        ports,
    }
}

/// Infer (project_name, project_path) from cwd or argv.
pub fn infer_project(proc: &ProcessInfo) -> Option<(String, String)> {
    infer_project_with_home(proc, home_dir().as_deref())
}

fn home_dir() -> Option<std::path::PathBuf> {
    std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
}

fn infer_project_with_home(proc: &ProcessInfo, home: Option<&Path>) -> Option<(String, String)> {
    if let Some(cwd) = proc.cwd.as_deref() {
        if let Some(pair) = infer_from_cwd(cwd, home) {
            return Some(pair);
        }
    }
    infer_from_argv(&proc.argv, proc.cwd.as_deref(), home)
}

pub fn infer_project_metadata(proc: &ProcessInfo) -> ProjectMetadata {
    let mut meta = ProjectMetadata::default();
    let home = home_dir();
    if let Some(cwd) = proc.cwd.as_deref() {
        let path = Path::new(cwd);
        if cwd_tree_blocked(path, home.as_deref()) || is_inside_app_bundle(path) {
            return meta;
        }
        if let Some(ws) = infer_workspace_package(cwd) {
            meta.workspace_root = Some(ws.workspace_root.to_string_lossy().into_owned());
            meta.package_name = ws.package_name;
        }
    }
    meta
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectMetadata {
    pub workspace_root: Option<String>,
    pub package_name: Option<String>,
    pub session_label: Option<String>,
}

pub(crate) const PROJECT_MARKERS: &[&str] = &[
    ".git",
    "package.json",
    "Cargo.toml",
    "pyproject.toml",
    "go.mod",
];

const SKIP_DIR_NAMES: &[&str] = &[
    "tmp",
    "temp",
    "home",
    "Users",
    "var",
    "private",
    "proc",
    "bin",
    "sbin",
    "lib",
    "lib64",
    "libexec",
    "etc",
    "opt",
    "run",
    "dev",
    "node_modules",
    "target",
];

fn infer_from_cwd(cwd: &str, home: Option<&Path>) -> Option<(String, String)> {
    if cwd.is_empty() {
        return None;
    }
    let path = Path::new(cwd);
    if cwd_tree_blocked(path, home) {
        return None;
    }
    if !is_inside_app_bundle(path) {
        if let Some(ws) = infer_workspace_package(cwd) {
            if !cwd_tree_blocked(&ws.package_path, home) && !is_inside_app_bundle(&ws.package_path)
            {
                return Some((
                    ws.display_name,
                    ws.package_path.to_string_lossy().into_owned(),
                ));
            }
        }
    }
    project_from_path(path, home)
}

fn infer_from_argv(
    argv: &[String],
    cwd: Option<&str>,
    home: Option<&Path>,
) -> Option<(String, String)> {
    let cwd_path = cwd.map(Path::new);
    for arg in argv {
        let Some(path) = argv_path(arg, cwd_path) else {
            continue;
        };
        if cwd_tree_blocked(&path, home) {
            continue;
        }
        if let Some(pair) = project_from_path(&path, home) {
            return Some(pair);
        }
    }
    None
}

fn argv_path(arg: &str, cwd: Option<&Path>) -> Option<PathBuf> {
    if !looks_like_path(arg) {
        return None;
    }
    let path = Path::new(arg);
    if path.is_absolute() {
        Some(path.to_path_buf())
    } else {
        cwd.map(|dir| dir.join(path))
    }
}

fn looks_like_path(arg: &str) -> bool {
    arg.starts_with('/') || arg.starts_with('.') || arg.contains('/')
}

/// A directory is a project when it, or an ancestor strictly below `home`,
/// contains a project marker. `~/Library`, `/Applications`, and `.app` bundles
/// are never project roots.
fn project_from_path(start: &Path, home: Option<&Path>) -> Option<(String, String)> {
    if path_text(start).is_some_and(|text| is_systemish_path(text, home)) {
        return None;
    }
    let mut cur = start.to_path_buf();
    if cur.is_file() && !cur.pop() {
        return None;
    }
    loop {
        if is_home_dir(&cur, home) || is_fs_root(&cur) {
            return None;
        }
        if acceptable_project_root(&cur, home) && has_project_marker(&cur) {
            let name = cur.file_name()?.to_string_lossy().into_owned();
            if !name.is_empty() && !is_skip_name(&name) {
                return Some((name, path_text(&cur)?.to_string()));
            }
        }
        let child = cur.clone();
        if !cur.pop() || !ancestor_allowed(&cur, &child, home) {
            return None;
        }
    }
}

fn acceptable_project_root(path: &Path, home: Option<&Path>) -> bool {
    !cwd_tree_blocked(path, home) && !is_inside_app_bundle(path)
}

fn ancestor_allowed(parent: &Path, child: &Path, home: Option<&Path>) -> bool {
    if is_fs_root(parent) || parent.as_os_str().is_empty() {
        return false;
    }
    if path_text(parent).is_some_and(|text| is_systemish_path(text, home)) {
        return false;
    }
    if let Some(home) = home {
        if parent == home || (child.starts_with(home) && !parent.starts_with(home)) {
            return false;
        }
    }
    true
}

fn cwd_tree_blocked(path: &Path, home: Option<&Path>) -> bool {
    path_text(path).is_some_and(|text| is_systemish_path(text, home))
        || is_under_applications(path)
        || is_under_user_library(path, home)
}

fn is_home_dir(path: &Path, home: Option<&Path>) -> bool {
    home.is_some_and(|home| path == home)
}

fn is_fs_root(path: &Path) -> bool {
    path == Path::new("/") || path.as_os_str().is_empty()
}

fn has_project_marker(dir: &Path) -> bool {
    PROJECT_MARKERS.iter().any(|name| {
        let marker = dir.join(name);
        if *name == ".git" {
            marker.exists()
        } else {
            marker.is_file()
        }
    })
}

fn is_skip_name(name: &str) -> bool {
    SKIP_DIR_NAMES
        .iter()
        .any(|skip| name.eq_ignore_ascii_case(skip))
}

fn is_under_applications(path: &Path) -> bool {
    match path_text(path) {
        Some(path) => path == "/Applications" || path.starts_with("/Applications/"),
        None => false,
    }
}

fn is_under_user_library(path: &Path, home: Option<&Path>) -> bool {
    let Some(home) = home else {
        return false;
    };
    let library = home.join("Library");
    path == library || path.starts_with(&library)
}

fn is_inside_app_bundle(path: &Path) -> bool {
    path.components().any(|component| {
        let name = component.as_os_str().to_string_lossy();
        let lower = name.to_ascii_lowercase();
        lower.ends_with(".app") && lower.len() > ".app".len()
    })
}

fn path_text(path: &Path) -> Option<&str> {
    path.to_str()
}

fn is_systemish_path(path: &str, home: Option<&Path>) -> bool {
    // A tool directory under home stays excluded even when that home is a
    // macOS temp dir (`/var/folders/...`), which the next check treats as user space.
    if is_under_hidden_home_dir(path, home) {
        return true;
    }
    // macOS per-user temp lives under /var/folders; TempDir and tools use it.
    // Treat it as user space so a temp directory with a project marker still infers.
    if path.starts_with("/var/folders/") {
        return false;
    }
    // `/opt` is vendor software (the same class as `/usr` and `/snap`), which
    // covers installs such as `/opt/cursor` without naming one environment.
    let prefixes = [
        "/bin", "/sbin", "/usr", "/lib", "/lib64", "/System", "/proc", "/run", "/var", "/dev",
        "/etc", "/snap", "/boot", "/sys", "/srv", "/mnt", "/media", "/root", "/opt",
    ];
    prefixes.iter().any(|prefix| has_path_prefix(path, prefix))
}

/// A hidden directory directly under the home directory is a tool or config
/// tree (`~/.cursor`, `~/.cursor-server`, `~/.vscode-server`), not a project.
fn is_under_hidden_home_dir(path: &str, home: Option<&Path>) -> bool {
    let Some(home) = home.and_then(Path::to_str) else {
        return false;
    };
    let home = home.trim_end_matches('/');
    if home.is_empty() {
        return false;
    }
    let Some(rest) = strip_path_prefix(path, home).filter(|rest| !rest.is_empty()) else {
        return false;
    };
    rest.split('/').next().is_some_and(is_hidden_dir_name)
}

fn is_hidden_dir_name(name: &str) -> bool {
    name.len() > 1 && name.starts_with('.') && name != ".."
}

fn has_path_prefix(path: &str, prefix: &str) -> bool {
    strip_path_prefix(path, prefix).is_some()
}

fn strip_path_prefix<'a>(path: &'a str, prefix: &str) -> Option<&'a str> {
    let rest = path.strip_prefix(prefix)?;
    if rest.is_empty() {
        Some("")
    } else {
        rest.strip_prefix('/')
    }
}

pub fn group_projects(procs: &[ProcessInfo]) -> Vec<ProjectGroup> {
    group_projects_with_home(procs, home_dir().as_deref())
}

fn group_projects_with_home(procs: &[ProcessInfo], home: Option<&Path>) -> Vec<ProjectGroup> {
    let by_pid: std::collections::HashMap<u32, &ProcessInfo> =
        procs.iter().map(|p| (p.pid, p)).collect();
    let mut map: BTreeMap<String, ProjectGroup> = BTreeMap::new();
    for p in procs {
        let Some((name, path)) = infer_project_with_home(p, home) else {
            continue;
        };
        let meta = infer_project_metadata(p);
        let session = infer_session_label(p, &by_pid);
        let entry = map.entry(path.clone()).or_insert_with(|| {
            let (git_branch, compose_project) = enrich_project_path(&path);
            ProjectGroup {
                name: name.clone(),
                path: path.clone(),
                processes: Vec::new(),
                session_label: session.clone(),
                workspace_root: meta.workspace_root.clone(),
                package_name: meta.package_name.clone(),
                git_branch,
                compose_project,
                dev_script: None,
            }
        });
        if entry.session_label.is_none() {
            entry.session_label = session;
        }
        if entry.workspace_root.is_none() {
            entry.workspace_root = meta.workspace_root;
        }
        if entry.package_name.is_none() {
            entry.package_name = meta.package_name;
        }
        entry.merge_dev_script(p.command.as_deref());
        entry.processes.push(p.clone());
    }
    let mut groups: Vec<_> = map.into_values().collect();
    groups.sort_by_key(|a| a.name.to_lowercase());
    groups
}

impl ProjectGroup {
    fn merge_dev_script(&mut self, command: Option<&str>) {
        if self.dev_script.is_none() {
            self.dev_script = infer_dev_script(command);
        }
    }
}

pub fn find_projects_by_name<'a>(groups: &'a [ProjectGroup], query: &str) -> Vec<&'a ProjectGroup> {
    let q = query.to_lowercase();
    groups
        .iter()
        .filter(|g| g.name.to_lowercase().contains(&q) || g.path.to_lowercase().contains(&q))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proc(pid: u32, name: &str, cwd: Option<&str>, command: Option<&str>) -> ProcessInfo {
        ProcessInfo {
            uid: None,
            pid,
            ppid: 1,
            name: name.into(),
            cpu: 0.0,
            memory_bytes: 10 * 1024 * 1024,
            ports: vec![],
            command: command.map(str::to_string),
            argv: Vec::new(),
            cwd: cwd.map(str::to_string),
            run_time_secs: 0,
            start_time: 0,
            is_zombie: false,
        }
    }

    fn marked_dir(parent: &Path, name: &str) -> std::path::PathBuf {
        let dir = parent.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("package.json"), "{}\n").unwrap();
        dir
    }

    #[test]
    fn infers_from_cwd() {
        let tmp = tempfile::tempdir().unwrap();
        let app = marked_dir(tmp.path(), "my-app");
        let p = proc(1, "node", Some(app.to_str().unwrap()), None);
        let (name, path) = infer_project(&p).unwrap();
        assert_eq!(name, "my-app");
        assert_eq!(path, app.to_string_lossy());
    }

    #[test]
    fn infers_from_node_modules_argv() {
        let tmp = tempfile::tempdir().unwrap();
        let web = marked_dir(tmp.path(), "web");
        let bin = web.join("node_modules/.bin/vite");
        let p = proc_argv(2, None, &[bin.to_str().unwrap()]);
        let (name, path) = infer_project(&p).unwrap();
        assert_eq!(name, "web");
        assert_eq!(path, web.to_string_lossy());
    }

    #[test]
    fn groups_by_path() {
        let tmp = tempfile::tempdir().unwrap();
        let a_dir = marked_dir(tmp.path(), "proj-a");
        let b_dir = marked_dir(tmp.path(), "proj-b");
        let procs = vec![
            proc(1, "node", Some(a_dir.to_str().unwrap()), None),
            proc(2, "vite", Some(a_dir.to_str().unwrap()), None),
            proc(3, "node", Some(b_dir.to_str().unwrap()), None),
        ];
        let groups = group_projects(&procs);
        assert_eq!(groups.len(), 2);
        let a = groups.iter().find(|g| g.name == "proj-a").unwrap();
        assert_eq!(a.processes.len(), 2);
    }

    #[test]
    fn skips_system_paths() {
        let p = proc(1, "bash", Some("/usr/bin"), None);
        assert!(infer_project(&p).is_none());
        let p = proc(3, "snap", Some("/snap/firefox/current"), None);
        assert!(infer_project(&p).is_none());
        let p = proc(4, "node", Some("/var/log/my-app"), None);
        assert!(infer_project(&p).is_none());
        assert!(is_systemish_path("/opt", None));
        assert!(is_systemish_path("/opt/cursor/resources/app", None));
        assert!(is_systemish_path("/opt/homebrew/bin", None));
        assert!(!is_systemish_path("/optional/cursor", None));
        let other_home = Path::new("/home/someone");
        assert!(!is_systemish_path(
            "/home/ubuntu/.cursor-server/bin",
            Some(other_home)
        ));
        assert!(!is_systemish_path("/home/ubuntu/.cursor", Some(other_home)));
        assert!(is_systemish_path(
            "/home/someone/.cursor-server/bin",
            Some(other_home)
        ));
        assert!(!is_systemish_path(
            "/home/someone/dev/my-app",
            Some(other_home)
        ));
        let temp_home = Path::new("/var/folders/xx/yyyy/T/home/me");
        assert!(is_systemish_path(
            "/var/folders/xx/yyyy/T/home/me/.cursor-server/bin",
            Some(temp_home)
        ));
        assert!(!is_systemish_path(
            "/var/folders/xx/yyyy/T/home/me/dev/my-app",
            Some(temp_home)
        ));
    }

    #[test]
    fn hidden_tool_dir_under_home_is_not_a_project() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home").join("me");
        let server = home.join(".cursor-server");
        let server_bin = server.join("bin");
        std::fs::create_dir_all(&server_bin).unwrap();
        std::fs::write(server.join("package.json"), "{}\n").unwrap();
        let cursor = home.join(".cursor");
        std::fs::create_dir_all(cursor.join("plugins")).unwrap();
        std::fs::write(cursor.join("plugins").join("package.json"), "{}\n").unwrap();

        let server_proc = proc(2, "node", Some(server_bin.to_str().unwrap()), None);
        assert!(infer_project_with_home(&server_proc, Some(home.as_path())).is_none());
        let cursor_proc = proc(3, "node", Some(cursor.to_str().unwrap()), None);
        assert!(infer_project_with_home(&cursor_proc, Some(home.as_path())).is_none());

        let project = marked_dir(&home.join("dev"), "my-app");
        let shown = proc(4, "node", Some(project.to_str().unwrap()), None);
        let (name, path) = infer_project_with_home(&shown, Some(home.as_path())).unwrap();
        assert_eq!(name, "my-app");
        assert_eq!(path, project.to_string_lossy());

        let nested_hidden = marked_dir(&home.join("dev"), ".hidden-app");
        let hidden = proc(5, "node", Some(nested_hidden.to_str().unwrap()), None);
        let (name, _) = infer_project_with_home(&hidden, Some(home.as_path())).unwrap();
        assert_eq!(name, ".hidden-app");
    }

    #[test]
    fn allows_macos_var_folders_temp_cwd_with_marker() {
        assert!(!is_systemish_path(
            "/var/folders/xx/yyyy/T/sweeper-proj-abc/my-app",
            None,
        ));
        let bare = proc(
            1,
            "node",
            Some("/var/folders/xx/yyyy/T/sweeper-proj-abc/my-app"),
            None,
        );
        assert!(infer_project(&bare).is_none());

        let tmp = tempfile::tempdir().unwrap();
        let app = marked_dir(tmp.path(), "my-app");
        let p = proc(2, "node", Some(app.to_str().unwrap()), None);
        let (name, path) = infer_project(&p).unwrap();
        assert_eq!(name, "my-app");
        assert_eq!(path, app.to_string_lossy());
    }

    #[test]
    fn find_by_name_substring() {
        let tmp = tempfile::tempdir().unwrap();
        let mine = marked_dir(tmp.path(), "my-app");
        let other = marked_dir(tmp.path(), "other");
        let procs = vec![
            proc(1, "node", Some(mine.to_str().unwrap()), None),
            proc(2, "node", Some(other.to_str().unwrap()), None),
        ];
        let groups = group_projects(&procs);
        let hits = find_projects_by_name(&groups, "my-app");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].name, "my-app");
    }

    #[test]
    fn summarize_group_totals() {
        let mut p1 = proc(1, "node", Some("/Users/me/app"), None);
        p1.memory_bytes = 100;
        p1.ports = vec![3000];
        let mut p2 = proc(2, "vite", Some("/Users/me/app"), None);
        p2.memory_bytes = 200;
        let group = ProjectGroup {
            name: "app".into(),
            path: "/Users/me/app".into(),
            processes: vec![p1, p2],
            session_label: None,
            workspace_root: None,
            package_name: None,
            git_branch: None,
            compose_project: None,
            dev_script: None,
        };
        let s = summarize_group(&group);
        assert_eq!(s.process_count, 2);
        assert_eq!(s.memory_bytes, 300);
        assert_eq!(s.ports, vec![3000]);
    }

    fn proc_argv(pid: u32, cwd: Option<&str>, argv: &[&str]) -> ProcessInfo {
        let argv: Vec<String> = argv.iter().map(|s| (*s).to_string()).collect();
        let command = if argv.is_empty() {
            None
        } else {
            Some(argv.join(" "))
        };
        ProcessInfo {
            uid: None,
            pid,
            ppid: 1,
            name: "node".into(),
            cpu: 0.0,
            memory_bytes: 10 * 1024 * 1024,
            ports: vec![],
            command,
            argv,
            cwd: cwd.map(str::to_string),
            run_time_secs: 0,
            start_time: 0,
            is_zombie: false,
        }
    }

    /// Paths with spaces stay one argv element, and a container `Data` directory
    /// is not a project even when a marker file was dropped inside it.
    #[test]
    fn fixture_spaced_argv_is_project_and_container_data_is_not() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("Users").join("me");
        let project = home.join("dev").join("Some App");
        std::fs::create_dir_all(project.join("node_modules/.bin")).unwrap();
        std::fs::write(project.join("package.json"), "{}\n").unwrap();
        let bin = project.join("node_modules/.bin/vite");
        let spaced = proc_argv(1, None, &[bin.to_str().unwrap()]);

        let data = home.join("Library/Containers/com.example.mail/Data");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("package.json"), "{}\n").unwrap();
        let junk = proc_argv(2, data.to_str(), &[]);

        let apps = proc_argv(
            3,
            None,
            &["/Applications/Some App.app/Contents/MacOS/Some App"],
        );
        let frameworks = proc_argv(
            4,
            Some("/Applications/Some App.app/Contents/Frameworks"),
            &[],
        );

        let home_ref = home.as_path();
        let (name, path) = infer_project_with_home(&spaced, Some(home_ref)).unwrap();
        assert_eq!(name, "Some App");
        assert_eq!(path, project.to_string_lossy());
        assert!(infer_project_with_home(&junk, Some(home_ref)).is_none());
        assert!(infer_project_with_home(&apps, Some(home_ref)).is_none());
        assert!(infer_project_with_home(&frameworks, Some(home_ref)).is_none());

        let groups = group_projects_with_home(&[spaced, junk, apps, frameworks], Some(home_ref));
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].name, "Some App");
        assert_eq!(groups[0].path, project.to_string_lossy());
    }

    #[test]
    fn project_requires_marker_in_dir_or_ancestor_below_home() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("Users").join("me");
        let project = home.join("dev").join("my-app");
        let nested = project.join("src");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(project.join("Cargo.toml"), "[package]\nname = \"my-app\"\n").unwrap();
        std::fs::write(home.join("package.json"), "{}\n").unwrap();
        std::fs::write(home.parent().unwrap().join("go.mod"), "module above\n").unwrap();

        let nested_proc = proc_argv(1, nested.to_str(), &[]);
        let (name, path) = infer_project_with_home(&nested_proc, Some(home.as_path())).unwrap();
        assert_eq!(name, "my-app");
        assert_eq!(path, project.to_string_lossy());

        let loose = home.join("scratch");
        std::fs::create_dir_all(&loose).unwrap();
        let loose_proc = proc_argv(2, loose.to_str(), &[]);
        assert!(infer_project_with_home(&loose_proc, Some(home.as_path())).is_none());

        let home_proc = proc_argv(3, home.to_str(), &[]);
        assert!(infer_project_with_home(&home_proc, Some(home.as_path())).is_none());
    }

    #[test]
    fn each_project_marker_defines_a_project() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let markers = [
            (".git", "git-app"),
            ("package.json", "node-app"),
            ("Cargo.toml", "rust-app"),
            ("pyproject.toml", "py-app"),
            ("go.mod", "go-app"),
        ];
        for (marker, name) in markers {
            let dir = home.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            let marker_path = dir.join(marker);
            if marker == ".git" {
                std::fs::create_dir(&marker_path).unwrap();
            } else {
                std::fs::write(&marker_path, "{}\n").unwrap();
            }
            let proc = proc_argv(1, dir.to_str(), &[]);
            let (got_name, got_path) =
                infer_project_with_home(&proc, Some(home.as_path())).unwrap();
            assert_eq!(got_name, name);
            assert_eq!(got_path, dir.to_string_lossy());
        }
    }

    #[test]
    fn app_bundle_with_marker_is_not_a_project() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("Users").join("me");
        let macos = home.join("dev/Some App.app/Contents/MacOS");
        std::fs::create_dir_all(&macos).unwrap();
        std::fs::write(macos.join("package.json"), "{}\n").unwrap();
        let proc = proc_argv(1, macos.to_str(), &[]);
        assert!(infer_project_with_home(&proc, Some(home.as_path())).is_none());
    }
}
