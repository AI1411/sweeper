use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::clean::StalePolicy;
use crate::process::ProcessInfo;
use crate::project::{infer_project, workspace::infer_workspace_package, PROJECT_MARKERS};

use super::{validate_config, CleanConfig, SweeperConfig};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanRuleDecision {
    pub pid: u32,
    pub process_name: String,
    pub project: Option<String>,
    pub action: String,
    pub detail: String,
    pub source: String,
}

impl CleanRuleDecision {
    pub fn explanation(&self) -> String {
        format!("{} {} from {}", self.action, self.detail, self.source)
    }
}

#[derive(Debug, Clone, Default)]
pub struct CompiledCleanRules {
    pub stale_policies: HashMap<u32, StalePolicy>,
    pub exclusions: HashMap<u32, CleanRuleDecision>,
    pub scalar_decisions: HashMap<u32, Vec<CleanRuleDecision>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectRuleContext {
    pub name: String,
    pub path: PathBuf,
    pub additional_names: Vec<String>,
    pub additional_paths: Vec<PathBuf>,
    pub workspace_root: Option<PathBuf>,
    pub workspace_name: Option<String>,
    pub package_relative_path: Option<String>,
}

pub fn compile_clean_rules(
    procs: &[ProcessInfo],
    allow_other_users: bool,
) -> Result<CompiledCleanRules, String> {
    let user = crate::config::load_config();
    if let Some(error) = &user.parse_error {
        return Err(format!(
            "invalid user config {}: {error}",
            user.path.display()
        ));
    }
    validate_config(&user.config)
        .map_err(|error| format!("invalid user config {}: {error}", user.path.display()))?;
    let scope = if allow_other_users || procs.is_empty() {
        None
    } else {
        // Owner uids are captured by the initial process scan, so the rule
        // scope is derived from `procs` directly instead of re-enumerating
        // every process. A missing uid cannot match the current euid, which
        // keeps unknown-owner processes out of project rules.
        let owners = procs
            .iter()
            .filter_map(|proc| proc.uid.map(|uid| (proc.pid, uid)))
            .collect();
        Some(CleanRuleScope {
            owners,
            current_uid: nix::unistd::geteuid().as_raw(),
        })
    };
    compile_clean_rules_with_user_scope(
        procs,
        &user.config,
        &user.path.display().to_string(),
        scope.as_ref(),
    )
}

struct CleanRuleScope {
    owners: HashMap<u32, u32>,
    current_uid: u32,
}

impl CleanRuleScope {
    fn allows_project_rules(&self, proc: &ProcessInfo) -> bool {
        self.owners
            .get(&proc.pid)
            .is_some_and(|owner| *owner == self.current_uid)
    }
}

pub fn compile_clean_rules_with_user(
    procs: &[ProcessInfo],
    user_config: &SweeperConfig,
    user_source: &str,
) -> Result<CompiledCleanRules, String> {
    compile_clean_rules_with_user_scope(procs, user_config, user_source, None)
}

fn compile_clean_rules_with_user_scope(
    procs: &[ProcessInfo],
    user_config: &SweeperConfig,
    user_source: &str,
    scope: Option<&CleanRuleScope>,
) -> Result<CompiledCleanRules, String> {
    let mut compiled = CompiledCleanRules::default();
    let mut config_cache = HashMap::new();
    let mut workspace_cache = HashMap::new();
    for proc in procs {
        let read_project_config = scope.is_none_or(|scope| scope.allows_project_rules(proc));
        let context = infer_project_rule_context_memo(proc, &mut workspace_cache);
        let mut values = LayeredRuleValues::default();
        apply_clean_layer(
            &mut values,
            &user_config.clean,
            context.as_ref(),
            user_source,
            true,
        );

        if read_project_config {
            if let Some(context) = &context {
                let mut local_paths = Vec::new();
                if let Some(workspace_root) = &context.workspace_root {
                    if workspace_root != &context.path {
                        local_paths.push(workspace_root.clone());
                    }
                }
                local_paths.push(context.path.clone());
                for root in local_paths {
                    let config_path = root.join(".sweeper.toml");
                    let Some(config) = load_project_config(&config_path, &mut config_cache)? else {
                        continue;
                    };
                    apply_clean_layer(
                        &mut values,
                        &config.clean,
                        Some(context),
                        &config_path.display().to_string(),
                        true,
                    );
                }
            }
        }

        if let Some((pattern, source, action)) = values.first_exclusion_for(proc) {
            compiled.exclusions.insert(
                proc.pid,
                decision(
                    proc,
                    context.as_ref(),
                    action,
                    format!("'{pattern}'"),
                    source,
                ),
            );
        }

        let mut scalar_decisions = Vec::new();
        if let Some((minutes, source)) = values.stale_after_minutes.as_ref() {
            scalar_decisions.push(decision(
                proc,
                context.as_ref(),
                "stale_after_minutes".into(),
                format!("{minutes}"),
                source.clone(),
            ));
        }
        if let Some((never_stale, source)) = values.never_stale.as_ref() {
            if *never_stale || values.never_stale_overrode_true {
                scalar_decisions.push(decision(
                    proc,
                    context.as_ref(),
                    "never_stale".into(),
                    format!("{never_stale}"),
                    source.clone(),
                ));
            }
        }
        if !scalar_decisions.is_empty() {
            compiled.scalar_decisions.insert(proc.pid, scalar_decisions);
        }

        let never_stale = values
            .never_stale
            .as_ref()
            .map(|(value, _)| *value)
            .unwrap_or(false);
        let stale_after_secs = values
            .stale_after_minutes
            .as_ref()
            .map(|(minutes, _)| minutes.saturating_mul(60));
        if values.never_stale.is_some() || stale_after_secs.is_some() {
            compiled.stale_policies.insert(
                proc.pid,
                StalePolicy {
                    never_stale,
                    stale_after_secs,
                },
            );
        }
    }
    Ok(compiled)
}

#[derive(Default)]
struct LayeredRuleValues {
    process_exclusions: Vec<(String, String)>,
    command_exclusions: Vec<(String, String)>,
    broad_exclusions: Vec<(String, String)>,
    never_stale: Option<(bool, String)>,
    never_stale_overrode_true: bool,
    stale_after_minutes: Option<(u64, String)>,
}

impl LayeredRuleValues {
    fn first_exclusion_for(&self, proc: &ProcessInfo) -> Option<(String, String, String)> {
        let name = proc.name.to_lowercase();
        if let Some((pattern, source)) = self
            .process_exclusions
            .iter()
            .find(|(pattern, _)| name.contains(&pattern.to_lowercase()))
        {
            return Some((pattern.clone(), source.clone(), "excluded_process".into()));
        }
        let command = proc.command.as_deref().unwrap_or("").to_lowercase();
        if let Some((pattern, source)) = self
            .command_exclusions
            .iter()
            .find(|(pattern, _)| command.contains(&pattern.to_lowercase()))
        {
            return Some((pattern.clone(), source.clone(), "excluded_command".into()));
        }
        let pid = proc.pid.to_string();
        if let Some((pattern, source)) = self.broad_exclusions.iter().find(|(pattern, _)| {
            let pattern = pattern.to_lowercase();
            name.contains(&pattern) || command.contains(&pattern) || pid.contains(&pattern)
        }) {
            return Some((pattern.clone(), source.clone(), "excluded".into()));
        }
        None
    }
}

fn apply_clean_layer(
    values: &mut LayeredRuleValues,
    clean: &CleanConfig,
    context: Option<&ProjectRuleContext>,
    source: &str,
    include_legacy_exclude: bool,
) {
    apply_rule_fields(values, clean, source);
    if let Some(context) = context {
        for rule in clean
            .project_rules
            .iter()
            .filter(|rule| project_rule_matches(&rule.project, context))
        {
            values.process_exclusions.extend(
                rule.exclude_processes
                    .iter()
                    .map(|pattern| (pattern.clone(), source.to_string())),
            );
            values.command_exclusions.extend(
                rule.exclude_commands
                    .iter()
                    .map(|pattern| (pattern.clone(), source.to_string())),
            );
            if let Some(never_stale) = rule.never_stale {
                set_never_stale(values, never_stale, source);
            }
            if let Some(minutes) = rule.stale_after_minutes {
                values.stale_after_minutes = Some((minutes, source.to_string()));
            }
        }
    }
    if include_legacy_exclude {
        values.broad_exclusions.extend(
            clean
                .exclude
                .iter()
                .map(|pattern| (pattern.clone(), source.to_string())),
        );
    }
}

fn apply_rule_fields(values: &mut LayeredRuleValues, clean: &CleanConfig, source: &str) {
    values.process_exclusions.extend(
        clean
            .exclude_processes
            .iter()
            .map(|pattern| (pattern.clone(), source.to_string())),
    );
    values.command_exclusions.extend(
        clean
            .exclude_commands
            .iter()
            .map(|pattern| (pattern.clone(), source.to_string())),
    );
    if let Some(never_stale) = clean.never_stale {
        set_never_stale(values, never_stale, source);
    }
    if let Some(minutes) = clean.stale_after_minutes {
        values.stale_after_minutes = Some((minutes, source.to_string()));
    }
}

fn set_never_stale(values: &mut LayeredRuleValues, never_stale: bool, source: &str) {
    if values.never_stale.as_ref().map(|(old, _)| *old) == Some(true) && !never_stale {
        values.never_stale_overrode_true = true;
    }
    values.never_stale = Some((never_stale, source.to_string()));
}

fn decision(
    proc: &ProcessInfo,
    context: Option<&ProjectRuleContext>,
    action: String,
    detail: String,
    source: String,
) -> CleanRuleDecision {
    CleanRuleDecision {
        pid: proc.pid,
        process_name: proc.name.clone(),
        project: context.map(|context| context.name.clone()),
        action,
        detail,
        source,
    }
}

fn load_project_config(
    path: &Path,
    cache: &mut HashMap<PathBuf, Result<Option<SweeperConfig>, String>>,
) -> Result<Option<SweeperConfig>, String> {
    if let Some(cached) = cache.get(path) {
        return cached.clone();
    }
    let loaded = if path.exists() {
        if !path.is_file() {
            let error = Err(format!(
                "invalid project config {}: not a regular file",
                path.display()
            ));
            cache.insert(path.to_path_buf(), error.clone());
            return error;
        }
        let result = crate::config::load_config_from_path(path);
        if let Some(error) = result.parse_error {
            Err(format!(
                "invalid project config {}: {error}",
                path.display()
            ))
        } else {
            match validate_config(&result.config) {
                Ok(()) => Ok(Some(result.config)),
                Err(error) => Err(format!(
                    "invalid project config {}: {error}",
                    path.display()
                )),
            }
        }
    } else {
        Ok(None)
    };
    cache.insert(path.to_path_buf(), loaded.clone());
    loaded
}

pub fn infer_project_rule_context(proc: &ProcessInfo) -> Option<ProjectRuleContext> {
    infer_project_rule_context_memo(proc, &mut HashMap::new())
}

/// [`infer_project_rule_context`] with memoized workspace detection.
///
/// Workspace inference walks up to 8 directories per process reading marker
/// files; project mates share the same paths, so cache per directory within
/// one compile pass.
fn infer_project_rule_context_memo(
    proc: &ProcessInfo,
    workspace_cache: &mut HashMap<String, Option<crate::project::workspace::WorkspaceInfo>>,
) -> Option<ProjectRuleContext> {
    fn workspace_memo(
        path: &Path,
        cache: &mut HashMap<String, Option<crate::project::workspace::WorkspaceInfo>>,
    ) -> Option<crate::project::workspace::WorkspaceInfo> {
        let key = path.to_string_lossy().into_owned();
        cache
            .entry(key.clone())
            .or_insert_with(|| infer_workspace_package(&key))
            .clone()
    }

    let (inferred_name, path) = infer_project(proc)?;
    let inferred_path = PathBuf::from(path);
    let workspace = workspace_memo(&inferred_path, workspace_cache);
    let mut additional_names = Vec::new();
    let mut additional_paths = Vec::new();
    let (name, path, workspace_root, workspace_name, package_relative_path) =
        if let Some(workspace) = workspace {
            let root = workspace.workspace_root;
            let path = nearest_project_root_within(&inferred_path, &root)
                .unwrap_or_else(|| inferred_path.clone());
            let workspace_name = workspace_memo(&root, workspace_cache)
                .map(|root_info| root_info.display_name)
                .or_else(|| {
                    root.file_name()
                        .and_then(|name| name.to_str())
                        .map(str::to_string)
                });
            let relative = path
                .strip_prefix(&root)
                .ok()
                .and_then(|path| path.to_str())
                .filter(|path| !path.is_empty())
                .map(str::to_string);
            let name = match (workspace_name.as_deref(), relative.as_deref()) {
                (Some(workspace), Some(relative)) => format!("{workspace}/{relative}"),
                (Some(workspace), None) => workspace.to_string(),
                _ => inferred_name.clone(),
            };
            if inferred_name != name {
                additional_names.push(inferred_name);
            }
            if inferred_path != path {
                additional_paths.push(inferred_path.clone());
            }
            (name, path, Some(root), workspace_name, relative)
        } else {
            (inferred_name, inferred_path.clone(), None, None, None)
        };
    Some(ProjectRuleContext {
        name,
        path,
        additional_names,
        additional_paths,
        workspace_root,
        workspace_name,
        package_relative_path,
    })
}

fn nearest_project_root_within(start: &Path, workspace_root: &Path) -> Option<PathBuf> {
    let mut current = start.to_path_buf();
    loop {
        if current != workspace_root
            && PROJECT_MARKERS
                .iter()
                .any(|marker| current.join(marker).exists())
        {
            return Some(current);
        }
        if current == workspace_root || !current.pop() {
            return None;
        }
    }
}

pub fn project_rule_matches(rule_project: &str, context: &ProjectRuleContext) -> bool {
    let rule = rule_project.trim().trim_end_matches('/');
    if rule.is_empty() {
        return false;
    }
    if rule == context.name || context.additional_names.iter().any(|name| rule == name) {
        return true;
    }
    if rule_matches_path(rule, &context.path)
        || context
            .additional_paths
            .iter()
            .any(|path| rule_matches_path(rule, path))
    {
        return true;
    }
    if context
        .package_relative_path
        .as_deref()
        .is_some_and(|package| rule == package)
    {
        return true;
    }
    if context
        .workspace_name
        .as_deref()
        .is_some_and(|workspace| rule == workspace)
    {
        return true;
    }
    context
        .path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| rule == name)
}

