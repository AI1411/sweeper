use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::json_output::{emit_json, GrowthRow};
use crate::memory::format_bytes;
use crate::sanitize::sanitize_cli;
use sysinfo::{ProcessRefreshKind, ProcessStatus, ProcessesToUpdate, System};

type Sample = HashMap<(u32, u64), (String, u64)>;

fn sample() -> anyhow::Result<Sample> {
    let mut sys = System::new()?;
    // Linux tasks share the process RSS and must not be ranked separately.
    sys.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing().without_tasks().with_memory(),
    );
    Ok(sys
        .processes()
        .values()
        .filter(|p| {
            p.pid().as_u32() != std::process::id()
                && p.start_time() != 0
                && p.status() != ProcessStatus::Zombie
        })
        .map(|p| {
            (
                (p.pid().as_u32(), p.start_time()),
                (p.name().to_string_lossy().into_owned(), p.memory()),
            )
        })
        .collect())
}

fn rank(before: &Sample, after: Sample) -> Vec<GrowthRow> {
    let mut rows: Vec<_> = after
        .into_iter()
        .filter_map(|(key, (name, end_bytes))| {
            let (_, start_bytes) = before.get(&key)?;
            Some(GrowthRow {
                pid: key.0,
                name,
                start_bytes: *start_bytes,
                end_bytes,
                delta_bytes: i128::from(end_bytes) - i128::from(*start_bytes),
            })
        })
        .collect();
    rows.sort_by_key(|row| (std::cmp::Reverse(row.delta_bytes), row.pid));
    rows
}

pub fn run(duration: Duration, json: bool) -> anyhow::Result<()> {
    let first = sample()?;
    let start = Instant::now();
    std::thread::sleep(duration);
    let second = sample()?;
    let elapsed = start.elapsed().as_secs_f64();
    let rows = rank(&first, second);
    if json {
        return emit_json(&serde_json::json!({"elapsed_secs":elapsed,"processes":rows}));
    }
    println!("RSS change over {elapsed:.2}s");
    println!(
        "{:>8} {:>12} {:>12} {:>13}  PROCESS",
        "PID", "START", "END", "CHANGE"
    );
    for row in rows {
        let sign = match row.delta_bytes.cmp(&0) {
            std::cmp::Ordering::Less => "-",
            std::cmp::Ordering::Greater => "+",
            _ => "",
        };
        let change = format_bytes(row.start_bytes.abs_diff(row.end_bytes));
        println!(
            "{:>8} {:>12} {:>12} {:>13}  {}",
            row.pid,
            format_bytes(row.start_bytes),
            format_bytes(row.end_bytes),
            format!("{sign}{change}"),
            sanitize_cli(&row.name)
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_only_survivors_and_orders_signed_deltas() {
        let sample = |entries: &[(u32, u64, u64)]| -> Sample {
            entries
                .iter()
                .map(|&(pid, start, rss)| ((pid, start), ("node".into(), rss)))
                .collect()
        };
        let first = sample(&[
            (1, 10, 100),
            (2, 10, 200),
            (3, 10, 300),
            (4, 10, 400),
            (5, 10, 500),
            (6, 10, 600),
        ]);
        let second = sample(&[
            (1, 11, 900),
            (2, 10, 190),
            (3, 10, 300),
            (4, 10, 440),
            (5, 10, 540),
            (7, 11, 900),
        ]);
        let rows = rank(&first, second);
        assert_eq!(
            rows.iter()
                .map(|r| (r.pid, r.delta_bytes))
                .collect::<Vec<_>>(),
            [(4, 40), (5, 40), (3, 0), (2, -10)]
        );
    }
}
