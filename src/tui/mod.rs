mod app;
pub mod ui;

pub use app::App;

pub mod resources;

use std::io::{self, stdout};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use crossterm::cursor::Show;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::Backend;
use ratatui::prelude::CrosstermBackend;
use ratatui::Terminal;

use crate::history::{append_entry, entry_for_process, KillSignal};
use crate::process::kill::{kill_pids_batch, KillOptions, KillOutcome};
use crate::process::list::ProcessSnapshot;
use crate::process::ports::listening_ports_cached;
use crate::process::tree::collect_tree_pids;
use crate::tui::app::ViewMode;

enum Msg {
    Ports(Vec<(u16, u32)>),
    Resources(Box<crate::tui::resources::ResourceSnapshot>),
}

/// Restores the terminal when dropped, so a `?` after raw mode is enabled cannot skip cleanup.
struct TerminalGuard<F: FnOnce()> {
    restore: Option<F>,
}

impl TerminalGuard<fn()> {
    fn armed() -> Self {
        Self::with_restore(restore_terminal)
    }
}

impl<F: FnOnce()> TerminalGuard<F> {
    fn with_restore(restore: F) -> Self {
        Self {
            restore: Some(restore),
        }
    }
}

impl<F: FnOnce()> Drop for TerminalGuard<F> {
    fn drop(&mut self) {
        if let Some(restore) = self.restore.take() {
            restore();
        }
    }
}

#[cfg(test)]
thread_local! {
    static RESTORE_OVERRIDE: std::cell::RefCell<Option<Box<dyn Fn()>>> =
        std::cell::RefCell::new(None);
}

fn restore_terminal() {
    #[cfg(test)]
    if RESTORE_OVERRIDE.with(|slot| {
        if let Some(restore) = slot.borrow_mut().take() {
            restore();
            true
        } else {
            false
        }
    }) {
        return;
    }

    // Each step is attempted on its own so one failure cannot skip the rest.
    // A second restore (panic hook, then `Drop`) is quiet when raw mode is already off.
    if crossterm::terminal::is_raw_mode_enabled().unwrap_or(false) {
        if let Err(err) = disable_raw_mode() {
            eprintln!("Failed to restore terminal: {err}");
        }
    }
    if let Err(err) = execute!(stdout(), LeaveAlternateScreen, Show) {
        eprintln!("Failed to restore terminal: {err}");
    }
}

/// Restores the terminal, then runs the previous hook so the panic message is readable.
fn install_terminal_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_terminal();
        previous(info);
    }));
}

pub fn run(allow_other_users: bool) -> anyhow::Result<()> {
    install_terminal_panic_hook();
    enable_raw_mode()?;
    let _guard = TerminalGuard::armed();
    execute!(stdout(), EnterAlternateScreen)?;
    let mut terminal = Terminal::new(CrosstermBackend::new(stdout()))?;
    run_session(&mut terminal, allow_other_users)
}

fn run_session<B: Backend>(
    terminal: &mut Terminal<B>,
    allow_other_users: bool,
) -> anyhow::Result<()> {
    let snapshot = ProcessSnapshot::new();
    let mut app = App::new(snapshot);
    app.allow_other_users = allow_other_users;

    let (tx, rx) = mpsc::channel();
    spawn_port_loader(tx.clone());
    spawn_resource_loader(tx.clone());
    run_event_loop(terminal, &mut app, &rx, &tx, &mut CrosstermEvents)
}

trait EventSource {
    fn poll(&mut self, timeout: Duration) -> io::Result<bool>;
    fn read(&mut self) -> io::Result<Event>;
}

struct CrosstermEvents;

impl EventSource for CrosstermEvents {
    fn poll(&mut self, timeout: Duration) -> io::Result<bool> {
        event::poll(timeout)
    }

    fn read(&mut self) -> io::Result<Event> {
        event::read()
    }
}

