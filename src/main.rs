use anyhow::{Context, Result, bail};
use clap::{ArgGroup, Parser, Subcommand};
use footprints::output::{self, Paint, sanitise, sanitise_lines};
use footprints::store::{Filter, Kind, Store};
use footprints::undo::{self, Refused};
use footprints::{budget, daemon, diff, export, hook, install, mcp, prune, run};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::ExitCode;

/// exit status for an undo that was refused on purpose, kept apart from 1 so scripts can tell
/// "nothing was changed because of a conflict" from a crash.
const EXIT_REFUSED: u8 = 3;

#[derive(Parser)]
// a fixed bin_name keeps usage lines the same on Windows, where argv[0] ends in .exe
#[command(
    name = "footprints",
    bin_name = "footprints",
    version,
    about = "See and undo what AI agents do on your machine",
    long_about = "See and undo what AI agents do on your machine.\n\n\
        Footprints keeps a local ledger of file writes, shell commands and network calls made by \
        AI agents, with a stored copy of every file before and after each change. Any one file \
        change can be undone. An undo refuses if the file changed since.\n\n\
        Data lives in $FOOTPRINTS_HOME when it is set, otherwise in ~/.local/share/footprints \
        on macOS and Linux and in %LOCALAPPDATA%\\footprints on Windows."
)]
struct Cli {
    /// never print colour, even on a terminal (NO_COLOR is also respected)
    #[arg(long, global = true)]
    no_color: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// show the timeline of recorded actions, oldest first
    Log {
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        agent: Option<String>,
        /// file_write, file_create, file_delete, command or network
        #[arg(long)]
        kind: Option<String>,
        /// show the most recent N actions
        #[arg(long, short = 'n', default_value_t = 50)]
        limit: usize,
        /// show every action, ignoring --limit
        #[arg(long)]
        all: bool,
        /// print JSON instead of a table
        #[arg(long)]
        json: bool,
    },
    /// show every recorded field of one action
    Show {
        id: i64,
        #[arg(long)]
        json: bool,
    },
    /// show a unified diff from an action's pre-image to its post-image
    Diff { id: i64 },
    /// restore a file's pre-image or delete a file the agent created
    Undo {
        #[arg(required_unless_present = "session", conflicts_with = "session")]
        id: Option<i64>,
        /// undo every file action in a session, newest first
        #[arg(long)]
        session: Option<String>,
        /// undo even when the file changed since it was recorded
        #[arg(long)]
        force: bool,
        #[arg(long)]
        json: bool,
    },
    /// export the ledger in another format
    Export {
        /// OpenTelemetry GenAI-style spans as OTLP JSON
        #[arg(long)]
        otel: bool,
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        agent: Option<String>,
        /// write to this file instead of standard output
        #[arg(long, short = 'o')]
        output: Option<PathBuf>,
    },
    /// agent hook adapter: reads a hook payload as JSON on standard input
    Hook {
        #[command(subcommand)]
        phase: HookPhase,
        /// which agent sent the payload
        #[arg(long, global = true, value_enum, default_value = "claude-code")]
        from: hook::Dialect,
        /// the agent name stored with each action (defaults to the --from agent)
        #[arg(long, global = true)]
        agent: Option<String>,
    },
    /// add the hooks that connect an agent to footprints, after showing the change and asking
    Install {
        #[command(subcommand)]
        target: InstallTarget,
    },
    /// run any command and record every file it creates, changes or deletes
    Run {
        /// agent name for the ledger (defaults to the program name)
        #[arg(long)]
        agent: Option<String>,
        /// session name (defaults to a new one per run)
        #[arg(long)]
        session: Option<String>,
        /// directory to watch and run the command in (defaults to the current directory)
        #[arg(long)]
        dir: Option<PathBuf>,
        /// what the run is meant to do, stored with every action
        #[arg(long)]
        intent: Option<String>,
        /// the command to run, after `--`
        #[arg(trailing_var_arg = true, required = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// serve the ledger to agents as an MCP server over stdio
    Mcp,
    /// record changes made by any process under the given roots, until stopped
    Daemon {
        /// a directory to watch; repeat for several
        #[arg(long = "root", required = true)]
        roots: Vec<PathBuf>,
        /// copy every file under the roots first, so the first change to each is reversible
        #[arg(long)]
        snapshot: bool,
        /// stop after this many seconds instead of waiting for Ctrl+C
        #[arg(long)]
        seconds: Option<u64>,
        /// Linux only: also read fanotify to name the writing process (needs CAP_SYS_ADMIN)
        #[arg(long)]
        fanotify: bool,
        /// Windows only: also read the volume's USN change journal (needs administrator rights)
        #[arg(long)]
        usn: bool,
    },
    /// record the changes of a `footprints run` that was killed before it could
    Recover,
    /// remove old actions and the stored file copies only they use
    ///
    /// Without --yes nothing is changed: the actions, sessions and bytes that would go are
    /// printed. With --yes the pruned actions and every file copy they use are written as one
    /// archive folder, footprints-pruned-<date>-<n>, which is moved to the Trash (the Recycle
    /// Bin on Windows). `footprints import` puts an archive back. Selectors combine: an action
    /// is pruned only when it matches every one given. A command and the file changes under it
    /// are pruned together. Sessions still being recorded are never pruned. Prune refuses
    /// while any other footprints process has the ledger open. Prune is not offered over MCP,
    /// so an agent can never erase its own trail.
    #[command(
        override_usage = "footprints prune <SELECTOR>... [--yes] [--permanent] [--json]",
        group(
        ArgGroup::new("selector")
            .required(true)
            .multiple(true)
            .args(["older_than", "before", "session", "agent", "all", "max_size"])
        )
    )]
    Prune {
        /// actions that finished longer ago than this, such as 30d, 12h or 2w
        #[arg(long, value_name = "DURATION", value_parser = prune::parse_duration)]
        older_than: Option<i64>,
        /// actions that finished before this local date (YYYY-MM-DD) or RFC 3339 time
        #[arg(long, value_name = "DATE", value_parser = prune::parse_date)]
        before: Option<i64>,
        /// actions in this session
        #[arg(long)]
        session: Option<String>,
        /// actions recorded for this agent
        #[arg(long)]
        agent: Option<String>,
        /// every action
        #[arg(long)]
        all: bool,
        /// prune the oldest sessions first until the data folder fits in this size, such as
        /// 500MB or 2GiB
        #[arg(long, value_name = "SIZE", value_parser = prune::parse_size)]
        max_size: Option<u64>,
        /// prune for real; without it nothing is changed
        #[arg(long)]
        yes: bool,
        /// delete outright instead of moving an archive to the Trash
        #[arg(long)]
        permanent: bool,
        /// print JSON instead of text
        #[arg(long)]
        json: bool,
    },
    /// restore the actions in an archive made by `footprints prune`
    ///
    /// Every action keeps its original id. The archive is read and left as it is.
    ///
    /// Import stops if an id is already in the ledger. Every action there means it was
    /// restored.
    ///
    /// Only some of them there means it was restored and then partly pruned, so keep it.
    ///
    /// A different action at an id means the archive cannot go into this ledger, so keep it.
    Import {
        /// the archive folder, taken out of the Trash first
        archive: PathBuf,
        /// print JSON instead of text
        #[arg(long)]
        json: bool,
    },
    /// keep the data folder within a size by pruning the oldest actions automatically
    ///
    /// `footprints budget <SIZE>` sets the budget and shows what the next check would prune;
    /// it prunes nothing itself. `footprints budget` shows the budget, the data folder's size
    /// and what the last check did. `footprints budget off` turns it off. The check runs at
    /// most once a day, after a run, recover, daemon, log, show, diff or undo that footprints
    /// itself completed. A run counts whatever the exit status of the command it wrapped. The
    /// check prunes the oldest actions first and only those that finished more than 24 hours
    /// ago, into one archive in the Trash that `footprints import` restores. It skips while
    /// another footprints process has the ledger open and holds back for 24 hours after an
    /// import. There is no timer and the budget is not offered over MCP.
    #[command(override_usage = "footprints budget [SIZE | off] [--json]")]
    Budget {
        /// a size such as 500MB or 2GiB; `off` removes the budget
        #[arg(value_name = "SIZE", value_parser = budget::parse_setting)]
        setting: Option<budget::Setting>,
        /// print JSON instead of text
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum HookPhase {
    /// PreToolUse: store the pre-image
    Pre,
    /// PostToolUse: store the post-image
    Post,
}

#[derive(Subcommand)]
enum InstallTarget {
    /// Claude Code hooks for settings.json
    ClaudeCode {
        #[command(flatten)]
        args: InstallArgs,
    },
    /// Cursor hooks for hooks.json
    Cursor {
        #[command(flatten)]
        args: InstallArgs,
    },
    /// OpenAI Codex CLI hooks for hooks.json
    Codex {
        #[command(flatten)]
        args: InstallArgs,
    },
    /// Gemini CLI hooks for settings.json
    Gemini {
        #[command(flatten)]
        args: InstallArgs,
    },
}

#[derive(clap::Args)]
struct InstallArgs {
    /// print the hooks snippet and change nothing
    #[arg(long, conflicts_with_all = ["project", "file", "yes", "uninstall"])]
    print: bool,
    /// change the settings file in the current folder instead of the user-level one
    #[arg(long, conflicts_with = "file")]
    project: bool,
    /// change this settings file instead
    #[arg(long, value_name = "PATH")]
    file: Option<PathBuf>,
    /// write the change without asking
    #[arg(long, short = 'y')]
    yes: bool,
    /// remove the footprints hooks instead of adding them
    #[arg(long)]
    uninstall: bool,
}

impl InstallTarget {
    fn parts(&self) -> (&InstallArgs, install::Agent) {
        match self {
            InstallTarget::ClaudeCode { args } => (args, install::Agent::ClaudeCode),
            InstallTarget::Cursor { args } => (args, install::Agent::Cursor),
            InstallTarget::Codex { args } => (args, install::Agent::Codex),
            InstallTarget::Gemini { args } => (args, install::Agent::Gemini),
        }
    }
}

fn main() -> ExitCode {
    // every file footprints creates holds or describes copies of user files, so none of them
    // should ever be readable by other accounts
    footprints::store::tighten_umask();
    let cli = match Cli::try_parse() {
        Ok(c) => c,
        Err(e) => {
            // exit status 2 from a PreToolUse hook blocks the tool call, so a bad hook
            // argument in an agent's settings is reported without stopping the agent
            let args: Vec<String> = std::env::args().collect();
            // asking for help or the version is not an error: it is printed as usual and never
            // waits for a payload that a person at a terminal will not send
            let asked = matches!(
                e.kind(),
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
            );
            if !asked && args.iter().skip(1).any(|a| a == "hook") {
                // one log line on the agent's standard error, so a newline in an argument
                // cannot start a second line that looks like the tool's own
                eprintln!(
                    "footprints: hook error: {}",
                    sanitise(e.to_string().trim_end())
                );
                // the agent is still writing the payload; reading it to the end first means
                // the agent never sees a closed pipe and the reply below always arrives
                let _ = std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink());
                // the safe reply for whichever agent this looks like, so a typo in its
                // settings never blocks a tool call
                let pre = args.iter().any(|a| a == "pre");
                let dialect = if args.iter().any(|a| a.contains("cursor")) {
                    hook::Dialect::Cursor
                } else if args.iter().any(|a| a.contains("gemini")) {
                    hook::Dialect::Gemini
                } else {
                    hook::Dialect::ClaudeCode
                };
                print!("{}", dialect.reply(pre));
                return ExitCode::SUCCESS;
            }
            e.exit();
        }
    };
    // a failing hook must never block the agent's tool call, so hook errors are reported on
    // stderr and the exit status stays 0
    if let Cmd::Hook { phase, from, agent } = &cli.cmd {
        let agent = agent.as_deref().unwrap_or(from.agent());
        // a panic is caught too, so the reply below is always printed
        match std::panic::catch_unwind(|| run_hook(phase, agent)) {
            Ok(Ok(())) => {}
            Ok(Err(e)) => eprintln!("footprints: hook error: {}", sanitise(&format!("{e:#}"))),
            Err(_) => eprintln!("footprints: hook error: internal panic"),
        }
        // printed even after an error, since Cursor blocks a before hook without a reply
        print!("{}", from.reply(matches!(phase, HookPhase::Pre)));
        return ExitCode::SUCCESS;
    }
    // only after commands that already open the ledger, so hooks, MCP and prune never prune.
    // It follows any of them that footprints itself completed, which includes a run whose
    // wrapped command failed: that run was still recorded in full
    let budget_check = matches!(
        cli.cmd,
        Cmd::Run { .. }
            | Cmd::Recover
            | Cmd::Daemon { .. }
            | Cmd::Log { .. }
            | Cmd::Show { .. }
            | Cmd::Diff { .. }
            | Cmd::Undo { .. }
    );
    match dispatch(cli) {
        Ok(code) => {
            if budget_check && let Ok(home) = footprints::store::default_home() {
                budget::auto_check(&home);
            }
            code
        }
        Err(e) => {
            if let Some(r) = e.downcast_ref::<Refused>() {
                eprintln!("footprints: refused: {}", sanitise_lines(&r.to_string()));
                ExitCode::from(EXIT_REFUSED)
            } else {
                // the chain is one line, so a newline in a quoted path is escaped like any control
                eprintln!("footprints: error: {}", sanitise(&format!("{e:#}")));
                ExitCode::FAILURE
            }
        }
    }
}

