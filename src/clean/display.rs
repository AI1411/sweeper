use super::*;

pub fn format_reasons_display(c: &CleanCandidate) -> Vec<String> {
    c.reasons
        .iter()
        .map(|tag| format_reason_tag(tag, &c.process))
        .collect()
}

/// Truncate a command line for CLI display (default max 40 chars) and replace
/// terminal controls.
pub fn format_command_snippet(command: Option<&str>) -> Option<String> {
    const MAX: usize = 40;
    command.map(|cmd| {
        let cmd = sanitize_cli(cmd);
        if cmd.len() <= MAX {
            cmd
        } else {
            format!("{}…", cmd.chars().take(MAX).collect::<String>())
        }
    })
}

pub fn format_age(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else {
        format!("{}h", secs / 3600)
    }
}

fn format_reason_tag(tag: &Reason, p: &ProcessInfo) -> String {
    match tag {
        Reason::StaleServer => {
            let age = format_age(p.run_time_secs);
            match p.ports.first() {
                Some(port) => format!("stale-server ({age} on :{port})"),
                None => format!("stale-server ({age})"),
            }
        }
        Reason::IdleListener => format!(
            "idle-listener ({}m, CPU {:.1}%)",
            p.run_time_secs / 60,
            p.cpu
        ),
        Reason::OrphanParent => format!("orphan-parent (ppid {} missing)", p.ppid),
        Reason::OrphanParentDefunct => format!("orphan-parent (ppid {} defunct)", p.ppid),
        Reason::OrphanPpid => "orphan-ppid (launchd)".into(),
        Reason::Stack(_)
        | Reason::Name(_)
        | Reason::CwdNodeModules
        | Reason::Zombie
        | Reason::Listening
        | Reason::DevPort => tag.to_string(),
    }
}
