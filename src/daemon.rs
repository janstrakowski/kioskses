use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::session::{default_shell, SessionPaths};

struct IndexWriter {
    file: File,
}

impl IndexWriter {
    fn record(&mut self, stream: char, offset: u64, len: usize) -> io::Result<()> {
        writeln!(self.file, "{stream} {offset} {len}")?;
        self.file.flush()
    }
}

struct StreamWriter {
    file: File,
    offset: u64,
    tag: char,
}

impl StreamWriter {
    fn append(&mut self, bytes: &[u8], index: &Arc<Mutex<IndexWriter>>) -> io::Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        self.file.write_all(bytes)?;
        self.file.flush()?;
        if let Ok(mut idx) = index.lock() {
            idx.record(self.tag, self.offset, bytes.len())?;
        }
        self.offset += bytes.len() as u64;
        Ok(())
    }
}

fn pipe_stream_to_log<R: Read>(
    mut reader: R,
    writer: Arc<Mutex<StreamWriter>>,
    index: Arc<Mutex<IndexWriter>>,
) {
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let res = match writer.lock() {
                    Ok(mut w) => w.append(&buf[..n], &index),
                    Err(_) => break,
                };
                if res.is_err() {
                    break;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}

#[derive(Debug, Clone)]
enum ExecTarget {
    Shell(String),
    Exec(Vec<String>),
}

impl ExecTarget {
    fn display(&self) -> String {
        match self {
            ExecTarget::Shell(s) => format!("shell ({s})"),
            ExecTarget::Exec(args) => args.join(" "),
        }
    }
}

enum DaemonEvent {
    StdinLine(Vec<u8>),
    ProcessExited(u64, ExitStatus),
}

enum RunState {
    Idle,
    Running {
        gen: u64,
        stdin: ChildStdin,
    },
    Countdown {
        deadline: Instant,
        until_ms: u64,
    },
}

struct Daemon {
    paths: SessionPaths,
    default_shell: String,
    stdout_writer: Arc<Mutex<StreamWriter>>,
    stderr_writer: Arc<Mutex<StreamWriter>>,
    index: Arc<Mutex<IndexWriter>>,
    tx: Sender<DaemonEvent>,
    state: RunState,
    next_gen: u64,
    last_target: Option<ExecTarget>,
    retry_enabled: bool,
    retry_delay_ms: u64,
    retry_times: u32,
    retries_used: u32,
}

impl Daemon {
    fn log_out(&self, text: &str) {
        if let Ok(mut w) = self.stdout_writer.lock() {
            let _ = w.append(text.as_bytes(), &self.index);
        }
    }

    fn log_err(&self, text: &str) {
        if let Ok(mut w) = self.stderr_writer.lock() {
            let _ = w.append(text.as_bytes(), &self.index);
        }
    }

    fn write_state_file(&self) {
        let (mode, countdown_until_ms) = match &self.state {
            RunState::Idle => ("idle", 0),
            RunState::Running { .. } => ("running", 0),
            RunState::Countdown { until_ms, .. } => ("countdown", *until_ms),
        };
        let target = self
            .last_target
            .as_ref()
            .map(ExecTarget::display)
            .unwrap_or_default();
        let retry_str = if self.retry_enabled { "on" } else { "off" };
        let content = format!(
            "mode={mode}\n\
             target={target}\n\
             retry={retry_str}\n\
             retry_delay_ms={}\n\
             retry_times={}\n\
             retries_used={}\n\
             countdown_until_ms={countdown_until_ms}\n",
            self.retry_delay_ms, self.retry_times, self.retries_used
        );
        let tmp = self.paths.root.join("state.info.tmp");
        if fs::write(&tmp, content).is_ok() {
            let _ = fs::rename(&tmp, &self.paths.state_info);
        }
    }

    fn spawn_target(&mut self, target: ExecTarget, is_retry: bool) {
        let mut cmd = match &target {
            ExecTarget::Shell(shell_cmd) => Command::new(shell_cmd),
            ExecTarget::Exec(args) => {
                let Some((prog, rest)) = args.split_first() else {
                    self.log_err("[kioskses] exec requires a program name\n");
                    self.state = RunState::Idle;
                    self.write_state_file();
                    return;
                };
                let mut c = Command::new(prog);
                c.args(rest);
                c
            }
        };

        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env("TERM", "xterm-256color")
            .env("COLORTERM", "truecolor")
            .env("CLICOLOR", "1");

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                self.log_err(&format!(
                    "[kioskses] failed to start '{}': {e}\n",
                    target.display()
                ));
                self.last_target = Some(target);
                self.state = RunState::Idle;
                self.write_state_file();
                return;
            }
        };

        let child_stdin = child.stdin.take().expect("piped stdin");
        let child_stdout = child.stdout.take().expect("piped stdout");
        let child_stderr = child.stderr.take().expect("piped stderr");

        let stdout_w = Arc::clone(&self.stdout_writer);
        let stdout_idx = Arc::clone(&self.index);
        thread::spawn(move || {
            pipe_stream_to_log(child_stdout, stdout_w, stdout_idx);
        });

        let stderr_w = Arc::clone(&self.stderr_writer);
        let stderr_idx = Arc::clone(&self.index);
        thread::spawn(move || {
            pipe_stream_to_log(child_stderr, stderr_w, stderr_idx);
        });

        self.next_gen += 1;
        let gen = self.next_gen;
        let tx = self.tx.clone();
        thread::spawn(move || {
            if let Ok(status) = child.wait() {
                let _ = tx.send(DaemonEvent::ProcessExited(gen, status));
            }
        });

        if is_retry {
            self.log_out(&format!(
                "\x1b[1;36m[kioskses]\x1b[0m retrying {} ({}/{})\n",
                target.display(),
                self.retries_used,
                self.retry_times
            ));
        } else {
            self.log_out(&format!(
                "\x1b[1;36m[kioskses]\x1b[0m started {}\n",
                target.display()
            ));
        }

        self.last_target = Some(target);
        self.state = RunState::Running {
            gen,
            stdin: child_stdin,
        };
        self.write_state_file();
    }

    fn print_help(&self) {
        let retry_state = if self.retry_enabled { "on" } else { "off" };
        let last = self
            .last_target
            .as_ref()
            .map(ExecTarget::display)
            .unwrap_or_else(|| "(none)".to_string());
        self.log_out(&format!(
            "\x1b[1;36mkioskses BIOS commands:\x1b[0m\n\
             \x20 help                 show this help\n\
             \x20 shell                start the default shell ({})\n\
             \x20 exec <cli...>        run a program with arguments\n\
             \x20 retry on             enable automatic retries on exit\n\
             \x20 retry off            disable automatic retries\n\
             \x20 retry delay <ms>     set delay between exit and retry\n\
             \x20 retry times <n>      set max number of retries\n\
             \x20 retry                immediately retry last target (when retry is on)\n\
             \x20 Ctrl-D               cancel an active retry countdown (keeps retry on)\n\
             \n\
             Current settings: retry={retry_state}, delay={}ms, times={}, last={last}\n",
            self.default_shell, self.retry_delay_ms, self.retry_times
        ));
    }

    fn handle_cancel(&mut self) {
        if matches!(self.state, RunState::Countdown { .. }) {
            self.state = RunState::Idle;
            self.retries_used = self.retry_times;
            self.write_state_file();
            self.log_err("[kioskses] retry canceled by Ctrl-D (retry remains on)\n");
        }
    }

    fn handle_bios_command(&mut self, raw_line: &str) {
        let trimmed = raw_line.trim();
        self.log_out(&format!("\x1b[1;34mbios>\x1b[0m {trimmed}\n"));
        if trimmed.is_empty() {
            return;
        }

        let mut parts = trimmed.splitn(2, char::is_whitespace);
        let cmd = parts.next().unwrap_or("");
        let rest = parts.next().unwrap_or("").trim();

        match cmd {
            "help" => self.print_help(),
            "shell" => {
                self.retries_used = 0;
                let target = ExecTarget::Shell(self.default_shell.clone());
                self.spawn_target(target, false);
            }
            "exec" => {
                if rest.is_empty() {
                    self.log_err("[kioskses] usage: exec <cli...>\n");
                    return;
                }
                match split_args(rest) {
                    Ok(args) if !args.is_empty() => {
                        self.retries_used = 0;
                        self.spawn_target(ExecTarget::Exec(args), false);
                    }
                    Ok(_) => self.log_err("[kioskses] usage: exec <cli...>\n"),
                    Err(e) => self.log_err(&format!("[kioskses] parse error: {e}\n")),
                }
            }
            "retry" => self.handle_retry_command(rest),
            _ => {
                self.log_err(&format!(
                    "[kioskses] unknown command '{cmd}'. Type 'help' for internal commands.\n"
                ));
            }
        }
    }

    fn handle_retry_command(&mut self, rest: &str) {
        if rest.is_empty() {
            // Manual immediate retry
            if matches!(self.state, RunState::Running { .. }) {
                self.log_err("[kioskses] cannot retry while a process is running\n");
                return;
            }
            if !self.retry_enabled {
                self.log_err("[kioskses] retry is off. Run 'retry on' first.\n");
                return;
            }
            let Some(target) = self.last_target.clone() else {
                self.log_err("[kioskses] nothing to retry yet.\n");
                return;
            };
            self.retries_used = self.retries_used.saturating_add(1);
            self.state = RunState::Idle;
            self.spawn_target(target, true);
            return;
        }

        let mut sub = rest.split_whitespace();
        match sub.next().unwrap_or("") {
            "on" => {
                self.retry_enabled = true;
                self.write_state_file();
                self.log_out("\x1b[1;36m[kioskses]\x1b[0m retry enabled\n");
            }
            "off" => {
                self.retry_enabled = false;
                if matches!(self.state, RunState::Countdown { .. }) {
                    self.state = RunState::Idle;
                    self.log_err("[kioskses] active retry countdown stopped\n");
                }
                self.write_state_file();
                self.log_out("\x1b[1;36m[kioskses]\x1b[0m retry disabled\n");
            }
            "delay" => match sub.next().and_then(|s| s.parse::<u64>().ok()) {
                Some(ms) => {
                    self.retry_delay_ms = ms;
                    self.write_state_file();
                    self.log_out(&format!(
                        "\x1b[1;36m[kioskses]\x1b[0m retry delay set to {ms}ms\n"
                    ));
                }
                None => self.log_err("[kioskses] usage: retry delay <ms>\n"),
            },
            "times" => match sub.next().and_then(|s| s.parse::<u32>().ok()) {
                Some(n) => {
                    self.retry_times = n;
                    self.write_state_file();
                    self.log_out(&format!(
                        "\x1b[1;36m[kioskses]\x1b[0m retry times set to {n}\n"
                    ));
                }
                None => self.log_err("[kioskses] usage: retry times <n>\n"),
            },
            _ => {
                self.log_err(
                    "[kioskses] usage: retry [on | off | delay <ms> | times <n>]\n",
                );
            }
        }
    }

    fn handle_stdin(&mut self, bytes: Vec<u8>) {
        // Ctrl-D cancels an active retry countdown without disabling retry.
        if bytes.len() == 1 && bytes[0] == 0x04
            || (bytes.len() == 2 && bytes[0] == 0x04 && bytes[1] == b'\n')
        {
            self.handle_cancel();
            return;
        }

        // Out-of-band CLI control message (prefixed with 0x1d GS) works even while running.
        if let Some(ctrl) = bytes.strip_prefix(&[0x1d]) {
            let line = String::from_utf8_lossy(ctrl);
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("retry") {
                self.handle_retry_command(rest.trim());
            }
            return;
        }

        if let RunState::Running { stdin, .. } = &mut self.state {
            // Echo prompt + command line for running process.
            let mut echo = Vec::with_capacity(bytes.len() + 16);
            echo.extend_from_slice(b"\x1b[1;32m$\x1b[0m ");
            echo.extend_from_slice(&bytes);
            if !echo.ends_with(b"\n") {
                echo.push(b'\n');
            }
            if let Ok(mut w) = self.stdout_writer.lock() {
                let _ = w.append(&echo, &self.index);
            }

            let _ = stdin.write_all(&bytes);
            let _ = stdin.flush();
            return;
        }

        let line = String::from_utf8_lossy(&bytes);
        self.handle_bios_command(&line);
    }

    fn handle_exit(&mut self, gen: u64, status: ExitStatus) {
        let is_current = matches!(self.state, RunState::Running { gen: g, .. } if g == gen);
        if !is_current {
            return;
        }

        self.log_err(&format!("[kioskses] process exited with status {status}\n"));

        if self.retry_enabled && self.retries_used < self.retry_times && self.last_target.is_some()
        {
            let delay = Duration::from_millis(self.retry_delay_ms);
            let deadline = Instant::now() + delay;
            let until_ms = epoch_ms_now().saturating_add(self.retry_delay_ms);
            self.state = RunState::Countdown { deadline, until_ms };
            self.write_state_file();
            self.log_err(&format!(
                "[kioskses] retrying in {}ms (attempt {}/{}) — press Ctrl-D to cancel\n",
                self.retry_delay_ms,
                self.retries_used + 1,
                self.retry_times
            ));
        } else {
            if self.retry_enabled && self.retries_used >= self.retry_times {
                self.log_err("[kioskses] max retries reached\n");
            }
            self.state = RunState::Idle;
            self.write_state_file();
        }
    }

    fn check_countdown(&mut self) {
        let trigger = matches!(self.state, RunState::Countdown { deadline, .. } if Instant::now() >= deadline);
        if trigger {
            if let Some(target) = self.last_target.clone() {
                self.retries_used = self.retries_used.saturating_add(1);
                self.spawn_target(target, true);
            } else {
                self.state = RunState::Idle;
                self.write_state_file();
            }
        }
    }
}