fn run_hook(phase: &HookPhase, agent: &str) -> Result<()> {
    let mut buf = String::new();
    std::io::stdin().read_to_string(&mut buf)?;
    let input = hook::HookInput::parse(&buf)?;
    let store = Store::open_default()?;
    match phase {
        HookPhase::Pre => hook::pre(&store, &input, agent)?,
        HookPhase::Post => hook::post(&store, &input, agent)?,
    };
    Ok(())
}

/// a ledger that is busy or that changed under a prune is a deliberate refusal with nothing
/// pruned, so it exits 3 like a refused undo.
fn busy_is_refusal(e: anyhow::Error) -> anyhow::Error {
    if e.is::<footprints::store::Busy>() || e.is::<prune::Changed>() {
        Refused(e.to_string()).into()
    } else {
        e
    }
}

fn print_json(v: &impl serde::Serialize) -> Result<()> {
    let mut out = std::io::stdout().lock();
    serde_json::to_writer_pretty(&mut out, v)?;
    writeln!(out)?;
    Ok(())
}

fn dispatch(cli: Cli) -> Result<ExitCode> {
    let paint = Paint {
        on: output::use_colour(cli.no_color),
    };
    match cli.cmd {
        Cmd::Log {
            session,
            agent,
            kind,
            limit,
            all,
            json,
        } => {
            let store = Store::open_default()?;
            let kind = kind.map(|k| k.parse::<Kind>()).transpose()?;
            let actions = store.list(&Filter {
                session,
                agent,
                kind,
                limit: if all { None } else { Some(limit) },
            })?;
            if json {
                print_json(&actions)?;
            } else {
                print!("{}", output::log_table(&actions, &paint));
            }
        }
        Cmd::Show { id, json } => {
            let store = Store::open_default()?;
            let a = store.require(id)?;
            if json {
                print_json(&a)?;
            } else {
                let children = store.children(id)?;
                print!("{}", output::show(&a, &children));
            }
        }
        Cmd::Diff { id } => {
            let store = Store::open_default()?;
            let a = store.require(id)?;
            print!("{}", output::colour_diff(&diff::diff(&store, &a)?, &paint));
        }
        Cmd::Undo {
            id,
            session,
            force,
            json,
        } => {
            let store = Store::open_default()?;
            let opts = undo::UndoOpts::cli(force);
            match (id, session) {
                (Some(id), _) => {
                    let u = undo::undo_one(&store, id, &opts)?;
                    if json {
                        print_json(&u)?;
                    } else {
                        println!("{}", sanitise(&u.to_string()));
                    }
                }
                (None, Some(s)) => {
                    let r = undo::undo_session(&store, &s, &opts)?;
                    if json {
                        print_json(&r)?;
                    } else {
                        for u in &r.done {
                            println!("{}", sanitise(&u.to_string()));
                        }
                        for (_, why) in &r.skipped {
                            println!("skipped: {}", sanitise(why));
                        }
                        println!(
                            "{} action(s) undone, {} skipped. To reverse this undo: footprints undo --session {}",
                            r.done.len(),
                            r.skipped.len(),
                            sanitise(&r.session)
                        );
                    }
                }
                (None, None) => unreachable!("clap requires an id or --session"),
            }
        }
        Cmd::Export {
            otel,
            session,
            agent,
            output,
        } => {
            if !otel {
                bail!("choose an export format; --otel is the only one in this version");
            }
            let store = Store::open_default()?;
            let actions = store.list(&Filter {
                session,
                agent,
                ..Default::default()
            })?;
            let doc = serde_json::to_string_pretty(&export::otel(&actions))?;
            match output {
                Some(p) => footprints::store::write_private(&p, (doc + "\n").as_bytes())
                    .with_context(|| format!("writing {}", p.display()))?,
                None => println!("{doc}"),
            }
        }
        Cmd::Hook { .. } => unreachable!("handled in main"),
        Cmd::Install { target } => {
            let (args, agent) = target.parts();
            if args.print {
                print!("{}", agent.snippet());
            } else {
                let scope = match (&args.file, args.project) {
                    (Some(f), _) => install::Scope::File(f.clone()),
                    (None, true) => install::Scope::Project,
                    (None, false) => install::Scope::User,
                };
                install::run(
                    agent,
                    &install::Options {
                        scope,
                        yes: args.yes,
                        uninstall: args.uninstall,
                    },
                )?;
            }
        }
        Cmd::Run {
            agent,
            session,
            dir,
            intent,
            command,
        } => {
            let store = Store::open_default()?;
            let outcome = run::run(
                &store,
                &run::RunOptions {
                    agent,
                    session,
                    dir,
                    intent,
                    command,
                },
            )?;
            eprintln!(
                "footprints: recorded command #{} in session {} with {} file change(s). See \
                 `footprints log --session {}`",
                outcome.command_id,
                sanitise(&outcome.session),
                outcome.changes.len(),
                sanitise(&outcome.session)
            );
            return Ok(ExitCode::from(outcome.exit_code.clamp(0, 255) as u8));
        }
        Cmd::Recover => {
            let store = Store::open_default()?;
            let lines = run::recover(&store)?;
            if lines.is_empty() {
                println!("nothing to recover");
            }
            for l in lines {
                println!("{}", sanitise(&l));
            }
        }
        Cmd::Daemon {
            roots,
            snapshot,
            seconds,
            fanotify,
            usn,
        } => {
            let store = Store::open_default()?;
            let r = daemon::run(
                &store,
                &daemon::DaemonOptions {
                    roots,
                    snapshot,
                    seconds,
                    fanotify,
                    usn,
                },
            )?;
            eprintln!(
                "footprints: daemon stopped. {} change(s) recorded in session {}, {} already \
                 recorded by another tier. See `footprints log --session {}`",
                r.recorded,
                sanitise(&r.session),
                r.joined,
                sanitise(&r.session)
            );
        }
        Cmd::Prune {
            older_than,
            before,
            session,
            agent,
            all,
            max_size,
            yes,
            permanent,
            json,
        } => {
            let sel = prune::Selectors {
                older_than_ms: older_than,
                before_ms: before,
                session,
                agent,
                all,
                max_size,
            };
            let home = footprints::store::default_home()?;
            let outcome = if yes {
                prune::run(&home, &sel, &prune::Disposal::from_env(permanent))
                    .map_err(busy_is_refusal)?
            } else {
                // a dry run still works while the ledger is in use. It says that --yes would be
                // refused
                let (store, busy) = match prune::open(&home) {
                    Ok(s) => (s, false),
                    Err(e) if e.is::<footprints::store::Busy>() => (Store::open(&home)?, true),
                    Err(e) => return Err(e),
                };
                let plan = prune::plan(&store, &sel)?;
                prune::Outcome {
                    plan,
                    pruned: false,
                    archive_kept_in: "none",
                    archive_name: None,
                    archive_path: None,
                    size_after: None,
                    busy,
                }
            };
            if json {
                print_json(&outcome)?;
            } else {
                print!("{}", prune::render(&outcome));
            }
        }
        Cmd::Import { archive, json } => {
            let store = Store::open_default()?;
            let r = prune::import(&store, &archive)?;
            if json {
                print_json(&r)?;
            } else {
                println!(
                    "restored {} action(s) in {} session(s) and {} stored file copy(ies) from {}",
                    r.actions,
                    r.sessions,
                    r.blobs_added,
                    output::sanitise(&archive.to_string_lossy())
                );
                if r.blobs_missing > 0 {
                    println!(
                        "{} file copy(ies) named by these actions are in neither the archive nor \
                         the ledger, so the changes that need them cannot be undone",
                        r.blobs_missing
                    );
                }
            }
            budget::note_import(store);
        }
        Cmd::Budget { setting, json } => {
            let (text, value) = budget::command(&footprints::store::default_home()?, setting)?;
            if json {
                print_json(&value)?;
            } else {
                print!("{text}");
            }
        }
        Cmd::Mcp => {
            let store = Store::open_default()?;
            let stdin = std::io::stdin().lock();
            mcp::serve(&store, stdin, std::io::stdout().lock())?;
        }
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// what `main` makes of an error from `prune --yes`: `Some` holds a refusal's text, which
    /// is printed after `footprints: refused:` with exit status 3.
    fn refusal(e: anyhow::Error) -> Option<String> {
        busy_is_refusal(e)
            .downcast_ref::<Refused>()
            .map(|r| r.to_string())
    }

    #[test]
    fn a_prune_stopped_by_a_busy_or_changed_ledger_is_a_refusal() {
        let busy = refusal(footprints::store::Busy.into()).expect("a refusal");
        assert!(
            busy.starts_with("another footprints process is using the ledger"),
            "{busy}"
        );
        assert_eq!(refusal(anyhow::anyhow!("the disk is full")), None);

        // a real prune whose planned row changes while its archive is built
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let old = {
            let store = Store::open(&home).unwrap();
            let mut a = footprints::store::Action::new("demo", "s", Kind::Command, "true");
            a.time_ms -= 3 * 24 * 60 * 60 * 1000;
            store.insert(&a).unwrap()
        };
        let sel = prune::Selectors {
            all: true,
            ..Default::default()
        };
        let keep = prune::Disposal::Folder(dir.path().join("kept"));
        let err = prune::run_paused(&home, &sel, &keep, &mut || {
            let store = Store::open(&home).unwrap();
            let mut a = store.require(old).unwrap();
            a.note = Some("changed meanwhile".into());
            store.save(&a).unwrap();
        })
        .unwrap_err();
        assert_eq!(
            refusal(err).as_deref(),
            Some(
                "the ledger changed while the archive was being built, so nothing was pruned. \
                 Run the command again"
            )
        );
    }
}
