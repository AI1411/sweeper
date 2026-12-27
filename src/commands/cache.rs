use std::fmt::Write as _;
use std::io::{BufRead, IsTerminal, Write};

use serde::Serialize;

use crate::cache::{
    cache_provider_specs, clean_cache_entry, collect_caches_fresh, collect_caches_scanned,
    format_cache_report, invalidate_scan_cache, validate_clean_root, CacheCleanResult,
    CacheCleanStatus, CacheEntry, CacheProviderSpec,
};
use crate::commands::confirm::confirm_read;
use crate::commands::select::{parse_selection, ParseHigh};
use crate::json_output::{emit_json, CacheJson};
use crate::memory::{format_bytes, format_estimate};
use crate::sanitize::sanitize_cli;
use crate::style;

pub fn run_cache(json: bool) -> anyhow::Result<()> {
    let scan = collect_caches_scanned();
    if json {
        return emit_json(&CacheJson::from_scan(&scan));
    }
    print!("{}", format_cache_report(&scan.entries));
    Ok(())
}

#[derive(Debug, Serialize)]
struct CacheCleanCandidateJson {
    name: String,
    path: String,
    size_bytes: u64,
    approximate: bool,
    method: String,
}

#[derive(Debug, Serialize)]
struct CacheCleanResultJson {
    name: String,
    path: String,
    method: String,
    status: String,
    size_before_bytes: u64,
    size_after_bytes: u64,
    freed_bytes: u64,
    skipped_count: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    skipped_samples: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    errors: Vec<String>,
}

#[derive(Debug, Serialize)]
struct CacheCleanSkippedJson {
    name: String,
    path: String,
    reason: String,
}

#[derive(Debug, Serialize)]
struct CacheCleanJson {
    dry_run: bool,
    status: String,
    candidates: Vec<CacheCleanCandidateJson>,
    total_size_bytes: u64,
    results: Vec<CacheCleanResultJson>,
    freed_bytes: u64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    skipped: Vec<CacheCleanSkippedJson>,
}

pub fn run_cache_clean(
    providers: &[String],
    dry_run: bool,
    json: bool,
    assume_yes: bool,
) -> anyhow::Result<()> {
    let scan = collect_caches_fresh();
    let specs = cache_provider_specs();
    let entries = match filter_cache_entries(&scan.entries, &specs, providers) {
        Ok(entries) => entries,
        Err(err) => {
            eprintln!("{}", style::warn(err));
            return crate::exit_code::finish(crate::exit_code::USAGE);
        }
    };
    let (entries, blocked) = partition_cleanable_entries(entries, &specs);
    if entries.is_empty() {
        if json {
            emit_json(&CacheCleanJson {
                dry_run,
                status: "no_match".into(),
                candidates: Vec::new(),
                total_size_bytes: 0,
                results: Vec::new(),
                freed_bytes: 0,
                skipped: blocked_json(&blocked),
            })?;
        } else {
            print!("{}", format_blocked_cache_roots(&blocked));
            eprintln!("{}", style::warn("No matching deletable dev caches found."));
        }
        return crate::exit_code::no_match();
    }

    if json {
        return run_cache_clean_json(&entries, &blocked, &specs, dry_run, assume_yes);
    }

    print!("{}", format_blocked_cache_roots(&blocked));
    print!("{}", format_cache_clean_candidates(&entries));
    if dry_run {
        println!("{}", style::dim("Dry run; no cache files were changed."));
        return Ok(());
    }

    let stdin = std::io::stdin();
    let is_terminal = stdin.is_terminal();
    let mut reader = stdin.lock();
    let indices = if providers.is_empty() {
        choose_cache_indices(entries.len(), assume_yes, is_terminal, &mut reader)?
    } else {
        (0..entries.len()).collect()
    };
    if indices.is_empty() {
        println!("{}", style::warn("Cancelled."));
        return crate::exit_code::cancelled();
    }
    let selected: Vec<CacheEntry> = indices.iter().map(|&idx| entries[idx].clone()).collect();
    print!("{}", format_selected_cache_plan(&selected));
    let total = selected.iter().map(|entry| entry.size_bytes).sum::<u64>();
    let question = format!(
        "Delete {} cache{} ({})?",
        selected.len(),
        if selected.len() == 1 { "" } else { "s" },
        format_estimate(total)
    );
    if !confirm_read(&question, assume_yes, is_terminal, &mut reader)? {
        println!("{}", style::warn("Cancelled."));
        return crate::exit_code::cancelled();
    }

    let blocked_is_incomplete =
        !blocked.is_empty() && (!providers.is_empty() || indices.len() == entries.len());
    let results = clean_selected_caches(&selected, &specs);
    print!("{}", format_cache_clean_results(&results));
    finish_cache_clean_results(&results, blocked_is_incomplete)
}

