use crate::clean::{
    apply_excludes, confidence_level, format_age, format_command_snippet, format_reasons_display,
    propose_leftovers, propose_leftovers_with_stale_policies, summarize, zombie_notices,
    CleanSummary, Reason, ZombieNotice,
};
use crate::commands::confirm::confirm;
use crate::commands::select::{confirm_or_pick, parse_selection, ParseHigh};
use crate::config::rules::{compile_clean_rules, CleanRuleDecision};
use crate::disk::collect_docker_disk_report;
use crate::json_output::{
    emit_json, CleanCandidateJson, CleanJson, CleanOrbstackReclaimJson, CleanSummaryJson,
    CleanZombieJson, ReclaimEstimateJson, ReclaimResultJson,
};
use crate::kill_flow::{execute_cli, ForcePrompt, PlannedKill};
use crate::memory::{
    collect_memory_report, estimate_reclaim, execute_reclaim, format_bytes, format_estimate,
    format_reclaim_result, LiveReclaimBackend, ReclaimEstimate, ReclaimResult,
};
use crate::process::list::list_processes_with_cpu;
use crate::process::plan::{plan_kills, print_dry_run};
use crate::process::ports::{listening_ports, merge_ports};
use crate::sanitize::sanitize_cli;
use crate::style;

pub fn run_clean(
    force: bool,
    exclude: &[String],
    dry_run: bool,
    json: bool,
    allow_other_users: bool,
    assume_yes: bool,
    explain_rules: bool,
) -> anyhow::Result<()> {
    let mut procs = list_processes_with_cpu();
    let ports = listening_ports().unwrap_or_default();
    merge_ports(&mut procs, &ports);
    let compiled_rules = match compile_clean_rules(&procs, allow_other_users) {
        Ok(rules) => rules,
        Err(error) => {
            eprintln!("{}", style::warn(sanitize_cli(&error)));
            eprintln!(
                "{}",
                style::warn("Fix the clean rule syntax; no processes were evaluated or killed.")
            );
            return crate::exit_code::finish(crate::exit_code::USAGE);
        }
    };
    let default_proposals = propose_leftovers(&procs, &ports);
    let ruled_proposals =
        propose_leftovers_with_stale_policies(&procs, &ports, &compiled_rules.stale_policies);
    let relevant_rule_pids = default_proposals
        .iter()
        .chain(ruled_proposals.iter())
        .map(|candidate| candidate.process.pid)
        .collect::<std::collections::HashSet<_>>();
    let mut rule_decisions = Vec::new();
    let mut proposals = Vec::new();
    for candidate in ruled_proposals {
        if let Some(decision) = compiled_rules.exclusions.get(&candidate.process.pid) {
            rule_decisions.push(decision.clone());
        } else {
            proposals.push(candidate);
        }
    }
    for decisions in compiled_rules.scalar_decisions.values() {
        for decision in decisions {
            if relevant_rule_pids.contains(&decision.pid) {
                rule_decisions.push(decision.clone());
            }
        }
    }
    rule_decisions.sort_by(|a, b| {
        a.pid
            .cmp(&b.pid)
            .then_with(|| a.action.cmp(&b.action))
            .then_with(|| a.source.cmp(&b.source))
    });
    rule_decisions.dedup();
    let excludes = crate::config::effective_clean_excludes(exclude);
    proposals = apply_excludes(proposals, &excludes);
    let notices = zombie_notices(&procs);

    let mut summary = summarize(&proposals);
    summary.zombies = notices.len();
    let (reclaim_estimate, disk_reclaimable) = orbstack_context();

    if json {
        let payload = build_clean_json(
            &proposals,
            &notices,
            &summary,
            &reclaim_estimate,
            disk_reclaimable,
            None,
            &rule_decisions,
        );
        return emit_json(&payload);
    }

    println!(
        "{}\n",
        style::header("Sweeper found possible leftovers (sorted by confidence):")
    );
    print_summary_lines(&summary, proposals.len(), reclaim_estimate.as_ref());

    for (i, c) in proposals.iter().enumerate() {
        print!("{}", format_numbered_candidate_block(i + 1, c));
    }
    print!("{}", format_zombie_notices(&notices));
    if explain_rules {
        print!("{}", format_clean_rule_decisions(&rule_decisions));
    }
    if proposals.is_empty() {
        return Ok(());
    }
    if dry_run {
        let roots: Vec<u32> = proposals.iter().map(|c| c.process.pid).collect();
        let planned = plan_kills(&procs, &roots, false, allow_other_users);
        print_dry_run(&planned, false);
        return Ok(());
    }
    let to_kill = select_clean_candidates(&proposals, assume_yes)?;
    if to_kill.is_empty() {
        println!("{}", style::warn("Cancelled."));
        return crate::exit_code::cancelled();
    }
    let planned: Vec<PlannedKill> = to_kill
        .iter()
        .map(|&idx| PlannedKill::new(proposals[idx].process.clone()))
        .collect();
    let outcomes = execute_cli(&planned, force, allow_other_users, ForcePrompt::Short)?;

    let reclaim_result = try_post_clean_reclaim(reclaim_estimate.as_ref(), assume_yes)?;
    if reclaim_result.is_some() || outcomes.iter().any(|o| o.is_success()) {
        print_recovered_summary(&outcomes, reclaim_result.as_ref(), disk_reclaimable);
    }
    crate::exit_code::finish_results(&outcomes)
}

