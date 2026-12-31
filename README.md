# Sweeper

**Sweep unwanted processes away.**

A developer-focused CLI/TUI for finding leftover processes and terminating them safely. Primary target is macOS; Linux is formally supported for CLI, TUI, ports, clean, history, and project. Resource commands (`memory`, `docker`, `disk`) work where Docker / OrbStack is available.

Binary name: `sw`

[![Sweeper demo: identify the process using port 3000, preview the target, and free the port](docs/sweeper-demo.webp)](docs/sweeper-demo.mp4?raw=true)

[Watch the full demo with sound](docs/sweeper-demo.mp4?raw=true) · 36 seconds · Japanese captions

## Platform compatibility

| Feature | macOS | Linux |
| --- | --- | --- |
| TUI (`sw`) | Yes | Yes |
| Name / port search | Yes | Yes |
| `sw ports` / `sw top` | Yes | Yes |
| `sw clean` / `sw history` | Yes | Yes |
| `sw project` | Yes | Yes |
| `sw watch` / `sw doctor` / completions | Yes | Yes |
| `sw cache` | Yes | Yes |
| `sw memory` / `sw docker` / `sw disk` | OrbStack / Docker | Docker when available |
| Native port lookup | libproc (`lsof` fallback) | `/proc/net/tcp` (`lsof` fallback) |
| History file | `~/Library/Application Support/com.sweeper.sweeper/history.json` | `~/.local/share/sweeper/history.json` (XDG) |
| Protect config | `~/Library/Application Support/com.sweeper.sweeper/protect.toml` | `~/.config/sweeper/protect.toml` (XDG) |
| User config | `~/Library/Application Support/com.sweeper.sweeper/config.toml` | `~/.config/sweeper/config.toml` (XDG) |
| Built-in protect list | macOS system daemons | Linux system daemons (`systemd`, `sshd`, …) |

## Install

From source:

```bash
cargo install --path .
```

From a release tag:

```bash
cargo install --git https://github.com/AI1411/sweeper --tag v0.1.0
```

