use std::io::{self, BufRead, Write};

use crate::commands::confirm::confirm_read;
use crate::memory::format_bytes;
use crate::process::list::{name_match_reason, NameMatchReason};
use crate::process::ProcessInfo;
use crate::sanitize::sanitize_cli;
use crate::style;

/// How `high` / `h` is resolved in [`parse_selection`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseHigh<'a> {
    /// Keyword `high` is invalid.
    None,
    /// 0-based indices of high-confidence rows.
    Indices(&'a [usize]),
}

/// Parse a 1-based selection string into 0-based indices.
///
/// `Some(vec![])` is cancel. `None` is invalid input.
pub fn parse_selection(input: &str, total: usize, high: ParseHigh<'_>) -> Option<Vec<usize>> {
    let trimmed = input.trim();
    let key = trimmed.to_ascii_lowercase();
    match key.as_str() {
        "" | "q" | "quit" | "n" | "no" => return Some(Vec::new()),
        "all" | "a" | "*" => return Some((0..total).collect()),
        "high" | "h" => {
            return match high {
                ParseHigh::Indices(idx) => {
                    let mut v: Vec<usize> = idx.iter().copied().filter(|&i| i < total).collect();
                    v.sort_unstable();
                    v.dedup();
                    Some(v)
                }
                ParseHigh::None => None,
            };
        }
        _ => {}
    }

    let normalized = trimmed.replace(',', " ");
    let mut indices = Vec::new();
    for part in normalized.split_whitespace() {
        for idx in parse_part(part, total)? {
            if !indices.contains(&idx) {
                indices.push(idx);
            }
        }
    }
    if indices.is_empty() {
        return None;
    }
    indices.sort_unstable();
    Some(indices)
}

fn parse_part(part: &str, total: usize) -> Option<Vec<usize>> {
    if let Some((start, end)) = part.split_once('-') {
        let start: usize = start.parse().ok()?;
        let end: usize = end.parse().ok()?;
        if start == 0 || end == 0 || start > end || end > total {
            return None;
        }
        return Some((start - 1..=end - 1).collect());
    }
    let n: usize = part.parse().ok()?;
    if n == 0 || n > total {
        return None;
    }
    Some(vec![n - 1])
}

/// Confirm all, or pick a subset with the shared selection grammar.
pub fn confirm_or_pick(
    total: usize,
    all_question: &str,
    high: ParseHigh<'_>,
    assume_yes: bool,
) -> io::Result<Vec<usize>> {
    let stdin = io::stdin();
    let is_terminal = std::io::IsTerminal::is_terminal(&stdin);
    let mut reader = stdin.lock();
    confirm_or_pick_from(
        total,
        all_question,
        high,
        assume_yes,
        is_terminal,
        &mut reader,
    )
}

/// Same selection as [`confirm_or_pick`], reading `reader` instead of the process stdin.
pub fn confirm_or_pick_from(
    total: usize,
    all_question: &str,
    high: ParseHigh<'_>,
    assume_yes: bool,
    is_terminal: bool,
    reader: &mut dyn BufRead,
) -> io::Result<Vec<usize>> {
    if total == 0 {
        return Ok(Vec::new());
    }
    if confirm_read(all_question, assume_yes, is_terminal, reader)? {
        return Ok((0..total).collect());
    }
    if total == 1 {
        return Ok(Vec::new());
    }
    if !is_terminal {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            crate::commands::confirm::NON_TTY_CONFIRM_MSG,
        ));
    }
    let hint = match high {
        ParseHigh::Indices(idx) if !idx.is_empty() => {
            format!("Kill which? (1-{total}, 1-3, all, high, q)")
        }
        _ => format!("Kill which? (1-{total}, 1-3, all, q)"),
    };
    print!("{} {} ", hint, style::dim("[1,2,...]"));
    io::stdout().flush()?;
    let mut buf = String::new();
    reader.read_line(&mut buf)?;
    match parse_selection(&buf, total, high) {
        Some(indices) => Ok(indices),
        None => {
            println!("{}", style::warn("Invalid selection."));
            Ok(Vec::new())
        }
    }
}