fn orbstack_context() -> (Option<ReclaimEstimate>, Option<u64>) {
    let memory_report = collect_memory_report().ok();
    let estimate = memory_report.as_ref().and_then(estimate_reclaim);
    let disk_reclaimable = collect_docker_disk_report()
        .ok()
        .map(|report| report.reclaimable_bytes);
    (estimate, disk_reclaimable)
}

fn try_post_clean_reclaim(
    estimate: Option<&ReclaimEstimate>,
    assume_yes: bool,
) -> anyhow::Result<Option<ReclaimResult>> {
    let Some(est) = estimate else {
        return Ok(None);
    };
    if est.reclaimable_bytes == 0 {
        return Ok(None);
    }
    println!();
    println!(
        "{} {}",
        style::dim("OrbStack reclaim available:"),
        style::mem(format_estimate(est.reclaimable_bytes))
    );
    if !confirm(
        &format!(
            "Reclaim approximately {} of OrbStack VM memory?",
            format_estimate(est.reclaimable_bytes)
        ),
        assume_yes,
    )? {
        println!("{}", style::dim("Skipped OrbStack memory reclaim."));
        return Ok(None);
    }
    let backend = LiveReclaimBackend;
    let (_, result) = execute_reclaim(&backend, false)?;
    if let Some(result) = &result {
        print!("{}", format_reclaim_result(result));
    }
    Ok(result)
}

fn build_clean_json(
    proposals: &[crate::clean::CleanCandidate],
    notices: &[ZombieNotice],
    summary: &CleanSummary,
    reclaim_estimate: &Option<ReclaimEstimate>,
    disk_reclaimable: Option<u64>,
    reclaim_result: Option<&ReclaimResult>,
    rule_decisions: &[CleanRuleDecision],
) -> CleanJson {
    CleanJson {
        candidates: proposals
            .iter()
            .map(|c| CleanCandidateJson {
                pid: c.process.pid,
                name: c.process.name.clone(),
                ports: c.process.ports.clone(),
                memory_bytes: c.process.memory_bytes,
                reasons: format_reasons_display(c),
                confidence: confidence_level(c).into(),
                applied_rules: rule_decisions
                    .iter()
                    .filter(|decision| {
                        decision.pid == c.process.pid && !decision.action.starts_with("excluded")
                    })
                    .map(CleanRuleDecision::explanation)
                    .collect(),
            })
            .collect(),
        zombie_notices: notices
            .iter()
            .map(|z| CleanZombieJson {
                pid: z.pid,
                name: z.name.clone(),
                parent_pid: z.parent_pid,
                parent_name: z.parent_name.clone(),
                suggested_action: z.suggested_action.clone(),
            })
            .collect(),
        summary: CleanSummaryJson {
            stale_servers: summary.stale_servers,
            orphans: summary.orphans,
            zombies: summary.zombies,
            idle_listeners: summary.idle_listeners,
            listening: summary.listening,
            estimated_bytes: summary.estimated_bytes,
        },
        orbstack_reclaim: reclaim_estimate.as_ref().map(|e| CleanOrbstackReclaimJson {
            estimate: Some(ReclaimEstimateJson::from(e)),
            executed: reclaim_result.is_some(),
            result: reclaim_result.cloned().map(ReclaimResultJson::from),
        }),
        disk_reclaimable_bytes: disk_reclaimable,
        rule_decisions: rule_decisions
            .iter()
            .map(crate::json_output::CleanRuleDecisionJson::from)
            .collect(),
    }
}

