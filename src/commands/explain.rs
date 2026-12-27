use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use crate::clean::{
    apply_excludes, confidence_level, format_reasons_display,
    propose_leftovers_with_stale_policies, CleanCandidate,
};
use crate::config::rules::compile_clean_rules;
use crate::json_output::{
    emit_json, ExplainCleanJson, ExplainJson, ExplainProcessJson, ExplainProcessRefJson,
    ExplainProjectJson, ExplainSafetyJson,
};
use crate::memory::format_bytes;
use crate::process::guard::{guard_kill, KillGuard};
use crate::process::list::list_processes_with_cpu;
use crate::process::ports::{listening_ports, merge_ports};
use crate::process::protect::is_protected;
use crate::process::ProcessInfo;
use crate::project::metadata::{enrich_project_path, infer_dev_script};
use crate::project::session::infer_session_label;
use crate::project::{
    find_projects_by_name, group_projects, infer_project, infer_project_metadata, ProjectGroup,
};
use crate::sanitize::sanitize_cli;
use crate::style;

#[derive(Debug, Clone, PartialEq, Eq)]
enum ExplainQuery {
    Pid(u32),
    Port(u16),
    Project(String),
}

impl ExplainQuery {
    fn kind(&self) -> &'static str {
        match self {
            Self::Pid(_) => "pid",
            Self::Port(_) => "port",
            Self::Project(_) => "project",
        }
    }
}

fn parse_query(target: &str) -> Result<ExplainQuery, String> {
    if let Some(port) = target.strip_prefix(':') {
        if port.is_empty() || !port.chars().all(|c| c.is_ascii_digit()) {
            return Err(format!("invalid port target '{target}' (use :3000)"));
        }
        let port = port
            .parse::<u16>()
            .map_err(|_| format!("invalid port target '{target}' (use :3000)"))?;
        return Ok(ExplainQuery::Port(port));
    }
    if !target.is_empty() && target.chars().all(|c| c.is_ascii_digit()) {
        let pid = target
            .parse::<u32>()
            .map_err(|_| format!("invalid pid target '{target}'"))?;
        return Ok(ExplainQuery::Pid(pid));
    }
    if target.trim().is_empty() {
        return Err("explain target must not be empty".into());
    }
    Ok(ExplainQuery::Project(target.to_string()))
}

pub fn run_explain(target: &str, json: bool, allow_other_users: bool) -> anyhow::Result<()> {
    let query = match parse_query(target) {
        Ok(query) => query,
        Err(err) => {
            eprintln!("{}", style::warn(err));
            return crate::exit_code::finish(crate::exit_code::USAGE);
        }
    };

    let mut procs = list_processes_with_cpu();
    let ports = listening_ports().map_err(|err| {
        anyhow::anyhow!("port lookup unavailable; cannot explain targets accurately: {err}")
    })?;
    merge_ports(&mut procs, &ports);
    let groups = group_projects(&procs);

    let (selected, project_group): (Vec<ProcessInfo>, Option<&ProjectGroup>) = match &query {
        ExplainQuery::Pid(pid) => {
            let selected = procs
                .iter()
                .find(|p| p.pid == *pid)
                .cloned()
                .into_iter()
                .collect();
            (selected, None)
        }
        ExplainQuery::Port(port) => {
            let selected = procs
                .iter()
                .filter(|p| p.ports.contains(port))
                .cloned()
                .collect();
            (selected, None)
        }
        ExplainQuery::Project(name) => {
            let hits = find_projects_by_name(&groups, name);
            if hits.len() > 1 {
                eprintln!(
                    "{}",
                    style::warn(format!(
                        "Multiple projects match '{}'; be more specific:",
                        sanitize_cli(name)
                    ))
                );
                for group in hits {
                    eprintln!(
                        "  {}  {}",
                        sanitize_cli(&group.name),
                        sanitize_cli(&group.path)
                    );
                }
                return crate::exit_code::no_match();
            }
            match hits.first().copied() {
                Some(group) => (group.processes.clone(), Some(group)),
                None => (Vec::new(), None),
            }
        }
    };

    if selected.is_empty() {
        eprintln!(
            "{}",
            style::warn(format!(
                "No process or project matching '{}'",
                sanitize_cli(target)
            ))
        );
        return crate::exit_code::no_match();
    }

    let compiled_rules = match compile_clean_rules(&selected, allow_other_users) {
        Ok(rules) => rules,
        Err(error) => {
            eprintln!("{}", style::warn(sanitize_cli(&error)));
            return crate::exit_code::finish(crate::exit_code::USAGE);
        }
    };
    let excludes = crate::config::effective_clean_excludes(&[]);
    let candidates = apply_excludes(
        propose_leftovers_with_stale_policies(&procs, &ports, &compiled_rules.stale_policies)
            .into_iter()
            .filter(|candidate| {
                !compiled_rules
                    .exclusions
                    .contains_key(&candidate.process.pid)
            })
            .collect(),
        &excludes,
    );
    let guard = KillGuard::live(allow_other_users);
    let payload = build_payload(
        target,
        query.kind(),
        &selected,
        project_group,
        &procs,
        &candidates,
        &guard,
    );

    if json {
        return emit_json(&payload);
    }

    if let Some(project) = payload.project.as_ref() {
        println!("{}", format_project_heading(project));
    }
    for process in &payload.processes {
        println!("{}", format_process_explanation(process));
    }
    Ok(())
}

