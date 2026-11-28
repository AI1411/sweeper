use std::sync::{Arc, Barrier};
use std::thread;

use sweeper::history::{append_entry_at, load_entries_at, HistoryEntry, KillSignal};
use tempfile::tempdir;

#[test]
fn append_and_load() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("history.json");
    let e = HistoryEntry::new(123, "node", vec![3000], KillSignal::Term, "terminated");
    append_entry_at(&path, e.clone()).unwrap();
    let all = load_entries_at(&path).unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].pid, 123);
    assert_eq!(all[0].signal, KillSignal::Term);
}

#[test]
fn missing_file_loads_empty() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("missing.json");
    let all = load_entries_at(&path).unwrap();
    assert!(all.is_empty());
}

#[test]
fn empty_file_loads_empty() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("history.json");
    std::fs::write(&path, "   ").unwrap();
    let all = load_entries_at(&path).unwrap();
    assert!(all.is_empty());
}

#[test]
fn caps_at_two_hundred_entries() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("history.json");
    for i in 0..205 {
        let e = HistoryEntry::new(i, "node", vec![], KillSignal::Term, "ok");
        append_entry_at(&path, e).unwrap();
    }
    let all = load_entries_at(&path).unwrap();
    assert_eq!(all.len(), 200);
    assert_eq!(all.first().unwrap().pid, 5);
    assert_eq!(all.last().unwrap().pid, 204);
}

#[test]
fn preserves_kill_signal() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("history.json");
    let e = HistoryEntry::new(1, "node", vec![1, 2], KillSignal::Kill, "force");
    append_entry_at(&path, e).unwrap();
    let all = load_entries_at(&path).unwrap();
    assert_eq!(all[0].signal, KillSignal::Kill);
    assert_eq!(all[0].ports, vec![1, 2]);
}

#[test]
#[cfg(target_os = "linux")]
fn history_path_uses_xdg_data_dir() {
    let path = sweeper::history::history_path().expect("history path");
    let s = path.to_string_lossy();
    assert!(s.contains(".local/share"));
    assert!(s.ends_with("history.json"));
}

#[test]
#[cfg(target_os = "linux")]
fn protect_config_uses_xdg_config_dir() {
    let path = sweeper::process::protect::protect_config_path().expect("protect path");
    let s = path.to_string_lossy();
    assert!(s.contains(".config/sweeper"));
    assert!(s.ends_with("protect.toml"));
}

#[test]
fn corrupt_history_is_moved_aside_and_new_file_started() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempdir().unwrap();
    let path = dir.path().join("history.json");
    let original = b"\xff\xfe not json";
    std::fs::write(&path, original).unwrap();

    let loaded = load_entries_at(&path).expect("corrupt history should recover");
    assert!(loaded.is_empty());
    assert_eq!(
        std::fs::read(dir.path().join("history.json.corrupt")).unwrap(),
        original
    );
    let fresh = std::fs::read_to_string(&path).unwrap();
    assert!(serde_json::from_str::<serde_json::Value>(&fresh).is_ok());
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );

    append_entry_at(
        &path,
        HistoryEntry::new(3, "node", vec![], KillSignal::Term, "ok"),
    )
    .unwrap();
    let all = load_entries_at(&path).unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].pid, 3);
    assert_eq!(
        std::fs::read(dir.path().join("history.json.corrupt")).unwrap(),
        original
    );
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[test]
fn history_file_is_created_with_mode_0600() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempdir().unwrap();
    let path = dir.path().join("history.json");
    append_entry_at(
        &path,
        HistoryEntry::new(1, "node", vec![3000], KillSignal::Term, "ok"),
    )
    .unwrap();
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let names: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(names.iter().any(|name| name == "history.json"));
    assert!(names.iter().all(|name| !name.contains(".tmp")));
}

#[test]
fn concurrent_appends_keep_every_entry() {
    let dir = tempdir().unwrap();
    let path = Arc::new(dir.path().join("history.json"));
    let count = 32;
    let barrier = Arc::new(Barrier::new(count));
    let mut handles = Vec::with_capacity(count);
    for i in 0..count as u32 {
        let path = Arc::clone(&path);
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            barrier.wait();
            append_entry_at(
                &path,
                HistoryEntry::new(i, "node", vec![], KillSignal::Term, "ok"),
            )
            .expect("concurrent append");
        }));
    }
    for handle in handles {
        handle.join().expect("append thread");
    }
    let all = load_entries_at(&path).expect("history stays valid json");
    let mut pids: Vec<_> = all.iter().map(|entry| entry.pid).collect();
    pids.sort_unstable();
    let expected: Vec<_> = (0..count as u32).collect();
    assert_eq!(pids, expected);
}

#[test]
fn append_reports_unwritable_parent() {
    let dir = tempdir().unwrap();
    let blocker = dir.path().join("not-a-directory");
    std::fs::write(&blocker, "x").unwrap();
    let err = append_entry_at(
        &blocker.join("history.json"),
        HistoryEntry::new(1, "node", vec![], KillSignal::Term, "ok"),
    )
    .expect_err("parent is a file");
    assert!(!err.to_string().is_empty());
}
