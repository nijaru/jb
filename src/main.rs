mod commands;
mod core;
mod supervisor;

use anyhow::Result;
use clap::{Parser, Subcommand};
use clap_complete::Shell;
use core::UserError;

#[derive(Parser)]
#[command(name = "jb")]
#[command(about = "Background job manager for AI agents", long_about = None)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,

    /// Output as JSON
    #[arg(long, global = true)]
    json: bool,
}

#[derive(Subcommand)]
enum Commands {
    /// Start a background job
    Run {
        /// Command to execute
        command: String,

        /// Human-readable job name
        #[arg(short, long)]
        name: Option<String>,

        /// Timeout duration (e.g., 30s, 5m, 1h)
        #[arg(short, long)]
        timeout: Option<String>,

        /// Working directory (default: current directory)
        #[arg(short, long)]
        dir: Option<String>,

        /// Idempotency key (skip if job with key exists)
        #[arg(short = 'k', long)]
        key: Option<String>,

        /// Wait for job to complete (silent)
        #[arg(short, long)]
        wait: bool,

        /// Follow output until job completes
        #[arg(short, long, conflicts_with = "wait")]
        follow: bool,
    },

    /// List jobs
    #[command(visible_alias = "ls")]
    List {
        /// Filter by status (pending, running, completed, failed, stopped, interrupted, timeout)
        #[arg(short, long)]
        status: Option<String>,

        /// Show only failed jobs
        #[arg(long)]
        failed: bool,

        /// Number of jobs to show (default: 10)
        #[arg(short = 'n', long)]
        limit: Option<usize>,

        /// Show all jobs (no limit)
        #[arg(short, long)]
        all: bool,
    },

    /// Show job or system status
    Status {
        /// Job ID or name (omit for system status)
        id: Option<String>,
    },

    /// Show job output
    Logs {
        /// Job ID or name
        id: String,

        /// Show last N lines (default: 50 if flag present)
        #[arg(short, long, num_args = 0..=1, default_missing_value = "50")]
        tail: Option<usize>,

        /// Follow output as it's written
        #[arg(short, long)]
        follow: bool,

        /// Pipe output through pager (less -R)
        #[arg(long)]
        pager: bool,
    },

    /// Stop a running job
    Stop {
        /// Job ID or name
        id: String,

        /// Force kill (SIGKILL instead of SIGTERM)
        #[arg(short, long)]
        force: bool,
    },

    /// Wait for a job to complete
    Wait {
        /// Job ID or name
        id: String,

        /// Timeout duration (e.g., 5m, 1h)
        #[arg(short, long)]
        timeout: Option<String>,
    },

    /// Re-run a job
    Retry {
        /// Job ID or name
        id: String,
    },

    /// Remove old jobs (default: older than 7d)
    Clean {
        /// Age threshold (e.g., 1d, 12h)
        #[arg(short = 't', long, default_value = "7d")]
        older_than: String,

        /// Filter: completed, failed, stopped, interrupted, timeout
        #[arg(long)]
        status: Option<String>,

        /// Ignore age, remove all non-running jobs
        #[arg(short, long)]
        all: bool,
    },

    /// Own a single execution (internal use)
    #[command(hide = true)]
    Supervise,

    /// Generate shell completions
    Completions {
        /// Shell to generate completions for
        shell: Shell,

        /// Install to standard location
        #[arg(long)]
        install: bool,
    },
}

fn main() {
    match run() {
        Ok(code) if code != 0 => std::process::exit(code),
        Ok(_) => {}
        Err(error) => {
            let broken_pipe = error.chain().any(|cause| {
                cause
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|io| io.kind() == std::io::ErrorKind::BrokenPipe)
            });
            if broken_pipe {
                std::process::exit(0);
            }
            if let Some(user_err) = error.downcast_ref::<UserError>() {
                eprintln!("Error: {user_err}");
            } else {
                eprintln!("Error: {error:#}");
            }
            std::process::exit(1);
        }
    }
}

fn run() -> Result<i32> {
    let cli = Cli::parse();

    let command = cli.command.unwrap_or(Commands::List {
        status: None,
        failed: false,
        limit: None,
        all: false,
    });

    let code = match command {
        Commands::Run {
            command,
            name,
            timeout,
            dir,
            key,
            wait,
            follow,
        } => commands::run::execute(command, name, timeout, dir, key, wait, follow, cli.json)?,
        Commands::List {
            status,
            failed,
            limit,
            all,
        } => {
            commands::list::execute(status, failed, limit, all, cli.json)?;
            0
        }
        Commands::Status { id } => {
            commands::status::execute(id, cli.json)?;
            0
        }
        Commands::Logs {
            id,
            tail,
            follow,
            pager,
        } => commands::logs::execute(&id, tail, follow, pager)?,
        Commands::Stop { id, force } => {
            commands::stop::execute(id, force, cli.json)?;
            0
        }
        Commands::Wait { id, timeout } => commands::wait::execute(id, timeout, cli.json)?,
        Commands::Retry { id } => {
            commands::retry::execute(id, cli.json)?;
            0
        }
        Commands::Clean {
            older_than,
            status,
            all,
        } => {
            commands::clean::execute(&older_than, status, all)?;
            0
        }
        Commands::Supervise => {
            supervisor::serve()?;
            0
        }
        Commands::Completions { shell, install } => {
            commands::completions::execute(shell, install)?;
            0
        }
    };

    Ok(code)
}
