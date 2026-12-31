# SW(1) — Sweeper

## NAME

sw — sweep unwanted processes away

## SYNOPSIS

**sw** [*options*]  
**sw** *name* [*options*]  
**sw** *:port* [*options*]  
**sw** *subcommand* [*options*]

## DESCRIPTION

Sweeper is a developer-focused CLI and TUI for finding leftover dev processes and terminating them safely after explicit confirmation.

Default signal is SIGTERM. SIGKILL requires **--force** or TUI `K` after confirmation.

Kill and reclaim prompts are read only from a terminal. Piped input is not accepted as a yes, and the command exits with an error before any signal. Pass **--yes** to confirm a proposed kill or reclaim without a prompt. **--yes** does not enable SIGKILL. **sw top** still needs a terminal to choose a rank or PID; **--dry-run** and listing commands do not.

PID 0, PID 1, **sw** itself, its ancestor processes, and targets with an unknown name are skipped. A process owned by another user is skipped unless **--allow-other-users** is set. Immediately before SIGTERM and again before SIGKILL, the live process name and start time must still match the snapshot; otherwise the target is skipped and reported as **AlreadyGone**.

A name query must contain a non-whitespace character; a blank query exits with status 2. Name search omits **sw** itself, its other threads, and the processes that launched it.

Pass one process name, or one or more ports. A name together with a port, or more than one name, is a usage error (exit 2). Several ports (`sw :3000 :3001`, `sw :3000-3010`) are still accepted.

## COMMANDS

**watch** *:port* **--http** */health*
Wait for an HTTP 2xx response on one loopback port. No redirects or proxies. Use **--interval** and **--timeout** in seconds. Cannot be combined with **--free**.

**check**
Compare visible TCP listeners with **[check]** arrays **free** and **listen** in the current directory's **.sweeper.toml**. Exit 0 for success, 1 for a mismatch, 2 for missing or invalid rules, 3 for lookup failure.

**trace** *:port*
Print changes in TCP listeners and possible common restart parents until Ctrl+C. Polling can miss short transitions. **--json** prints one object per event.

**ports** (**p**)
List TCP LISTEN ports with process name and PID. Add **--project** to include inferred projects and Git branches for your own listeners.

**top** (**t**)  
Show CPU and memory leaders; interactive kill by rank or PID. **--growth** *10m* instead samples RSS twice, ten minutes apart, and ranks surviving processes by signed change without a kill prompt. Units: s, m, h, d.

**clean** (**c**)  
Propose leftover dev candidates (orphans, stale listeners, zombies). Never auto-kills. After the list, confirm all or pick with `1-3`, `all`, `high`, or `q`. User and project clean rules can exclude processes or adjust stale-server detection; **--explain-rules** prints applied decisions.

**history** (**h**)  
Show kill history. **--last** prints one entry.

**project** (**proj**)  
List inferred projects from cwd/command. **sw project** *name* inspects or kills a project.

**explain** *target*
Read-only diagnostics for a PID, *:port*, or project before killing it. Shows command, cwd, parent chain, ports, CPU, memory, age, inferred project/workspace/session, safety status, and current **clean** confidence/reasons when applicable. It never sends signals. Multiple matching projects are listed without selection.

**restart** *target*
Restart exactly one dev process selected by *:port* or project name. If several processes match, an interactive terminal can choose one; non-interactive use must select a unique port. Before confirmation, shows the original command, cwd, PID, ports, and signal policy. SIGTERM is always first; **--yes** never enables SIGKILL. The original argv and cwd must be identified confidently. After termination, Sweeper waits for the port to become free before spawning the original argv in the original cwd. **--dry-run** prints only the plan.

**cache**
Scan common npm, cargo, and pnpm cache locations.

**cache clean** [*providers*]
Clean selected provider caches by direct file deletion; provider-specific prune commands are not used in v1. npm targets its package and npx caches while preserving npm debug logs. pnpm targets both the package store and metadata cache; unlike **pnpm store prune**, direct deletion can remove packages that are still referenced and cause later downloads, but existing projects keep their hard-linked, cloned, or copied files. cargo uses direct deletion. Without provider names, an interactive terminal offers numbered multi-selection. **--dry-run** prints candidates without changing files. Before deletion, Sweeper shows target paths and total estimated size and requires confirmation. Only built-in provider cache roots are eligible. Symlinked roots are excluded before confirmation, and symlinks or unsupported file types inside a cache are left in place. **--yes** is required for unattended deletion and never skips these safety checks.

