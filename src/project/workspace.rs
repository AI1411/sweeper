use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

const MAX_WALK: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceInfo {
    pub workspace_root: PathBuf,
    pub package_name: Option<String>,
    pub display_name: String,
    pub package_path: PathBuf,
}

/// Detect monorepo workspace root markers and optional package directory.
pub fn infer_workspace_package(cwd: &str) -> Option<WorkspaceInfo> {
    if cwd.is_empty() {
        return None;
    }
    let start = Path::new(cwd);
    if !start.is_absolute() {
        return None;
    }
    let mut cur = start.to_path_buf();
    for _ in 0..MAX_WALK {
        if is_workspace_root(&cur) {
            let workspace_root = cur.clone();
            let root_name = workspace_display_name(&workspace_root);
            let package_path = start.to_path_buf();
            let rel = package_path
                .strip_prefix(&workspace_root)
                .ok()
                .and_then(|p| p.to_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let display_name = match rel.as_deref() {
                Some(sub) if sub != "." => format!("{root_name}/{sub}"),
                _ => root_name.clone(),
            };
            let package_name = rel.filter(|s| s != "." && !s.is_empty());
            return Some(WorkspaceInfo {
                workspace_root,
                package_name,
                display_name,
                package_path,
            });
        }
        if !cur.pop() {
            break;
        }
    }
    None
}

const MAX_METADATA_BYTES: u64 = 1024 * 1024;

fn read_regular_file_to_string(path: &Path) -> std::io::Result<String> {
    let fd = nix::fcntl::open(
        path,
        nix::fcntl::OFlag::O_RDONLY | nix::fcntl::OFlag::O_CLOEXEC | nix::fcntl::OFlag::O_NONBLOCK,
        nix::sys::stat::Mode::empty(),
    )
    .map_err(|error| std::io::Error::from_raw_os_error(error as i32))?;
    let mut file = fs::File::from(fd);
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    let mut bytes = Vec::new();
    (&mut file)
        .take(MAX_METADATA_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_METADATA_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "workspace metadata is too large",
        ));
    }
    String::from_utf8(bytes)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
}

fn is_workspace_root(path: &Path) -> bool {
    if path.join("pnpm-workspace.yaml").is_file() {
        return true;
    }
    if path.join("turbo.json").is_file() && !is_turbo_package_config(path) {
        return true;
    }
    if path.join("nx.json").is_file() {
        return true;
    }
    if let Ok(text) = read_regular_file_to_string(&path.join("package.json")) {
        if text.contains("\"workspaces\"") {
            return true;
        }
    }
    false
}

fn is_turbo_package_config(path: &Path) -> bool {
    let Ok(text) = read_regular_file_to_string(&path.join("turbo.json")) else {
        return false;
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return false;
    };
    match value.get("extends") {
        Some(serde_json::Value::Array(entries)) => {
            entries.iter().any(|entry| entry.as_str() == Some("//"))
        }
        Some(serde_json::Value::String(entry)) => entry == "//",
        _ => false,
    }
}

fn workspace_display_name(root: &Path) -> String {
    if let Ok(text) = read_regular_file_to_string(&root.join("package.json")) {
        if let Some(name) = parse_json_name_field(&text) {
            return name;
        }
    }
    root.file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("workspace")
        .to_string()
}

fn parse_json_name_field(text: &str) -> Option<String> {
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(text) {
        return value
            .get("name")
            .and_then(|v| v.as_str())
            .map(str::to_string);
    }
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("\"name\"") {
            let rest = rest.trim_start_matches(':').trim();
            if let Some(quoted) = rest.strip_prefix('"').and_then(|s| s.split('"').next()) {
                if !quoted.is_empty() {
                    return Some(quoted.to_string());
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn write(path: &Path, contents: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, contents).unwrap();
    }

    #[test]
    fn detects_pnpm_workspace_package() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        write(&root.join("pnpm-workspace.yaml"), "packages:\n  - apps/*\n");
        write(&root.join("package.json"), r#"{"name":"my-monorepo"}"#);
        let app = root.join("apps/web");
        write(&app.join("package.json"), r#"{"name":"web"}"#);
        let info = infer_workspace_package(app.to_str().unwrap()).unwrap();
        assert_eq!(info.display_name, "my-monorepo/apps/web");
        assert_eq!(
            info.workspace_root
                .canonicalize()
                .unwrap_or_else(|_| root.to_path_buf()),
            root.canonicalize().unwrap_or_else(|_| root.to_path_buf())
        );
        assert_eq!(info.package_name.as_deref(), Some("apps/web"));
    }

    #[test]
    fn detects_npm_workspaces_root() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        write(
            &root.join("package.json"),
            r#"{"name":"repo","workspaces":["packages/*"]}"#,
        );
        let pkg = root.join("packages/api");
        fs::create_dir_all(&pkg).unwrap();
        let info = infer_workspace_package(pkg.to_str().unwrap()).unwrap();
        assert_eq!(info.display_name, "repo/packages/api");
    }

    #[test]
    fn package_turbo_config_does_not_hide_workspace_root() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("my-monorepo");
        let package = root.join("api");
        write(&root.join("turbo.json"), r#"{"tasks":{}}"#);
        write(&root.join("package.json"), r#"{"name":"my-monorepo"}"#);
        write(&package.join("turbo.json"), r#"{"extends":["//"]}"#);
        write(&package.join("package.json"), "{}");
        let info = infer_workspace_package(package.to_str().unwrap()).unwrap();
        assert_eq!(info.workspace_root, root);
        assert_eq!(info.display_name, "my-monorepo/api");
    }

    #[test]
    fn oversized_workspace_metadata_is_not_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("package.json");
        fs::write(&path, "x".repeat(1024 * 1024 + 1)).unwrap();
        assert!(read_regular_file_to_string(&path).is_err());
    }

    #[test]
    fn non_regular_workspace_metadata_is_not_read() {
        let tmp = TempDir::new().unwrap();
        let fifo = tmp.path().join("package.json");
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRUSR).unwrap();
        assert!(read_regular_file_to_string(&fifo).is_err());
    }

    #[test]
    fn non_workspace_returns_none() {
        let tmp = TempDir::new().unwrap();
        let app = tmp.path().join("standalone-app");
        fs::create_dir_all(&app).unwrap();
        assert!(infer_workspace_package(app.to_str().unwrap()).is_none());
    }
}
