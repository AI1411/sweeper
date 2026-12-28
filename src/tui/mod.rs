mod app;
pub mod ui;

pub use app::{App, PendingKill};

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

use crate::error::SweeperError;
use crate::kill_flow::{
    execute_planned_kills, format_kill_failure, format_tui_kill_status, KillUi, PlannedKill,
};
use crate::process::kill::TermWaitProgress;
use crate::process::list::ProcessSnapshot;
use crate::process::ports::listening_ports_cached;
use crate::process::tree::collect_tree_pids;
use crate::process::ProcessInfo;
use crate::tui::app::{InflightKill, ViewMode};

enum Msg {
    Ports(Vec<(u16, u32)>),
    Resources(Box<crate::tui::resources::ResourceSnapshot>),
    KillProgress(TermWaitProgress),
    KillFinished(std::result::Result<String, String>),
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
    static TEST_STATUSES: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
fn publish_test_status(status: &str) {
    TEST_STATUSES.with(|slot| {
        let mut statuses = slot.borrow_mut();
        if statuses.last().map(String::as_str) != Some(status) {
            statuses.push(status.to_string());
        }
    });
}

#[cfg(test)]
fn test_status() -> String {
    TEST_STATUSES.with(|slot| slot.borrow().last().cloned().unwrap_or_default())
}

#[cfg(test)]
fn take_test_statuses() -> Vec<String> {
    TEST_STATUSES.with(|slot| std::mem::take(&mut *slot.borrow_mut()))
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
        drain_messages(app, rx);

        if app.kill_in_progress {
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(Msg::KillFinished(result)) => {
                    finish_kill(app, result);
                    continue;
                }
                Ok(msg) => {
                    apply_message(app, msg);
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    app.kill_in_progress = false;
                }
            }
        }

        if app.dirty {
            terminal
                .draw(|frame| ui::draw(frame, app))
                .map_err(|err| anyhow::anyhow!("{err}"))?;
            #[cfg(test)]
            publish_test_status(&app.status);
            app.clear_dirty();
        }

        if app.should_quit && !app.kill_in_progress {
            break;
        }