fn print_recovered_summary(
    outcomes: &[crate::report::KillResult],
    reclaim: Option<&ReclaimResult>,
    disk_reclaimable: Option<u64>,
) {
    print!(
        "{}",
        format_recovered_summary(outcomes, reclaim, disk_reclaimable)
    );
}

pub fn format_recovered_summary(
    outcomes: &[crate::report::KillResult],
    reclaim: Option<&ReclaimResult>,
    disk_reclaimable: Option<u64>,
) -> String {
    use std::fmt::Write;
    let killed = outcomes.iter().filter(|o| o.is_success()).count();
    let process_memory = crate::report::freed_bytes_from_results(outcomes);
    let orbstack_memory = reclaim.map(|r| r.recovered_bytes).unwrap_or(0);
    if killed == 0 && orbstack_memory == 0 {
        return String::new();
    }
    let mut out = String::new();
    writeln!(out).unwrap();
    writeln!(out, "{}", style::header("Recovered")).unwrap();
    if process_memory > 0 {
        writeln!(
            out,
            "{:<14} {}",
            "Processes",
            style::mem(format_bytes(process_memory))
        )
        .unwrap();
    }
    if orbstack_memory > 0 {
        writeln!(
            out,
            "{:<14} {}",
            "Memory",
            style::mem(format_estimate(orbstack_memory))
        )
        .unwrap();
    }
    if let Some(disk) = disk_reclaimable {
        if disk > 0 {
            writeln!(
                out,
                "{:<14} {} {}",
                "Disk",
                style::mem(format_estimate(disk)),
                style::dim("(informational — run sw disk for prune options)")
            )
            .unwrap();
        }
    }
    out
}

fn print_summary_lines(
    summary: &CleanSummary,
    total: usize,
    reclaim_estimate: Option<&ReclaimEstimate>,
) {
    print!("{}", format_summary_lines(summary, total, reclaim_estimate));
}

pub fn format_summary_lines(
    summary: &CleanSummary,
    total: usize,
    reclaim_estimate: Option<&ReclaimEstimate>,
) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    if total == 0 {
        writeln!(out, "{} No leftover candidates right now.", style::dim("·")).unwrap();
        if summary.zombies > 0 {
            writeln!(
                out,
                "{} {} zombie process{} (not kill targets)",
                style::dim("·"),
                summary.zombies,
                if summary.zombies == 1 { "" } else { "es" }
            )
            .unwrap();
        }
        if let Some(est) = reclaim_estimate {
            if est.reclaimable_bytes > 0 {
                writeln!(
                    out,
                    "{} {}",
                    style::dim("OrbStack reclaim available:"),
                    style::mem(format_estimate(est.reclaimable_bytes))
                )
                .unwrap();
            }
        }
        return out;
    }
    writeln!(
        out,
        "{} {} candidate process{}",
        style::success("✓"),
        style::process_name(total),
        if total == 1 { "" } else { "es" }
    )
    .unwrap();
    if summary.stale_servers > 0 {
        writeln!(
            out,
            "{} {} stale dev server{}",
            style::success("✓"),
            summary.stale_servers,
            if summary.stale_servers == 1 { "" } else { "s" }
        )
        .unwrap();
    }
    if summary.orphans > 0 {
        writeln!(
            out,
            "{} {} orphan process{}",
            style::success("✓"),
            summary.orphans,
            if summary.orphans == 1 { "" } else { "es" }
        )
        .unwrap();
    }
    if summary.zombies > 0 {
        writeln!(
            out,
            "{} {} zombie process{} (not kill targets)",
            style::success("✓"),
            summary.zombies,
            if summary.zombies == 1 { "" } else { "es" }
        )
        .unwrap();
    }
    if summary.idle_listeners > 0 {
        writeln!(
            out,
            "{} {} idle listener{}",
            style::success("✓"),
            summary.idle_listeners,
            if summary.idle_listeners == 1 { "" } else { "s" }
        )
        .unwrap();
    }
    if summary.listening > 0 {
        writeln!(
            out,
            "{} {} listening on dev port{}",
            style::dim("·"),
            summary.listening,
            if summary.listening == 1 { "" } else { "s" }
        )
        .unwrap();
    }
    if summary.estimated_bytes > 0 {
        writeln!(
            out,
            "{} {}",
            style::dim("Estimated memory reclaim:"),
            style::mem(format_bytes(summary.estimated_bytes))
        )
        .unwrap();
    }
    if let Some(est) = reclaim_estimate {
        if est.reclaimable_bytes > 0 {
            writeln!(
                out,
                "{} {}",
                style::dim("OrbStack reclaim available:"),
                style::mem(format_estimate(est.reclaimable_bytes))
            )
            .unwrap();
        }
    }
    writeln!(out).unwrap();
    out
}