fn run_cache_clean_json(
    entries: &[CacheEntry],
    blocked: &[(CacheEntry, String)],
    specs: &[CacheProviderSpec],
    dry_run: bool,
    assume_yes: bool,
) -> anyhow::Result<()> {
    let candidates = entries.iter().map(candidate_json).collect::<Vec<_>>();
    let total_size_bytes = entries.iter().map(|entry| entry.size_bytes).sum();
    if dry_run || !assume_yes {
        emit_json(&CacheCleanJson {
            dry_run,
            status: if dry_run {
                "dry_run".into()
            } else {
                "confirmation_required".into()
            },
            candidates,
            total_size_bytes,
            results: Vec::new(),
            freed_bytes: 0,
            skipped: blocked_json(blocked),
        })?;
        return Ok(());
    }

    let results = clean_selected_caches(entries, specs);
    let freed_bytes = results.iter().map(|result| result.freed_bytes).sum();
    let status = cache_clean_overall_status(&results, !blocked.is_empty()).to_string();
    emit_json(&CacheCleanJson {
        dry_run,
        status,
        candidates,
        total_size_bytes,
        results: results.iter().map(result_json).collect(),
        freed_bytes,
        skipped: blocked_json(blocked),
    })?;
    finish_cache_clean_results(&results, !blocked.is_empty())
}

fn filter_cache_entries(
    entries: &[CacheEntry],
    specs: &[CacheProviderSpec],
    providers: &[String],
) -> Result<Vec<CacheEntry>, String> {
    if providers.is_empty() {
        return Ok(entries.to_vec());
    }
    let mut known_providers = specs
        .iter()
        .map(|spec| spec.name.as_str())
        .collect::<Vec<_>>();
    known_providers.sort_unstable();
    known_providers.dedup();
    for provider in providers {
        if !known_providers
            .iter()
            .any(|known| known.eq_ignore_ascii_case(provider))
        {
            return Err(format!(
                "unknown cache provider '{provider}' (known: {})",
                known_providers.join(", ")
            ));
        }
    }
    let mut wanted = providers
        .iter()
        .map(|provider| provider.to_ascii_lowercase())
        .collect::<Vec<_>>();
    wanted.sort();
    wanted.dedup();
    Ok(entries
        .iter()
        .filter(|entry| wanted.contains(&entry.name.to_ascii_lowercase()))
        .cloned()
        .collect())
}

fn partition_cleanable_entries(
    entries: Vec<CacheEntry>,
    specs: &[CacheProviderSpec],
) -> (Vec<CacheEntry>, Vec<(CacheEntry, String)>) {
    let mut cleanable = Vec::new();
    let mut blocked = Vec::new();
    for entry in entries {
        if let Some(reason) = validate_clean_root(&entry, specs) {
            blocked.push((entry, reason));
        } else {
            cleanable.push(entry);
        }
    }
    (cleanable, blocked)
}

fn blocked_json(blocked: &[(CacheEntry, String)]) -> Vec<CacheCleanSkippedJson> {
    blocked
        .iter()
        .map(|(entry, reason)| CacheCleanSkippedJson {
            name: entry.name.clone(),
            path: entry.path.display().to_string(),
            reason: reason.clone(),
        })
        .collect()
}

fn choose_cache_indices(
    total: usize,
    assume_yes: bool,
    is_terminal: bool,
    reader: &mut dyn BufRead,
) -> std::io::Result<Vec<usize>> {
    if assume_yes || total == 1 || !is_terminal {
        return Ok((0..total).collect());
    }
    print!(
        "Clean which caches? (1-{total}, all, q) {} ",
        style::dim("[1,2,...]")
    );
    std::io::stdout().flush()?;
    let mut input = String::new();
    reader.read_line(&mut input)?;
    match parse_selection(&input, total, ParseHigh::None) {
        Some(indices) => Ok(indices),
        None => {
            println!("{}", style::warn("Invalid selection."));
            Ok(Vec::new())
        }
    }
}