fn rule_matches_path(rule: &str, path: &Path) -> bool {
    if rule == path.to_string_lossy() {
        return true;
    }
    let rule_path = Path::new(rule);
    if !rule_path.is_absolute() {
        return false;
    }
    if rule_path == path {
        return true;
    }
    if let (Ok(rule_canonical), Ok(path_canonical)) =
        (rule_path.canonicalize(), path.canonicalize())
    {
        return rule_canonical == path_canonical;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ProjectCleanRule, SweeperConfig};
    use std::fs;

    fn proc_with_cwd(pid: u32, name: &str, command: Option<&str>, cwd: &str) -> ProcessInfo {
        ProcessInfo {
            uid: None,
            pid,
            ppid: 1,
            name: name.into(),
            cpu: 0.0,
            memory_bytes: 0,
            ports: Vec::new(),
            argv: Vec::new(),
            command: command.map(str::to_string),
            cwd: Some(cwd.into()),
            run_time_secs: 0,
            start_time: 0,
            is_zombie: false,
        }
    }

    fn project_fixture() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("package.json"), "{}").unwrap();
        (dir, root)
    }

    #[test]
    fn user_rules_apply_without_reading_other_user_project_config() {
        let (_dir, root) = project_fixture();
        fs::write(root.join(".sweeper.toml"), "[clean\n").unwrap();
        let mut user = SweeperConfig::default();
        user.clean.exclude_processes = vec!["node".into()];
        let proc = proc_with_cwd(10, "node", None, root.to_str().unwrap());
        let scope = CleanRuleScope {
            owners: HashMap::from([(10, 1001)]),
            current_uid: 1000,
        };
        let compiled =
            compile_clean_rules_with_user_scope(&[proc], &user, "user-config", Some(&scope))
                .unwrap();
        assert_eq!(compiled.exclusions[&10].action, "excluded_process");
    }

    #[test]
    fn user_project_rule_applies_to_other_user_process() {
        let (_dir, root) = project_fixture();
        fs::write(root.join(".sweeper.toml"), "[clean\n").unwrap();
        let mut user = SweeperConfig::default();
        user.clean.project_rules = vec![ProjectCleanRule {
            project: "repo".into(),
            exclude_processes: vec!["node".into()],
            ..ProjectCleanRule::default()
        }];
        let proc = proc_with_cwd(10, "node", None, root.to_str().unwrap());
        let scope = CleanRuleScope {
            owners: HashMap::from([(10, 1001)]),
            current_uid: 1000,
        };
        let compiled =
            compile_clean_rules_with_user_scope(&[proc], &user, "user-config", Some(&scope))
                .unwrap();
        assert_eq!(compiled.exclusions[&10].action, "excluded_process");
    }

    #[test]
    fn unknown_owner_project_config_is_not_read() {
        let (_dir, root) = project_fixture();
        fs::write(root.join(".sweeper.toml"), "[clean\n").unwrap();
        let proc = proc_with_cwd(10, "node", None, root.to_str().unwrap());
        let scope = CleanRuleScope {
            owners: HashMap::new(),
            current_uid: 1000,
        };
        compile_clean_rules_with_user_scope(
            &[proc],
            &SweeperConfig::default(),
            "user-config",
            Some(&scope),
        )
        .unwrap();
    }

    #[test]
    fn project_rule_excludes_process_and_records_decision() {
        let (_dir, root) = project_fixture();
        fs::write(
            root.join(".sweeper.toml"),
            "[[clean.project_rules]]\nproject = \"repo\"\nexclude_processes = [\"node\"]\n",
        )
        .unwrap();
        let proc = proc_with_cwd(10, "node", None, root.to_str().unwrap());
        let compiled =
            compile_clean_rules_with_user(&[proc], &SweeperConfig::default(), "user-config")
                .unwrap();
        assert_eq!(compiled.exclusions[&10].action, "excluded_process");
    }

    #[test]
    fn project_rule_excludes_command_and_records_decision() {
        let (_dir, root) = project_fixture();
        fs::write(
            root.join(".sweeper.toml"),
            "[[clean.project_rules]]\nproject = \"repo\"\nexclude_commands = [\"vite dev\"]\n",
        )
        .unwrap();
        let proc = proc_with_cwd(
            10,
            "sh",
            Some("./node_modules/.bin/vite dev"),
            root.to_str().unwrap(),
        );
        let compiled =
            compile_clean_rules_with_user(&[proc], &SweeperConfig::default(), "user-config")
                .unwrap();
        assert_eq!(compiled.exclusions[&10].action, "excluded_command");
    }

    #[test]
    fn project_local_scalar_overrides_user_scalar() {
        let (_dir, root) = project_fixture();
        fs::write(
            root.join(".sweeper.toml"),
            "[clean]\nstale_after_minutes = 30\n",
        )
        .unwrap();
        let mut user = SweeperConfig::default();
        user.clean.stale_after_minutes = Some(600);
        let proc = proc_with_cwd(10, "node", None, root.to_str().unwrap());
        let compiled = compile_clean_rules_with_user(&[proc], &user, "user-config").unwrap();
        assert_eq!(compiled.stale_policies[&10].stale_after_secs, Some(30 * 60));
    }

    #[test]
    fn workspace_project_rule_matches_display_name_and_package_path() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("my-monorepo");
        let package = root.join("api");
        fs::create_dir_all(&package).unwrap();
        fs::write(root.join("pnpm-workspace.yaml"), "packages:\n  - api\n").unwrap();
        fs::write(root.join("package.json"), r#"{"name":"my-monorepo"}"#).unwrap();
        fs::write(package.join("package.json"), "{}").unwrap();
        fs::write(
            root.join(".sweeper.toml"),
            "[[clean.project_rules]]\nproject = \"my-monorepo/api\"\nnever_stale = true\n",
        )
        .unwrap();
        let proc = proc_with_cwd(10, "node", None, package.to_str().unwrap());
        let compiled =
            compile_clean_rules_with_user(&[proc], &SweeperConfig::default(), "user-config")
                .unwrap();
        assert!(compiled.stale_policies[&10].never_stale);
    }

    #[test]
    fn workspace_rule_applies_through_package_turbo_config() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("my-monorepo");
        let package = root.join("api");
        fs::create_dir_all(&package).unwrap();
        fs::write(root.join("turbo.json"), r#"{"tasks":{}}"#).unwrap();
        fs::write(root.join("package.json"), r#"{"name":"my-monorepo"}"#).unwrap();
        fs::write(package.join("turbo.json"), r#"{"extends":["//"]}"#).unwrap();
        fs::write(package.join("package.json"), "{}").unwrap();
        fs::write(
            root.join(".sweeper.toml"),
            "[[clean.project_rules]]\nproject = \"my-monorepo/api\"\nnever_stale = true\n",
        )
        .unwrap();
        let proc = proc_with_cwd(10, "node", None, package.to_str().unwrap());
        let compiled =
            compile_clean_rules_with_user(&[proc], &SweeperConfig::default(), "user-config")
                .unwrap();
        assert!(compiled.stale_policies[&10].never_stale);
    }

    #[test]
    fn package_scalar_overrides_workspace_scalar() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("my-monorepo");
        let package = root.join("api");
        fs::create_dir_all(&package).unwrap();
        fs::write(root.join("pnpm-workspace.yaml"), "packages:\n  - api\n").unwrap();
        fs::write(root.join("package.json"), r#"{"name":"my-monorepo"}"#).unwrap();
        fs::write(package.join("package.json"), "{}").unwrap();
        fs::write(
            root.join(".sweeper.toml"),
            "[clean]\nstale_after_minutes = 600\n",
        )
        .unwrap();
        fs::write(
            package.join(".sweeper.toml"),
            "[clean]\nstale_after_minutes = 30\n",
        )
        .unwrap();
        let proc = proc_with_cwd(10, "node", None, package.to_str().unwrap());
        let compiled =
            compile_clean_rules_with_user(&[proc], &SweeperConfig::default(), "user-config")
                .unwrap();
        assert_eq!(compiled.stale_policies[&10].stale_after_secs, Some(30 * 60));
    }

    #[test]
    fn non_regular_project_config_is_an_error_not_read() {
        let (_dir, root) = project_fixture();
        fs::create_dir(root.join(".sweeper.toml")).unwrap();
        let proc = proc_with_cwd(10, "node", None, root.to_str().unwrap());
        let error =
            compile_clean_rules_with_user(&[proc], &SweeperConfig::default(), "user-config")
                .unwrap_err();
        assert!(error.contains("not a regular file"));
    }

    #[test]
    fn project_config_syntax_error_is_clear() {
        let (_dir, root) = project_fixture();
        fs::write(root.join(".sweeper.toml"), "[clean\n").unwrap();
        let proc = proc_with_cwd(10, "node", None, root.to_str().unwrap());
        let error =
            compile_clean_rules_with_user(&[proc], &SweeperConfig::default(), "user-config")
                .unwrap_err();
        assert!(error.contains("invalid project config"));
        assert!(error.contains(".sweeper.toml"));
    }

    #[test]
    fn project_rule_can_reenable_stale_after_user_never_stale() {
        let (_dir, root) = project_fixture();
        fs::write(
            root.join(".sweeper.toml"),
            "[[clean.project_rules]]\nproject = \"repo\"\nnever_stale = false\n",
        )
        .unwrap();
        let mut user = SweeperConfig::default();
        user.clean.never_stale = Some(true);
        let proc = proc_with_cwd(10, "node", None, root.to_str().unwrap());
        let compiled = compile_clean_rules_with_user(&[proc], &user, "user-config").unwrap();
        assert!(!compiled.stale_policies[&10].never_stale);
        assert!(compiled.scalar_decisions[&10]
            .iter()
            .any(|decision| decision.detail == "false"));
    }

    #[test]
    fn workspace_nested_cwd_matches_original_project_name_and_path() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("my-monorepo");
        let package = root.join("api");
        let nested = package.join("src");
        fs::create_dir_all(&nested).unwrap();
        fs::write(root.join("pnpm-workspace.yaml"), "packages:\n  - api\n").unwrap();
        fs::write(root.join("package.json"), r#"{"name":"my-monorepo"}"#).unwrap();
        fs::write(package.join("package.json"), "{}").unwrap();
        let proc = proc_with_cwd(10, "node", None, nested.to_str().unwrap());
        let (displayed_name, displayed_path) = infer_project(&proc).unwrap();
        let context = infer_project_rule_context(&proc).unwrap();
        assert_eq!(displayed_name, "my-monorepo/api/src");
        assert!(project_rule_matches(&displayed_name, &context));
        assert!(project_rule_matches(&displayed_path, &context));
    }

    #[test]
    fn project_rule_matches_absolute_path() {
        let (_dir, root) = project_fixture();
        let context = ProjectRuleContext {
            name: "repo".into(),
            path: root.clone(),
            additional_names: Vec::new(),
            additional_paths: Vec::new(),
            workspace_root: None,
            workspace_name: None,
            package_relative_path: None,
        };
        assert!(project_rule_matches(root.to_str().unwrap(), &context));
    }

    #[test]
    fn workspace_nested_cwd_uses_nearest_package_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("my-monorepo");
        let package = root.join("api");
        let nested = package.join("src");
        fs::create_dir_all(&nested).unwrap();
        fs::write(root.join("pnpm-workspace.yaml"), "packages:\n  - api\n").unwrap();
        fs::write(root.join("package.json"), r#"{"name":"my-monorepo"}"#).unwrap();
        fs::write(package.join("package.json"), "{}").unwrap();
        let proc = proc_with_cwd(10, "node", None, nested.to_str().unwrap());
        let context = infer_project_rule_context(&proc).unwrap();
        assert_eq!(context.path, package);
        assert_eq!(context.name, "my-monorepo/api");
        assert_eq!(context.package_relative_path.as_deref(), Some("api"));
    }

    #[test]
    fn project_rule_type_supports_all_fields() {
        let rule: ProjectCleanRule = toml::from_str(
            r#"
project = "repo"
exclude_processes = ["node"]
exclude_commands = ["storybook"]
never_stale = true
stale_after_minutes = 30
"#,
        )
        .unwrap();
        assert_eq!(rule.project, "repo");
        assert_eq!(rule.exclude_processes, ["node"]);
        assert_eq!(rule.exclude_commands, ["storybook"]);
        assert_eq!(rule.never_stale, Some(true));
        assert_eq!(rule.stale_after_minutes, Some(30));
    }
}