Prebuilt binaries for Linux (x86_64) and macOS (arm64 / x86_64) are attached to [GitHub Releases](https://github.com/AI1411/sweeper/releases). Download the archive for your platform, extract `sw`, and place it on your `PATH`.

Man page source: [`docs/sw.1.md`](docs/sw.1.md) (install manually to your `MANPATH` if desired).

## Quick start

```bash
sw              # open the TUI process browser
sw node         # find processes by name
sw :3000        # find whatever is listening on a port
sw :3000 :3001  # multiple ports
sw :3000-3010   # port range
sw p            # list listening ports
sw p --project  # include project names and Git branches
sw t            # show CPU / memory leaders
sw top --growth 10m # compare resident memory over ten minutes
sw c            # propose leftovers (confirm each kill)
sw h --last     # most recent kill
sw project      # list inferred projects
sw project app  # inspect / kill a project
sw explain :3000 # inspect before killing
sw restart :3000 # confirm, stop, and restart a dev server
sw cache clean --dry-run # preview dev cache cleanup
sw disk prune --dry-run  # preview Docker cleanup
sw watch :3000  # wait until a port is listening
sw watch :3000 --http /health --timeout 60 && npm run test:e2e
sw m            # OrbStack / Docker memory overview
sw doctor       # diagnose setup
```

## Commands

| Command | Alias | Description |
| --- | --- | --- |
| `sw` | — | Interactive TUI process browser |
| `sw <name>` | — | Fuzzy search by one process name |
| `sw :<port>` | — | Find process(es) by port (repeatable; ranges like `:3000-3010` supported). Not combined with a name |
| `sw ports` | `p` | List LISTEN ports with process and PID |
| `sw top` | `t` | Top processes by CPU and memory; interactive kill by rank or PID |
| `sw clean` | `c` | Propose leftover candidates; confirm before kill |
| `sw history` | `h` | Kill history (`--last`, `--project`, `--since`, `--limit`) |
| `sw project` | `proj` | List inferred projects; `sw project <name>` to inspect / kill |
| `sw explain <pid\|:port\|project>` | — | Read-only diagnostic context before killing |
| `sw restart <:port\|project>` | — | SIGTERM, wait for the port, then restart with original cwd/command |
| `sw memory` | `m` | OrbStack / Docker memory overview (`reclaim`, `watch` subcommands) |
| `sw docker` | — | Combined Docker / OrbStack memory + disk overview |
| `sw disk` | `d` | Docker disk usage (`--top N` to limit rows) |
| `sw disk prune` | — | Prune selected Docker resource categories after confirmation |
| `sw cache` | — | Scan common dev tool caches (npm, cargo, pnpm) |
| `sw cache clean` | — | Clean selected dev caches after confirmation |
| `sw watch :<port>` | — | Poll until port is listening or free |
| `sw trace :<port>` | — | Follow port ownership changes until Ctrl+C |
| `sw doctor` | — | Diagnose setup (permissions, port lookup, config paths) |
| `sw check` | — | Verify project TCP port requirements before startup |
| `sw completions <shell>` | — | Generate shell completions (`bash`, `zsh`, `fish`) |

### Command notes

- **`sw ports --project`** adds `PROJECT` and `BRANCH` for listeners owned by the current user, including nested packages and linked Git worktrees. Unavailable values are `-` (`null` for `project` and `git_branch` in `sw p --project --json`). Without the flag, output is unchanged.

- **`sw trace :3000`** prints the initial state and changes (LISTEN, FREE, ERROR) with UTC timestamps. When a single listener replaces another under the same parent PID and start time, the parent is a possible restarter, not proof of causation. This read-only command polls every 0.5s, so short transitions or listeners hidden by OS permissions may be missed. Use `sw trace :3000 --json` for one JSON object per event; stop with Ctrl+C.

- **Kill selection**: After `sw node`, `sw :3000`, or `sw clean` lists matches, answer `Kill all?` or pick rows with `1,3`, ranges (`1-3`), `all`, `high` (clean only), or `q`. Empty Enter cancels.
- **`sw <name>`**: An empty or whitespace-only query is a usage error (exit 2). The running `sw` process, its other threads, and its ancestors are never selected, so the query cannot match the command that contains it.
- **Targets**: One process name (`sw node`) or one or more ports (`sw :3000`, `sw :3000 :3001`, `:3000-3010`). A name together with a port, or more than one name, is a usage error (exit 2). Extra targets are not dropped.
- **`sw clean`**: `--exclude <pattern>` skips candidates whose name or PID contains the pattern (repeatable). Also honors `SWEEPER_CLEAN_EXCLUDE` (comma-separated) and the user `config.toml` (`clean.exclude`) — see platform paths above. Project-specific rules are documented below; `--explain-rules` shows exclusions and stale-threshold decisions.
- **`sw explain`**: Read-only inspection of a PID, `:port`, or project. Shows command, cwd, parent chain, ports, CPU, memory, age, inferred project/workspace/session, safety status, and the current `clean` confidence/reasons when applicable. It never sends signals. If several projects match, it lists them and asks for a more specific query.
- **`sw restart`**: Restarts exactly one dev process selected by `:port` or project name. It shows command, cwd, PID, ports, and signal policy before confirmation; `--dry-run` only prints that plan. SIGTERM is always first, and `--yes` never enables SIGKILL. If the original argv or cwd cannot be identified confidently, nothing is signaled. When several processes match, an interactive terminal can choose one; non-interactive use must select a unique `:port`.
- **`sw cache clean`**: Cleans only built-in npm, cargo, and pnpm cache roots by direct file deletion. npm targets `_cacache` / `_npx` and leaves `_logs` intact. pnpm targets both the package store and metadata cache; unlike `pnpm store prune`, this direct deletion can remove packages that are still referenced, so they may be downloaded again later, while existing projects keep their hard-linked/cloned/copied files. cargo has no standard prune command in v1. Use `--dry-run` to preview, provider names such as `sw cache clean cargo npm` to select directly, or an interactive terminal for numbered multi-selection. The confirmation shows target paths and total estimated size. A cache root that is a symlink or otherwise unexpected is excluded before confirmation, and symlinks or unsupported file types inside a cache are left in place.
- **`sw disk prune`**: Uses Docker's category-specific prune commands, never a blanket `docker system prune -a`. The default categories are dangling images, unused build cache, and stopped containers. Unused anonymous volumes are never selected by default; select them explicitly with `--unused-volumes` or their interactive row. Named volumes are kept because Sweeper does not pass `docker volume prune --all`. Use `--build-cache`, `--dangling-images`, and `--stopped-containers` to choose categories directly. Dangling-image estimates exclude images referenced by any container, and Docker itself skips in-use resources. Sweeper shows per-category target counts and estimated sizes plus approximate before/after Docker disk totals, and requires confirmation before deletion. Unused anonymous volume sizes are measured from `docker system df -v` rather than the all-volume summary. Unused anonymous volumes are removed individually with `docker volume rm` only when they carry Docker's anonymous-volume label and have Docker's generated 64-character lowercase hex ID form; named, renamed, or unlabeled volumes are kept.
- **`sw project`**: Recognizes monorepo workspaces (`pnpm-workspace.yaml`, npm `workspaces`, `turbo.json`, `nx.json`) and shows tmux/screen session labels when detected. Different git worktree paths appear as separate groups. Remote/nested tmux sessions may not resolve a session name.
- **`sw memory`**: `sw memory reclaim` reclaims OrbStack VM memory (confirmation required). `sw memory watch` streams usage (`--interval`, `--containers`). Show mode supports `--sort`, `--warn-above`, and `--leaks`.
- **`sw watch`**: `sw watch :3000` waits until a process listens. Use `--free` or `--until free` to wait until released. `--interval` defaults to 1s (minimum 0.5s). Distinct from `sw memory watch`.

`sw watch :3000 --http /health` waits for a 2xx response from a local HTTP GET
instead of just a listening socket. It uses IPv4 loopback (IPv6 loopback if
connection fails), never follows redirects or uses proxies, and does not print
response bodies. Each request has a 2s limit, capped by the remaining `--timeout`.
Use `--interval` to set the delay between attempts, `--quiet` for the final result
or `--json` for status and timeout details. Use one port, without `--free`.

### Project startup checks

Run `sw check && npm run dev` from the directory containing `.sweeper.toml`.
Only the file in the current directory is read; parent and user settings are not merged.
The `[check]` section can coexist with `[clean]`.

```toml
[check]
free = [3000, 5173]
listen = [5432]
```

`sw check --json` reports `passed` and each port's expected and observed state.
Exit codes: 0 all match, 1 mismatch, 2 missing or invalid rules, 3 lookup failure.
Use each port (1–65535) only once. This read-only snapshot neither waits nor starts
services. LISTEN does not imply application health, and FREE means no visible TCP
listener, not a guarantee that a later bind will succeed.

### Project clean rules

`sw clean` reads the user `config.toml` and project-local `.sweeper.toml` files. A project file is looked up only at the inferred workspace root and package/project root; Sweeper does not scan the whole home directory. In a monorepo, both the workspace root configuration and the package configuration can apply.

```toml
# .sweeper.toml
[clean]
exclude_processes = ["postgres", "redis"]
exclude_commands = ["storybook", "license-server"]

[[clean.project_rules]]
project = "my-monorepo/api"
exclude_processes = ["uvicorn"]
never_stale = true

[[clean.project_rules]]
project = "my-monorepo/web"
stale_after_minutes = 360
```

`exclude_processes` matches the process name case-insensitively; `exclude_commands` matches command-line text case-insensitively. `never_stale = true` suppresses only the stale-server reason for matching processes. `stale_after_minutes` replaces the default stale-server threshold; it does not suppress orphan, idle-listener, or build-watchdog reasons. `stale_after_minutes` must be greater than zero, empty patterns are rejected, and unknown TOML fields are configuration errors.

A `project` rule matches the inferred project display name, workspace/package relative path, project directory basename, workspace name, or absolute project path. In a monorepo it also matches the name and path shown by `sw project` for a process started in a nested package directory. For example, `my-monorepo/api`, `api`, and the absolute path can all select the `api` package depending on how specific the rule should be.

Precedence is user configuration first, then workspace-root `.sweeper.toml`, then package/project `.sweeper.toml`. Within each file, base `[clean]` settings apply before matching `[[clean.project_rules]]`. Process and command exclusions are additive. Scalar stale settings are overwritten by the more-local layer, and a project-local `never_stale = false` can re-enable stale detection after a broader `never_stale = true`.

Use `sw clean --explain-rules` to print applied exclusions and scalar stale decisions. JSON output includes `rule_decisions` and per-candidate `applied_rules` when applicable. A malformed user or project configuration is reported with its path, no processes are evaluated or killed, and `sw clean` exits with usage error status 2. These rules currently affect `sw clean` and the clean diagnosis shown by `sw explain`.

### Scripting with JSON

`--json` works on `ports`, `top`, `clean`, `project`, `explain`, `restart`, `history`, `memory`, `docker`, `disk`, `disk prune`, and `cache`:

```bash
sw ports --json | jq '.[] | select(.port == 3000)'
sw clean --json | jq '.candidates[].pid'
sw project --json | jq '.[].name'
sw explain :3000 --json | jq '.processes[0].safety'
sw restart :3000 --dry-run --json | jq '.command'
sw history --json | jq '.[-1].pid'
sw memory --json | jq '.system'
sw cache --json | jq '.entries[].name'
sw cache clean npm --yes --json | jq '.freed_bytes'
sw disk prune --yes --json | jq '.freed_bytes'
```

### Measure memory growth

`sw top --growth 30s` takes two RSS samples 30 seconds apart and ranks processes
by signed change, largest increase first. Use a positive integer with `s`, `m`,
`h` or `d`. Only processes matching by PID and start time at both endpoints are
included. This mode never prompts to kill. An increase alone does not prove a leak.

`sw top --growth 30s --json` returns `elapsed_secs` and a `processes` array with
`pid`, `name`, `start_bytes`, `end_bytes` and signed `delta_bytes`.

## Options

| Flag | Description |
| --- | --- |
| `--force` | Allow SIGKILL when a process does not exit after SIGTERM |
| `--tree` | Also kill descendants (PPID tree), children first |
| `--dry-run` | Show kill targets without sending signals |
| `--json` | Machine-readable JSON output (disables colors) |
| `--allow-other-users` | Kill processes owned by another user (for example under sudo) |
| `--yes` | Confirm a proposed kill or memory reclaim without a prompt. Does not enable SIGKILL |
| `-h`, `--help` | Print help |

Flags may appear before or after targets:

```bash
sw :3000 --force
sw --force node
sw node --tree
```

## Exit status

```text
Exit status:
  0    all targets terminated
  1    no match
  2    usage error
  3    at least one target still alive or skipped
  130  cancelled
```

A name, port, or project query that matches nothing exits 1, including with `--dry-run`. A cancelled confirmation exits 130. `StillAlive`, `SkippedProtected`, `AlreadyGone`, and `PermissionDenied` exit 3. `AlreadyExited` counts as terminated. A finished listing, or `--dry-run` that found targets, exits 0. `sw doctor` exits 1 when a check fails. `sw watch` exits 1 on timeout.

## TUI

Launch with bare `sw`. Press `?` for the in-app help overlay.

| Key | Action |
| --- | --- |
| `↑` / `↓` / `j` | Move |
| `g` / `G` | Jump to first / last row |
| `PgUp` / `PgDn` | Page up / down |
| `Ctrl-u` / `Ctrl-d` | Page up / down |
| `Space` | Select / deselect |
| `/` or type | Search (PID digits match too) |
| `k` | Preview SIGTERM selected; `y` confirms |
| `K` | Preview SIGKILL selected; `y` confirms |
| `t` | Preview SIGTERM + descendants; `y` confirms |
| `T` | Preview SIGKILL + descendants; `y` confirms |
| `y` / `n` / `Esc` | Confirm or cancel pending kill |
| `p` | Toggle “listening ports only” filter |
| `s` | Cycle sort order (default / CPU / memory / name / port) |
| `P` | Toggle project grouping view |
| `e` | Toggle process tree view |
| `c` | Toggle clean (leftover) view |
| `H` | Filter high-confidence clean candidates only |
| `o` | Toggle OrbStack / Docker resources view |
| `R` / `C` / `D` | In resources view: reclaim / containers / docker disk |
| `i` / `Enter` | Toggle process detail panel (Enter expands project in project view) |
| `r` | Refresh processes and ports |
| `?` | Help overlay |
| `q` | Quit |

CPU and memory refresh automatically every 2 seconds in the process view (ports reload every 10s, or immediately with `r`). Override the interval with `SWEEPER_TUI_REFRESH_SECS` (e.g. `3`).

## Safety

- Default signal is **SIGTERM**. **SIGKILL** only with `--force` or TUI `K`.
- Critical system processes are protected from kill (OS-specific built-in list).
- PID 0, PID 1, the `sw` process, its ancestors, and processes with an unknown name are never killed.
- Immediately before each signal, the PID is looked up again. If the name or start time no longer matches the snapshot, the target is skipped and reported as `AlreadyGone`.
- Processes owned by another user are skipped unless you pass `--allow-other-users`.
- `sw clean` never auto-kills — it proposes; you decide.
- `sw clean` skips active dev servers; it flags orphans, stale/idle listeners, and zombies.
- `sw clean` sorts candidates by confidence (`high` → `medium` → `low`), then score.
- Confirmations are read only from a terminal. Piped input such as `yes | sw node` is refused: no signal is sent, and the command exits with an error.
- Unattended kills, restarts, cache deletion, Docker pruning, and memory reclaim need an explicit `--yes`. `--yes` confirms the proposed set for `sw <name>`, `sw :<port>`, `sw clean`, `sw project <name>`, `sw restart`, `sw cache clean`, and `sw disk prune`, and it confirms `sw memory reclaim`. It does not send SIGKILL; pass `--force` for that. A follow-up `Force kill?` prompt is declined when stdin is not a terminal.
- `sw top` still needs a terminal to pick a rank or PID. `sw top --dry-run` and `sw top --json` list without a prompt.
- `--dry-run` and listing commands (`ports`, `history`, `project`, `explain`, `restart --dry-run`, `cache clean --dry-run`, `disk prune --dry-run`, `clean --json`, `clean --dry-run`, and the other read-only commands) work when stdin is not a terminal.
- After kills, Sweeper prints an **estimated** memory freed total from the pre-kill snapshot (not proof of OS reclaim).

## Protected processes

Built-in protection covers critical system daemons on macOS and Linux. Extend the list with a config file:

```text
# ~/.config/sweeper/protect.toml  (Linux)
# ~/Library/Application Support/com.sweeper.sweeper/protect.toml  (macOS)

postgres
redis
my-critical-daemon
```

One process name per line; `#` comments allowed. Protected names are matched case-insensitively against the process basename.

## Shell completions

```bash
# bash
sw completions bash > ~/.local/share/bash-completion/completions/sw

# zsh
sw completions zsh > "${fpath[1]}/_sw"

# fish
sw completions fish > ~/.config/fish/completions/sw.fish
```

## Troubleshooting

Run `sw doctor` to check common setup issues: native vs `lsof` port lookup, history/protect config paths, and optional OrbStack/Docker CLIs. Use `sw doctor --json` for scripting. Exit code is non-zero when any hard check fails.

## Colors

CLI and TUI use color when stdout is a TTY. Set `NO_COLOR` to disable.

## Development

Port lookup uses native OS APIs by default (`/proc/net/tcp` on Linux, `libproc` on macOS). If native lookup fails, Sweeper falls back to `lsof` and prints a one-line note.

```bash
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --all -- --check
```
