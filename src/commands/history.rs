use crate::history::{filter_entries, load_entries, parse_since_duration, HistoryEntry};
use crate::json_output::{emit_json, HistoryJson};
use crate::sanitize::sanitize_cli;
use crate::style;

pub struct HistoryOptions {
    pub last: bool,
    pub project: Option<String>,
    pub since: Option<String>,
    pub limit: Option<usize>,
    pub json: bool,
}

pub fn run_history(opts: HistoryOptions) -> anyhow::Result<()> {
    let since_secs =
        match opts.since.as_deref() {
            None => None,
            Some(s) => Some(parse_since_duration(s).ok_or_else(|| {
                anyhow::anyhow!("invalid --since duration (use e.g. 1h, 30m, 2d)")
            })?),
        };

    let limit = if opts.last { Some(1) } else { opts.limit };
    let entries = filter_entries(load_entries()?, opts.project.as_deref(), since_secs, limit);

    if opts.json {
        let rows: Vec<HistoryJson> = entries
            .into_iter()
            .map(|e| HistoryJson {
                time: e.time,
                pid: e.pid,
                name: e.name,
                ports: e.ports,
                signal: format!("{:?}", e.signal).to_lowercase(),
                result: e.result,
                project: e.project,
            })
            .collect();
        return emit_json(&rows);
    }

    if entries.is_empty() {
        println!("{}", style::warn("No history yet."));
        return Ok(());
    }
    for e in entries {
        print_entry(&e);
    }
    Ok(())
}

fn print_entry(e: &HistoryEntry) {
    println!("{}", format_entry(e));
}

fn format_entry(e: &HistoryEntry) -> String {
    let project = e
        .project
        .as_deref()
        .map(|p| format!("  project:{}", sanitize_cli(p)))
        .unwrap_or_default();
    format!(
        "{}  {}  {} {}  {} {:?}{}",
        style::dim(&e.time),
        style::process_name(sanitize_cli(&e.name)),
        style::dim("PID"),
        style::pid(e.pid),
        style::dim("ports"),
        e.ports,
        style::dim(project)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::KillSignal;

    #[test]
    fn history_line_replaces_clear_screen_in_name_and_project() {
        std::env::set_var("NO_COLOR", "1");
        let entry = HistoryEntry::with_project(
            7,
            "\u{1b}[2J",
            vec![3000],
            KillSignal::Term,
            "terminated",
            Some("\u{1b}[2J".into()),
        );
        let line = format_entry(&entry);
        assert!(!line.contains('\u{1b}'));
        assert!(line.contains("?[2J"));
        assert!(line.contains("project:?[2J"));
    }
}