fn build_payload(
    target: &str,
    kind: &str,
    selected: &[ProcessInfo],
    project_group: Option<&ProjectGroup>,
    all: &[ProcessInfo],
    candidates: &[CleanCandidate],
    guard: &KillGuard,
) -> ExplainJson {
    let by_pid: HashMap<u32, &ProcessInfo> = all.iter().map(|p| (p.pid, p)).collect();
    let clean_by_pid: HashMap<u32, &CleanCandidate> =
        candidates.iter().map(|c| (c.process.pid, c)).collect();
    ExplainJson {
        query: target.to_string(),
        kind: kind.to_string(),
        project: project_group.map(project_group_json),
        processes: selected
            .iter()
            .map(|p| process_payload(p, &by_pid, &clean_by_pid, guard))
            .collect(),
    }
}

fn project_group_json(group: &ProjectGroup) -> ExplainProjectJson {
    ExplainProjectJson {
        name: group.name.clone(),
        path: group.path.clone(),
        workspace_root: group.workspace_root.clone(),
        package_name: group.package_name.clone(),
        session_label: group.session_label.clone(),
        git_branch: group.git_branch.clone(),
        compose_project: group.compose_project.clone(),
        dev_script: group.dev_script.clone(),
    }
}

fn process_project_json(
    p: &ProcessInfo,
    by_pid: &HashMap<u32, &ProcessInfo>,
) -> Option<ExplainProjectJson> {
    let (name, path) = infer_project(p)?;
    let meta = infer_project_metadata(p);
    let (git_branch, compose_project) = enrich_project_path(&path);
    Some(ExplainProjectJson {
        name,
        path,
        workspace_root: meta.workspace_root,
        package_name: meta.package_name,
        session_label: infer_session_label(p, by_pid),
        git_branch,
        compose_project,
        dev_script: infer_dev_script(p.command.as_deref()),
    })
}

