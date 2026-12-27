use std::fmt::Write as _;
use std::io::{BufRead, IsTerminal, Write};

use serde::Serialize;

use crate::commands::confirm::confirm_read;
use crate::commands::select::{parse_selection, ParseHigh};
use crate::disk::{collect_docker_disk_report, docker_disk_available, DockerDiskReport};
use crate::external::{self, Tool};
use crate::json_output::{emit_json, DiskJson};
use crate::memory::format_bytes;
use crate::sanitize::sanitize_cli;
use crate::style;

pub fn run_disk(top: Option<usize>, json: bool) -> anyhow::Result<()> {
    if !docker_disk_available() {
        anyhow::bail!("Docker is not available");
    }
    let report = collect_docker_disk_report()?;
    if json {
        return emit_json(&DiskJson::from(&report));
    }
    print_disk_report(&report, top);
    Ok(())
}

pub fn format_disk_report(report: &DockerDiskReport, top: Option<usize>) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    writeln!(out, "{}", style::header("Disk (Docker)")).unwrap();
    writeln!(out, "{}", style::dim("────────────────────────────────")).unwrap();
    let rows: Vec<_> = if let Some(n) = top {
        report.rows.iter().take(n).collect()
    } else {
        report.rows.iter().collect()
    };
    for row in rows {
        let reclaim = row
            .reclaimable_bytes
            .map(|b| format!("(reclaimable {})", format_bytes(b)))
            .unwrap_or_default();
        writeln!(
            out,
            "{:<16} {} {}",
            style::process_name(&row.kind),
            style::mem(format_bytes(row.total_bytes)),
            style::dim(reclaim)
        )
        .unwrap();
    }
    writeln!(out, "{}", style::dim("────────────────────────────────")).unwrap();
    writeln!(
        out,
        "{:<16} {}",
        "Total",
        style::mem(format_bytes(report.total_bytes))
    )
    .unwrap();
    writeln!(
        out,
        "{:<16} {}",
        "Reclaimable",
        style::mem(format_bytes(report.reclaimable_bytes))
    )
    .unwrap();
    out
}

