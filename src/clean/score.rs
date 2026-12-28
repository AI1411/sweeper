use super::*;

/// Sort clean candidates by confidence (high first), then score, then name/pid.
pub fn compare_candidates(a: &CleanCandidate, b: &CleanCandidate) -> std::cmp::Ordering {
    confidence_rank(confidence_level(b))
        .cmp(&confidence_rank(confidence_level(a)))
        .then_with(|| score_candidate(b).cmp(&score_candidate(a)))
        .then_with(|| a.process.name.cmp(&b.process.name))
        .then_with(|| a.process.pid.cmp(&b.process.pid))
}

fn confidence_rank(level: &str) -> u8 {
    match level {
        "high" => 3,
        "medium" => 2,
        _ => 1,
    }
}

/// An exited process still waiting to be reaped. Shown as information, not a kill target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZombieNotice {
    pub pid: u32,
    pub name: String,
    pub parent_pid: u32,
    pub parent_name: String,
    /// Names the parent process that has to reap this zombie.
    pub suggested_action: String,
}

impl ZombieNotice {
    /// One informational line: process, parent pid, and parent name.
    pub fn listing_line(&self) -> String {
        format!(
            "{} pid {} parent {} (pid {})",
            self.name, self.pid, self.parent_name, self.parent_pid
        )
    }
}

pub fn summarize(candidates: &[CleanCandidate]) -> CleanSummary {
    let mut summary = CleanSummary::default();
    for c in candidates {
        summary.estimated_bytes += c.process.memory_bytes;
        let mut saw_stale = false;
        let mut saw_orphan = false;
        let mut saw_zombie = false;
        let mut saw_idle = false;
        let mut saw_listening = false;
        for reason in &c.reasons {
            match reason {
                Reason::StaleServer => saw_stale = true,
                Reason::OrphanPpid | Reason::OrphanParent | Reason::OrphanParentDefunct => {
                    saw_orphan = true;
                }
                Reason::Zombie => saw_zombie = true,
                Reason::IdleListener => saw_idle = true,
                Reason::Listening => saw_listening = true,
                Reason::Stack(_) | Reason::Name(_) | Reason::CwdNodeModules | Reason::DevPort => {}
            }
        }
        if saw_stale {
            summary.stale_servers += 1;
        }
        if saw_orphan {
            summary.orphans += 1;
        }
        if saw_zombie {
            summary.zombies += 1;
        }
        if saw_idle {
            summary.idle_listeners += 1;
        }
        if saw_listening {
            summary.listening += 1;
        }
    }
    summary
}

pub fn score_candidate(c: &CleanCandidate) -> u32 {
    let mut score = 0;
    for reason in &c.reasons {
        score += match reason {
            Reason::OrphanParent | Reason::OrphanParentDefunct => 80,
            // Under the medium cutoff (30) so this tag alone stays low confidence.
            Reason::OrphanPpid => 20,
            Reason::StaleServer => 60,
            Reason::IdleListener => 50,
            Reason::Listening => 20,
            Reason::DevPort => 15,
            Reason::Stack(_) | Reason::Name(_) | Reason::CwdNodeModules | Reason::Zombie => 0,
        };
    }
    score
}

/// Confidence hint for CLI display derived from `score_candidate`.
pub fn confidence_level(c: &CleanCandidate) -> &'static str {
    match score_candidate(c) {
        60.. => "high",
        30..60 => "medium",
        0..30 => "low",
    }
}