fn process_payload(
    p: &ProcessInfo,
    by_pid: &HashMap<u32, &ProcessInfo>,
    clean_by_pid: &HashMap<u32, &CleanCandidate>,
    guard: &KillGuard,
) -> ExplainProcessJson {
    let owner = guard.owner(p.pid);
    let blocker = guard_kill(p.pid, &p.name, owner, guard);
    ExplainProcessJson {
        pid: p.pid,
        ppid: p.ppid,
        name: p.name.clone(),
        command: p.command.clone(),
        cwd: p.cwd.clone(),
        cpu: p.cpu,
        memory_bytes: p.memory_bytes,
        age_secs: explain_age_secs(p),
        ports: p.ports.clone(),
        parent_chain: parent_chain(p, by_pid),
        project: process_project_json(p, by_pid),
        safety: ExplainSafetyJson {
            protected: is_protected(&p.name),
            owner_uid: owner,
            owned_by_current_user: owner.map(|uid| uid == guard.current_uid),
            kill_blocker: blocker.map(|reason| reason.to_string()),
        },
        clean: clean_by_pid.get(&p.pid).map(|candidate| ExplainCleanJson {
            confidence: confidence_level(candidate).to_string(),
            reasons: format_reasons_display(candidate),
        }),
    }
}

fn format_explain_age(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86_400 {
        let minutes = (secs % 3600) / 60;
        if minutes == 0 {
            format!("{}h", secs / 3600)
        } else {
            format!("{}h {}m", secs / 3600, minutes)
        }
    } else {
        format!("{}d {}h", secs / 86_400, (secs % 86_400) / 3600)
    }
}

fn explain_age_secs(p: &ProcessInfo) -> Option<u64> {
    if p.start_time == 0 {
        None
    } else {
        Some(p.run_time_secs)
    }
}

fn parent_chain(
    p: &ProcessInfo,
    by_pid: &HashMap<u32, &ProcessInfo>,
) -> Vec<ExplainProcessRefJson> {
    let mut chain = Vec::new();
    let mut current = p.ppid;
    let mut seen = HashSet::from([p.pid]);
    while current != 0 && seen.insert(current) && chain.len() < 8 {
        let Some(parent) = by_pid.get(&current) else {
            break;
        };
        chain.push(ExplainProcessRefJson {
            pid: parent.pid,
            name: parent.name.clone(),
        });
        current = parent.ppid;
    }
    chain
}

fn format_project_heading(project: &ExplainProjectJson) -> String {
    format!(
        "{} {}  {}\n",
        style::header("Project"),
        style::process_name(sanitize_cli(&project.name)),
        style::dim(sanitize_cli(&project.path))
    )
}

pub fn format_process_explanation(process: &ExplainProcessJson) -> String {
    let mut out = String::new();
    writeln!(
        out,
        "{} {} {}",
        style::process_name(sanitize_cli(&process.name)),
        style::dim("pid"),
        style::pid(process.pid)
    )
    .unwrap();
    if let Some(command) = process.command.as_deref() {
        field(&mut out, "command", &sanitize_cli(command));
    }
    if let Some(cwd) = process.cwd.as_deref() {
        field(&mut out, "cwd", &sanitize_cli(cwd));
    }
    if let Some(project) = process.project.as_ref() {
        let mut details = format!(
            "{} ({})",
            sanitize_cli(&project.name),
            sanitize_cli(&project.path)
        );
        if let Some(workspace) = project.workspace_root.as_deref() {
            write!(details, ", workspace: {}", sanitize_cli(workspace)).unwrap();
        }
        if let Some(package) = project.package_name.as_deref() {
            write!(details, ", package: {}", sanitize_cli(package)).unwrap();
        }
        if let Some(session) = project.session_label.as_deref() {
            write!(details, ", session: {}", sanitize_cli(session)).unwrap();
        }
        field(&mut out, "project", &details);
    }
    if process.parent_chain.is_empty() {
        field(
            &mut out,
            "parent",
            &format!("missing or unavailable (pid {})", process.ppid),
        );
    } else {
        let chain = process
            .parent_chain
            .iter()
            .map(|p| format!("{} pid {}", sanitize_cli(&p.name), p.pid))
            .collect::<Vec<_>>()
            .join(" <- ");
        field(&mut out, "parent", &chain);
    }
    let ports = if process.ports.is_empty() {
        "-".into()
    } else {
        process
            .ports
            .iter()
            .map(|port| format!(":{port}"))
            .collect::<Vec<_>>()
            .join(",")
    };
    field(&mut out, "ports", &ports);
    writeln!(
        out,
        "  {} {}   {} {}   {} {}",
        style::dim("cpu"),
        style::cpu(process.cpu),
        style::dim("memory"),
        style::mem(format_bytes(process.memory_bytes)),
        style::dim("age"),
        style::dim(
            process
                .age_secs
                .map(format_explain_age)
                .unwrap_or_else(|| "-".into())
        )
    )
    .unwrap();
    field(&mut out, "safety", &safety_text(&process.safety));
    if let Some(clean) = process.clean.as_ref() {
        field(
            &mut out,
            "clean",
            &format!(
                "{} confidence: {}",
                clean.confidence,
                clean.reasons.join(", ")
            ),
        );
    } else {
        field(&mut out, "clean", "not a current clean candidate");
    }
    out
}

