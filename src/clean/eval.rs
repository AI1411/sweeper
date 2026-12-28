use super::*;

use crate::config::effective_clean_excludes;
use crate::config::rules::{compile_clean_rules, CleanRuleDecision};

/// Rule-aware clean proposals plus the decisions that shaped them.
pub struct CleanEvaluation {
    pub proposals: Vec<CleanCandidate>,
    pub rule_decisions: Vec<CleanRuleDecision>,
}

/// Compile project clean rules for `procs` and produce rule-aware proposals.
///
/// Single evaluation path shared by `sw clean`, `sw explain` and the TUI so
/// every surface honors the same exclusions and stale policies.
pub fn evaluate_clean(
    procs: &[ProcessInfo],
    listening: &[(u16, u32)],
    cli_excludes: &[String],
    allow_other_users: bool,
) -> Result<CleanEvaluation, String> {
    evaluate_clean_scoped(procs, listening, cli_excludes, allow_other_users, procs)
}

/// Like [`evaluate_clean`], but compiles project rules only for `rule_scope`.
///
/// Evaluation still covers every process in `procs` (orphan detection needs the
/// full table); scoping keeps unrelated projects' broken configs from failing
/// single-target views such as `sw explain`.
pub fn evaluate_clean_scoped(
    procs: &[ProcessInfo],
    listening: &[(u16, u32)],
    cli_excludes: &[String],
    allow_other_users: bool,
    rule_scope: &[ProcessInfo],
) -> Result<CleanEvaluation, String> {
    let compiled_rules = compile_clean_rules(rule_scope, allow_other_users)?;
    let default_proposals = propose_leftovers(procs, listening);
    let ruled_proposals =
        propose_leftovers_with_stale_policies(procs, listening, &compiled_rules.stale_policies);
    let relevant_rule_pids = default_proposals
        .iter()
        .chain(ruled_proposals.iter())
        .map(|candidate| candidate.process.pid)
        .collect::<HashSet<_>>();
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
    let excludes = effective_clean_excludes(cli_excludes);
    let proposals = apply_excludes(proposals, &excludes);
    Ok(CleanEvaluation {
        proposals,
        rule_decisions,
    })
}