fn epoch_ms_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Split a CLI string into argv items respecting single quotes, double quotes, and backslash escapes.
pub fn split_args(input: &str) -> Result<Vec<String>, String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut chars = input.chars().peekable();

    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' => {
                if in_token {
                    args.push(std::mem::take(&mut current));
                    in_token = false;
                }
            }
            '\'' => {
                in_token = true;
                let mut closed = false;
                while let Some(qc) = chars.next() {
                    if qc == '\'' {
                        closed = true;
                        break;
                    }
                    current.push(qc);
                }
                if !closed {
                    return Err("unterminated single quote".to_string());
                }
            }
            '"' => {
                in_token = true;
                let mut closed = false;
                while let Some(qc) = chars.next() {
                    if qc == '"' {
                        closed = true;
                        break;
                    }
                    if qc == '\\' {
                        if let Some(esc) = chars.next() {
                            current.push(esc);
                        }
                    } else {
                        current.push(qc);
                    }
                }
                if !closed {
                    return Err("unterminated double quote".to_string());
                }
            }
            '\\' => {
                in_token = true;
                if let Some(esc) = chars.next() {
                    current.push(esc);
                }
            }
            _ => {
                in_token = true;
                current.push(c);
            }
        }
    }

    if in_token {
        args.push(current);
    }

    Ok(args)
}

