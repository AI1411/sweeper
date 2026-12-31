pub mod rules;

use std::path::{Path, PathBuf};

use directories::ProjectDirs;
use serde::Deserialize;

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SweeperConfig {
    #[serde(default)]
    pub check: CheckConfig,
    #[serde(default)]
    pub clean: CleanConfig,
    #[serde(default)]
    pub tui: TuiConfig,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct CheckConfig {
    pub free: Vec<u16>,
    pub listen: Vec<u16>,
}

impl CheckConfig {
    pub fn validate(&self) -> Result<(), String> {
        let mut seen = std::collections::HashSet::new();
        for &port in self.free.iter().chain(&self.listen) {
            if port == 0 {
                return Err("check ports must be in 1..=65535".into());
            }
            if !seen.insert(port) {
                return Err(format!("duplicate or conflicting check for port {port}"));
            }
        }
        if seen.is_empty() {
            return Err("define [check] with free or listen ports in .sweeper.toml".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CleanConfig {
    /// Legacy broad exclusion matched against process name, command, or pid.
    #[serde(default)]
    pub exclude: Vec<String>,
    #[serde(default)]
    pub default_high_only: bool,
    #[serde(default)]
    pub exclude_processes: Vec<String>,
    #[serde(default)]
    pub exclude_commands: Vec<String>,
    #[serde(default)]
    pub never_stale: Option<bool>,
    #[serde(default)]
    pub stale_after_minutes: Option<u64>,
    #[serde(default)]
    pub project_rules: Vec<ProjectCleanRule>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProjectCleanRule {
    pub project: String,
    #[serde(default)]
    pub exclude_processes: Vec<String>,
    #[serde(default)]
    pub exclude_commands: Vec<String>,
    #[serde(default)]
    pub never_stale: Option<bool>,
    #[serde(default)]
    pub stale_after_minutes: Option<u64>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TuiConfig {
    #[serde(default)]
    pub auto_refresh_secs: Option<u64>,
    #[serde(default)]
    pub default_view: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ConfigLoadResult {
    pub config: SweeperConfig,
    pub path: PathBuf,
    pub parse_error: Option<String>,
}

pub fn config_path() -> PathBuf {
    let dirs = ProjectDirs::from("com", "sweeper", "sweeper").expect("home directory");
    dirs.config_dir().join("config.toml")
}

pub fn parse_config_text(text: &str) -> Result<SweeperConfig, toml::de::Error> {
    toml::from_str(text)
}

pub fn validate_config(config: &SweeperConfig) -> Result<(), String> {
    validate_patterns("clean.exclude", &config.clean.exclude)?;
    validate_patterns("clean.exclude_processes", &config.clean.exclude_processes)?;
    validate_patterns("clean.exclude_commands", &config.clean.exclude_commands)?;
    if config.clean.stale_after_minutes == Some(0) {
        return Err("clean.stale_after_minutes must be greater than 0".into());
    }
    for rule in &config.clean.project_rules {
        if rule.project.trim().is_empty() {
            return Err("clean.project_rules.project must not be empty".into());
        }
        validate_patterns(
            "clean.project_rules.exclude_processes",
            &rule.exclude_processes,
        )?;
        validate_patterns(
            "clean.project_rules.exclude_commands",
            &rule.exclude_commands,
        )?;
        if rule.stale_after_minutes == Some(0) {
            return Err(format!(
                "clean.project_rules '{}' stale_after_minutes must be greater than 0",
                rule.project
            ));
        }
    }
    Ok(())
}

fn validate_patterns(field: &str, patterns: &[String]) -> Result<(), String> {
    if patterns.iter().any(|pattern| pattern.trim().is_empty()) {
        return Err(format!("{field} must not contain empty patterns"));
    }
    Ok(())
}

const MAX_CONFIG_BYTES: u64 = 1024 * 1024;

pub fn load_config_from_path(path: &Path) -> ConfigLoadResult {
    if !path.exists() {
        return ConfigLoadResult {
            config: SweeperConfig::default(),
            path: path.to_path_buf(),
            parse_error: None,
        };
    }
    match crate::fsutil::read_regular_file_to_string_limited(path, MAX_CONFIG_BYTES) {
        Ok(text) => match parse_config_text(&text) {
            Ok(config) => ConfigLoadResult {
                config,
                path: path.to_path_buf(),
                parse_error: None,
            },
            Err(e) => ConfigLoadResult {
                config: SweeperConfig::default(),
                path: path.to_path_buf(),
                parse_error: Some(e.to_string()),
            },
        },
        Err(e) => ConfigLoadResult {
            config: SweeperConfig::default(),
            path: path.to_path_buf(),
            parse_error: Some(e.to_string()),
        },
    }
}

static CONFIG: std::sync::OnceLock<ConfigLoadResult> = std::sync::OnceLock::new();

pub fn load_config() -> &'static ConfigLoadResult {
    CONFIG.get_or_init(|| load_config_from_path(&config_path()))
}

pub fn effective_clean_excludes(cli_excludes: &[String]) -> Vec<String> {
    let mut excludes = load_config().config.clean.exclude.clone();
    excludes.extend(crate::clean::excludes_from_env());
    excludes.extend(cli_excludes.iter().cloned());
    excludes
}

pub fn effective_clean_high_only() -> bool {
    if matches!(
        std::env::var("SWEEPER_CLEAN_HIGH_ONLY").ok().as_deref(),
        Some("1") | Some("true") | Some("yes")
    ) {
        return true;
    }
    load_config().config.clean.default_high_only
}

pub fn effective_tui_refresh_secs() -> u64 {
    std::env::var("SWEEPER_TUI_REFRESH_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .filter(|&n| n > 0)
        .or(load_config().config.tui.auto_refresh_secs)
        .filter(|&n| n > 0)
        .unwrap_or(2)
}

pub fn effective_tui_default_view() -> Option<String> {
    std::env::var("SWEEPER_TUI_DEFAULT_VIEW")
        .ok()
        .or_else(|| load_config().config.tui.default_view.clone())
}

#[cfg(test)]
mod tests {
    #[test]
    fn oversized_config_is_a_clear_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "x".repeat(1024 * 1024 + 1)).unwrap();
        let loaded = load_config_from_path(&path);
        assert!(loaded.parse_error.unwrap().contains("too large"));
    }

    use super::*;
    use std::io::Write;

    #[test]
    fn parses_clean_and_tui_sections() {
        let text = r#"
[clean]
exclude = ["postgres", "redis"]
default_high_only = true

[tui]
auto_refresh_secs = 3
default_view = "projects"
"#;
        let cfg = parse_config_text(text).expect("parse");
        assert_eq!(cfg.clean.exclude, vec!["postgres", "redis"]);
        assert!(cfg.clean.default_high_only);
        assert_eq!(cfg.tui.auto_refresh_secs, Some(3));
        assert_eq!(cfg.tui.default_view.as_deref(), Some("projects"));
    }

    #[test]
    fn invalid_toml_returns_error() {
        assert!(parse_config_text("[clean\nexclude = bad").is_err());
    }

    #[test]
    fn load_from_temp_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        let mut file = std::fs::File::create(&path).expect("create");
        writeln!(file, "[tui]\nauto_refresh_secs = 5\n").expect("write");
        let loaded = load_config_from_path(&path);
        assert!(loaded.parse_error.is_none());
        assert_eq!(loaded.config.tui.auto_refresh_secs, Some(5));
    }

    #[test]
    fn invalid_file_falls_back_with_parse_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "not = [valid").expect("write");
        let loaded = load_config_from_path(&path);
        assert!(loaded.parse_error.is_some());
        assert_eq!(loaded.config, SweeperConfig::default());
    }
    #[test]
    fn rejects_empty_patterns_and_zero_stale_threshold() {
        let mut cfg = SweeperConfig::default();
        cfg.clean.exclude_processes = vec!["".into()];
        assert!(validate_config(&cfg)
            .unwrap_err()
            .contains("must not contain empty"));
        let mut cfg = SweeperConfig::default();
        cfg.clean.stale_after_minutes = Some(0);
        assert!(validate_config(&cfg)
            .unwrap_err()
            .contains("greater than 0"));
    }

    #[test]
    fn unknown_clean_rule_fields_are_rejected() {
        let error = parse_config_text("[clean]\nexclude_process = [\"node\"]\n").unwrap_err();
        assert!(error.to_string().contains("unknown field"));
    }

    #[test]
    fn parses_project_clean_rules() {
        let cfg = parse_config_text(
            r#"
[clean]
exclude_processes = ["postgres"]
exclude_commands = ["license-server"]

[[clean.project_rules]]
project = "my-monorepo/api"
exclude_processes = ["uvicorn"]
never_stale = true

[[clean.project_rules]]
project = "my-monorepo/web"
stale_after_minutes = 360
"#,
        )
        .expect("parse");
        assert_eq!(cfg.clean.exclude_processes, ["postgres"]);
        assert_eq!(cfg.clean.exclude_commands, ["license-server"]);
        assert_eq!(cfg.clean.project_rules.len(), 2);
        assert_eq!(cfg.clean.project_rules[0].project, "my-monorepo/api");
        assert_eq!(cfg.clean.project_rules[0].never_stale, Some(true));
        assert_eq!(cfg.clean.project_rules[1].stale_after_minutes, Some(360));
        validate_config(&cfg).unwrap();
    }
}
