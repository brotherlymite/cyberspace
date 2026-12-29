//! `deck`: deckd and its command line (SPEC 6, 19, 22).

mod agents;
mod attach;
mod backup;
mod changes;
mod cli;
mod conn;
mod doctor;
mod hook;
mod http;
mod lamps;
mod lanes;
mod log;
mod loginpath;
mod manager;
mod notify;
mod opener;
mod paths;
mod runstep;
mod runsteps;
mod schedule;
mod scheduler;
mod secrets;
mod serve;
mod sshwrap;
mod store;
mod sweep;
mod tasks;
mod telegram;
mod tools;
mod uninstall;
mod usage;
mod voice;
mod voicefile;
mod work;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};
use nix::sys::stat::{Mode, umask};

#[derive(Parser)]
#[command(
    name = "deck",
    version,
    about = "Cyberspace: agents in tmux, run from one window"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run deckd, the deck's server, in the foreground.
    Serve,
    /// Connect stdin and stdout to deckd. Starts deckd when it is not running.
    Attach,
    /// Report a harness hook event to deckd. Hooks run this; it always exits 0.
    State {
        /// working, needs, turn, failure, limit, session or edited.
        event: String,
        /// The field of the hook input (JSON on stdin) that holds the session id.
        #[arg(long)]
        session_field: Option<String>,
        /// The field of the hook input that holds a summary. Its first line is kept.
        #[arg(long)]
        summary_field: Option<String>,
    },
    /// Mark a pane seen, then attach this terminal to its tmux session.
    PaneAttach {
        /// The pane id, for example p12.
        pane: String,
    },
    /// Check tmux, the deck's folders, deckd, the harnesses and the disk,
    /// and list the host's tools.
    Doctor {
        /// Print `{"checks":[{name, level, detail, fix?}]}`.
        #[arg(long)]
        json: bool,
    },
    /// Stop the deck serve of this deck home. Panes keep running in tmux;
    /// the next deck serve takes them back.
    Stop,
    /// Set whether this deck is the VPS of a remote deck (`[host] remote`
    /// in config.toml). deckd reads it when it starts.
    HostMode { mode: HostMode },
    /// Read a project seed (a tar stream) on stdin and unpack it into the
    /// project's seed folder on this host. Prints `{"files":…,"bytes":…}`.
    SeedUnpack {
        /// The project id, for example pr-3.
        #[arg(long)]
        project: String,
        /// The commit the seed was made from. Left out for a seed made
        /// from no commit (a repo with no commits yet, or a folder that is
        /// not a git repo).
        #[arg(long)]
        commit: Option<String>,
    },
    /// Tasks: list, show, add, note, move (SPEC 14.6).
    #[command(subcommand)]
    Task(cli::TaskCmd),
    /// Schedules: list (SPEC 15.8).
    #[command(subcommand)]
    Schedule(cli::ScheduleCmd),
    /// The last quota read of each harness with a usage command.
    Usage {
        #[arg(long)]
        json: bool,
    },
    /// What a headless step's pane runs: the harness, with its output
    /// copied to a log. deckd starts it; you never need to.
    #[command(hide = true)]
    RunStep {
        #[arg(long)]
        log: PathBuf,
        /// A file whose text replaces the prompt marker in the arguments.
        #[arg(long)]
        prompt_file: Option<PathBuf>,
        #[arg(last = true, required = true)]
        argv: Vec<String>,
    },
    /// What an install pane runs: each step's argv in turn, printed first,
    /// stopping at the first that fails (whose exit code it ends with).
    /// Steps are separated by `--`. deckd starts it; you never need to.
    #[command(hide = true)]
    RunSteps {
        /// A downloaded file to delete at the end, whatever happened.
        #[arg(long)]
        remove: Vec<PathBuf>,
        #[arg(last = true, required = true)]
        steps: Vec<String>,
    },
    /// Remove the deck from this host: stop deckd and delete its folder
    /// (the root, `~/cyberspace` by default). Refuses a folder without the
    /// `.cyberspace-root` marker unless it is the default with only the
    /// deck's own folders in it, and refuses while panes still run.
    Uninstall {
        /// Yes, delete it.
        #[arg(long)]
        yes: bool,
        /// Also delete `~/.mutagen`, Mutagen's agent.
        #[arg(long)]
        mutagen: bool,
    },
    /// Write a backup of this deck's state to stdout as a gzip tar: the
    /// store (tasks, the queue, schedules, manager history), config.toml,
    /// secrets.toml and the tasks folder. It holds secrets: keep it private.
    Backup,
    /// Put a backup made by `deck backup` in place of this deck's state.
    /// Stops deckd; the current state moves to `<home>/before-restore-<time>`
    /// and is never deleted. The file is removed once it is restored.
    Restore {
        /// The backup file.
        file: PathBuf,
    },
}