/// Print `prompt` with the selection hint, read one line, and parse it.
///
/// Invalid input prints a warning and returns `None` so callers can tell it
/// apart from an explicit cancel (`Some(vec![])`).
pub fn prompt_selection(
    prompt: &str,
    total: usize,
    high: ParseHigh<'_>,
    reader: &mut dyn BufRead,
) -> io::Result<Option<Vec<usize>>> {
    print!("{} {} ", prompt, style::dim("[1,2,...]"));
    io::stdout().flush()?;
    let mut buf = String::new();
    reader.read_line(&mut buf)?;
    match parse_selection(&buf, total, high) {
        Some(indices) => Ok(Some(indices)),
        None => {
            println!("{}", style::warn("Invalid selection."));
            Ok(None)
        }
    }
}

pub fn format_process_header() -> String {
    format!(
        "     {}  {}  {}  {}  {}  {}",
        style::header(pad("PID", 6)),
        style::header(pad("PROCESS", 12)),
        style::header(pad("PORT", 12)),
        style::header(pad("PROJECT", 14)),
        style::header("CPU"),
        style::header("MEM")
    )
}

pub fn format_process_row(n: usize, p: &ProcessInfo) -> String {
    let ports = format_ports(&p.ports);
    let project = crate::project::infer_project(p)
        .map(|(name, _)| sanitize_cli(&name))
        .unwrap_or_else(|| "-".into());
    format!(
        "{:>3}. {}  {}  {}  {}  {}  {}",
        n,
        style::pid(pad(&p.pid.to_string(), 6)),
        style::process_name(pad_trunc(&sanitize_cli(&p.name), 12)),
        style::port(pad_trunc(&ports, 12)),
        style::dim(pad_trunc(&project, 14)),
        style::cpu(p.cpu),
        style::mem(format_bytes(p.memory_bytes))
    )
}

pub fn print_process_table(items: &[ProcessInfo]) {
    println!("{}", format_process_header());
    for (i, p) in items.iter().enumerate() {
        println!("{}", format_process_row(i + 1, p));
    }
}

/// Table for `sw <name>`. When any row matched only through the command line,
/// a MATCH column marks those rows `cmd` and name matches `name`.
pub fn format_name_match_table(query: &str, items: &[ProcessInfo]) -> String {
    let show_match = items.iter().any(|p| {
        name_match_reason(query, &p.name, p.command.as_deref()) == NameMatchReason::Command
    });
    let mut lines = Vec::with_capacity(items.len() + 1);
    if show_match {
        lines.push(format!(
            "{}  {}",
            format_process_header(),
            style::header(pad("MATCH", 5))
        ));
    } else {
        lines.push(format_process_header());
    }
    for (i, p) in items.iter().enumerate() {
        let row = format_process_row(i + 1, p);
        if show_match {
            let label = match name_match_reason(query, &p.name, p.command.as_deref()) {
                NameMatchReason::Name => "name",
                NameMatchReason::Command => "cmd",
                NameMatchReason::None => "-",
            };
            let painted = if label == "cmd" {
                style::warn(pad(label, 5))
            } else {
                style::dim(pad(label, 5))
            };
            lines.push(format!("{row}  {painted}"));
        } else {
            lines.push(row);
        }
    }
    lines.join("\n")
}

pub fn print_name_match_table(query: &str, items: &[ProcessInfo]) {
    println!("{}", format_name_match_table(query, items));
}

fn format_ports(ports: &[u16]) -> String {
    if ports.is_empty() {
        return "-".into();
    }
    ports
        .iter()
        .map(|port| format!(":{port}"))
        .collect::<Vec<_>>()
        .join(",")
}

fn pad(s: &str, width: usize) -> String {
    format!("{s:<width$}")
}

fn pad_trunc(s: &str, width: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    let display: String = if chars.len() > width {
        let mut t: String = chars.iter().take(width.saturating_sub(1)).collect();
        t.push('…');
        t
    } else {
        s.to_string()
    };
    format!("{display:<width$}")
}