fn run_event_loop<B: Backend, E: EventSource>(
    terminal: &mut Terminal<B>,
    app: &mut App,
    rx: &mpsc::Receiver<Msg>,
    tx: &mpsc::Sender<Msg>,
    events: &mut E,
) -> anyhow::Result<()> {
    let tick_rate = Duration::from_millis(250);
    let mut last_tick = Instant::now();
    let data_refresh_rate = Duration::from_secs(tui_data_refresh_secs());
    let port_refresh_rate = Duration::from_secs(10);
    let mut last_data_refresh = Instant::now();
    let mut last_port_refresh = Instant::now();

    loop {
        while let Ok(msg) = rx.try_recv() {
            match msg {
                Msg::Ports(ports) => {
                    app.apply_ports(&ports);
                }
                Msg::Resources(snapshot) => {
                    app.apply_resource_snapshot(*snapshot);
                }
            }
        }

        if app.dirty {
            terminal.draw(|frame| ui::draw(frame, app))?;
            app.clear_dirty();
        }

        let timeout = tick_rate.saturating_sub(last_tick.elapsed());
        if events.poll(timeout)? {
            match events.read()? {
                Event::Key(key) => {
                    if key.kind != KeyEventKind::Press {
                        continue;
                    }
                    app.mark_dirty();
                    if handle_key(app, key, tx, terminal)? {
                        break;
                    }
                }
                Event::Resize(_, _) => {
                    app.mark_dirty();
                }
                _ => {}
            }
        }

        if last_tick.elapsed() >= tick_rate {
            last_tick = Instant::now();
        }

        if app.should_auto_refresh_stats() && last_data_refresh.elapsed() >= data_refresh_rate {
            last_data_refresh = Instant::now();
            app.refresh_stats();
        }

        if app.view_mode == ViewMode::Processes
            && !app.resources_open
            && !app.is_confirming_kill()
            && !app.is_confirming_reclaim()
            && last_port_refresh.elapsed() >= port_refresh_rate
        {
            last_port_refresh = Instant::now();
            spawn_port_loader(tx.clone());
        }

        if app.should_quit {
            break;
        }
    }
    Ok(())
}

fn tui_data_refresh_secs() -> u64 {
    crate::config::effective_tui_refresh_secs()
}

fn spawn_resource_loader(tx: mpsc::Sender<Msg>) {
    thread::spawn(move || {
        let snapshot = crate::tui::resources::load_resource_snapshot();
        let _ = tx.send(Msg::Resources(Box::new(snapshot)));
    });
}

fn spawn_port_loader(tx: mpsc::Sender<Msg>) {
    thread::spawn(move || {
        if let Ok(ports) = listening_ports_cached(false) {
            let _ = tx.send(Msg::Ports(ports));
        } else {
            let _ = tx.send(Msg::Ports(Vec::new()));
        }
    });
}

fn handle_key<B: Backend>(
    app: &mut App,
    key: KeyEvent,
    tx: &mpsc::Sender<Msg>,
    terminal: &mut Terminal<B>,
) -> anyhow::Result<bool> {
    if key.kind != KeyEventKind::Press {
        return Ok(false);
    }
    if app.is_confirming_reclaim() {
        match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') => {
                app.confirming_reclaim = false;
                run_reclaim(app)?;
            }
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                app.cancel_reclaim_confirm();
            }
            _ => {}
        }
        return Ok(false);
    }
    if app.is_confirming_kill() {
        match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') => {
                if let Some(pending) = app.take_pending_kill() {
                    kill_selection(app, pending.force, pending.tree);
                }
            }
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                app.cancel_kill_confirm();
            }
            _ => {}
        }
        return Ok(false);
    }
    if is_kill_preview_key(key) {
        let (force, tree) = kill_preview_flags(key);
        request_kill_preview(app, terminal, force, tree)?;
        return Ok(false);
    }
    if key.code == KeyCode::Char('r') {
        crate::process::ports::clear_port_cache();
        app.refresh();
        app.status = "Refreshing processes + ports…".into();
        spawn_port_loader(tx.clone());
        return Ok(false);
    }
    Ok(handle_key_event(app, key))
}