**disk prune**
Prune Docker resources with category-specific commands after confirmation. The default categories are dangling images, unused build cache, and stopped containers. Unused anonymous volumes are never selected by default; select them explicitly with **--unused-volumes** or their interactive row. Named volumes are kept because Sweeper does not pass **docker volume prune --all**. Category flags are **--build-cache**, **--dangling-images**, **--stopped-containers**, and **--unused-volumes**. Without flags, an interactive terminal offers numbered multi-selection. **--dry-run** prints candidates without changing Docker data. Sweeper uses Docker's own prune commands, and dangling-image estimates exclude images referenced by any container, so in-use images, containers, and volumes are not deleted. It shows per-category target counts and estimated sizes plus approximate before/after Docker disk totals. Unused anonymous volume sizes are measured from `docker system df -v` rather than the all-volume summary. Unused anonymous volumes are removed individually with `docker volume rm` only when they carry Docker's anonymous-volume label and have Docker's generated 64-character lowercase hex ID form; named, renamed, or unlabeled volumes are kept. If Docker or OrbStack's Docker-compatible CLI is unavailable, it warns and changes nothing.

## PROJECT CLEAN RULES

**sw clean** reads the user configuration and project-local **.sweeper.toml** files. Project files are read only at the inferred workspace root and package/project root. In a monorepo, workspace-root and package configurations can both apply.

```toml
[clean]
exclude_processes = ["postgres"]
exclude_commands = ["license-server"]

[[clean.project_rules]]
project = "my-monorepo/api"
exclude_processes = ["uvicorn"]
never_stale = true

[[clean.project_rules]]
project = "my-monorepo/web"
stale_after_minutes = 360
```

**exclude_processes** matches process names case-insensitively and **exclude_commands** matches command-line text case-insensitively. **never_stale** suppresses only stale-server detection; **stale_after_minutes** replaces the stale threshold and does not suppress orphan, idle-listener, or build-watchdog reasons. A project rule matches the inferred project display name, package relative path, project basename, workspace name, or absolute path. In a monorepo it also matches the name and path shown by **sw project** for a process started in a nested package directory.

Precedence is user configuration, then workspace-root configuration, then package/project configuration. Within a file, base **[clean]** settings apply before matching **[[clean.project_rules]]**. Exclusions are additive. Scalar stale settings from more-local layers overwrite broader settings, and **never_stale = false** can re-enable stale detection locally.

JSON output includes **rule_decisions** and per-candidate **applied_rules** when applicable. Unknown fields, empty patterns, a zero stale threshold, or malformed TOML are errors. The error includes the configuration path, no processes are evaluated or killed, and **sw clean** exits 2. These rules currently affect **sw clean** and the clean diagnosis shown by **sw explain**.

## OPTIONS

**--force**  
Allow SIGKILL when SIGTERM is insufficient.

**--tree**  
Include descendant processes (children first).

**--dry-run**  
Show kill, restart, cache-clean, or disk-prune targets without changing anything. Works when stdin is not a terminal.

**--yes**  
Confirm a proposed kill, restart, cache deletion, Docker prune, or memory reclaim without a prompt. Required for those actions when stdin is not a terminal. Piped input is not accepted as confirmation. Does not enable SIGKILL; **--force** is still required for that.

**--json**  
Emit JSON on listing, diagnostic, cache-clean, and disk-prune commands, including **explain** (colors disabled).

**--allow-other-users**  
Allow killing processes owned by another user. Required when **sw** is run as root and the target belongs to someone else.

**-h**, **--help**  
Print help.

## EXIT STATUS

```text
Exit status:
  0    all targets terminated
  1    no match
  2    usage error
  3    at least one target still alive or skipped
  130  cancelled
```

A name, port, or project query that matches nothing exits 1, including with **--dry-run**. A cancelled confirmation exits 130. **StillAlive**, **SkippedProtected**, **AlreadyGone**, and **PermissionDenied** exit 3. **AlreadyExited** counts as terminated. A finished listing, or **--dry-run** that found targets, exits 0. **sw doctor** exits 1 when a check fails. **sw watch** exits 1 on timeout.

## TUI KEYS

| Key | Action |
| --- | --- |
| ↑/↓, j | Move selection |
| g / G | First / last row |
| PgUp/PgDn, Ctrl-u/d | Page |
| / or type | Search (names, ports, PIDs) |
| p | Ports-only filter |
| k / K | SIGTERM / SIGKILL preview; y confirms |
| t / T | Tree kill preview |
| P | Project view |
| e | Tree view |
| i / Enter | Detail panel |
| r | Refresh |
| q | Quit |

## FILES

Linux history: `~/.local/share/com.sweeper.sweeper/history.json`  
macOS history: `~/Library/Application Support/com.sweeper.sweeper/history.json`  
Protect config: `~/.config/sweeper/protect.toml` (Linux) or Application Support path (macOS).

## SEE ALSO

README.md in the repository for platform compatibility and install instructions.