fn print_disk_report(report: &DockerDiskReport, top: Option<usize>) {
    print!("{}", format_disk_report(report, top));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskPruneSelection {
    pub build_cache: bool,
    pub dangling_images: bool,
    pub stopped_containers: bool,
    pub unused_volumes: bool,
}

impl DiskPruneSelection {
    fn has_explicit_category(self) -> bool {
        self.build_cache || self.dangling_images || self.stopped_containers || self.unused_volumes
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiskPruneCategory {
    DanglingImages,
    BuildCache,
    StoppedContainers,
    UnusedVolumes,
}

impl DiskPruneCategory {
    fn label(self) -> &'static str {
        match self {
            Self::DanglingImages => "dangling images",
            Self::BuildCache => "build cache",
            Self::StoppedContainers => "stopped containers",
            Self::UnusedVolumes => "unused volumes",
        }
    }

    fn key(self) -> &'static str {
        match self {
            Self::DanglingImages => "dangling_images",
            Self::BuildCache => "build_cache",
            Self::StoppedContainers => "stopped_containers",
            Self::UnusedVolumes => "unused_volumes",
        }
    }

    fn df_kind(self) -> &'static str {
        match self {
            Self::DanglingImages => "Images",
            Self::BuildCache => "Build Cache",
            Self::StoppedContainers => "Containers",
            Self::UnusedVolumes => "Local Volumes",
        }
    }

    fn prune_args(self) -> &'static [&'static str] {
        match self {
            Self::DanglingImages => &["image", "prune", "-f"],
            Self::BuildCache => &["builder", "prune", "-f", "-a"],
            Self::StoppedContainers => &["container", "prune", "-f"],
            Self::UnusedVolumes => &["volume", "rm"],
        }
    }

    fn default_safe() -> Vec<Self> {
        vec![
            Self::DanglingImages,
            Self::BuildCache,
            Self::StoppedContainers,
        ]
    }

    fn all() -> Vec<Self> {
        vec![
            Self::DanglingImages,
            Self::BuildCache,
            Self::StoppedContainers,
            Self::UnusedVolumes,
        ]
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DiskPruneCandidate {
    category: DiskPruneCategory,
    estimated_reclaimable_bytes: u64,
    target_count: Option<u64>,
    count_approximate: bool,
    volume_names: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DiskPruneResult {
    category: DiskPruneCategory,
    status: DiskPruneResultStatus,
    output: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiskPruneResultStatus {
    Completed,
    Failed,
}

impl DiskPruneResultStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }
}

#[derive(Debug, Serialize)]
struct DiskPruneCandidateJson {
    category: String,
    label: String,
    estimated_reclaimable_bytes: u64,
    target_count: Option<u64>,
    count_approximate: bool,
    command: String,
    selected_by_default: bool,
}

#[derive(Debug, Serialize)]
struct DiskPruneResultJson {
    category: String,
    status: String,
    command: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    output: String,
}

#[derive(Debug, Serialize)]
struct DiskPruneJson {
    dry_run: bool,
    status: String,
    candidates: Vec<DiskPruneCandidateJson>,
    results: Vec<DiskPruneResultJson>,
    before_total_bytes: u64,
    after_total_bytes: Option<u64>,
    freed_bytes: u64,
}

pub fn run_disk_prune(
    selection: DiskPruneSelection,
    dry_run: bool,
    json: bool,
    assume_yes: bool,
) -> anyhow::Result<()> {
    if !docker_disk_available() {
        return disk_prune_unavailable(dry_run, json);
    }
    let Some(engine_id) = docker_engine_id() else {
        return disk_prune_unavailable(dry_run, json);
    };
    let before = collect_docker_disk_report()?;
    let stdin = std::io::stdin();
    let is_terminal = stdin.is_terminal();
    let mut reader = stdin.lock();
    let explicit = selection.has_explicit_category();
    let interactive_selection = !explicit && !json && !dry_run && !assume_yes && is_terminal;
    let selected_categories = if explicit {
        explicit_categories(selection)
    } else if !interactive_selection {
        DiskPruneCategory::default_safe()
    } else {
        let all_candidates = disk_prune_candidates(&before, &DiskPruneCategory::all());
        print!("{}", format_disk_prune_candidates(&all_candidates, false));
        choose_prune_categories(&mut reader)?
    };
    if selected_categories.is_empty() {
        println!("{}", style::warn("Cancelled."));
        return crate::exit_code::cancelled();
    }
    let candidates = disk_prune_candidates(&before, &selected_categories);
    if json {
        return run_disk_prune_json(&before, &candidates, dry_run, assume_yes, &engine_id);
    }
    if !explicit && !json && !dry_run && !assume_yes && is_terminal {
        print!("{}", format_selected_prune_plan(&candidates));
    } else {
        print!("{}", format_disk_prune_candidates(&candidates, true));
    }
    if dry_run {
        println!("{}", style::dim("Dry run; no Docker data was changed."));
        return Ok(());
    }

    let total = candidates
        .iter()
        .map(|candidate| candidate.estimated_reclaimable_bytes)
        .sum::<u64>();
    let question = format!(
        "Prune {} Docker resource categor{} ({})?",
        candidates.len(),
        if candidates.len() == 1 { "y" } else { "ies" },
        crate::memory::format_estimate(total)
    );
    if !confirm_read(&question, assume_yes, is_terminal, &mut reader)? {
        println!("{}", style::warn("Cancelled."));
        return crate::exit_code::cancelled();
    }

    let results = execute_disk_prune(&candidates, &engine_id);
    let after = collect_docker_disk_report().ok();
    let freed = freed_bytes(&before, after.as_ref());
    print!(
        "{}",
        format_disk_prune_results(&results, &before, after.as_ref(), freed)
    );
    finish_disk_prune_results(&results)
}

fn disk_prune_unavailable(dry_run: bool, json: bool) -> anyhow::Result<()> {
    if json {
        emit_json(&DiskPruneJson {
            dry_run,
            status: "docker_unavailable".into(),
            candidates: Vec::new(),
            results: Vec::new(),
            before_total_bytes: 0,
            after_total_bytes: None,
            freed_bytes: 0,
        })?;
    } else {
        eprintln!(
            "{}",
            style::warn("Docker is not available; no Docker data was changed.")
        );
    }
    crate::exit_code::finish(crate::exit_code::NO_MATCH)
}

fn explicit_categories(selection: DiskPruneSelection) -> Vec<DiskPruneCategory> {
    let mut categories = Vec::new();
    if selection.dangling_images {
        categories.push(DiskPruneCategory::DanglingImages);
    }
    if selection.build_cache {
        categories.push(DiskPruneCategory::BuildCache);
    }
    if selection.stopped_containers {
        categories.push(DiskPruneCategory::StoppedContainers);
    }
    if selection.unused_volumes {
        categories.push(DiskPruneCategory::UnusedVolumes);
    }
    categories
}

fn disk_prune_candidates(
    report: &DockerDiskReport,
    categories: &[DiskPruneCategory],
) -> Vec<DiskPruneCandidate> {
    categories
        .iter()
        .map(|category| {
            let row = report
                .rows
                .iter()
                .find(|row| row.kind == category.df_kind());
            let (target_count, count_approximate, inspected_size, volume_names) =
                inspect_prune_targets(*category, row);
            DiskPruneCandidate {
                category: *category,
                estimated_reclaimable_bytes: inspected_size
                    .or_else(|| row.and_then(|row| row.reclaimable_bytes))
                    .unwrap_or(0),
                target_count,
                count_approximate,
                volume_names,
            }
        })
        .collect()
}

fn inspect_prune_targets(
    category: DiskPruneCategory,
    row: Option<&crate::disk::DockerDiskRow>,
) -> (Option<u64>, bool, Option<u64>, Option<Vec<String>>) {
    match category {
        DiskPruneCategory::BuildCache => {
            let (count, size) = inspect_build_cache();
            (
                count.or_else(|| row.map(|row| row.total_count.saturating_sub(row.active_count))),
                true,
                size,
                None,
            )
        }
        DiskPruneCategory::DanglingImages => {
            let (count, size) = inspect_dangling_images();
            (count, false, size, None)
        }
        DiskPruneCategory::StoppedContainers => {
            let (count, size) = inspect_target_sizes(&[
                "container",
                "ls",
                "--all",
                "--size",
                "--filter",
                "status=created",
                "--filter",
                "status=exited",
                "--filter",
                "status=dead",
                "--format",
                "{{.ID}} {{.Size}}",
            ]);
            (count, false, size, None)
        }
        DiskPruneCategory::UnusedVolumes => {
            let volumes = unused_anonymous_volumes();
            let size = volumes
                .as_ref()
                .and_then(|volumes| anonymous_volumes_size(volumes));
            (
                volumes.as_ref().map(|volumes| volumes.len() as u64),
                false,
                size,
                volumes,
            )
        }
    }
}

fn inspect_build_cache() -> (Option<u64>, Option<u64>) {
    let Ok(output) = external::output(Tool::Docker, &["buildx", "du"]) else {
        return (None, None);
    };
    if !output.status.success() {
        return (None, None);
    }
    parse_buildx_du(&String::from_utf8_lossy(&output.stdout))
        .map(|(count, size)| (Some(count), Some(size)))
        .unwrap_or((None, None))
}

fn parse_buildx_du(output: &str) -> Option<(u64, u64)> {
    if !output
        .lines()
        .any(|line| line.starts_with("ID") && line.contains("RECLAIMABLE"))
    {
        return None;
    }
    let mut count = 0;
    let mut total_size: u64 = 0;
    for line in output.lines() {
        let parts = line.split_whitespace().collect::<Vec<_>>();
        if parts.len() < 3 || parts[1] != "true" {
            continue;
        }
        let size_token = parts[2].trim_end_matches('*');
        let Some(size) = crate::memory::parse_docker_bytes(size_token) else {
            continue;
        };
        count += 1;
        total_size = total_size.saturating_add(size);
    }
    Some((count, total_size))
}

fn inspect_dangling_images() -> (Option<u64>, Option<u64>) {
    let Ok(output) = external::output(
        Tool::Docker,
        &[
            "image",
            "ls",
            "--filter",
            "dangling=true",
            "--no-trunc",
            "--format",
            "{{.ID}} {{.Size}}",
        ],
    ) else {
        return (None, None);
    };
    if !output.status.success() {
        return (None, None);
    }
    let Some(used_image_ids) = used_image_ids() else {
        return (None, None);
    };
    let mut count = 0;
    let mut total_size: u64 = 0;
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let mut parts = line.split_whitespace();
        let Some(id) = parts.next() else {
            continue;
        };
        if used_image_ids.contains(id) {
            continue;
        }
        let Some(size_token) = parts.next() else {
            continue;
        };
        let Some(size) = crate::memory::parse_docker_bytes(size_token) else {
            continue;
        };
        count += 1;
        total_size = total_size.saturating_add(size);
    }
    (Some(count), Some(total_size))
}