fn is_kill_preview_key(key: KeyEvent) -> bool {
    if key.kind != KeyEventKind::Press {
        return false;
    }
    matches!(
        key.code,
        KeyCode::Char('k') | KeyCode::Char('K') | KeyCode::Char('t') | KeyCode::Char('T')
    )
}

fn kill_preview_flags(key: KeyEvent) -> (bool, bool) {
    match key.code {
        KeyCode::Char('K') => (true, false),
        KeyCode::Char('t') => (false, true),
        KeyCode::Char('T') => (true, true),
        _ => (false, false),
    }
}

/// Handle a key press without drawing. Returns `true` when the TUI should exit.
pub fn handle_key_event(app: &mut App, key: KeyEvent) -> bool {
    if key.kind != KeyEventKind::Press {
        return false;
    }
    let code = key.code;

    if app.searching {
        match code {
            KeyCode::Esc => {
                app.searching = false;
            }
            KeyCode::Enter => {
                app.searching = false;
            }
            KeyCode::Backspace => {
                app.query.pop();
                app.refilter();
            }
            KeyCode::Char(c) => {
                app.query.push(c);
                app.refilter();
            }
            _ => {}
        }
        return false;
    }

    if app.show_help_overlay {
        match code {
            KeyCode::Char('?') | KeyCode::Esc => {
                app.show_help_overlay = false;
            }
            _ => {}
        }
        return false;
    }

    if key.modifiers.contains(KeyModifiers::CONTROL) {
        match code {
            KeyCode::Char('u') | KeyCode::Char('U') => {
                app.move_page_up(app.viewport_rows);
                return false;
            }
            KeyCode::Char('d') | KeyCode::Char('D') => {
                app.move_page_down(app.viewport_rows);
                return false;
            }
            _ => {}
        }
    }

    match code {
        KeyCode::Char('q') => {
            app.should_quit = true;
            return true;
        }
        KeyCode::Esc => {
            if app.resources_open {
                app.toggle_resources_view();
            } else if app.show_detail {
                app.show_detail = false;
            } else if app.expanded_project.is_some() {
                app.collapse_project();
            } else {
                app.should_quit = true;
                return true;
            }
        }
        KeyCode::Enter => {
            if app.in_project_list() {
                app.toggle_project_expand();
            } else {
                app.toggle_detail();
            }
        }
        KeyCode::Char('i') => app.toggle_detail(),
        KeyCode::Char('/') => {
            app.searching = true;
        }
        KeyCode::Char('?') => {
            app.show_help_overlay = true;
        }
        KeyCode::Up => app.move_up(),
        KeyCode::Down | KeyCode::Char('j') => app.move_down(),
        KeyCode::PageUp => app.move_page_up(app.viewport_rows),
        KeyCode::PageDown => app.move_page_down(app.viewport_rows),
        KeyCode::Char('g') => app.move_first(),
        KeyCode::Char('G') => app.move_last(),
        KeyCode::Char(' ') => app.toggle_select_current(),
        KeyCode::Char('k') | KeyCode::Char('K') | KeyCode::Char('t') | KeyCode::Char('T') => {
            let (force, tree) = kill_preview_flags(key);
            app.request_kill_confirm(force, tree);
        }
        KeyCode::Char('p') => app.toggle_ports_only(),
        KeyCode::Char('s') => app.toggle_sort_mode(),
        KeyCode::Char('e') => app.toggle_tree_view(),
        KeyCode::Char('P') => app.toggle_project_view(),
        KeyCode::Char('c') => app.toggle_clean_view(),
        KeyCode::Char('H') => app.toggle_clean_high_only(),
        KeyCode::Char('o') | KeyCode::Char('O') => app.toggle_resources_view(),
        KeyCode::Char('R') if app.resources_open => app.request_reclaim_confirm(),
        KeyCode::Char('C') if app.resources_open => {
            app.set_resource_panel(crate::tui::resources::ResourcePanel::Containers);
        }
        KeyCode::Char('D') if app.resources_open => {
            app.set_resource_panel(crate::tui::resources::ResourcePanel::Docker);
        }
        KeyCode::Char(c) if !app.resources_open && !c.is_control() && !c.is_whitespace() => {
            app.searching = true;
            app.query.push(c);
            app.refilter();
        }
        _ => {}
    }
    false
}