fn clean_selected_caches(
    selected: &[CacheEntry],
    specs: &[CacheProviderSpec],
) -> Vec<CacheCleanResult> {
    let results = selected
        .iter()
        .map(|entry| clean_cache_entry(entry, specs))
        .collect::<Vec<_>>();
    invalidate_scan_cache();
    results
}

fn cache_clean_overall_status(
    results: &[CacheCleanResult],
    blocked_is_incomplete: bool,
) -> &'static str {
    if !blocked_is_incomplete
        && results
            .iter()
            .all(|result| result.status == CacheCleanStatus::Deleted)
    {
        "completed"
    } else {
        "incomplete"
    }
}

fn finish_cache_clean_results(
    results: &[CacheCleanResult],
    blocked_is_incomplete: bool,
) -> anyhow::Result<()> {
    if cache_clean_overall_status(results, blocked_is_incomplete) == "completed" {
        Ok(())
    } else {
        crate::exit_code::finish(crate::exit_code::INCOMPLETE)
    }
}

fn candidate_json(entry: &CacheEntry) -> CacheCleanCandidateJson {
    CacheCleanCandidateJson {
        name: entry.name.clone(),
        path: entry.path.display().to_string(),
        size_bytes: entry.size_bytes,
        approximate: entry.approximate,
        method: "direct file deletion".into(),
    }
}

fn result_json(result: &CacheCleanResult) -> CacheCleanResultJson {
    CacheCleanResultJson {
        name: result.name.clone(),
        path: result.path.display().to_string(),
        method: result.method.clone(),
        status: result.status.as_str().into(),
        size_before_bytes: result.size_before_bytes,
        size_after_bytes: result.size_after_bytes,
        freed_bytes: result.freed_bytes,
        skipped_count: result.skipped_count,
        skipped_samples: result.skipped_samples.clone(),
        errors: result.errors.clone(),
    }
}

fn format_blocked_cache_roots(blocked: &[(CacheEntry, String)]) -> String {
    let mut out = String::new();
    if blocked.is_empty() {
        return out;
    }
    writeln!(out, "{}", style::warn("Skipped unsafe cache roots")).unwrap();
    for (entry, reason) in blocked {
        writeln!(
            out,
            "  {:<8} {} ({})",
            sanitize_cli(&entry.name),
            sanitize_cli(&entry.path.display().to_string()),
            sanitize_cli(reason)
        )
        .unwrap();
    }
    out
}

fn format_cache_clean_candidates(entries: &[CacheEntry]) -> String {
    let mut out = String::new();
    writeln!(out, "{}", style::header("Dev caches")).unwrap();
    for (index, entry) in entries.iter().enumerate() {
        writeln!(
            out,
            "  {}. {:<8} {:>10}   {}   {}",
            index + 1,
            sanitize_cli(&entry.name),
            format_estimate(entry.size_bytes),
            sanitize_cli(&entry.path.display().to_string()),
            style::dim("direct file deletion")
        )
        .unwrap();
    }
    out
}

fn format_selected_cache_plan(entries: &[CacheEntry]) -> String {
    let mut out = String::new();
    writeln!(out, "{}", style::header("Selected caches")).unwrap();
    for entry in entries {
        writeln!(
            out,
            "  {:<8} {:>10}   {}",
            sanitize_cli(&entry.name),
            format_estimate(entry.size_bytes),
            sanitize_cli(&entry.path.display().to_string())
        )
        .unwrap();
    }
    out
}