fn field(out: &mut String, label: &str, value: &str) {
    writeln!(out, "  {:<8} {}", style::dim(label.to_string()), value).unwrap();
}

fn safety_text(safety: &ExplainSafetyJson) -> String {
    let protected = if safety.protected {
        "protected"
    } else {
        "not protected"
    };
    let ownership = match safety.owned_by_current_user {
        Some(true) => "owned by current user".to_string(),
        Some(false) => match safety.owner_uid {
            Some(uid) => format!("owned by another user (uid {uid})"),
            None => "owned by another user".into(),
        },
        None => "owner unknown".into(),
    };
    let blocker = safety
        .kill_blocker
        .as_deref()
        .map(|reason| format!(", kill blocked: {reason}"))
        .unwrap_or_default();
    format!("{protected}, {ownership}{blocker}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clean::Reason;
    use crate::process::guard::SkipReason;
    use std::collections::HashSet;

    fn proc(pid: u32, ppid: u32, name: &str) -> ProcessInfo {
        ProcessInfo {
            pid,
            ppid,
            name: name.into(),
            cpu: 1.5,
            memory_bytes: 19 * 1024 * 1024,
            ports: vec![3000],
            argv: vec!["node".into(), "server.js".into()],
            command: Some("node server.js".into()),
            cwd: Some("/tmp/app".into()),
            run_time_secs: 5 * 3600,
            start_time: 1,
            is_zombie: false,
        }
    }

    #[test]
    fn parses_pid_port_and_project_targets() {
        assert_eq!(parse_query("4812"), Ok(ExplainQuery::Pid(4812)));
        assert_eq!(parse_query(":3000"), Ok(ExplainQuery::Port(3000)));
        assert_eq!(
            parse_query("my-app"),
            Ok(ExplainQuery::Project("my-app".into()))
        );
        assert!(parse_query(":notaport").is_err());
        assert!(parse_query("").is_err());
    }

    #[test]
    fn unknown_start_time_omits_age() {
        let mut p = proc(100, 10, "node");
        p.start_time = 0;
        assert_eq!(explain_age_secs(&p), None);
        p.start_time = 1;
        assert_eq!(explain_age_secs(&p), Some(p.run_time_secs));
    }

    #[test]
    fn parent_chain_follows_snapshot_order() {
        let child = proc(100, 10, "node");
        let parent = proc(10, 1, "zsh");
        let root = proc(1, 0, "launchd");
        let by_pid: HashMap<u32, &ProcessInfo> = [(10, &parent), (1, &root)].into_iter().collect();
        let chain = parent_chain(&child, &by_pid);
        assert_eq!(chain.len(), 2);
        assert_eq!(chain[0].name, "zsh");
        assert_eq!(chain[1].name, "launchd");
    }

    #[test]
    fn process_payload_includes_safety_project_and_clean() {
        let child = proc(100, 10, "node");
        let parent = proc(10, 1, "zsh");
        let by_pid: HashMap<u32, &ProcessInfo> = [(10, &parent)].into_iter().collect();
        let candidate = CleanCandidate {
            process: child.clone(),
            reasons: vec![Reason::StaleServer, Reason::Listening],
        };
        let clean_by_pid: HashMap<u32, &CleanCandidate> = [(100, &candidate)].into_iter().collect();
        let guard = KillGuard::new(
            999,
            HashSet::new(),
            1000,
            false,
            HashMap::from([(100, 1000)]),
        );
        let payload = process_payload(&child, &by_pid, &clean_by_pid, &guard);
        assert_eq!(payload.clean.as_ref().unwrap().confidence, "high");
        assert_eq!(payload.safety.owned_by_current_user, Some(true));
        assert!(payload.safety.kill_blocker.is_none());
        assert_eq!(payload.parent_chain[0].name, "zsh");
    }

    #[test]
    fn process_payload_reports_other_user_blocker() {
        let child = proc(100, 10, "node");
        let by_pid = HashMap::new();
        let clean_by_pid = HashMap::new();
        let guard = KillGuard::new(999, HashSet::new(), 1000, false, HashMap::from([(100, 0)]));
        let payload = process_payload(&child, &by_pid, &clean_by_pid, &guard);
        assert_eq!(payload.safety.owned_by_current_user, Some(false));
        assert_eq!(
            payload.safety.kill_blocker,
            Some(SkipReason::OtherUser.to_string())
        );
    }

    #[test]
    fn explain_age_includes_hours_and_minutes() {
        assert_eq!(format_explain_age(5 * 3600 + 12 * 60), "5h 12m");
        assert_eq!(format_explain_age(42 * 60), "42m");
        assert_eq!(format_explain_age(2 * 86_400 + 3 * 3600), "2d 3h");
    }

    #[test]
    fn text_output_includes_kill_review_context() {
        std::env::set_var("NO_COLOR", "1");
        let process = ExplainProcessJson {
            pid: 4812,
            ppid: 4301,
            name: "node".into(),
            command: Some("node vite --port 3000".into()),
            cwd: Some("/work/app".into()),
            cpu: 0.2,
            memory_bytes: 210 * 1024 * 1024,
            age_secs: Some(5 * 3600),
            ports: vec![3000],
            parent_chain: vec![ExplainProcessRefJson {
                pid: 4301,
                name: "zsh".into(),
            }],
            project: Some(ExplainProjectJson {
                name: "app".into(),
                path: "/work/app".into(),
                workspace_root: None,
                package_name: None,
                session_label: None,
                git_branch: None,
                compose_project: None,
                dev_script: None,
            }),
            safety: ExplainSafetyJson {
                protected: false,
                owner_uid: Some(1000),
                owned_by_current_user: Some(true),
                kill_blocker: None,
            },
            clean: Some(ExplainCleanJson {
                confidence: "high".into(),
                reasons: vec!["stale-server (5h on :3000)".into()],
            }),
        };
        let text = format_process_explanation(&process);
        for expected in [
            "node pid 4812",
            "command",
            "cwd",
            "project",
            "zsh pid 4301",
            ":3000",
            "210 MB",
            "not protected, owned by current user",
            "high confidence: stale-server (5h on :3000)",
        ] {
            assert!(text.contains(expected), "missing {expected} in\n{text}");
        }
    }

    #[test]
    fn text_output_sanitizes_process_fields() {
        std::env::set_var("NO_COLOR", "1");
        let process = ExplainProcessJson {
            pid: 1,
            ppid: 0,
            name: "\u{1b}[2J".into(),
            command: Some("run \u{1b}[2J".into()),
            cwd: Some("/tmp/\u{1b}[2J".into()),
            cpu: 0.0,
            memory_bytes: 0,
            age_secs: Some(0),
            ports: vec![],
            parent_chain: vec![],
            project: None,
            safety: ExplainSafetyJson {
                protected: false,
                owner_uid: None,
                owned_by_current_user: None,
                kill_blocker: None,
            },
            clean: None,
        };
        let text = format_process_explanation(&process);
        assert!(!text.contains('\u{1b}'), "{text:?}");
        assert!(text.contains("?[2J"), "{text:?}");
    }
}