fn request_kill_preview<B: Backend>(
    app: &mut App,
    terminal: &mut Terminal<B>,
    force: bool,
    tree: bool,
) -> anyhow::Result<()> {
    app.request_kill_confirm(force, tree);
    terminal.draw(|frame| ui::draw(frame, app))?;
    Ok(())
}

fn kill_selection(app: &mut App, force: bool, tree: bool) {
    let roots = app.pids_to_kill();
    if roots.is_empty() {
        app.status = "Nothing to kill".into();
        return;
    }

    let pids = if tree {
        collect_tree_pids(&app.processes, &roots)
    } else {
        roots
    };

    let targets: Vec<(u32, String, u64)> = pids
        .iter()
        .map(|pid| {
            let info = app.processes.iter().find(|p| p.pid == *pid);
            let name = info.map(|p| p.name.clone()).unwrap_or_else(|| "?".into());
            let start_time = info.map(|p| p.start_time).unwrap_or(0);
            (*pid, name, start_time)
        })
        .collect();
    let target_refs: Vec<(u32, &str, u64)> = targets
        .iter()
        .map(|(pid, name, start_time)| (*pid, name.as_str(), *start_time))
        .collect();
    let outcomes =
        match kill_pids_batch(&target_refs, KillOptions::new(force, app.allow_other_users)) {
            Ok(outcomes) => outcomes,
            Err(err) => {
                app.status = format!("Kill failed: {err}");
                return;
            }
        };

    let mut killed = 0;
    let mut results = Vec::new();
    for ((pid, name, _), (_, outcome)) in targets.into_iter().zip(outcomes) {
        let info = app.processes.iter().find(|p| p.pid == pid);
        let ports = info.map(|p| p.ports.clone()).unwrap_or_default();
        let mem = info.map(|p| p.memory_bytes).unwrap_or(0);

        let signal = if force && matches!(outcome, KillOutcome::ForceKilled) {
            KillSignal::Kill
        } else {
            KillSignal::Term
        };
        let _ = append_entry(entry_for_process(
            pid,
            &name,
            ports.clone(),
            signal,
            outcome.to_string(),
            info,
        ));
        let result = crate::report::KillResult::new(mem, ports, outcome);
        if result.is_success() {
            killed += 1;
        }
        results.push(result);
    }

    app.refresh();
    if let Ok(ports) = listening_ports_cached(false) {
        app.apply_ports(&ports);
    }
    let kind = if tree { "tree " } else { "" };
    let freed = crate::report::freed_bytes_from_results(&results);
    let released = crate::report::released_ports(&results);
    let mb = freed as f64 / (1024.0 * 1024.0);
    let ports_hint = if released.is_empty() {
        String::new()
    } else {
        let list = released
            .iter()
            .map(|p| format!(":{p}"))
            .collect::<Vec<_>>()
            .join(", ");
        format!("; ports {list}")
    };
    let skipped: Vec<String> = results
        .iter()
        .filter_map(|result| match result.outcome {
            KillOutcome::SkippedProtected(_)
            | KillOutcome::AlreadyGone
            | KillOutcome::PermissionDenied => Some(result.outcome.to_string()),
            _ => None,
        })
        .collect();
    let skip_hint = if skipped.is_empty() {
        String::new()
    } else {
        format!("; skipped {}", skipped.join(", "))
    };
    app.status = format!(
        "Killed {killed} {kind}process(es); ~{mb:.0} MB freed (estimate){ports_hint}{skip_hint}"
    );
    let _ = io::Write::flush(&mut io::stdout());
}

