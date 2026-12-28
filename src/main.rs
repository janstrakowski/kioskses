mod ansi;
mod daemon;
mod log_reader;
mod session;
mod tui;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "kioskses",
    about = "Run a permanent shell session backed by stdout/stderr logs and a locked stdin pipe"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum RetryAction {
    /// Enable automatic retries when the process exits
    On,
    /// Disable automatic retries
    Off,
    /// Set delay between exit and retry in milliseconds
    Delay {
        /// Delay in milliseconds
        ms: u64,
    },
    /// Set max number of retries
    Times {
        /// Maximum number of retries
        count: u32,
    },
}

#[derive(Subcommand)]
enum Commands {
    /// Open a permanent shell session directory (creating it if needed) and start its daemon
    Open {
        /// Path to the session directory
        path: PathBuf,
        /// Shell executable to run (defaults to $SHELL or /bin/sh)
        #[arg(long)]
        shell: Option<String>,
    },
    /// Close a session by stopping its daemon/shell and deleting its directory
    Close {
        /// Path to the session directory
        path: PathBuf,
    },
    /// Check the current state of a session (exit 0 if process running, 1 if idle/countdown, 2 if down)
    Status {
        /// Path to the session directory
        path: PathBuf,
        /// Suppress output; only use exit code
        #[arg(short, long)]
        quiet: bool,
    },
    /// Enter the TUI for an existing session
    Enter {
        /// Path to the session directory
        path: PathBuf,
    },
    /// Send a line to the session's stdin pipe (acquires lock, writes line, releases lock)
    Send {
        /// Path to the session directory
        path: PathBuf,
        /// Line to send to stdin
        #[arg(trailing_var_arg = true, required = true)]
        line: Vec<String>,
    },
    /// Control retry settings or trigger an immediate manual retry
    Retry {
        /// Path to the session directory
        path: PathBuf,
        #[command(subcommand)]
        action: Option<RetryAction>,
    },
    /// Internal background daemon entrypoint
    #[command(name = "__daemon", hide = true)]
    Daemon {
        /// Path to the session directory
        path: PathBuf,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();

    let result = match cli.command {
        Commands::Open { path, shell } => session::open_session(&path, shell).map(|(p, pid)| {
            println!("Opened session at {} (pid {})", p.root.display(), pid);
        }),
        Commands::Close { path } => session::close_session(&path).map(|stopped| match stopped {
            Some(pid) => println!(
                "Closed and removed session at {} (stopped pid {})",
                path.display(),
                pid
            ),
            None => println!("Removed stopped session at {}", path.display()),
        }),
        Commands::Status { path, quiet } => {
            match session::validate_session(&path) {
                Ok(paths) => {
                    let pid = session::read_daemon_pid(&paths);
                    let daemon_up = pid.map(session::is_pid_alive).unwrap_or(false);
                    let state = session::read_session_state(&paths);

                    if !daemon_up {
                        if !quiet {
                            println!("status=down");
                            println!("daemon=down");
                        }
                        return ExitCode::from(2);
                    }

                    let (status_str, exit_code) = match state.mode {
                        session::SessionMode::Running => ("running", 0),
                        session::SessionMode::Idle => ("idle", 1),
                        session::SessionMode::Countdown => ("countdown", 1),
                    };

                    if !quiet {
                        println!("status={status_str}");
                        println!("daemon=up");
                        if let Some(p) = pid {
                            println!("pid={p}");
                        }
                        println!("target={}", state.target);
                        println!("retry={}", if state.retry_enabled { "on" } else { "off" });
                        println!("retry_delay_ms={}", state.retry_delay_ms);
                        println!("retry_times={}", state.retry_times);
                        println!("retries_used={}", state.retries_used);
                        if state.mode == session::SessionMode::Countdown {
                            let now_ms = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|d| d.as_millis() as u64)
                                .unwrap_or(0);
                            let rem = state.countdown_until_ms.saturating_sub(now_ms);
                            println!("countdown_remaining_ms={rem}");
                        }
                    }
                    return ExitCode::from(exit_code);
                }
                Err(err) => {
                    if !quiet {
                        eprintln!("kioskses: {err}");
                    }
                    return ExitCode::from(2);
                }
            }
        }
        Commands::Enter { path } => tui::run_tui(&path),
        Commands::Send { path, line } => {
            let joined = line.join(" ");
            session::send_line(&path, &joined)
        }
        Commands::Retry { path, action } => {
            let cmd = match action {
                None => "\x1dretry".to_string(),
                Some(RetryAction::On) => "\x1dretry on".to_string(),
                Some(RetryAction::Off) => "\x1dretry off".to_string(),
                Some(RetryAction::Delay { ms }) => format!("\x1dretry delay {ms}"),
                Some(RetryAction::Times { count }) => format!("\x1dretry times {count}"),
            };
            session::send_line(&path, &cmd)
        }
        Commands::Daemon { path } => daemon::run_daemon(&path),
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("kioskses: {err}");
            ExitCode::FAILURE
        }
    }
}
