mod ansi;
mod log_reader;
mod manager;
mod perm;
mod protocol;
mod session;
mod tui;

use std::io;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

use crate::protocol::send_request;
use crate::session::{manager_socket_path, parse_session_state, SessionMode};

#[derive(Parser)]
#[command(
    name = "kioskses",
    about = "Manage named permanent shell sessions through the kioskses manager daemon"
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
    /// Show current retry settings
    Show,
}

#[derive(Subcommand)]
enum AutostartAction {
    /// Start the session's saved program when the manager daemon starts
    On,
    /// Do not autostart this session on manager startup
    Off,
}

#[derive(Subcommand)]
enum Commands {
    /// Run the global manager daemon in the foreground (explicitly started by systemd or a user)
    Manager,
    /// List sessions you have read or execute access to
    List,
    /// Open a new named session
    Open {
        /// Session name
        name: String,
        /// Shell executable to run (defaults to $SHELL or /bin/sh)
        #[arg(long)]
        shell: Option<String>,
    },
    /// Close a named session by stopping its process and removing its directory
    Close {
        /// Session name
        name: String,
    },
    /// Check the current state of a session (exit 0 if running, 1 if idle/countdown, 2 if down/unavailable)
    Status {
        /// Session name
        name: String,
        /// Suppress output; only use exit code
        #[arg(short, long)]
        quiet: bool,
    },
    /// Enter the TUI for a named session
    Enter {
        /// Session name
        name: String,
    },
    /// Send a line to the session's stdin (or BIOS when idle)
    Send {
        /// Session name
        name: String,
        /// Line to send
        #[arg(trailing_var_arg = true, required = true)]
        line: Vec<String>,
    },
    /// Control retry settings or trigger an immediate manual retry
    Retry {
        /// Session name
        name: String,
        #[command(subcommand)]
        action: Option<RetryAction>,
    },
    /// Show or set whether this session autostarts when the manager daemon starts
    Autostart {
        /// Session name
        name: String,
        #[command(subcommand)]
        action: Option<AutostartAction>,
    },
    /// Show or set the user for newly started processes (takes effect only when in BIOS/idle)
    User {
        /// Session name
        name: String,
        /// Username to run as, or "default" to reset to the manager user
        user: Option<String>,
    },
    /// Show or set the working directory for newly started processes (takes effect only when in BIOS/idle)
    Workdir {
        /// Session name
        name: String,
        /// Absolute directory path, or "default" to reset to the manager working directory
        path: Option<String>,
    },
    /// Show or change session permissions (grant/revoke owner|group|others|user <name> read|write <target>)
    Perm {
        /// Session name
        name: String,
        /// Permission specification: grant|revoke owner|group|others|user <name> read|write retry|autostart|program|console|permissions|user|workdir
        #[arg(trailing_var_arg = true)]
        args: Vec<String>,
    },
}

fn call_manager(cmd: &str, args: &[&str]) -> io::Result<String> {
    let sock = manager_socket_path();
    match send_request(&sock, cmd, args)? {
        Ok(body) => Ok(body),
        Err(msg) => Err(io::Error::other(msg)),
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();

    let result = match cli.command {
        Commands::Manager => manager::run_manager(),
        Commands::List => call_manager("list", &[]).map(|body| {
            if !body.is_empty() {
                println!("{body}");
            }
        }),
        Commands::Open { name, shell } => {
            let shell_str = shell.unwrap_or_default();
            let args: Vec<&str> = if shell_str.is_empty() {
                vec![&name]
            } else {
                vec![&name, &shell_str]
            };
            call_manager("open", &args).map(|msg| println!("{msg}"))
        }
        Commands::Close { name } => call_manager("close", &[&name]).map(|msg| println!("{msg}")),
        Commands::Status { name, quiet } => {
            let sock = manager_socket_path();
            match send_request(&sock, "status", &[&name]) {
                Ok(Ok(body)) => {
                    let state = parse_session_state(&body);
                    let exit_code = match state.mode {
                        SessionMode::Running => 0,
                        SessionMode::Idle | SessionMode::Countdown => 1,
                    };
                    if !quiet {
                        print!("{body}");
                    }
                    return ExitCode::from(exit_code);
                }
                Ok(Err(msg)) => {
                    if !quiet {
                        eprintln!("kioskses: {msg}");
                    }
                    return ExitCode::from(2);
                }
                Err(err) => {
                    if !quiet {
                        eprintln!("kioskses: {err}");
                    }
                    return ExitCode::from(2);
                }
            }
        }
        Commands::Enter { name } => tui::run_tui(&name),
        Commands::Send { name, line } => {
            let joined = line.join(" ");
            call_manager("send", &[&name, &joined]).map(|_| ())
        }
        Commands::Retry { name, action } => {
            let owned: Vec<String> = match action {
                None => vec![name],
                Some(RetryAction::Show) => vec![name, "show".to_string()],
                Some(RetryAction::On) => vec![name, "on".to_string()],
                Some(RetryAction::Off) => vec![name, "off".to_string()],
                Some(RetryAction::Delay { ms }) => vec![name, "delay".to_string(), ms.to_string()],
                Some(RetryAction::Times { count }) => {
                    vec![name, "times".to_string(), count.to_string()]
                }
            };
            let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
            call_manager("retry", &refs).map(|msg| {
                if !msg.is_empty() && msg != "retrying" {
                    println!("{msg}");
                }
            })
        }
        Commands::Autostart { name, action } => {
            let owned: Vec<String> = match action {
                None => vec![name],
                Some(AutostartAction::On) => vec![name, "on".to_string()],
                Some(AutostartAction::Off) => vec![name, "off".to_string()],
            };
            let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
            call_manager("autostart", &refs).map(|msg| println!("{msg}"))
        }
        Commands::User { name, user } => {
            let owned: Vec<String> = match user {
                None => vec![name],
                Some(u) => vec![name, u],
            };
            let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
            call_manager("user", &refs).map(|msg| println!("{msg}"))
        }
        Commands::Workdir { name, path } => {
            let owned: Vec<String> = match path {
                None => vec![name],
                Some(p) => vec![name, p],
            };
            let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
            call_manager("workdir", &refs).map(|msg| println!("{msg}"))
        }
        Commands::Perm { name, args } => {
            let mut owned = Vec::with_capacity(1 + args.len());
            owned.push(name);
            owned.extend(args);
            let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
            call_manager("perm", &refs).map(|msg| println!("{msg}"))
        }
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("kioskses: {err}");
            ExitCode::FAILURE
        }
    }
}