pub fn run_daemon(dir: &Path) -> io::Result<()> {
    let paths = SessionPaths::new(dir);

    let stdout_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&paths.stdout_log)?;
    let stdout_offset = stdout_file.metadata()?.len();

    let stderr_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&paths.stderr_log)?;
    let stderr_offset = stderr_file.metadata()?.len();

    let index_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&paths.index_log)?;
    let index = Arc::new(Mutex::new(IndexWriter { file: index_file }));

    let stdout_writer = Arc::new(Mutex::new(StreamWriter {
        file: stdout_file,
        offset: stdout_offset,
        tag: 'O',
    }));
    let stderr_writer = Arc::new(Mutex::new(StreamWriter {
        file: stderr_file,
        offset: stderr_offset,
        tag: 'E',
    }));

    let shell_cmd = fs::read_to_string(&paths.shell_info)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(default_shell);

    let (tx, rx) = mpsc::channel::<DaemonEvent>();

    // Open FIFO with read+write so writers closing never cause EOF on our reader.
    let fifo_path = paths.stdin_pipe.clone();
    let tx_stdin = tx.clone();
    thread::spawn(move || {
        let fifo = match OpenOptions::new()
            .read(true)
            .write(true)
            .open(&fifo_path)
        {
            Ok(f) => f,
            Err(_) => return,
        };
        let mut reader = BufReader::new(fifo);
        let mut line = Vec::new();
        loop {
            line.clear();
            match reader.read_until(b'\n', &mut line) {
                Ok(0) => break,
                Ok(_) => {
                    if tx_stdin.send(DaemonEvent::StdinLine(line.clone())).is_err() {
                        break;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    });

    let mut daemon = Daemon {
        paths: paths.clone(),
        default_shell: shell_cmd,
        stdout_writer,
        stderr_writer,
        index,
        tx,
        state: RunState::Idle,
        next_gen: 0,
        last_target: None,
        retry_enabled: false,
        retry_delay_ms: 1000,
        retry_times: 3,
        retries_used: 0,
    };

    daemon.write_state_file();

    // Publish PID once ready to accept commands.
    let pid = std::process::id();
    fs::write(&paths.daemon_pid, format!("{pid}\n"))?;

    daemon.log_out("\x1b[1;36mkioskses BIOS ready.\x1b[0m Type 'help' for internal commands.\n");

    loop {
        let timeout = match daemon.state {
            RunState::Countdown { .. } => Duration::from_millis(50),
            _ => Duration::from_millis(250),
        };
        match rx.recv_timeout(timeout) {
            Ok(DaemonEvent::StdinLine(bytes)) => daemon.handle_stdin(bytes),
            Ok(DaemonEvent::ProcessExited(gen, status)) => daemon.handle_exit(gen, status),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        daemon.check_countdown();
    }

    let _ = fs::remove_file(&paths.daemon_pid);
    let _ = fs::remove_file(&paths.state_info);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_quoted_args() {
        assert_eq!(
            split_args(r#"sh -c "echo hello world" 'a b'"#).unwrap(),
            vec!["sh", "-c", "echo hello world", "a b"]
        );
    }

    #[test]
    fn rejects_unterminated_quote() {
        assert!(split_args(r#"echo "oops"#).is_err());
    }
}