        let timeout = tick_rate.saturating_sub(last_tick.elapsed());
        if events.poll(timeout)? {
            match events.read()? {
                Event::Key(key) => {
                    if key.kind != KeyEventKind::Press {
                        continue;
                    }
                    app.mark_dirty();
                    let quit = handle_key(app, key, tx, terminal)?;
                    if quit && !app.kill_in_progress {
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
            && !app.kill_in_progress
            && last_port_refresh.elapsed() >= port_refresh_rate
        {
            last_port_refresh = Instant::now();
            spawn_port_loader(tx.clone());
        }

        if app.should_quit && !app.kill_in_progress {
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
    // Control chords never fall through to the plain letter bindings. Ctrl+C quits
    // from every mode, including the confirm prompts handled below.
    if let Some(quit) = handle_control_key(app, key) {
        return Ok(quit);
    }
    if app.kill_in_progress {
        if matches!(key.code, KeyCode::Char('q')) {
            app.should_quit = true;
            app.mark_dirty();
        }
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
                    begin_kill(app, pending, tx);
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

/// `Some(quit)` when `key` carries Control and has been consumed.
/// Bound chords are Ctrl+C (quit) and Ctrl+U / Ctrl+D (page). Anything else is a no-op.
fn handle_control_key(app: &mut App, key: KeyEvent) -> Option<bool> {
    if !key.modifiers.contains(KeyModifiers::CONTROL) {
        return None;
    }
    match key.code {
        KeyCode::Char('c') | KeyCode::Char('C') => {
            app.should_quit = true;
            Some(true)
        }
        KeyCode::Char('u') | KeyCode::Char('U') => {
            app.move_page_up(app.viewport_rows);
            Some(false)
        }
        KeyCode::Char('d') | KeyCode::Char('D') => {
            app.move_page_down(app.viewport_rows);
            Some(false)
        }
        _ => Some(false),
    }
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
    if let Some(quit) = handle_control_key(app, key) {
        return quit;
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
    terminal
        .draw(|frame| ui::draw(frame, app))
        .map_err(|err| anyhow::anyhow!("{err}"))?;
    Ok(())
}

fn drain_messages(app: &mut App, rx: &mpsc::Receiver<Msg>) {
    let mut finished = None;
    while let Ok(msg) = rx.try_recv() {
        match msg {
            Msg::KillFinished(result) => finished = Some(result),
            other => apply_message(app, other),
        }
    }
    if let Some(result) = finished {
        finish_kill(app, result);
    }
}

fn apply_message(app: &mut App, msg: Msg) {
    match msg {
        Msg::Ports(ports) => {
            let status = kill_status_to_keep(app);
            app.apply_ports(&ports);
            restore_kill_status(app, status);
        }
        Msg::Resources(snapshot) => {
            let status = kill_status_to_keep(app);
            app.apply_resource_snapshot(*snapshot);
            restore_kill_status(app, status);
        }
        Msg::KillProgress(progress) => {
            if app.kill_in_progress && progress.alive > 0 {
                app.status = format_wait_status(progress);
                app.mark_dirty();
            }
        }
        Msg::KillFinished(result) => finish_kill(app, result),
    }
}

fn kill_status_to_keep(app: &App) -> Option<String> {
    app.kill_in_progress.then(|| app.status.clone())
}

fn restore_kill_status(app: &mut App, status: Option<String>) {
    if let Some(status) = status {
        app.status = status;
        app.mark_dirty();
    }
}

fn format_wait_status(progress: TermWaitProgress) -> String {
    format!(
        "Waiting for {}/{} process(es) to exit… {:.1}s",
        progress.alive,
        progress.total,
        progress.elapsed.as_secs_f32()
    )
}

struct KillFinishedOnDrop {
    tx: mpsc::Sender<Msg>,
    armed: bool,
}

impl Drop for KillFinishedOnDrop {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.tx.send(Msg::KillFinished(Err(format_kill_failure(
                &SweeperError::Kill(0, "kill interrupted".into()),
            ))));
        }
    }
}

/// Force is chosen with `K` / `T` before the batch. Survivors are not prompted.
struct TuiKillUi {
    tx: mpsc::Sender<Msg>,
    tree: bool,
    summary: Option<String>,
}

impl KillUi for TuiKillUi {
    fn confirm_force(&mut self, _pid: u32) -> anyhow::Result<bool> {
        Ok(false)
    }

    fn on_wait(&mut self, progress: TermWaitProgress) {
        let _ = self.tx.send(Msg::KillProgress(progress));
    }

    fn report_summary(&mut self, results: &[crate::report::KillResult]) {
        self.summary = Some(format_tui_kill_status(self.tree, results));
    }
}

fn begin_kill(app: &mut App, pending: PendingKill, tx: &mpsc::Sender<Msg>) {
    let PendingKill {
        force,
        tree,
        pids: roots,
    } = pending;
    if roots.is_empty() {
        app.status = "Nothing to kill".into();
        app.mark_dirty();
        return;
    }

    let pids = if tree {
        collect_tree_pids(&app.processes, &roots)
    } else {
        roots
    };
    let planned: Vec<PlannedKill> = pids
        .iter()
        .map(|pid| {
            PlannedKill::new(
                app.processes
                    .iter()
                    .find(|process| process.pid == *pid)
                    .cloned()
                    .unwrap_or_else(|| unknown_process(*pid)),
            )
        })
        .collect();
    let allow_other_users = app.allow_other_users;
    let count = planned.len();
    app.inflight_kill = Some(InflightKill);
    app.kill_in_progress = true;
    app.status = format!("Terminating {count} process(es)…");
    app.mark_dirty();

    let tx_worker = tx.clone();
    thread::spawn(move || {
        let tx_done = tx_worker.clone();
        let mut guard = KillFinishedOnDrop {
            tx: tx_worker,
            armed: true,
        };
        let mut ui = TuiKillUi {
            tx: tx_done.clone(),
            tree,
            summary: None,
        };
        let finished = match execute_planned_kills(&planned, force, allow_other_users, &mut ui) {
            Ok(_) => Ok(ui.summary.take().unwrap_or_default()),
            Err(err) => Err(format_kill_failure(&err)),
        };
        guard.armed = false;
        let _ = tx_done.send(Msg::KillFinished(finished));
    });
}

fn unknown_process(pid: u32) -> ProcessInfo {
    ProcessInfo {
        uid: None,
        pid,
        ppid: 0,
        name: "?".into(),
        cpu: 0.0,
        memory_bytes: 0,
        ports: Vec::new(),
        command: None,
        argv: Vec::new(),
        cwd: None,
        run_time_secs: 0,
        start_time: 0,
        is_zombie: false,
    }
}

fn finish_kill(app: &mut App, result: std::result::Result<String, String>) {
    app.kill_in_progress = false;
    if app.inflight_kill.take().is_none() {
        return;
    }
    app.status = match result {
        Ok(status) => {
            app.refresh();
            if let Ok(ports) = listening_ports_cached(false) {
                app.apply_ports(&ports);
            }
            status
        }
        Err(status) => status,
    };
    app.mark_dirty();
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
    use crate::process::kill::{set_kill_hook, set_term_wait_hook, KillOutcome};
    use crate::process::ProcessInfo;
    use crate::tui::App;

    struct ClearKillHook;

    impl Drop for ClearKillHook {
        fn drop(&mut self) {
            set_kill_hook(None);
            set_term_wait_hook(None);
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
        /// When set, `y` starts a kill whose wait blocks until this flag is set.
        release_wait: Option<Arc<AtomicBool>>,
        saw_progress: bool,
    }

    impl EventSource for ScriptedEvents {
        fn poll(&mut self, _timeout: Duration) -> io::Result<bool> {
            if self.release_wait.is_some() {
                let status = super::test_status();
                if status.contains("Waiting") {
                    self.saw_progress = true;
                    if let Some(flag) = &self.release_wait {
                        flag.store(true, Ordering::SeqCst);
                    }
                }
                if self.events.is_empty() && self.saw_progress && status.contains("Killed") {
                    self.events.push_back(press(KeyCode::Char('q')));
                }
            }
            if self.events.is_empty() {
                self.idle_polls += 1;
                let limit = if self.release_wait.is_some() { 80 } else { 2 };
                if self.idle_polls > limit {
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

    fn ctrl_key(code: char) -> Event {
        Event::Key(KeyEvent::new(KeyCode::Char(code), KeyModifiers::CONTROL))
    }

    fn run_script(app: &mut App, keys: Vec<Event>) -> anyhow::Result<()> {
        let backend = TestBackend::new(100, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        let (tx, rx) = mpsc::channel();
        let mut events = ScriptedEvents {
            events: VecDeque::from(keys),
            idle_polls: 0,
            release_wait: None,
            saw_progress: false,
        };
        run_event_loop(&mut terminal, app, &rx, &tx, &mut events)
    }

    #[test]
    fn ctrl_c_on_confirm_quits_and_restores_the_terminal() {
        let restored = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&restored);
        let mut app = App::with_processes(vec![fixture_proc()]);
        {
            let _guard = TerminalGuard::with_restore(move || flag.store(true, Ordering::SeqCst));
            let result = run_script(&mut app, vec![press(KeyCode::Char('k')), ctrl_key('c')]);
            assert!(result.is_ok(), "event loop failed: {result:?}");
            assert!(app.should_quit);
            assert!(
                app.is_confirming_kill(),
                "Ctrl+C should quit without answering the kill prompt"
            );
            assert!(
                !restored.load(Ordering::SeqCst),
                "terminal restore runs when the session guard drops"
            );
        }
        assert!(
            restored.load(Ordering::SeqCst),
            "leaving the event loop should restore the terminal"
        );

        let restored = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&restored);
        let mut app = App::with_processes(vec![fixture_proc()]);
        app.confirming_reclaim = true;
        {
            let _guard = TerminalGuard::with_restore(move || flag.store(true, Ordering::SeqCst));
            let result = run_script(&mut app, vec![ctrl_key('c')]);
            assert!(result.is_ok(), "event loop failed: {result:?}");
            assert!(app.should_quit);
            assert!(
                app.is_confirming_reclaim(),
                "Ctrl+C should quit without running reclaim"
            );
        }
        assert!(restored.load(Ordering::SeqCst));
    }

    #[test]
    fn unbound_control_keys_do_not_run_modal_actions() {
        let mut app = App::with_processes(vec![fixture_proc()]);
        let result = run_script(&mut app, vec![ctrl_key('k'), press(KeyCode::Char('q'))]);
        assert!(result.is_ok(), "event loop failed: {result:?}");
        assert!(!app.is_confirming_kill());
        assert!(app.should_quit);

        let mut app = App::with_processes(vec![fixture_proc()]);
        let result = run_script(&mut app, vec![ctrl_key('r'), press(KeyCode::Char('q'))]);
        assert!(result.is_ok(), "event loop failed: {result:?}");
        assert!(
            !app.status.contains("Refreshing"),
            "Ctrl+R should not refresh, status: {}",
            app.status
        );
        assert!(app.should_quit);
    }

    fn fixture_proc() -> ProcessInfo {
        ProcessInfo {
            uid: None,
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
            release_wait: None,
            saw_progress: false,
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
        // `catch_unwind` still runs the process-wide panic hook. Hold the same
        // lock as the hook test so the two cannot swap that hook under each other.
        let _hook_lock = panic_hook_lock();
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
        std::panic::set_hook(Box::new(move |info| {
            let ours = info
                .payload()
                .downcast_ref::<&str>()
                .is_some_and(|message| *message == "tui boom");
            if ours {
                print_log
                    .lock()
                    .unwrap_or_else(|err| err.into_inner())
                    .push("print");
            }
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

    #[test]
    fn kill_wait_runs_off_the_ui_thread_and_shows_progress() {
        let _lock = crate::process::kill::lock_kill_hooks_for_test();
        let _clear = ClearKillHook;
        let _ = super::take_test_statuses();
        let release = Arc::new(AtomicBool::new(false));
        let batches = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&batches);
        set_kill_hook(Some(Box::new(|_, _, _| Ok(KillOutcome::Terminated))));
        set_term_wait_hook(Some(Box::new({
            let release = Arc::clone(&release);
            move |count| {
                seen.lock()
                    .unwrap_or_else(|err| err.into_inner())
                    .push(count);
                let started = std::time::Instant::now();
                while !release.load(Ordering::SeqCst) {
                    if started.elapsed() > Duration::from_secs(3) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        })));

        let processes = vec![
            fixture_at(2_100_000_011),
            fixture_at(2_100_000_012),
            fixture_at(2_100_000_013),
        ];
        let backend = TestBackend::new(100, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut app = App::with_processes(processes);
        app.allow_other_users = true;
        app.selected
            .extend([2_100_000_011, 2_100_000_012, 2_100_000_013]);
        let (tx, rx) = mpsc::channel();
        let mut events = ScriptedEvents {
            events: VecDeque::from([press(KeyCode::Char('k')), press(KeyCode::Char('y'))]),
            idle_polls: 0,
            release_wait: Some(Arc::clone(&release)),
            saw_progress: false,
        };

        let result = run_event_loop(&mut terminal, &mut app, &rx, &tx, &mut events);

        assert!(result.is_ok(), "event loop failed: {result:?}");
        assert!(
            events.saw_progress,
            "UI thread never drew progress while the wait was still running; statuses: {:?}",
            super::take_test_statuses()
        );
        let statuses = super::take_test_statuses();
        let waiting = statuses
            .iter()
            .position(|status| status.contains("Waiting"));
        let killed = statuses.iter().position(|status| status.contains("Killed"));
        assert!(
            waiting.is_some() && killed.is_some() && waiting < killed,
            "progress should be drawn before the kill finishes: {statuses:?}"
        );
        assert_eq!(
            batches
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .as_slice(),
            &[3],
            "one wait for the whole selection"
        );
        assert!(app.status.contains("Killed 3"), "status: {}", app.status);
        assert!(buffer_text(&terminal).contains("Killed 3"));
    }

    fn fixture_at(pid: u32) -> ProcessInfo {
        let mut process = fixture_proc();
        process.pid = pid;
        process
    }
}
