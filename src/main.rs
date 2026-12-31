use sweeper::cli::{CacheAction, Cli, DiskAction, SubCommand, Target};
use sweeper::commands::{
    cache, check, clean, completions, disk, docker, doctor, explain, history, memory, name, port,
    ports_list, project, restart, top, trace, watch,
};
use sweeper::json_output;
use sweeper::memory::MemorySort;
use sweeper::tui;

fn main() -> std::process::ExitCode {
    // Rust ignores SIGPIPE, so a closed pipe surfaces as EPIPE and `println!`
    // panics (`sw top | head`). Restore the default disposition so the process
    // ends on SIGPIPE with an empty stderr, like other Unix tools.
    #[cfg(unix)]
    reset_sigpipe();

    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(err) => {
            if let Some(status) = err.downcast_ref::<sweeper::exit_code::Status>() {
                std::process::ExitCode::from(status.code)
            } else {
                eprintln!("Error: {err:?}");
                std::process::ExitCode::FAILURE
            }
        }
    }
}

fn run() -> anyhow::Result<()> {
    let cli = Cli::parse();
    if cli.json {
        json_output::prepare_json_mode();
    }
    let force = cli.force;
    let tree = cli.tree;
    let dry_run = cli.dry_run;
    let json = cli.json;
    let allow_other_users = cli.allow_other_users;
    let assume_yes = cli.assume_yes;
    match cli.target {
        Target::Name(q) => name::run_name(&q, force, tree, dry_run, allow_other_users, assume_yes)?,
        Target::Ports(ps) => {
            port::run_ports(&ps, force, tree, dry_run, allow_other_users, assume_yes)?
        }
        Target::Sub(SubCommand::Ports) => ports_list::run_ports_list(json, false)?,
        Target::Sub(SubCommand::ProjectPorts) => ports_list::run_ports_list(json, true)?,
        Target::Sub(SubCommand::Growth(duration)) => top::growth::run(duration, json)?,
        Target::Sub(SubCommand::Top) => {
            top::run_top(force, tree, dry_run, json, allow_other_users, assume_yes)?
        }
        Target::Sub(SubCommand::Clean {
            exclude,
            explain_rules,
        }) => clean::run_clean(
            force,
            &exclude,
            dry_run,
            json,
            allow_other_users,
            assume_yes,
            explain_rules,
        )?,
        Target::Sub(SubCommand::History {
            last,
            project,
            since,
            limit,
        }) => history::run_history(history::HistoryOptions {
            last,
            project,
            since,
            limit,
            json,
        })?,
        Target::Sub(SubCommand::Project { name }) => {
            project::run_project(name, force, dry_run, json, allow_other_users, assume_yes)?
        }
        Target::Sub(SubCommand::Explain { target }) => {
            explain::run_explain(&target, json, allow_other_users)?
        }
        Target::Sub(SubCommand::Restart { target }) => {
            restart::run_restart(&target, force, dry_run, json, allow_other_users, assume_yes)?
        }
        Target::Sub(SubCommand::Disk { top, action }) => match action {
            None => disk::run_disk(top, json)?,
            Some(DiskAction::Prune {
                build_cache,
                dangling_images,
                stopped_containers,
                unused_volumes,
            }) => disk::run_disk_prune(
                disk::DiskPruneSelection {
                    build_cache,
                    dangling_images,
                    stopped_containers,
                    unused_volumes,
                },
                dry_run,
                json,
                assume_yes,
            )?,
        },
        Target::Sub(SubCommand::Cache { action }) => match action {
            None => cache::run_cache(json)?,
            Some(CacheAction::Clean { providers }) => {
                cache::run_cache_clean(&providers, dry_run, json, assume_yes)?
            }
        },
        Target::Sub(SubCommand::Docker) => docker::run_docker(json)?,
        Target::Sub(SubCommand::Memory {
            action,
            sort,
            warn_above,
            leaks,
        }) => {
            let sort_field = match sort.as_deref() {
                None => MemorySort::default(),
                Some(s) => MemorySort::parse(s).ok_or_else(|| {
                    anyhow::anyhow!("invalid --sort value: {s} (use memory, name, or status)")
                })?,
            };
            memory::run_memory(
                action, sort_field, warn_above, leaks, dry_run, json, assume_yes,
            )?
        }
        Target::Sub(SubCommand::Completions { shell }) => completions::run_completions(&shell)?,
        Target::Sub(SubCommand::Doctor) => doctor::run_doctor(json)?,
        Target::Sub(SubCommand::Check) => check::run_check(json)?,
        Target::Sub(SubCommand::Trace { port }) => trace::run_trace(port, json)?,
        Target::Sub(SubCommand::Watch {
            ports,
            http,
            until,
            interval,
            timeout,
            quiet,
        }) => {
            if let Some(path) = http {
                use std::time::Duration;
                return watch::http::watch(
                    ports[0],
                    &path,
                    Duration::from_secs_f64(interval),
                    timeout.map(Duration::from_secs),
                    quiet,
                    json,
                );
            }
            let until_mode = match until.as_str() {
                "free" => watch::WatchUntil::Free,
                _ => watch::WatchUntil::Listen,
            };
            watch::run_watch(watch::WatchOptions {
                ports,
                until: until_mode,
                interval_secs: interval,
                timeout_secs: timeout,
                quiet,
                json,
            })?
        }
        Target::Tui => tui::run(allow_other_users)?,
    }
    Ok(())
}

#[cfg(unix)]
fn reset_sigpipe() {
    use nix::sys::signal::{signal, SigHandler, Signal};

    // SAFETY: the runtime installs `SIG_IGN` for SIGPIPE before `main`.
    // `SigDfl` is the kernel's terminate action, not a custom handler, and
    // `signal` returns that previous `SIG_IGN` disposition without calling it.
    unsafe {
        let _ = signal(Signal::SIGPIPE, SigHandler::SigDfl);
    }
}
