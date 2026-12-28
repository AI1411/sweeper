//! CLI text must not carry terminal controls from process-controlled fields.
//! `--json` keeps those bytes and lets serde escape them.

use sweeper::clean::{CleanCandidate, Reason, ZombieNotice};
use sweeper::commands::clean::{format_candidate_block, format_zombie_notices};
use sweeper::commands::ports_list::format_ports_table;
use sweeper::commands::select::format_process_row;
use sweeper::json_output::HistoryJson;
use sweeper::process::ProcessInfo;

const CLEAR_SCREEN: &str = "\u{1b}[2J";
const PLACEHOLDER_CLEAR: &str = "?[2J";

fn no_color() {
    std::env::set_var("NO_COLOR", "1");
}

fn assert_no_controls(text: &str) {
    for (i, line) in text.split('\n').enumerate() {
        for c in line.chars() {
            let u = c as u32;
            assert!(
                !matches!(u, 0x00..=0x1F | 0x7F | 0x80..=0x9F),
                "control U+{u:04X} leaked on line {i}: {line:?}"
            );
        }
    }
}

fn proc(name: &str, command: Option<&str>, cwd: Option<&str>) -> ProcessInfo {
    ProcessInfo {
        uid: None,
        pid: 4242,
        ppid: 1,
        name: name.into(),
        cpu: 0.0,
        memory_bytes: 1024,
        ports: vec![3000],
        command: command.map(str::to_string),
        argv: Vec::new(),
        cwd: cwd.map(str::to_string),
        run_time_secs: 10,
        start_time: 0,
        is_zombie: false,
    }
}

#[test]
fn process_row_replaces_esc_clear_and_other_controls() {
    no_color();
    let name = format!("\u{0}\n\r\t{CLEAR_SCREEN}\u{7f}\u{80}\u{9b}\u{9f}");
    let row = format_process_row(1, &proc(&name, None, None));
    assert_eq!(
        row.lines().count(),
        1,
        "a name must not inject lines: {row:?}"
    );
    assert_no_controls(&row);
    assert!(
        row.contains(PLACEHOLDER_CLEAR),
        "ESC [ 2 J should stay visible as {PLACEHOLDER_CLEAR:?}, row={row:?}"
    );
    assert!(
        !row.contains(CLEAR_SCREEN),
        "raw clear-screen sequence leaked: {row:?}"
    );
}

#[test]
fn process_row_sanitizes_project_name_from_cwd() {
    no_color();
    let tmp = tempfile::tempdir().unwrap();
    let app = tmp.path().join(CLEAR_SCREEN);
    std::fs::create_dir_all(&app).unwrap();
    std::fs::write(app.join("package.json"), "{}\n").unwrap();
    let row = format_process_row(1, &proc("node", None, app.to_str()));
    assert_no_controls(&row);
    assert!(
        row.contains(PLACEHOLDER_CLEAR),
        "project name from the working directory leaked: {row:?}"
    );
}

#[test]
fn clean_block_sanitizes_name_and_command() {
    no_color();
    let candidate = CleanCandidate {
        process: proc(CLEAR_SCREEN, Some("node \u{1b}[2J server"), None),
        reasons: vec![Reason::Listening],
    };
    let block = format_candidate_block(&candidate);
    assert_no_controls(&block);
    assert!(
        block.contains(PLACEHOLDER_CLEAR),
        "name or command still contains the clear sequence: {block:?}"
    );
    assert!(
        block.contains("node ?[2J server") || block.contains("node ?[2J serve"),
        "command line should keep its printable text, block={block:?}"
    );
}

#[test]
fn ports_table_sanitizes_process_name() {
    no_color();
    let table = format_ports_table(&[(3000, 4242)], &[proc(CLEAR_SCREEN, None, None)]);
    assert_no_controls(&table);
    assert!(
        table.contains(PLACEHOLDER_CLEAR),
        "ports table leaked the clear sequence: {table:?}"
    );
}

#[test]
fn zombie_listing_sanitizes_names_and_action() {
    no_color();
    let notice = ZombieNotice {
        pid: 9,
        name: CLEAR_SCREEN.into(),
        parent_pid: 8,
        parent_name: "vi\u{1b}[2Jte".into(),
        suggested_action: format!("Parent {CLEAR_SCREEN} must reap it"),
    };
    let text = format_zombie_notices(&[notice]);
    assert_no_controls(&text);
    assert!(
        text.contains(PLACEHOLDER_CLEAR),
        "zombie listing leaked the clear sequence: {text:?}"
    );
    assert!(
        text.contains("vi?[2Jte"),
        "parent name should stay readable, text={text:?}"
    );
}

#[test]
fn json_keeps_original_controls_escaped_by_the_encoder() {
    let name = CLEAR_SCREEN.to_string();
    let row = HistoryJson {
        time: "2026-11-28T00:00:00Z".into(),
        pid: 7,
        name: name.clone(),
        ports: vec![3000],
        signal: "term".into(),
        result: "terminated".into(),
        project: Some(name.clone()),
    };
    let json = serde_json::to_string(&row).expect("serialize");
    assert!(
        !json.contains('\u{1b}'),
        "encoder should escape ESC rather than emit it: {json}"
    );
    assert!(
        json.contains("\\u001b"),
        "JSON should keep the original ESC as \\\\u001b: {json}"
    );
    let parsed: serde_json::Value = serde_json::from_str(&json).expect("parse");
    assert_eq!(parsed["name"], name);
    assert_eq!(parsed["project"], name);
    assert!(
        !json.contains(PLACEHOLDER_CLEAR),
        "JSON must not substitute the CLI placeholder: {json}"
    );
}