fn run_reclaim(app: &mut App) -> anyhow::Result<()> {
    use crate::memory::{execute_reclaim, format_bytes, format_reclaim_result, LiveReclaimBackend};
    let backend = LiveReclaimBackend;
    match execute_reclaim(&backend, false) {
        Ok((_, Some(result))) => {
            app.status = if result.success {
                format!("Reclaimed {}", format_bytes(result.recovered_bytes))
            } else {
                "Reclaim completed with no measurable reduction".into()
            };
            app.resource_snapshot = crate::tui::resources::load_resource_snapshot();
            let _ =
                io::Write::write_all(&mut io::stdout(), format_reclaim_result(&result).as_bytes());
        }
        Err(e) => app.status = format!("Reclaim failed: {e}"),
        Ok((_, None)) => app.status = "Reclaim produced no result".into(),
    }
    let _ = io::Write::flush(&mut io::stdout());
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::io;
    use std::sync::mpsc;
    use std::time::Duration;

    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    use std::panic::AssertUnwindSafe;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, MutexGuard};

    use super::{install_terminal_panic_hook, run_event_loop, EventSource, TerminalGuard};
    use crate::error::SweeperError;
    use crate::process::kill::set_kill_hook;
    use crate::process::ProcessInfo;
    use crate::tui::App;

    struct ClearKillHook;

    impl Drop for ClearKillHook {
        fn drop(&mut self) {
            set_kill_hook(None);
        }
    }

    type PanicHook = Box<dyn Fn(&std::panic::PanicHookInfo<'_>) + Send + Sync>;

    struct HookReset {
        previous: Option<PanicHook>,
    }

    impl Drop for HookReset {
        fn drop(&mut self) {
            if let Some(previous) = self.previous.take() {
                std::panic::set_hook(previous);
            }
        }
    }

    struct ClearRestoreOverride;

    impl Drop for ClearRestoreOverride {
        fn drop(&mut self) {
            super::RESTORE_OVERRIDE.with(|slot| {
                slot.borrow_mut().take();
            });
        }
    }

    struct ScriptedEvents {
        events: VecDeque<Event>,
        idle_polls: u32,
    }

    impl EventSource for ScriptedEvents {
        fn poll(&mut self, _timeout: Duration) -> io::Result<bool> {
            if self.events.is_empty() {
                self.idle_polls += 1;
                if self.idle_polls > 2 {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "event loop did not stop",
                    ));
                }
                return Ok(false);
            }
            Ok(true)
        }

        fn read(&mut self) -> io::Result<Event> {
            self.events
                .pop_front()
                .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "no scripted event"))
        }
    }

    fn press(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn fixture_proc() -> ProcessInfo {
        ProcessInfo {
            pid: 2_000_000_123,
            ppid: 1,
            name: "fixture-worker".into(),
            cpu: 0.0,
            memory_bytes: 1024,
            ports: vec![3000],
            command: None,
            argv: Vec::new(),
            cwd: None,
            run_time_secs: 0,
            start_time: 1_700_000_000,
            is_zombie: false,
        }
    }

    fn buffer_text(terminal: &Terminal<TestBackend>) -> String {
        let buffer = terminal.backend().buffer();
        let area = *buffer.area();
        let mut lines = Vec::new();
        for y in 0..area.height {
            let mut line = String::new();
            for x in 0..area.width {
                if let Some(cell) = buffer.cell((x, y)) {
                    line.push_str(cell.symbol());
                }
            }
            lines.push(line);
        }
        lines.join("\n")
    }

    #[test]
    fn kill_hook_error_stays_on_status_line_and_does_not_end_the_loop() {
        let _lock = crate::process::kill::lock_kill_hooks_for_test();
        let _clear = ClearKillHook;
        set_kill_hook(Some(Box::new(|pid, _, _| {
            Err(SweeperError::Kill(pid, "EPERM".into()))
        })));

        let backend = TestBackend::new(100, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut app = App::with_processes(vec![fixture_proc()]);
        app.allow_other_users = true;
        let (tx, rx) = mpsc::channel();
        let mut events = ScriptedEvents {
            events: VecDeque::from([
                press(KeyCode::Char('k')),
                press(KeyCode::Char('y')),
                press(KeyCode::Char('q')),
            ]),
            idle_polls: 0,
        };

        let result = run_event_loop(&mut terminal, &mut app, &rx, &tx, &mut events);

        assert!(result.is_ok(), "kill error ended the loop: {result:?}");
        assert!(
            app.should_quit,
            "loop stopped before the quit key; status: {}",
            app.status
        );
        assert!(
            app.status.contains("Kill failed"),
            "status should show the kill error, got {}",
            app.status
        );
        assert!(
            app.status.contains("EPERM"),
            "status should include the kill error, got {}",
            app.status
        );
        let drawn = buffer_text(&terminal);
        assert!(
            drawn.contains("Kill failed"),
            "status line was not drawn:\n{drawn}"
        );
    }

    #[test]
    fn terminal_guard_restores_when_scope_returns_error() {
        let restored = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&restored);
        let result: Result<(), &str> = (|| {
            let _guard = TerminalGuard::with_restore(move || flag.store(true, Ordering::SeqCst));
            Err("draw failed")?;
            #[allow(unreachable_code)]
            Ok(())
        })();
        assert!(result.is_err());
        assert!(restored.load(Ordering::SeqCst));
    }

    #[test]
    fn terminal_guard_restores_when_scope_panics() {
        let restored = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&restored);
        let caught = std::panic::catch_unwind(AssertUnwindSafe(|| {
            let _guard = TerminalGuard::with_restore(move || flag.store(true, Ordering::SeqCst));
            panic!("event loop");
        }));
        assert!(caught.is_err());
        assert!(restored.load(Ordering::SeqCst));
    }

    #[test]
    fn armed_terminal_guard_calls_restore_on_drop() {
        let _clear = ClearRestoreOverride;
        let restored = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&restored);
        super::RESTORE_OVERRIDE.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || flag.store(true, Ordering::SeqCst)));
        });
        {
            let _guard = TerminalGuard::armed();
        }
        assert!(restored.load(Ordering::SeqCst));
    }

    #[test]
    fn panic_hook_restores_terminal_before_the_panic_message() {
        let _hook_lock = panic_hook_lock();
        let _clear = ClearRestoreOverride;
        let log = Arc::new(Mutex::new(Vec::new()));
        let harness = std::panic::take_hook();
        let mut reset = HookReset {
            previous: Some(harness),
        };

        let print_log = Arc::clone(&log);
        std::panic::set_hook(Box::new(move |_| {
            print_log
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .push("print");
        }));

        let restore_log = Arc::clone(&log);
        super::RESTORE_OVERRIDE.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                restore_log
                    .lock()
                    .unwrap_or_else(|err| err.into_inner())
                    .push("restore");
            }));
        });

        install_terminal_panic_hook();
        let caught = std::panic::catch_unwind(|| panic!("tui boom"));
        if let Some(previous) = reset.previous.take() {
            std::panic::set_hook(previous);
        }

        assert!(caught.is_err());
        assert_eq!(
            log.lock().unwrap_or_else(|err| err.into_inner()).as_slice(),
            ["restore", "print"]
        );
    }

    fn panic_hook_lock() -> MutexGuard<'static, ()> {
        static LOCK: Mutex<()> = Mutex::new(());
        LOCK.lock().unwrap_or_else(|err| err.into_inner())
    }
}
