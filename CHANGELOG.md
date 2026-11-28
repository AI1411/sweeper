# Changelog

All notable changes to Sweeper are documented in this file.

## Unreleased

- Upgrade `sysinfo` from 0.33.1 to 0.40.4. `System::new` and `System::new_all` now return `Result`. CPU sampling records a baseline refresh before the interval, because the first cycle stays at 0%. Process refresh keeps the `multithread` feature, which is no longer a default.
- Upgrade `ratatui` from 0.29.0 to 0.30.2. The TUI still uses the crossterm backend, and the upgrade drops the leftover `crossterm` 0.28.1 copy. Draw errors are wrapped because `Backend::Error` is no longer `Send` and `Sync`.
- Upgrade the direct `crossterm` dependency from 0.28.1 to 0.29.0. Raw mode, alternate screen, and key events use the same calls.
- Upgrade `nix` from 0.29.0 to 0.32.0. Signal, flock, and process calls keep the same `nix` wrappers; `pipe` now returns owned file descriptors.
- Upgrade `directories` from 5.0.1 to 6.0.0. Config, cache, history, and home paths still come from `ProjectDirs` and `UserDirs`; the bump updates `dirs-sys` to 0.5.0.
- A name query no longer matches this process's other threads, so a token that appears only on `sw`'s own command line is a real no-match.
- Target commands report a status scripts can branch on: 0 when every confirmed target terminated, 1 when a name, port, or project query matches nothing, 2 for a usage error, 3 when a target is still alive or was skipped, and 130 when a confirmation is cancelled. The table is in `--help`, the README, and `docs/sw.1.md`.
- Kill and reclaim prompts refuse non-terminal stdin, so `yes | sw node` cannot answer them (including `Force kill?`). Unattended confirmation requires `--yes`, which does not enable SIGKILL. `--dry-run` and listing commands still run without a terminal.
- CLI printers replace C0, DEL, and C1 controls in process names, commands, working directories, and project names with `?`, so a process cannot rewrite the kill prompt with an escape sequence. `--json` still emits the original text, escaped by the JSON encoder.
- The TUI restores the terminal when the event loop returns an error or panics. A failed kill is shown on the status line and the TUI keeps running.
- A kill batch continues when one `kill(2)` returns `ESRCH` or `EPERM`. An already-exited process is `AlreadyExited` (counted as a successful outcome). A refused signal is `PermissionDenied`. Every target is still reported and written to history.
- Before SIGTERM and again before SIGKILL, Sweeper re-reads the PID and signals only when the name and start time still match the snapshot. A reused or exited PID is skipped and reported as `AlreadyGone`.
- Kill guards reject PID 0, PID 1, the running `sw` process, its ancestors, unknown names (`?`), and processes owned by another user. Other users require `--allow-other-users`. Skipped targets are reported as `SkippedProtected` with the reason.
- A name together with a port (`sw node :3000`), or more than one name (`sw node python`), is a usage error (exit 2). Sweeper no longer keeps the first name and drops the rest.
- `sw ""` and whitespace-only name queries exit with a usage error instead of matching every process. Name search also skips the running `sw` process and its ancestors.
- `sw <name>` selects exact, prefix, and substring matches on the process name, plus command-line substrings. Subsequence matches stay in the TUI search only. Command-line-only rows are marked `cmd`.
- CLI kill flows share an inspect-then-select loop: numbered rows show port and project, then `all` / `1-3` / `high` / `q`.
- `sw node` merges listening ports into the match list so you can tell which Node is which.
- TUI: type to search without `/` first; PID digits match; help footer stays visible when the detail panel is closed; footer no longer doubles brackets.

## 0.1.0 — 2026-08-23

Initial public MVP and post-MVP feature set:

- CLI/TUI process browser (`sw`)
- Name and port targeting, project grouping, clean proposals
- Native port resolution on Linux and macOS with `lsof` fallback
- Kill history, protect list, dry-run, JSON output, and CI quality gates