pub fn format_numbered_candidate_block(n: usize, c: &crate::clean::CleanCandidate) -> String {
    use std::fmt::Write;
    let mut out = format!("  {n}. ");
    write!(out, "{}", format_candidate_block(c).trim_start()).unwrap();
    out
}

pub fn format_clean_rule_decisions(decisions: &[CleanRuleDecision]) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    writeln!(out, "{}", style::header("Clean rule decisions")).unwrap();
    if decisions.is_empty() {
        writeln!(
            out,
            "  {}",
            style::dim("No user or project clean rules applied.")
        )
        .unwrap();
        return out;
    }
    for decision in decisions {
        let project = decision
            .project
            .as_deref()
            .map(|project| format!(" project {}", sanitize_cli(project)))
            .unwrap_or_default();
        writeln!(
            out,
            "  pid {} {}{}: {} {} from {}",
            decision.pid,
            sanitize_cli(&decision.process_name),
            project,
            sanitize_cli(&decision.action),
            sanitize_cli(&decision.detail),
            sanitize_cli(&decision.source)
        )
        .unwrap();
    }
    out
}

/// Parse 1-based comma-separated selection (e.g. `"1,3"`) into 0-based indices.
pub fn parse_clean_selection(input: &str, total: usize) -> Option<Vec<usize>> {
    parse_selection(input, total, ParseHigh::None)
}

fn select_clean_candidates(
    proposals: &[crate::clean::CleanCandidate],
    assume_yes: bool,
) -> anyhow::Result<Vec<usize>> {
    let total = proposals.len();
    if total == 0 {
        return Ok(Vec::new());
    }
    let high: Vec<usize> = proposals
        .iter()
        .enumerate()
        .filter(|(_, c)| confidence_level(c) == "high")
        .map(|(i, _)| i)
        .collect();
    let label = if total == 1 {
        "Kill 1 process?".to_string()
    } else {
        format!("Kill all {total} processes?")
    };
    let high = if high.is_empty() {
        ParseHigh::None
    } else {
        ParseHigh::Indices(&high)
    };
    Ok(confirm_or_pick(total, &label, high, assume_yes)?)
}

pub fn format_zombie_notices(notices: &[ZombieNotice]) -> String {
    use std::fmt::Write;
    if notices.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    writeln!(
        out,
        "{}",
        style::header("Zombies (already exited; not kill targets):")
    )
    .unwrap();
    for z in notices {
        writeln!(out, "  {}", sanitize_cli(&z.listing_line())).unwrap();
        writeln!(
            out,
            "    {} {}",
            style::dim("action:"),
            sanitize_cli(&z.suggested_action)
        )
        .unwrap();
    }
    writeln!(out).unwrap();
    out
}

