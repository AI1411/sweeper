use clap::error::ErrorKind;
use clap::{CommandFactory, Parser, Subcommand as ClapSubcommand};

#[derive(Debug, Clone, PartialEq)]
pub enum Target {
    Tui,
    Name(String),
    Ports(Vec<u16>),
    Sub(SubCommand),
}

#[derive(Debug, Clone, PartialEq)]
pub enum SubCommand {
    Ports,
    ProjectPorts,
    Top,
    Growth(std::time::Duration),
    Clean {
        exclude: Vec<String>,
        explain_rules: bool,
    },
    History {
        last: bool,
        project: Option<String>,
        since: Option<String>,
        limit: Option<usize>,
    },
    Project {
        name: Option<String>,
    },
    Explain {
        target: String,
    },
    Restart {
        target: String,
    },
    Disk {
        top: Option<usize>,
        action: Option<DiskAction>,
    },
    Cache {
        action: Option<CacheAction>,
    },
    Docker,
    Memory {
        action: Option<MemoryAction>,
        sort: Option<String>,
        warn_above: Option<String>,
        leaks: bool,
    },
    Completions {
        shell: String,
    },
    Doctor,
    Check,
    Trace {
        port: u16,
    },
    Watch {
        ports: Vec<u16>,
        http: Option<String>,
        until: String,
        interval: f64,
        timeout: Option<u64>,
        quiet: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemoryAction {
    Reclaim,
    Watch { interval: u64, containers: bool },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CacheAction {
    Clean { providers: Vec<String> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiskAction {
    Prune {
        build_cache: bool,
        dangling_images: bool,
        stopped_containers: bool,
        unused_volumes: bool,
    },
}

#[derive(Debug, Parser)]
#[command(
    name = "sw",
    version,
    about = "Sweep unwanted processes away",
    long_about = "Sweeper (sw) — developer-focused process browser and safe killer.\n\n\
Safety: default SIGTERM; SIGKILL only with --force or TUI K. Protected system daemons \
cannot be killed. PID 0, PID 1, this process, its ancestors, and unknown names are \
skipped. Processes owned by another user need --allow-other-users. sw clean proposes \
leftovers — it never auto-kills. Confirmations are answered only from a terminal. \
Pass --yes to confirm a proposed kill, cache deletion, Docker prune, or reclaim without \
a prompt. Piped stdin is ignored. --yes does not enable SIGKILL.\n\n\
One process name (`sw node`), or one or more ports (`sw :3000`, `sw :3000 :3001`). \
A name together with a port, or more than one name, is a usage error (exit 2).\n\n\
Run `sw doctor` to diagnose setup issues (permissions, port lookup, config paths).\n\n\
Examples:\n  \
sw                  TUI browser\n  \
sw node             find by name\n  \
sw :3000            find by port\n  \
sw ports --json     machine-readable ports\n  \
sw clean            review leftover candidates\n  \
sw restart :3000    restart a dev server after confirmation\n  \
sw cache clean --dry-run    preview cache cleanup\n  \
sw disk prune --dry-run     preview Docker cleanup\n\n\
After listing matches, confirm all or pick rows with 1-3, all, high, or q.\n\n\
See docs/sw.1.md or README for full TUI keybindings.",
    after_help = crate::exit_code::EXIT_STATUS_HELP,
    after_long_help = crate::exit_code::EXIT_STATUS_HELP
)]
pub struct CliArgs {
    /// Use SIGKILL when needed / requested
    #[arg(long, global = true)]
    pub force: bool,

    /// Kill process tree (root + descendants via PPID)
    #[arg(long, global = true)]
    pub tree: bool,

    /// Show kill targets without sending signals
    #[arg(long = "dry-run", global = true)]
    pub dry_run: bool,

    /// Emit machine-readable JSON (disables colors)
    #[arg(long, global = true)]
    pub json: bool,

    /// Allow killing processes owned by another user (for example under sudo)
    #[arg(long = "allow-other-users", global = true)]
    pub allow_other_users: bool,

    /// Confirm a proposed kill, cache deletion, Docker prune, or memory reclaim without a prompt. Does not enable SIGKILL.
    #[arg(long = "yes", global = true)]
    pub assume_yes: bool,

    #[command(subcommand)]
    subcommand: Option<RawSub>,

    /// One process name, or one or more :ports (not both; not more than one name)
    // Unknown tokens that look like flags must not become search queries.
    // `allow_hyphen_values` stays off so clap rejects them before any positional;
    // a name that starts with `-` is still accepted after `--` (`sw -- -weird-name`).
    #[arg(trailing_var_arg = true, allow_hyphen_values = false)]
    raw_targets: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Cli {
    pub force: bool,
    pub tree: bool,
    pub dry_run: bool,
    pub json: bool,
    pub allow_other_users: bool,
    pub assume_yes: bool,
    pub target: Target,
}

#[derive(Debug, ClapSubcommand)]
enum RawSub {
    #[command(visible_alias = "p")]
    Ports {
        /// Include the inferred project and Git branch
        #[arg(long)]
        project: bool,
    },
    #[command(visible_alias = "t")]
    Top {
        /// Compare RSS over a duration (e.g. 30s, 10m, 1h) without a kill prompt
        #[arg(long, value_name = "DURATION", value_parser = growth_duration)]
        growth: Option<std::time::Duration>,
    },
    #[command(visible_alias = "c")]
    Clean {
        /// Exclude candidates whose name or PID contains this pattern (repeatable)
        #[arg(long = "exclude", value_name = "PATTERN")]
        exclude: Vec<String>,
        /// Explain project and user clean rules applied to candidates
        #[arg(long = "explain-rules")]
        explain_rules: bool,
    },
    #[command(visible_alias = "h")]
    History {
        #[arg(long)]
        last: bool,
        /// Filter by process or project name substring
        #[arg(long, value_name = "NAME")]
        project: Option<String>,
        /// Only entries within this duration (e.g. 1h, 30m, 2d)
        #[arg(long, value_name = "DURATION")]
        since: Option<String>,
        /// Show only the last N entries
        #[arg(long, value_name = "N")]
        limit: Option<usize>,
    },
    #[command(visible_alias = "proj")]
    Project {
        name: Option<String>,
    },
    /// Explain a PID, :port, or project before killing it
    Explain {
        /// PID, :port, or project name
        target: String,
    },
    /// Safely restart a dev process by :port or project
    Restart {
        /// :port or project name
        target: String,
    },
    #[command(visible_alias = "d")]
    Disk {
        /// Show only the top N disk categories
        #[arg(long)]
        top: Option<usize>,
        #[command(subcommand)]
        action: Option<RawDiskAction>,
    },
    Cache {
        #[command(subcommand)]
        action: Option<RawCacheAction>,
    },
    Docker,
    #[command(visible_alias = "m")]
    Memory {
        #[command(subcommand)]
        action: Option<RawMemoryAction>,
        /// Sort containers by memory, name, or status (show mode)
        #[arg(long, value_name = "FIELD", global = true)]
        sort: Option<String>,
        /// Warn when container memory exceeds this threshold (e.g. 2gb, 2048mb)
        #[arg(long = "warn-above", value_name = "BYTES|GB", global = true)]
        warn_above: Option<String>,
        /// Show possible container memory leak candidates from stored snapshots
        #[arg(long, global = true)]
        leaks: bool,
    },
    /// Generate shell completion script (bash, zsh, fish)
    Completions {
        shell: String,
    },
    /// Diagnose common setup problems
    Doctor,
    /// Check TCP port requirements in the current directory's .sweeper.toml
    Check,
    /// Follow listener changes and possible restart parents until Ctrl+C
    Trace {
        port: String,
    },
    /// Poll until port(s) are listening or free
    Watch {
        /// Ports to watch (e.g. :3000 :3001)
        #[arg(value_name = "PORT", required = true)]
        ports: Vec<String>,
        /// Wait for HTTP 2xx on one loopback port (e.g. /health)
        #[arg(long, value_name = "PATH")]
        http: Option<String>,
        /// Wait until port is free (alias for --until free)
        #[arg(long)]
        free: bool,
        /// Wait condition: listen or free
        #[arg(long = "until", value_name = "MODE")]
        until: Option<String>,
        /// Poll interval in seconds (minimum 0.5)
        #[arg(long, default_value_t = 1.0)]
        interval: f64,
        /// Exit with error after this many seconds
        #[arg(long)]
        timeout: Option<u64>,
        /// Only print the final line
        #[arg(long)]
        quiet: bool,
    },
}

#[derive(Debug, ClapSubcommand)]
enum RawDiskAction {
    /// Prune selected Docker resource categories after confirmation
    Prune {
        /// Prune unused build cache
        #[arg(long)]
        build_cache: bool,
        /// Prune dangling images
        #[arg(long)]
        dangling_images: bool,
        /// Prune stopped containers
        #[arg(long)]
        stopped_containers: bool,
        /// Prune unused anonymous volumes (never included by default)
        #[arg(long)]
        unused_volumes: bool,
    },
}

#[derive(Debug, ClapSubcommand)]
enum RawCacheAction {
    /// Clean provider caches after selection and confirmation
    Clean {
        /// Provider names to clean (for example: cargo npm pnpm)
        providers: Vec<String>,
    },
}

#[derive(Debug, ClapSubcommand)]
enum RawMemoryAction {
    /// Reclaim reclaimable OrbStack VM memory (requires confirmation)
    Reclaim,
    /// Stream OrbStack VM memory usage
    Watch {
        /// Refresh interval in seconds
        #[arg(long, default_value_t = 5)]
        interval: u64,
        /// Include per-container lines each tick
        #[arg(long)]
        containers: bool,
    },
}

impl Cli {
    pub fn parse_from<I, T>(itr: I) -> Self
    where
        I: IntoIterator<Item = T>,
        T: Into<std::ffi::OsString> + Clone,
    {
        let args = CliArgs::parse_from(itr);
        Self::from_args(args)
    }

    pub fn parse() -> Self {
        Self::from_args(CliArgs::parse())
    }

    fn from_args(args: CliArgs) -> Self {
        let mut force = args.force;
        let mut tree = args.tree;
        let mut dry_run = args.dry_run;
        let mut json = args.json;
        let mut allow_other_users = args.allow_other_users;
        let mut assume_yes = args.assume_yes;
        let mut raw_targets = Vec::new();
        // Clap consumes a leading `--`. A hyphen-prefixed value with no earlier
        // positional is that escaped name, and everything after it is literal too.
        let mut literal = false;
        for t in args.raw_targets {
            if t == "--" {
                literal = true;
                continue;
            }
            if !literal && raw_targets.is_empty() && t.starts_with('-') {
                literal = true;
            }
            if literal || !t.starts_with('-') {
                raw_targets.push(t);
                continue;
            }
            match t.as_str() {
                "--force" => force = true,
                "--tree" => tree = true,
                "--dry-run" => dry_run = true,
                "--json" => json = true,
                "--allow-other-users" => allow_other_users = true,
                "--yes" => assume_yes = true,
                _ => unknown_flag(&t),
            }
        }
        let target = match resolve_target(args.subcommand, raw_targets) {
            Ok(t) => t,
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(2);
            }
        };
        Self {
            force,
            tree,
            dry_run,
            json,
            allow_other_users,
            assume_yes,
            target,
        }
    }
}

fn unknown_flag(flag: &str) -> ! {
    let mut cmd = CliArgs::command();
    cmd.error(
        ErrorKind::UnknownArgument,
        format!("unexpected argument '{flag}' found"),
    )
    .exit();
}

fn resolve_target(subcommand: Option<RawSub>, raw_targets: Vec<String>) -> Result<Target, String> {
    if let Some(sub) = subcommand {
        return Ok(match sub {
            RawSub::Ports { project } => Target::Sub(if project {
                SubCommand::ProjectPorts
            } else {
                SubCommand::Ports
            }),
            RawSub::Top { growth } => {
                Target::Sub(growth.map_or(SubCommand::Top, SubCommand::Growth))
            }
            RawSub::Clean {
                exclude,
                explain_rules,
            } => Target::Sub(SubCommand::Clean {
                exclude,
                explain_rules,
            }),
            RawSub::History {
                last,
                project,
                since,
                limit,
            } => Target::Sub(SubCommand::History {
                last,
                project,
                since,
                limit,
            }),
            RawSub::Project { name } => Target::Sub(SubCommand::Project { name }),
            RawSub::Explain { target } => Target::Sub(SubCommand::Explain { target }),
            RawSub::Restart { target } => Target::Sub(SubCommand::Restart { target }),
            RawSub::Disk { top, action } => Target::Sub(SubCommand::Disk {
                top,
                action: action.map(|action| match action {
                    RawDiskAction::Prune {
                        build_cache,
                        dangling_images,
                        stopped_containers,
                        unused_volumes,
                    } => DiskAction::Prune {
                        build_cache,
                        dangling_images,
                        stopped_containers,
                        unused_volumes,
                    },
                }),
            }),
            RawSub::Cache { action } => Target::Sub(SubCommand::Cache {
                action: action.map(|action| match action {
                    RawCacheAction::Clean { providers } => CacheAction::Clean { providers },
                }),
            }),
            RawSub::Docker => Target::Sub(SubCommand::Docker),
            RawSub::Memory {
                action,
                sort,
                warn_above,
                leaks,
            } => Target::Sub(SubCommand::Memory {
                action: action.map(|a| match a {
                    RawMemoryAction::Reclaim => MemoryAction::Reclaim,
                    RawMemoryAction::Watch {
                        interval,
                        containers,
                    } => MemoryAction::Watch {
                        interval,
                        containers,
                    },
                }),
                sort,
                warn_above,
                leaks,
            }),
            RawSub::Completions { shell } => Target::Sub(SubCommand::Completions { shell }),
            RawSub::Doctor => Target::Sub(SubCommand::Doctor),
            RawSub::Check => Target::Sub(SubCommand::Check),
            RawSub::Trace { port } => {
                let port = port
                    .strip_prefix(':')
                    .and_then(|p| p.parse::<u16>().ok())
                    .filter(|p| *p != 0)
                    .ok_or("trace requires one port (e.g. :3000)")?;
                Target::Sub(SubCommand::Trace { port })
            }
            RawSub::Watch {
                ports,
                http,
                free,
                until,
                interval,
                timeout,
                quiet,
            } => {
                let parsed_ports = parse_watch_ports(ports)?;
                let mode = if free {
                    "free".to_string()
                } else if let Some(u) = until {
                    let u = u.to_ascii_lowercase();
                    if u == "listen" || u == "listening" || u == "free" {
                        if u == "listening" {
                            "listen".to_string()
                        } else {
                            u
                        }
                    } else {
                        return Err(format!("invalid --until value: {u} (use listen or free)"));
                    }
                } else {
                    "listen".to_string()
                };
                if let Some(path) = &http {
                    if parsed_ports.len() != 1 || parsed_ports[0] == 0 || mode == "free" {
                        return Err("--http requires one nonzero port and cannot be combined with --free or --until free".into());
                    }
                    crate::commands::watch::http::validate_path(path)?;
                    if interval < 0.5 || std::time::Duration::try_from_secs_f64(interval).is_err() {
                        return Err("--interval must be a finite duration of at least 0.5s".into());
                    }
                }
                Target::Sub(SubCommand::Watch {
                    http,
                    ports: parsed_ports,
                    until: mode,
                    interval,
                    timeout,
                    quiet,
                })
            }
        });
    }

    if raw_targets.is_empty() {
        return Ok(Target::Tui);
    }

    let mut ports = Vec::new();
    let mut names = Vec::new();
    for t in &raw_targets {
        if let Some(p) = t.strip_prefix(':') {
            if let Some(expanded) = parse_port_token(p) {
                ports.extend(expanded);
                continue;
            }
        }
        names.push(t.clone());
    }

    if names.iter().any(|name| name.trim().is_empty()) {
        return Err(blank_target_error(&raw_targets));
    }
    if !ports.is_empty() && names.is_empty() {
        return Ok(Target::Ports(ports));
    }
    if ports.is_empty() && names.len() == 1 {
        return Ok(Target::Name(names.remove(0)));
    }
    Err(format!(
        "only one process name, or one or more ports, is supported; got {}",
        render_targets(&raw_targets)
    ))
}

/// A blank query is a usage error. When other targets were also given, name them
/// so none of them disappear without a message.
fn blank_target_error(raw_targets: &[String]) -> String {
    let mut err = "process query must not be empty or whitespace".to_string();
    if raw_targets.len() > 1 {
        err.push_str("; got ");
        err.push_str(&render_targets(raw_targets));
    }
    err
}

fn render_targets(raw_targets: &[String]) -> String {
    raw_targets
        .iter()
        .map(|token| {
            if let Some(port) = token.strip_prefix(':') {
                if parse_port_token(port).is_some() {
                    return token.clone();
                }
            }
            format!("'{token}'")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn growth_duration(text: &str) -> Result<std::time::Duration, String> {
    let error = "expected a positive duration with s, m, h or d (e.g. 10m)";
    let digits = text.strip_suffix(['s', 'm', 'h', 'd']).ok_or(error)?;
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(error.into());
    }
    crate::history::parse_since_duration(text)
        .filter(|&secs| secs > 0)
        .map(std::time::Duration::from_secs)
        .filter(|&duration| std::time::Instant::now().checked_add(duration).is_some())
        .ok_or_else(|| error.into())
}

fn parse_watch_ports(tokens: Vec<String>) -> Result<Vec<u16>, String> {
    if tokens.is_empty() {
        return Err("watch requires at least one port (e.g. sw watch :3000)".into());
    }
    let mut ports = Vec::new();
    for t in tokens {
        let token = t.strip_prefix(':').unwrap_or(t.as_str());
        match parse_port_token(token) {
            Some(expanded) => ports.extend(expanded),
            None => return Err(format!("invalid port token: {t}")),
        }
    }
    Ok(ports)
}

/// Parse `:3000` or inclusive range `3000-3010`.
fn parse_port_token(token: &str) -> Option<Vec<u16>> {
    if token.is_empty() {
        return None;
    }
    if let Some((start, end)) = token.split_once('-') {
        let start: u16 = start.parse().ok()?;
        let end: u16 = end.parse().ok()?;
        if start > end {
            return None;
        }
        return Some((start..=end).collect());
    }
    let port: u16 = token.parse().ok()?;
    Some(vec![port])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_single_port() {
        assert_eq!(parse_port_token("3000"), Some(vec![3000]));
    }

    #[test]
    fn parse_port_range_inclusive() {
        assert_eq!(parse_port_token("3000-3002"), Some(vec![3000, 3001, 3002]));
    }

    #[test]
    fn parse_invalid_range_returns_none() {
        assert_eq!(parse_port_token("3010-3000"), None);
        assert_eq!(parse_port_token(""), None);
    }

    #[test]
    fn empty_name_query_is_usage_error() {
        let err = resolve_target(None, vec![String::new()]).unwrap_err();
        assert!(
            err.contains("empty"),
            "usage error should mention an empty query, got {err}"
        );
    }

    #[test]
    fn whitespace_only_name_query_is_usage_error() {
        for query in [" ", "   ", "\t", "\n", " \t\n ", "\u{00A0}", "\u{3000}"] {
            let err = resolve_target(None, vec![query.into()]).unwrap_err();
            assert!(
                err.contains("empty") || err.contains("whitespace"),
                "query {query:?} should be a usage error, got {err}"
            );
        }
    }

    #[test]
    fn blank_name_with_port_is_usage_error() {
        let err = resolve_target(None, vec![String::new(), ":3000".into()]).unwrap_err();
        assert!(err.contains("empty") || err.contains("whitespace"), "{err}");
        assert!(
            err.contains(":3000"),
            "the port must be named so it is not dropped, got {err}"
        );
    }

    #[test]
    fn name_plus_blank_does_not_keep_the_name() {
        let err = resolve_target(None, vec!["node".into(), String::new()]).unwrap_err();
        assert!(err.contains("node"), "{err}");
        assert!(err.contains("empty") || err.contains("whitespace"), "{err}");
    }

    #[test]
    fn mixed_name_and_port_names_every_token() {
        let err = resolve_target(None, vec!["node".into(), ":3000".into()]).unwrap_err();
        assert!(err.contains("node") && err.contains(":3000"), "{err}");
        assert!(
            err.contains("only one process name"),
            "error should state the supported form, got {err}"
        );
    }

    #[test]
    fn multiple_names_name_every_token() {
        let err = resolve_target(None, vec!["node".into(), "python".into()]).unwrap_err();
        assert!(err.contains("node") && err.contains("python"), "{err}");
    }

    #[test]
    fn port_then_name_is_not_a_name_search() {
        let err = resolve_target(None, vec![":3000".into(), "python".into()]).unwrap_err();
        assert!(err.contains(":3000") && err.contains("python"), "{err}");
    }

    #[test]
    fn name_with_surrounding_spaces_is_not_blank() {
        assert_eq!(
            resolve_target(None, vec![" node ".into()]).unwrap(),
            Target::Name(" node ".into())
        );
    }
}