fn used_image_ids() -> Option<std::collections::HashSet<String>> {
    let output = external::output(Tool::Docker, &["container", "ls", "--all", "--quiet"]).ok()?;
    if !output.status.success() {
        return None;
    }
    let container_ids = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect::<Vec<_>>();
    if container_ids.is_empty() {
        return Some(std::collections::HashSet::new());
    }
    let mut args = vec!["container", "inspect", "--format", "{{.Image}}"];
    args.extend(container_ids.iter().map(String::as_str));
    let output = external::output(Tool::Docker, &args).ok()?;
    if !output.status.success() {
        return None;
    }
    Some(
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect(),
    )
}

fn inspect_target_sizes(args: &[&str]) -> (Option<u64>, Option<u64>) {
    let Ok(output) = external::output(Tool::Docker, args) else {
        return (None, None);
    };
    if !output.status.success() {
        return (None, None);
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines = stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect::<Vec<_>>();
    let mut total_size: u64 = 0;
    for line in &lines {
        let Some(size_token) = line.split_whitespace().nth(1) else {
            return (Some(lines.len() as u64), None);
        };
        let Some(size) = crate::memory::parse_docker_bytes(size_token) else {
            return (Some(lines.len() as u64), None);
        };
        total_size = total_size.saturating_add(size);
    }
    (Some(lines.len() as u64), Some(total_size))
}

fn docker_output_lines(args: &[&str]) -> Option<Vec<String>> {
    let output = external::output(Tool::Docker, args).ok()?;
    if !output.status.success() {
        return None;
    }
    Some(
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect(),
    )
}

fn anonymous_volumes_size(names: &[String]) -> Option<u64> {
    if names.is_empty() {
        return Some(0);
    }
    let output = external::output(Tool::Docker, &["system", "df", "-v"]).ok()?;
    if !output.status.success() {
        return None;
    }
    let sizes = parse_verbose_volume_sizes(&String::from_utf8_lossy(&output.stdout))?;
    let mut total: u64 = 0;
    for name in names {
        total = total.saturating_add(*sizes.get(name)?);
    }
    Some(total)
}

fn parse_verbose_volume_sizes(output: &str) -> Option<std::collections::HashMap<String, u64>> {
    let mut in_volumes = false;
    let mut found_section = false;
    let mut sizes = std::collections::HashMap::new();
    for line in output.lines() {
        if line.trim() == "Local Volumes space usage:" {
            in_volumes = true;
            found_section = true;
            continue;
        }
        if !in_volumes {
            continue;
        }
        if line.starts_with("Build cache usage:") {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("VOLUME NAME") {
            continue;
        }
        let parts = trimmed.split_whitespace().collect::<Vec<_>>();
        if parts.len() < 3 {
            continue;
        }
        let Some(size) = crate::memory::parse_docker_bytes(parts[2]) else {
            continue;
        };
        sizes.insert(parts[0].to_string(), size);
    }
    if found_section {
        Some(sizes)
    } else {
        None
    }
}

fn unused_anonymous_volumes() -> Option<Vec<String>> {
    docker_output_lines(&[
        "volume",
        "ls",
        "--filter",
        "dangling=true",
        "--filter",
        "label=com.docker.volume.anonymous",
        "--quiet",
    ])
    .map(|names| {
        names
            .into_iter()
            .filter(|name| is_generated_volume_name(name))
            .collect()
    })
}

fn is_generated_volume_name(name: &str) -> bool {
    name.len() == 64
        && name
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
}

fn choose_prune_categories(reader: &mut dyn BufRead) -> std::io::Result<Vec<DiskPruneCategory>> {
    print!(
        "Prune which categories? (1-4, all, q) {} ",
        style::dim("[1,2,...]")
    );
    std::io::stdout().flush()?;
    let mut input = String::new();
    reader.read_line(&mut input)?;
    let total = DiskPruneCategory::all().len();
    match parse_selection(&input, total, ParseHigh::None) {
        Some(indices) => Ok(indices
            .into_iter()
            .filter_map(|index| DiskPruneCategory::all().get(index).copied())
            .collect()),
        None => {
            println!("{}", style::warn("Invalid selection."));
            Ok(Vec::new())
        }
    }
}

fn run_disk_prune_json(
    before: &DockerDiskReport,
    candidates: &[DiskPruneCandidate],
    dry_run: bool,
    assume_yes: bool,
    engine_id: &str,
) -> anyhow::Result<()> {
    if dry_run || !assume_yes {
        emit_json(&DiskPruneJson {
            dry_run,
            status: if dry_run {
                "dry_run".into()
            } else {
                "confirmation_required".into()
            },
            candidates: candidates.iter().map(candidate_json).collect(),
            results: Vec::new(),
            before_total_bytes: before.total_bytes,
            after_total_bytes: None,
            freed_bytes: 0,
        })?;
        return Ok(());
    }

    let results = execute_disk_prune(candidates, engine_id);
    let after = collect_docker_disk_report().ok();
    let freed = freed_bytes(before, after.as_ref());
    let status = disk_prune_overall_status(&results).to_string();
    emit_json(&DiskPruneJson {
        dry_run,
        status,
        candidates: candidates.iter().map(candidate_json).collect(),
        results: results.iter().map(result_json).collect(),
        before_total_bytes: before.total_bytes,
        after_total_bytes: after.as_ref().map(|report| report.total_bytes),
        freed_bytes: freed,
    })?;
    finish_disk_prune_results(&results)
}

fn execute_disk_prune(candidates: &[DiskPruneCandidate], engine_id: &str) -> Vec<DiskPruneResult> {
    candidates
        .iter()
        .map(|candidate| {
            if docker_engine_id().as_deref() != Some(engine_id) {
                return DiskPruneResult {
                    category: candidate.category,
                    status: DiskPruneResultStatus::Failed,
                    output: "Docker engine changed after the prune plan was shown; nothing was deleted for this category".into(),
                };
            }
            if candidate.category == DiskPruneCategory::UnusedVolumes {
                return prune_unused_volumes(candidate);
            }
            let result = external::output(Tool::Docker, candidate.category.prune_args());
            match result {
                Ok(output) if output.status.success() => DiskPruneResult {
                    category: candidate.category,
                    status: DiskPruneResultStatus::Completed,
                    output: String::from_utf8_lossy(&output.stdout).trim().to_string(),
                },
                Ok(output) => DiskPruneResult {
                    category: candidate.category,
                    status: DiskPruneResultStatus::Failed,
                    output: String::from_utf8_lossy(&output.stderr).trim().to_string(),
                },
                Err(error) => DiskPruneResult {
                    category: candidate.category,
                    status: DiskPruneResultStatus::Failed,
                    output: error.to_string(),
                },
            }
        })
        .collect()
}

fn docker_engine_id() -> Option<String> {
    let output = external::output(Tool::Docker, &["info", "--format", "{{.ID}}"]).ok()?;
    if !output.status.success() {
        return None;
    }
    let id = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if id.is_empty() {
        None
    } else {
        Some(id)
    }
}

fn prune_unused_volumes(candidate: &DiskPruneCandidate) -> DiskPruneResult {
    let Some(volume_names) = &candidate.volume_names else {
        return DiskPruneResult {
            category: candidate.category,
            status: DiskPruneResultStatus::Failed,
            output: "could not list unused anonymous volumes".into(),
        };
    };
    if volume_names.is_empty() {
        return DiskPruneResult {
            category: candidate.category,
            status: DiskPruneResultStatus::Completed,
            output: "No unused anonymous volumes found".into(),
        };
    }
    let mut args = vec!["volume", "rm"];
    args.extend(volume_names.iter().map(String::as_str));
    match external::output(Tool::Docker, &args) {
        Ok(output) if output.status.success() => DiskPruneResult {
            category: candidate.category,
            status: DiskPruneResultStatus::Completed,
            output: String::from_utf8_lossy(&output.stdout).trim().to_string(),
        },
        Ok(output) => DiskPruneResult {
            category: candidate.category,
            status: DiskPruneResultStatus::Failed,
            output: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        },
        Err(error) => DiskPruneResult {
            category: candidate.category,
            status: DiskPruneResultStatus::Failed,
            output: error.to_string(),
        },
    }
}

fn freed_bytes(before: &DockerDiskReport, after: Option<&DockerDiskReport>) -> u64 {
    after
        .map(|after| before.total_bytes.saturating_sub(after.total_bytes))
        .unwrap_or(0)
}

fn disk_prune_overall_status(results: &[DiskPruneResult]) -> &'static str {
    if results
        .iter()
        .all(|result| result.status == DiskPruneResultStatus::Completed)
    {
        "completed"
    } else {
        "incomplete"
    }
}

fn finish_disk_prune_results(results: &[DiskPruneResult]) -> anyhow::Result<()> {
    if results
        .iter()
        .all(|result| result.status == DiskPruneResultStatus::Completed)
    {
        Ok(())
    } else {
        crate::exit_code::finish(crate::exit_code::INCOMPLETE)
    }
}

fn planned_command(candidate: &DiskPruneCandidate) -> String {
    if candidate.category == DiskPruneCategory::UnusedVolumes {
        return match &candidate.volume_names {
            Some(names) => format!(
                "docker volume rm <{} unused anonymous volume{}>",
                names.len(),
                if names.len() == 1 { "" } else { "s" }
            ),
            None => "docker volume rm <unused anonymous volumes>".into(),
        };
    }
    format!("docker {}", candidate.category.prune_args().join(" "))
}

fn candidate_json(candidate: &DiskPruneCandidate) -> DiskPruneCandidateJson {
    DiskPruneCandidateJson {
        category: candidate.category.key().into(),
        label: candidate.category.label().into(),
        estimated_reclaimable_bytes: candidate.estimated_reclaimable_bytes,
        target_count: candidate.target_count,
        count_approximate: candidate.count_approximate,
        command: planned_command(candidate),
        selected_by_default: DiskPruneCategory::default_safe().contains(&candidate.category),
    }
}

fn result_json(result: &DiskPruneResult) -> DiskPruneResultJson {
    DiskPruneResultJson {
        category: result.category.key().into(),
        status: result.status.as_str().into(),
        command: if result.category == DiskPruneCategory::UnusedVolumes {
            "docker volume rm <unused anonymous volumes>".into()
        } else {
            format!("docker {}", result.category.prune_args().join(" "))
        },
        output: result.output.clone(),
    }
}

fn format_disk_prune_candidates(candidates: &[DiskPruneCandidate], selected: bool) -> String {
    let mut out = String::new();
    if selected {
        writeln!(out, "{}", style::header("Selected Docker prune categories")).unwrap();
    } else {
        writeln!(out, "{}", style::header("Docker prune categories")).unwrap();
    }
    for (index, candidate) in candidates.iter().enumerate() {
        let volume_note = if candidate.category == DiskPruneCategory::UnusedVolumes {
            "   not selected by default; named volumes are kept"
        } else {
            ""
        };
        let count = candidate
            .target_count
            .map(|count| {
                format!(
                    "{}{count} target{}",
                    if candidate.count_approximate { "~" } else { "" },
                    if count == 1 { "" } else { "s" }
                )
            })
            .unwrap_or_else(|| "target count unknown".into());
        writeln!(
            out,
            "  {}. {:<18} reclaimable {:>10}  {:<20} {}{}",
            index + 1,
            candidate.category.label(),
            crate::memory::format_estimate(candidate.estimated_reclaimable_bytes),
            count,
            style::dim(planned_command(candidate)),
            style::dim(volume_note)
        )
        .unwrap();
    }
    out
}

fn format_selected_prune_plan(candidates: &[DiskPruneCandidate]) -> String {
    format_disk_prune_candidates(candidates, true)
}

fn format_disk_prune_results(
    results: &[DiskPruneResult],
    before: &DockerDiskReport,
    after: Option<&DockerDiskReport>,
    freed: u64,
) -> String {
    let mut out = String::new();
    writeln!(out, "{}", style::header("Docker prune results")).unwrap();
    for result in results {
        writeln!(
            out,
            "  {:<18} {}",
            result.category.label(),
            result.status.as_str()
        )
        .unwrap();
        if result.status == DiskPruneResultStatus::Failed && !result.output.is_empty() {
            writeln!(out, "    error {}", sanitize_cli(&result.output)).unwrap();
        }
    }
    writeln!(
        out,
        "Before total: {}",
        style::mem(format_bytes(before.total_bytes))
    )
    .unwrap();
    if let Some(after) = after {
        writeln!(
            out,
            "After total:  {}",
            style::mem(format_bytes(after.total_bytes))
        )
        .unwrap();
    }
    writeln!(out, "Estimated freed: {}", style::mem(format_bytes(freed))).unwrap();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::parse_docker_system_df;

    const FIXTURE: &str = "\
TYPE            TOTAL     ACTIVE    SIZE      RECLAIMABLE
Images          10        5         8.4GB     3.1GB (37%)
Containers      5         2         1.2GB     800MB (66%)
";

    #[test]
    fn formatted_report_lists_kinds() {
        let report = parse_docker_system_df(FIXTURE).unwrap();
        let text = format_disk_report(&report, None);
        assert!(text.contains("Images"));
        assert!(text.contains("Reclaimable"));
    }
    #[test]
    fn default_prune_categories_exclude_volumes() {
        let defaults = DiskPruneCategory::default_safe();
        assert!(!defaults.contains(&DiskPruneCategory::UnusedVolumes));
        assert!(defaults.contains(&DiskPruneCategory::DanglingImages));
        assert!(defaults.contains(&DiskPruneCategory::BuildCache));
        assert!(defaults.contains(&DiskPruneCategory::StoppedContainers));
    }

    #[test]
    fn explicit_category_selection_preserves_fixed_order() {
        let categories = explicit_categories(DiskPruneSelection {
            build_cache: true,
            dangling_images: false,
            stopped_containers: true,
            unused_volumes: true,
        });
        assert_eq!(
            categories,
            vec![
                DiskPruneCategory::BuildCache,
                DiskPruneCategory::StoppedContainers,
                DiskPruneCategory::UnusedVolumes,
            ]
        );
    }

    #[test]
    fn interactive_selection_can_include_volumes_explicitly() {
        let mut input = std::io::Cursor::new("1,4\n");
        let categories = choose_prune_categories(&mut input).unwrap();
        assert_eq!(
            categories,
            vec![
                DiskPruneCategory::DanglingImages,
                DiskPruneCategory::UnusedVolumes,
            ]
        );
    }

    #[test]
    fn prune_commands_do_not_use_system_prune_or_all_images() {
        assert_eq!(
            DiskPruneCategory::DanglingImages.prune_args(),
            &["image", "prune", "-f"]
        );
        for category in DiskPruneCategory::all() {
            assert_ne!(category.prune_args()[0], "system");
        }
    }

    #[test]
    fn interactive_all_is_an_explicit_choice() {
        let mut input = std::io::Cursor::new("all\n");
        let categories = choose_prune_categories(&mut input).unwrap();
        assert_eq!(categories, DiskPruneCategory::all());
    }
    #[test]
    fn generated_volume_names_require_sixty_four_hex_digits() {
        assert!(is_generated_volume_name(
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
        ));
        assert!(!is_generated_volume_name("restored-database"));
        assert!(!is_generated_volume_name(
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdeg"
        ));
        assert!(!is_generated_volume_name(
            "0123456789ABCDEF0123456789abcdef0123456789abcdef0123456789abcdef"
        ));
    }
    #[test]
    fn parses_buildx_du_reclaimable_rows() {
        let output = "\
ID                                RECLAIMABLE    SIZE          LAST ACCESSED
abc123*                           true           1.5GB         13 days ago
def456                            false          2GB           13 days ago
Shared:        115.5MB
Reclaimable:   1.5GB
";
        assert_eq!(
            parse_buildx_du(output),
            Some((1, 3 * 1024 * 1024 * 1024 / 2))
        );
        assert_eq!(parse_buildx_du("unexpected"), None);
    }
    #[test]
    fn parses_verbose_volume_sizes() {
        let output = "\
Images space usage:

REPOSITORY TAG IMAGE ID SIZE
alpine latest abc 10MB

Local Volumes space usage:

VOLUME NAME LINKS SIZE
postgres_data 1 500MB
0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef 0 10MB

Build cache usage: 1GB
";
        let sizes = parse_verbose_volume_sizes(output).unwrap();
        assert_eq!(sizes["postgres_data"], 500 * 1024 * 1024);
        assert_eq!(
            sizes["0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"],
            10 * 1024 * 1024
        );
        assert_eq!(parse_verbose_volume_sizes("unexpected"), None);
    }
}