fn main() -> ExitCode {
    if let Some(arg0) = std::env::args_os().next().map(PathBuf::from) {
        // Called as `ssh` or `scp` through the app's links: Mutagen's ssh,
        // with the deck's options (SPEC 8.1).
        if let Some(tool) = sshwrap::called_as(&arg0) {
            return sshwrap::run(tool);
        }
        // Called as `xdg-open` in a pane on the VPS (SPEC 11.6).
        if opener::called_as(&arg0) {
            return opener::run();
        }
    }
    let hook = std::env::args().nth(1).as_deref() == Some("state");
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        // A hook never fails the harness, not even with bad arguments.
        Err(e) if hook => {
            eprintln!("deck state: {}", e.kind());
            return ExitCode::SUCCESS;
        }
        Err(e) => e.exit(),
    };
    // Every file and folder the deck makes is for this user only (SPEC 20):
    // each one is made with mode 0600 or 0700. `serve`, `attach` (which
    // may start `serve`) and `run-step` keep your umask, because the tmux
    // server, every pane and a step's harness inherit it: an agent's files
    // in your repo get your usual modes. `seed-unpack` keeps it too, so the
    // files of a seed get the modes of a checkout, and `run-steps`, so what
    // an installer (or `sudo apt-get`) writes gets its usual modes.
    if !matches!(
        cli.cmd,
        Cmd::Serve
            | Cmd::Attach
            | Cmd::RunStep { .. }
            | Cmd::RunSteps { .. }
            | Cmd::SeedUnpack { .. }
    ) {
        umask(Mode::from_bits_truncate(0o077));
    }
    let result = match cli.cmd {
        Cmd::Serve => serve::run(),
        Cmd::Attach => attach::attach(),
        Cmd::State {
            event,
            session_field,
            summary_field,
        } => {
            hook::run(hook::Args {
                event,
                session_field,
                summary_field,
            });
            Ok(())
        }
        Cmd::PaneAttach { pane } => attach::pane_attach(&pane),
        Cmd::Doctor { json } => doctor::run(json),
        Cmd::Stop => attach::stop(),
        Cmd::HostMode { mode } => host_mode(mode),
        Cmd::SeedUnpack { project, commit } => work::seed_unpack(&project, commit.as_deref()),
        Cmd::Task(cmd) => cli::task(cmd),
        Cmd::Schedule(cmd) => cli::schedule(cmd),
        Cmd::Usage { json } => cli::usage(json),
        Cmd::RunStep {
            log,
            prompt_file,
            argv,
        } => return ExitCode::from(runstep::run(&log, prompt_file.as_deref(), &argv)),
        Cmd::RunSteps { remove, steps } => return ExitCode::from(runsteps::run(&remove, &steps)),
        Cmd::Uninstall { yes, mutagen } => uninstall::run(yes, mutagen),
        Cmd::Backup => backup::backup(),
        Cmd::Restore { file } => backup::restore(&file),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("deck: {e}");
            ExitCode::FAILURE
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum HostMode {
    /// deckd runs on a VPS; the window is on your laptop.
    Remote,
    /// deckd runs on the laptop with the window.
    Local,
}

fn host_mode(mode: HostMode) -> Result<(), String> {
    let paths = paths::Paths::from_env()?;
    paths.create()?;
    let remote = matches!(mode, HostMode::Remote);
    log::set_remote(&paths.config, remote)?;
    println!("{}", if remote { "remote" } else { "local" });
    Ok(())
}