fn format_cache_clean_results(results: &[CacheCleanResult]) -> String {
    let mut out = String::new();
    writeln!(out, "{}", style::header("Cache clean results")).unwrap();
    let mut freed_total = 0;
    for result in results {
        freed_total += result.freed_bytes;
        writeln!(
            out,
            "  {:<8} {:<8} freed {}",
            sanitize_cli(&result.name),
            result.status.as_str(),
            format_estimate(result.freed_bytes)
        )
        .unwrap();
        for skipped in &result.skipped_samples {
            writeln!(out, "    skipped {}", sanitize_cli(skipped)).unwrap();
        }
        if result.skipped_count > result.skipped_samples.len() {
            writeln!(
                out,
                "    ... {} more skipped paths",
                result.skipped_count - result.skipped_samples.len()
            )
            .unwrap();
        }
        for error in &result.errors {
            writeln!(out, "    error {}", sanitize_cli(error)).unwrap();
        }
    }
    writeln!(
        out,
        "Estimated freed: {}",
        style::mem(format_bytes(freed_total))
    )
    .unwrap();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn fixture_base(dir: &tempfile::TempDir) -> std::path::PathBuf {
        dir.path()
            .canonicalize()
            .unwrap_or_else(|_| dir.path().to_path_buf())
    }

    fn fixture_entry(root: &std::path::Path, name: &str) -> (CacheEntry, CacheProviderSpec) {
        (
            CacheEntry {
                name: name.into(),
                path: root.to_path_buf(),
                size_bytes: crate::cache::dir_size(root),
                approximate: true,
            },
            CacheProviderSpec {
                name: name.into(),
                path: root.to_path_buf(),
            },
        )
    }

    #[test]
    fn selection_supports_multiple_numbers_and_cancel() {
        assert_eq!(parse_selection("1,3", 3, ParseHigh::None), Some(vec![0, 2]));
        assert_eq!(parse_selection("q", 3, ParseHigh::None), Some(vec![]));
    }

    #[test]
    fn interactive_selection_reads_multiple_indices() {
        let mut input = std::io::Cursor::new(&b"1,3\n"[..]);
        let indices = choose_cache_indices(3, false, true, &mut input).unwrap();
        assert_eq!(indices, vec![0, 2]);
        let mut cancel = std::io::Cursor::new(&b"q\n"[..]);
        assert!(choose_cache_indices(3, false, true, &mut cancel)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn direct_delete_removes_temp_cache_contents() {
        let dir = tempfile::tempdir().unwrap();
        let root = fixture_base(&dir).join("npm");
        fs::create_dir_all(root.join("nested")).unwrap();
        fs::write(root.join("nested/cache.bin"), vec![0u8; 128]).unwrap();
        let (entry, spec) = fixture_entry(&root, "npm");
        let result = clean_cache_entry(&entry, &[spec]);
        assert_eq!(result.status, CacheCleanStatus::Deleted);
        assert!(result.freed_bytes >= 128);
        assert!(root.exists());
        assert!(!root.join("nested").exists());
    }

    #[test]
    fn symlink_inside_cache_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let root = fixture_base(&dir).join("npm");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("cache.bin"), vec![0u8; 64]).unwrap();
        std::os::unix::fs::symlink("/tmp", root.join("link")).unwrap();
        let (entry, spec) = fixture_entry(&root, "npm");
        let result = clean_cache_entry(&entry, &[spec]);
        assert_eq!(result.status, CacheCleanStatus::Partial);
        assert_eq!(result.skipped_count, 1);
        assert!(!root.join("cache.bin").exists());
        assert!(root.join("link").exists());
    }

    #[test]
    fn symlink_cache_root_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let real = fixture_base(&dir).join("real");
        fs::create_dir_all(&real).unwrap();
        fs::write(real.join("keep.bin"), b"keep").unwrap();
        let root = fixture_base(&dir).join("npm");
        std::os::unix::fs::symlink(&real, &root).unwrap();
        let (entry, spec) = fixture_entry(&root, "npm");
        let result = clean_cache_entry(&entry, &[spec]);
        assert_eq!(result.status, CacheCleanStatus::Skipped);
        assert!(real.join("keep.bin").exists());
        assert!(fs::symlink_metadata(&root)
            .unwrap()
            .file_type()
            .is_symlink());
    }

    #[test]
    fn dry_run_output_does_not_require_confirmation_or_delete() {
        let dir = tempfile::tempdir().unwrap();
        let root = fixture_base(&dir).join("cargo");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("cache.bin"), vec![0u8; 32]).unwrap();
        let (entry, _spec) = fixture_entry(&root, "cargo");
        let rendered = format_cache_clean_candidates(&[entry]);
        assert!(rendered.contains("cargo"));
        assert!(root.join("cache.bin").exists());
    }
}