pub fn format_candidate_block(c: &crate::clean::CleanCandidate) -> String {
    use std::fmt::Write;
    let p = &c.process;
    let age = format_age(p.run_time_secs);
    let confidence = confidence_level(c);
    let port_str = if p.ports.is_empty() {
        "-".to_string()
    } else {
        p.ports
            .iter()
            .map(|port| format!(":{port}"))
            .collect::<Vec<_>>()
            .join(",")
    };
    let stack = c.reasons.iter().find_map(Reason::stack_name).unwrap_or("-");
    let mut out = String::new();
    writeln!(
        out,
        "  {} {} {} {} {} {} {} {} {}",
        style::confidence_badge(confidence),
        style::process_name(sanitize_cli(&p.name)),
        style::dim("pid"),
        style::pid(p.pid),
        style::port(port_str),
        style::dim("age"),
        style::dim(age),
        style::dim("stack:"),
        style::dim(stack)
    )
    .unwrap();
    let reasons = format_reasons_display(c);
    writeln!(
        out,
        "         {} {}",
        style::dim("reasons:"),
        style::warn(reasons.join(", "))
    )
    .unwrap();
    if let Some(cmd) = format_command_snippet(p.command.as_deref()) {
        writeln!(out, "         {} {}", style::dim("cmd:"), style::dim(cmd)).unwrap();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clean::CleanSummary;
    use crate::memory::ReclaimEstimate;
    use crate::process::kill::KillOutcome;

    fn sample_estimate() -> ReclaimEstimate {
        ReclaimEstimate {
            vm_bytes: 18_400_000_000,
            container_total_bytes: 2_500_000_000,
            reclaimable_bytes: 14_200_000_000,
            page_cache_bytes: 9_000_000_000,
            filesystem_cache_bytes: 3_000_000_000,
            other_bytes: 2_200_000_000,
        }
    }

    #[test]
    fn summary_includes_orbstack_reclaim_hint() {
        let text = format_summary_lines(&CleanSummary::default(), 2, Some(&sample_estimate()));
        assert!(text.contains("OrbStack reclaim available"));
    }

    #[test]
    fn recovered_summary_includes_memory_and_disk() {
        let outcomes = vec![crate::report::KillResult::new(
            100_000_000,
            vec![3000],
            KillOutcome::Terminated,
        )];
        let reclaim = ReclaimResult {
            before_vm_bytes: 18_000_000_000,
            after_vm_bytes: 4_000_000_000,
            recovered_bytes: 14_000_000_000,
            success: true,
        };
        let text = format_recovered_summary(&outcomes, Some(&reclaim), Some(8_700_000_000));
        assert!(text.contains("Recovered"));
        assert!(text.contains("Memory"));
        assert!(text.contains("Disk"));
    }

    #[test]
    fn parse_clean_selection_all_indices() {
        assert_eq!(parse_clean_selection("1,3", 3), Some(vec![0, 2]));
    }

    #[test]
    fn parse_clean_selection_dedupes() {
        assert_eq!(parse_clean_selection("2,2,1", 2), Some(vec![0, 1]));
    }

    #[test]
    fn parse_clean_selection_quit() {
        assert_eq!(parse_clean_selection("q", 5), Some(vec![]));
    }

    #[test]
    fn parse_clean_selection_invalid() {
        assert_eq!(parse_clean_selection("0,1", 2), None);
        assert_eq!(parse_clean_selection("99", 2), None);
        assert_eq!(parse_clean_selection("nope", 2), None);
    }

    #[test]
    fn parse_clean_selection_empty_cancels() {
        assert_eq!(parse_clean_selection("", 2), Some(vec![]));
    }

    #[test]
    fn zombie_notice_names_parent_and_is_not_a_numbered_target() {
        let notice = ZombieNotice {
            pid: 900,
            name: "node".into(),
            parent_pid: 42,
            parent_name: "vite".into(),
            suggested_action: "This zombie ignores signals. Parent vite (pid 42) must reap it"
                .into(),
        };
        let text = format_zombie_notices(&[notice]);
        assert!(text.contains("not kill targets"));
        assert!(text.contains("node pid 900 parent vite (pid 42)"));
        assert!(text.contains("Parent vite (pid 42)"));
        assert!(text
            .lines()
            .all(|line| !line.trim_start().starts_with("1.")));
    }

    #[test]
    fn empty_candidate_summary_still_mentions_zombies() {
        let summary = CleanSummary {
            zombies: 1,
            ..CleanSummary::default()
        };
        let text = format_summary_lines(&summary, 0, None);
        assert!(text.contains("No leftover candidates"));
        assert!(text.contains("1 zombie process (not kill targets)"));
    }
}
