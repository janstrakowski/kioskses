use std::collections::HashMap;
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{ChildStdin, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::perm::{self, PermAccess};
use crate::protocol::{decode_line, get_peer_cred, write_response, PeerCred};
use crate::session::{
    current_euid, default_shell, manager_socket_path, read_autostart, read_program_file,
    read_retry_settings, read_user_file, read_workdir_file, sessions_root_dir,
    validate_session_name, validate_target_user, write_autostart, write_program_file,
    write_retry_settings, write_user_file, write_workdir_file, SessionPaths,
};

static SHUTDOWN: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_signal(_: libc::c_int) {
    SHUTDOWN.store(true, Ordering::SeqCst);
}

fn install_signal_handlers() {
    unsafe {
        libc::signal(libc::SIGTERM, handle_signal as *const () as usize);
        libc::signal(libc::SIGINT, handle_signal as *const () as usize);
    }
}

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
pub enum ExecTarget {
    Shell(String),
    Exec(Vec<String>),
}

impl ExecTarget {
    pub fn display(&self) -> String {
        match self {
            ExecTarget::Shell(s) => format!("shell ({s})"),
            ExecTarget::Exec(args) => args.join(" "),
        }
    }

    fn to_program_line(&self) -> String {
        match self {
            ExecTarget::Shell(s) => format!("shell={s}"),
            ExecTarget::Exec(args) => {
                let quoted: Vec<String> = args.iter().map(|a| quote_arg(a)).collect();
                format!("exec={}", quoted.join(" "))
            }
        }
    }

    fn from_program_line(line: &str) -> Option<Self> {
        let trimmed = line.trim();
        if let Some(sh) = trimmed.strip_prefix("shell=") {
            let sh = sh.trim();
            if !sh.is_empty() {
                return Some(ExecTarget::Shell(sh.to_string()));
            }
        } else if let Some(cmd) = trimmed.strip_prefix("exec=") {
            let cmd = cmd.trim();
            if let Ok(args) = split_args(cmd) {
                if !args.is_empty() {
                    return Some(ExecTarget::Exec(args));
                }
            }
        } else if !trimmed.is_empty() {
            if let Ok(args) = split_args(trimmed) {
                if !args.is_empty() {
                    return Some(ExecTarget::Exec(args));
                }
            }
        }
        None
    }
}

enum RunState {
    Idle,
    Running {
        gen: u64,
        pid: u32,
        stdin: ChildStdin,
    },
    Countdown {
        deadline: Instant,
        until_ms: u64,
    },
}

struct ManagedSession {
    name: String,
    paths: SessionPaths,
    default_shell: String,
    stdout_writer: Arc<Mutex<StreamWriter>>,
    stderr_writer: Arc<Mutex<StreamWriter>>,
    index: Arc<Mutex<IndexWriter>>,
    tx: Sender<ManagerEvent>,
    state: RunState,
    next_gen: u64,
    last_target: Option<ExecTarget>,
    retries_used: u32,
}

impl ManagedSession {
    fn open_existing(name: String, paths: SessionPaths, tx: Sender<ManagerEvent>) -> io::Result<Self> {
        let _ = perm::ensure_setting_files(&paths);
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

        let shell_cmd = fs::read_to_string(&paths.shell_info)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(default_shell);

        let last_target = read_program_file(&paths).and_then(|s| ExecTarget::from_program_line(&s));

        let session = Self {
            name,
            paths,
            default_shell: shell_cmd,
            stdout_writer: Arc::new(Mutex::new(StreamWriter {
                file: stdout_file,
                offset: stdout_offset,
                tag: 'O',
            })),
            stderr_writer: Arc::new(Mutex::new(StreamWriter {
                file: stderr_file,
                offset: stderr_offset,
                tag: 'E',
            })),
            index: Arc::new(Mutex::new(IndexWriter { file: index_file })),
            tx,
            state: RunState::Idle,
            next_gen: 0,
            last_target,
            retries_used: 0,
        };
        session.write_state_file();
        Ok(session)
    }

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

    fn status_text(&self) -> String {
        let retry = read_retry_settings(&self.paths);
        let autostart = read_autostart(&self.paths);
        let user = read_user_file(&self.paths);
        let workdir = read_workdir_file(&self.paths);
        let target = self
            .last_target
            .as_ref()
            .map(ExecTarget::display)
            .unwrap_or_default();

        let (mode, rem_ms, child_pid) = match &self.state {
            RunState::Idle => ("idle", 0, None),
            RunState::Running { pid, .. } => ("running", 0, Some(*pid)),
            RunState::Countdown { until_ms, .. } => {
                ("countdown", until_ms.saturating_sub(epoch_ms_now()), None)
            }
        };

        let mut out = format!(
            "name={}\n\
             status={mode}\n\
             target={target}\n\
             user={}\n\
             workdir={}\n\
             autostart={}\n\
             retry={}\n\
             retry_delay_ms={}\n\
             retry_times={}\n\
             retries_used={}\n",
            self.name,
            user.as_deref().unwrap_or("(default)"),
            workdir.as_deref().unwrap_or("(default)"),
            if autostart { "on" } else { "off" },
            if retry.enabled { "on" } else { "off" },
            retry.delay_ms,
            retry.times,
            self.retries_used
        );
        if let Some(pid) = child_pid {
            out.push_str(&format!("pid={pid}\n"));
        }
        if mode == "countdown" {
            out.push_str(&format!("countdown_remaining_ms={rem_ms}\n"));
        }
        out
    }

    fn write_state_file(&self) {
        let content = self.status_text();
        let tmp = self.paths.root.join("state.info.tmp");
        if fs::write(&tmp, content).is_ok() {
            let _ = fs::rename(&tmp, &self.paths.state_info);
        }
    }

    fn stop_child(&mut self) {
        let pid = match &self.state {
            RunState::Running { pid, .. } => Some(*pid as i32),
            _ => None,
        };
        if let Some(pid) = pid {
            unsafe {
                let rc = libc::kill(-pid, libc::SIGTERM);
                if rc != 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                    libc::kill(pid, libc::SIGTERM);
                }
            }
            let deadline = Instant::now() + Duration::from_secs(2);
            while is_pid_alive(pid) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(25));
            }
            if is_pid_alive(pid) {
                unsafe {
                    let rc = libc::kill(-pid, libc::SIGKILL);
                    if rc != 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                        libc::kill(pid, libc::SIGKILL);
                    }
                }
            }
        }
        self.state = RunState::Idle;
        self.write_state_file();
    }

    fn spawn_target(&mut self, target: ExecTarget, is_retry: bool) -> Result<(), String> {
        let mut cmd = match &target {
            ExecTarget::Shell(shell_cmd) => Command::new(shell_cmd),
            ExecTarget::Exec(args) => {
                let Some((prog, rest)) = args.split_first() else {
                    let msg = "exec requires a program name";
                    self.log_err(&format!("[kioskses] {msg}\n"));
                    self.state = RunState::Idle;
                    self.write_state_file();
                    return Err(msg.to_string());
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

        if let Some(dir) = read_workdir_file(&self.paths) {
            let p = Path::new(&dir);
            if !p.is_absolute() || !p.is_dir() {
                let msg = format!("working directory '{dir}' does not exist or is not an absolute directory");
                self.log_err(&format!("[kioskses] {msg}\n"));
                self.last_target = Some(target);
                self.state = RunState::Idle;
                self.write_state_file();
                return Err(msg);
            }
            cmd.current_dir(p);
        }

        let configured_user = read_user_file(&self.paths);
        let drop_to = if let Some(ref user_name) = configured_user {
            let spec = validate_target_user(user_name).map_err(|e| {
                let msg = format!("failed to switch to user '{user_name}': {e}");
                self.log_err(&format!("[kioskses] {msg}\n"));
                self.last_target = Some(target.clone());
                self.state = RunState::Idle;
                self.write_state_file();
                msg
            })?;
            cmd.env("HOME", &spec.home)
                .env("USER", &spec.name)
                .env("LOGNAME", &spec.name)
                .env("SHELL", &spec.shell);
            if spec.uid != current_euid() {
                Some(spec)
            } else {
                None
            }
        } else {
            None
        };

        unsafe {
            cmd.pre_exec(move || {
                // Own process group so stopping kills the whole tree cleanly.
                if libc::setpgid(0, 0) != 0 {
                    return Err(io::Error::last_os_error());
                }
                if let Some(ref spec) = drop_to {
                    if libc::setgroups(spec.groups.len(), spec.groups.as_ptr()) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                    if libc::setgid(spec.gid) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                    if libc::setuid(spec.uid) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                let msg = format!("failed to start '{}': {e}", target.display());
                self.log_err(&format!("[kioskses] {msg}\n"));
                self.last_target = Some(target);
                self.state = RunState::Idle;
                self.write_state_file();
                return Err(msg);
            }
        };

        let child_pid = child.id();
        let child_stdin = child.stdin.take().expect("piped stdin");
        let child_stdout = child.stdout.take().expect("piped stdout");
        let child_stderr = child.stderr.take().expect("piped stderr");

        let stdout_w = Arc::clone(&self.stdout_writer);
        let stdout_idx = Arc::clone(&self.index);
        thread::spawn(move || pipe_stream_to_log(child_stdout, stdout_w, stdout_idx));

        let stderr_w = Arc::clone(&self.stderr_writer);
        let stderr_idx = Arc::clone(&self.index);
        thread::spawn(move || pipe_stream_to_log(child_stderr, stderr_w, stderr_idx));

        self.next_gen += 1;
        let gen = self.next_gen;
        let tx = self.tx.clone();
        let name = self.name.clone();
        thread::spawn(move || {
            if let Ok(status) = child.wait() {
                let _ = tx.send(ManagerEvent::ProcessExited { name, gen, status });
            }
        });

        let retry = read_retry_settings(&self.paths);
        if is_retry {
            self.log_out(&format!(
                "\x1b[1;36m[kioskses]\x1b[0m retrying {} ({}/{})\n",
                target.display(),
                self.retries_used,
                retry.times
            ));
        } else {
            let _ = write_program_file(&self.paths, &target.to_program_line());
            self.log_out(&format!(
                "\x1b[1;36m[kioskses]\x1b[0m started {}\n",
                target.display()
            ));
        }

        self.last_target = Some(target);
        self.state = RunState::Running {
            gen,
            pid: child_pid,
            stdin: child_stdin,
        };
        self.write_state_file();
        Ok(())
    }

    fn print_help(&self) {
        let retry = read_retry_settings(&self.paths);
        let autostart = if read_autostart(&self.paths) {
            "on"
        } else {
            "off"
        };
        let user_display = read_user_file(&self.paths).unwrap_or_else(|| "(default)".to_string());
        let workdir_display =
            read_workdir_file(&self.paths).unwrap_or_else(|| "(default)".to_string());
        let last = self
            .last_target
            .as_ref()
            .map(ExecTarget::display)
            .unwrap_or_else(|| "(none)".to_string());
        self.log_out(&format!(
            "\x1b[1;36mkioskses BIOS commands ({}):\x1b[0m\n\
             \x20 help                    show this help\n\
             \x20 shell                   start the default shell ({})\n\
             \x20 exec <cli...>           run a program with arguments\n\
             \x20 user [name|default]     show or set user for new processes\n\
             \x20 workdir [path|default]  show or set working directory for new processes\n\
             \x20 autostart [on|off]      show or set autostart on manager boot\n\
             \x20 perm [grant|revoke ...] show or change session permissions\n\
             \x20 retry on|off            enable/disable automatic retries\n\
             \x20 retry delay <ms>        set delay between exit and retry\n\
             \x20 retry times <n>         set max number of retries\n\
             \x20 retry                   immediately retry last target\n\
             \x20 Ctrl-D                  cancel an active retry countdown\n\
             \n\
             Settings: user={user_display}, workdir={workdir_display}, autostart={autostart}, retry={}, delay={}ms, times={}, last={last}\n",
            self.name,
            self.default_shell,
            if retry.enabled { "on" } else { "off" },
            retry.delay_ms,
            retry.times
        ));
    }

    fn handle_cancel(&mut self, caller_uid: u32) -> Result<String, String> {
        let can_cancel = perm::caller_has_access(&self.paths.retry_file, PermAccess::Write, caller_uid)
            .unwrap_or(false)
            || perm::caller_has_access(&self.paths.stdin_pipe, PermAccess::Write, caller_uid)
                .unwrap_or(false);
        if !can_cancel {
            return Err("permission denied: need write access to 'retry' or 'console'".to_string());
        }
        if matches!(self.state, RunState::Countdown { .. }) {
            let retry = read_retry_settings(&self.paths);
            self.state = RunState::Idle;
            self.retries_used = retry.times;
            self.write_state_file();
            self.log_err("[kioskses] retry canceled by Ctrl-D (retry remains on)\n");
        }
        Ok("ok".to_string())
    }

    fn handle_exit(&mut self, gen: u64, status: ExitStatus) {
        let is_current = matches!(self.state, RunState::Running { gen: g, .. } if g == gen);
        if !is_current {
            return;
        }
        self.log_err(&format!("[kioskses] process exited with status {status}\n"));
        let retry = read_retry_settings(&self.paths);
        if retry.enabled && self.retries_used < retry.times && self.last_target.is_some() {
            let delay = Duration::from_millis(retry.delay_ms);
            let deadline = Instant::now() + delay;
            let until_ms = epoch_ms_now().saturating_add(retry.delay_ms);
            self.state = RunState::Countdown { deadline, until_ms };
            self.write_state_file();
            self.log_err(&format!(
                "[kioskses] retrying in {}ms (attempt {}/{}) — press Ctrl-D to cancel\n",
                retry.delay_ms,
                self.retries_used + 1,
                retry.times
            ));
        } else {
            if retry.enabled && self.retries_used >= retry.times {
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
                let _ = self.spawn_target(target, true);
            } else {
                self.state = RunState::Idle;
                self.write_state_file();
            }
        }
    }

    fn require_access(&self, path: &Path, access: PermAccess, label: &str, uid: u32) -> Result<(), String> {
        let ok = perm::caller_has_access(path, access, uid)
            .map_err(|e| format!("failed checking permissions on '{label}': {e}"))?;
        if !ok {
            return Err(format!(
                "permission denied: you do not have {} access to '{label}'",
                access.as_str()
            ));
        }
        Ok(())
    }

    fn handle_retry(&mut self, args: &[&str], uid: u32) -> Result<String, String> {
        let mut cfg = read_retry_settings(&self.paths);
        if args.is_empty() {
            // Manual immediate retry.
            self.require_access(&self.paths.retry_file, PermAccess::Write, "retry", uid)?;
            if matches!(self.state, RunState::Running { .. }) {
                return Err("cannot retry while a process is running".to_string());
            }
            if !cfg.enabled {
                return Err("retry is off. Run 'retry on' first.".to_string());
            }
            let Some(target) = self.last_target.clone() else {
                return Err("nothing to retry yet.".to_string());
            };
            self.retries_used = self.retries_used.saturating_add(1);
            self.state = RunState::Idle;
            self.spawn_target(target, true)?;
            return Ok("retrying".to_string());
        }

        match args[0] {
            "show" => {
                if !perm::caller_can_view_dir(&self.paths.root, uid).unwrap_or(false)
                    && !perm::caller_has_access(&self.paths.retry_file, PermAccess::Read, uid)
                        .unwrap_or(false)
                {
                    return Err("permission denied: cannot read 'retry'".to_string());
                }
                Ok(format!(
                    "retry={}\nretry_delay_ms={}\nretry_times={}\nretries_used={}",
                    if cfg.enabled { "on" } else { "off" },
                    cfg.delay_ms,
                    cfg.times,
                    self.retries_used
                ))
            }
            "on" => {
                self.require_access(&self.paths.retry_file, PermAccess::Write, "retry", uid)?;
                cfg.enabled = true;
                write_retry_settings(&self.paths, &cfg).map_err(|e| e.to_string())?;
                self.write_state_file();
                self.log_out("\x1b[1;36m[kioskses]\x1b[0m retry enabled\n");
                Ok("retry=on".to_string())
            }
            "off" => {
                self.require_access(&self.paths.retry_file, PermAccess::Write, "retry", uid)?;
                cfg.enabled = false;
                write_retry_settings(&self.paths, &cfg).map_err(|e| e.to_string())?;
                if matches!(self.state, RunState::Countdown { .. }) {
                    self.state = RunState::Idle;
                    self.log_err("[kioskses] active retry countdown stopped\n");
                }
                self.write_state_file();
                self.log_out("\x1b[1;36m[kioskses]\x1b[0m retry disabled\n");
                Ok("retry=off".to_string())
            }
            "delay" => {
                self.require_access(&self.paths.retry_file, PermAccess::Write, "retry", uid)?;
                let Some(ms) = args.get(1).and_then(|s| s.parse::<u64>().ok()) else {
                    return Err("usage: retry delay <ms>".to_string());
                };
                cfg.delay_ms = ms;
                write_retry_settings(&self.paths, &cfg).map_err(|e| e.to_string())?;
                self.write_state_file();
                self.log_out(&format!("\x1b[1;36m[kioskses]\x1b[0m retry delay set to {ms}ms\n"));
                Ok(format!("retry_delay_ms={ms}"))
            }
            "times" => {
                self.require_access(&self.paths.retry_file, PermAccess::Write, "retry", uid)?;
                let Some(n) = args.get(1).and_then(|s| s.parse::<u32>().ok()) else {
                    return Err("usage: retry times <n>".to_string());
                };
                cfg.times = n;
                write_retry_settings(&self.paths, &cfg).map_err(|e| e.to_string())?;
                self.write_state_file();
                self.log_out(&format!("\x1b[1;36m[kioskses]\x1b[0m retry times set to {n}\n"));
                Ok(format!("retry_times={n}"))
            }
            _ => Err("usage: retry [on | off | delay <ms> | times <n> | show]".to_string()),
        }
    }

    fn handle_autostart(&mut self, args: &[&str], uid: u32) -> Result<String, String> {
        if args.is_empty() {
            if !perm::caller_can_view_dir(&self.paths.root, uid).unwrap_or(false)
                && !perm::caller_has_access(&self.paths.autostart_file, PermAccess::Read, uid)
                    .unwrap_or(false)
            {
                return Err("permission denied: cannot read 'autostart'".to_string());
            }
            let enabled = read_autostart(&self.paths);
            let msg = format!("autostart={}", if enabled { "on" } else { "off" });
            self.log_out(&format!("\x1b[1;36m[kioskses]\x1b[0m {msg}\n"));
            return Ok(msg);
        }

        self.require_access(&self.paths.autostart_file, PermAccess::Write, "autostart", uid)?;
        let enabled = match args[0] {
            "on" => true,
            "off" => false,
            _ => return Err("usage: autostart [on | off]".to_string()),
        };
        write_autostart(&self.paths, enabled).map_err(|e| e.to_string())?;
        self.write_state_file();
        let msg = format!("autostart={}", if enabled { "on" } else { "off" });
        self.log_out(&format!("\x1b[1;36m[kioskses]\x1b[0m {msg}\n"));
        Ok(msg)
    }

    fn handle_user(&mut self, args: &[&str], uid: u32) -> Result<String, String> {
        if args.is_empty() {
            if !perm::caller_can_view_dir(&self.paths.root, uid).unwrap_or(false)
                && !perm::caller_has_access(&self.paths.user_file, PermAccess::Read, uid)
                    .unwrap_or(false)
            {
                return Err("permission denied: cannot read 'user'".to_string());
            }
            let cur = read_user_file(&self.paths).unwrap_or_else(|| "(default)".to_string());
            let msg = format!("user={cur}");
            self.log_out(&format!("\x1b[1;36m[kioskses]\x1b[0m {msg}\n"));
            return Ok(msg);
        }

        self.require_access(&self.paths.user_file, PermAccess::Write, "user", uid)?;
        if matches!(self.state, RunState::Running { .. }) {
            return Err(
                "cannot change user while a process is running (applies only to new sessions)"
                    .to_string(),
            );
        }
        if args.len() != 1 {
            return Err("usage: user [name | default]".to_string());
        }

        if args[0] == "default" {
            if uid != 0 {
                return Err("permission denied: resetting user requires root".to_string());
            }
            write_user_file(&self.paths, None).map_err(|e| e.to_string())?;
            self.write_state_file();
            self.log_out("\x1b[1;36m[kioskses]\x1b[0m user reset to daemon default\n");
            return Ok("user=(default)".to_string());
        }

        let spec = validate_target_user(args[0]).map_err(|e| e.to_string())?;
        if uid != 0 && spec.uid != uid {
            return Err(format!(
                "permission denied: non-root users cannot set session user to '{}'",
                spec.name
            ));
        }

        write_user_file(&self.paths, Some(&spec.name)).map_err(|e| e.to_string())?;
        self.write_state_file();
        let msg = format!("user={}", spec.name);
        self.log_out(&format!(
            "\x1b[1;36m[kioskses]\x1b[0m user set to {} (uid={}, gid={})\n",
            spec.name, spec.uid, spec.gid
        ));
        Ok(msg)
    }

    fn handle_workdir(&mut self, args: &[&str], uid: u32) -> Result<String, String> {
        if args.is_empty() {
            if !perm::caller_can_view_dir(&self.paths.root, uid).unwrap_or(false)
                && !perm::caller_has_access(&self.paths.workdir_file, PermAccess::Read, uid)
                    .unwrap_or(false)
            {
                return Err("permission denied: cannot read 'workdir'".to_string());
            }
            let cur = read_workdir_file(&self.paths).unwrap_or_else(|| "(default)".to_string());
            let msg = format!("workdir={cur}");
            self.log_out(&format!("\x1b[1;36m[kioskses]\x1b[0m {msg}\n"));
            return Ok(msg);
        }

        self.require_access(&self.paths.workdir_file, PermAccess::Write, "workdir", uid)?;
        if matches!(self.state, RunState::Running { .. }) {
            return Err(
                "cannot change workdir while a process is running (applies only to new processes)"
                    .to_string(),
            );
        }
        if args.len() != 1 {
            return Err("usage: workdir [path | default]".to_string());
        }

        if args[0] == "default" {
            write_workdir_file(&self.paths, None).map_err(|e| e.to_string())?;
            self.write_state_file();
            self.log_out("\x1b[1;36m[kioskses]\x1b[0m workdir reset to daemon default\n");
            return Ok("workdir=(default)".to_string());
        }

        let dir = args[0];
        let p = Path::new(dir);
        if !p.is_absolute() {
            return Err(format!(
                "working directory '{dir}' must be an absolute path"
            ));
        }
        if !p.is_dir() {
            return Err(format!(
                "working directory '{dir}' does not exist or is not a directory"
            ));
        }

        write_workdir_file(&self.paths, Some(dir)).map_err(|e| e.to_string())?;
        self.write_state_file();
        let msg = format!("workdir={dir}");
        self.log_out(&format!(
            "\x1b[1;36m[kioskses]\x1b[0m workdir set to {dir}\n"
        ));
        Ok(msg)
    }

    fn handle_perm(&mut self, args: &[&str], uid: u32) -> Result<String, String> {
        match perm::parse_perm_args(args) {
            Ok(None) => {
                if !perm::caller_can_view_dir(&self.paths.root, uid).unwrap_or(false)
                    && !perm::caller_has_access(&self.paths.permissions_file, PermAccess::Read, uid)
                        .unwrap_or(false)
                {
                    return Err("permission denied: cannot view permissions".to_string());
                }
                let _ = perm::ensure_setting_files(&self.paths);
                let summary = perm::format_perms(&self.paths);
                self.log_out(&format!("\x1b[1;36mkioskses permissions:\x1b[0m\n{summary}\n"));
                Ok(summary)
            }
            Ok(Some(cmd)) => {
                perm::apply_perm(&self.paths, &cmd, uid).map_err(|e| e.to_string())?;
                let msg = perm::describe_command(&cmd);
                self.log_out(&format!("\x1b[1;36m[kioskses]\x1b[0m {msg}\n"));
                Ok(msg)
            }
            Err(usage) => Err(usage),
        }
    }

    fn handle_send(&mut self, raw_line: &str, uid: u32) -> Result<String, String> {
        if raw_line == "\x04" || raw_line == "\x04\n" {
            return self.handle_cancel(uid);
        }

        if let RunState::Running { stdin, .. } = &mut self.state {
            let can_write =
                perm::caller_has_access(&self.paths.stdin_pipe, PermAccess::Write, uid)
                    .unwrap_or(false);
            if !can_write {
                return Err("permission denied: you do not have write access to 'console'".to_string());
            }

            let mut line = raw_line.to_string();
            if !line.ends_with('\n') {
                line.push('\n');
            }
            let mut echo = format!("\x1b[1;32m$\x1b[0m {line}");
            if !echo.ends_with('\n') {
                echo.push('\n');
            }
            if let Ok(mut w) = self.stdout_writer.lock() {
                let _ = w.append(echo.as_bytes(), &self.index);
            }
            let _ = stdin.write_all(line.as_bytes());
            let _ = stdin.flush();
            return Ok("sent".to_string());
        }

        // BIOS mode (idle or countdown).
        let trimmed = raw_line.trim();
        self.log_out(&format!("\x1b[1;34mbios>\x1b[0m {trimmed}\n"));
        if trimmed.is_empty() {
            return Ok(String::new());
        }

        let mut parts = trimmed.splitn(2, char::is_whitespace);
        let cmd = parts.next().unwrap_or("");
        let rest = parts.next().unwrap_or("").trim();
        let arg_vec: Vec<&str> = if rest.is_empty() {
            Vec::new()
        } else {
            rest.split_whitespace().collect()
        };

        let res = match cmd {
            "help" => {
                if !perm::caller_can_view_dir(&self.paths.root, uid).unwrap_or(false) {
                    Err("permission denied".to_string())
                } else {
                    self.print_help();
                    Ok("ok".to_string())
                }
            }
            "shell" => {
                self.require_access(&self.paths.program_file, PermAccess::Write, "program", uid)?;
                self.retries_used = 0;
                let target = ExecTarget::Shell(self.default_shell.clone());
                self.spawn_target(target, false).map(|()| "started".to_string())
            }
            "exec" => {
                self.require_access(&self.paths.program_file, PermAccess::Write, "program", uid)?;
                if rest.is_empty() {
                    Err("usage: exec <cli...>".to_string())
                } else {
                    match split_args(rest) {
                        Ok(args) if !args.is_empty() => {
                            self.retries_used = 0;
                            self.spawn_target(ExecTarget::Exec(args), false)
                                .map(|()| "started".to_string())
                        }
                        Ok(_) => Err("usage: exec <cli...>".to_string()),
                        Err(e) => Err(format!("parse error: {e}")),
                    }
                }
            }
            "retry" => self.handle_retry(&arg_vec, uid),
            "autostart" => self.handle_autostart(&arg_vec, uid),
            "user" => self.handle_user(&arg_vec, uid),
            "workdir" => {
                if rest.is_empty() {
                    self.handle_workdir(&[], uid)
                } else {
                    match split_args(rest) {
                        Ok(parsed) => {
                            let refs: Vec<&str> = parsed.iter().map(String::as_str).collect();
                            self.handle_workdir(&refs, uid)
                        }
                        Err(e) => Err(format!("parse error: {e}")),
                    }
                }
            }
            "perm" => self.handle_perm(&arg_vec, uid),
            _ => Err(format!(
                "unknown command '{cmd}'. Type 'help' for internal commands."
            )),
        };

        if let Err(ref e) = res {
            self.log_err(&format!("[kioskses] {e}\n"));
        }
        res
    }
}

enum ManagerEvent {
    Request {
        cred: PeerCred,
        fields: Vec<String>,
        reply: SyncSender<Result<String, String>>,
    },
    ProcessExited {
        name: String,
        gen: u64,
        status: ExitStatus,
    },
}

fn is_pid_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    let rc = unsafe { libc::kill(pid, 0) };
    if rc == 0 {
        true
    } else {
        io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
}

fn epoch_ms_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn chown_path(path: &Path, uid: u32, gid: u32) -> io::Result<()> {
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL byte"))?;
    let rc = unsafe { libc::chown(c_path.as_ptr(), uid, gid) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn create_fifo(path: &Path, mode: libc::mode_t) -> io::Result<()> {
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let rc = unsafe { libc::mkfifo(c_path.as_ptr(), mode) };
    if rc != 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::EEXIST) {
            return Err(err);
        }
    }
    Ok(())
}

fn create_session_files(
    paths: &SessionPaths,
    shell_cmd: &str,
    owner_uid: u32,
    owner_gid: u32,
    manager_is_root: bool,
) -> io::Result<()> {
    fs::create_dir_all(&paths.root)?;
    fs::set_permissions(&paths.root, fs::Permissions::from_mode(0o750))?;
    for f in [&paths.stdout_log, &paths.stderr_log, &paths.index_log] {
        OpenOptions::new().create(true).append(true).open(f)?;
        fs::set_permissions(f, fs::Permissions::from_mode(0o640))?;
    }
    create_fifo(&paths.stdin_pipe, 0o600)?;
    fs::write(&paths.shell_info, format!("{shell_cmd}\n"))?;
    perm::ensure_setting_files(paths)?;
    write_retry_settings(paths, &Default::default())?;
    write_autostart(paths, false)?;

    // Record the creating user as the session user when running as root manager.
    if manager_is_root {
        if owner_uid != 0 {
            if let Some(name) = username_for_uid(owner_uid) {
                write_user_file(paths, Some(&name))?;
            }
        }
        // Own session dir and user-configurable files by the creator.
        chown_path(&paths.root, owner_uid, owner_gid)?;
        for f in [
            &paths.stdout_log,
            &paths.stderr_log,
            &paths.index_log,
            &paths.stdin_pipe,
            &paths.shell_info,
            &paths.retry_file,
            &paths.autostart_file,
            &paths.program_file,
            &paths.permissions_file,
            &paths.workdir_file,
        ] {
            let _ = chown_path(f, owner_uid, owner_gid);
        }
        // user.txt stays root-owned and read-only to non-root users by default.
        let _ = chown_path(&paths.user_file, 0, 0);
        let _ = fs::set_permissions(&paths.user_file, fs::Permissions::from_mode(0o644));
    }
    Ok(())
}

fn username_for_uid(uid: u32) -> Option<String> {
    let mut pwd = std::mem::MaybeUninit::<libc::passwd>::zeroed();
    let mut buf = vec![0u8; 4096];
    let mut result: *mut libc::passwd = std::ptr::null_mut();
    let rc = unsafe {
        libc::getpwuid_r(
            uid,
            pwd.as_mut_ptr(),
            buf.as_mut_ptr().cast::<libc::c_char>(),
            buf.len(),
            &mut result,
        )
    };
    if rc == 0 && !result.is_null() {
        let pw = unsafe { &*result };
        if !pw.pw_name.is_null() {
            return Some(
                unsafe { std::ffi::CStr::from_ptr(pw.pw_name) }
                    .to_string_lossy()
                    .into_owned(),
            );
        }
    }
    None
}

fn handle_client_connection(mut stream: UnixStream, tx: Sender<ManagerEvent>) {
    let Ok(cred) = get_peer_cred(&stream) else {
        let _ = write_response(&mut stream, false, "failed to read peer credentials");
        return;
    };
    let Ok(read_stream) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(read_stream);
    let mut line = String::new();
    if reader.read_line(&mut line).unwrap_or(0) == 0 {
        return;
    }
    let fields = decode_line(&line);
    if fields.is_empty() {
        let _ = write_response(&mut stream, false, "empty request");
        return;
    }
    let (reply_tx, reply_rx) = mpsc::sync_channel(1);
    if tx
        .send(ManagerEvent::Request {
            cred,
            fields,
            reply: reply_tx,
        })
        .is_err()
    {
        let _ = write_response(&mut stream, false, "manager shutting down");
        return;
    }
    match reply_rx.recv_timeout(Duration::from_secs(15)) {
        Ok(Ok(payload)) => {
            let _ = write_response(&mut stream, true, &payload);
        }
        Ok(Err(err)) => {
            let _ = write_response(&mut stream, false, &err);
        }
        Err(_) => {
            let _ = write_response(&mut stream, false, "request timed out");
        }
    }
}

fn dispatch_request(
    sessions: &mut HashMap<String, ManagedSession>,
    sessions_root: &Path,
    tx: &Sender<ManagerEvent>,
    cred: PeerCred,
    fields: Vec<String>,
) -> Result<String, String> {
    let cmd = fields[0].as_str();
    let args: Vec<&str> = fields[1..].iter().map(String::as_str).collect();
    let uid = cred.uid;
    let manager_is_root = current_euid() == 0;

    match cmd {
        "ping" => Ok("pong".to_string()),
        "list" => {
            let mut names: Vec<String> = sessions
                .iter()
                .filter(|(_, s)| perm::caller_can_view_dir(&s.paths.root, uid).unwrap_or(false))
                .map(|(n, _)| n.clone())
                .collect();
            names.sort();
            Ok(names.join("\n"))
        }
        "open" => {
            let Some(&name) = args.first() else {
                return Err("usage: open <name> [--shell <shell>]".to_string());
            };
            validate_session_name(name).map_err(|e| e.to_string())?;
            if sessions.contains_key(name) {
                return Err(format!("session '{name}' already exists"));
            }
            let shell = args
                .get(1)
                .copied()
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(default_shell);

            let paths = SessionPaths::new(sessions_root.join(name));
            create_session_files(&paths, &shell, uid, cred.gid, manager_is_root)
                .map_err(|e| e.to_string())?;
            let session = ManagedSession::open_existing(name.to_string(), paths, tx.clone())
                .map_err(|e| e.to_string())?;
            session.log_out("\x1b[1;36mkioskses BIOS ready.\x1b[0m Type 'help' for internal commands.\n");
            sessions.insert(name.to_string(), session);
            Ok(format!("Opened session '{name}'"))
        }
        "close" => {
            let Some(&name) = args.first() else {
                return Err("usage: close <name>".to_string());
            };
            validate_session_name(name).map_err(|e| e.to_string())?;
            let Some(session) = sessions.get(name) else {
                return Err(format!("session '{name}' not found"));
            };
            if !perm::caller_can_close_dir(&session.paths.root, uid).unwrap_or(false) {
                return Err(format!(
                    "permission denied: cannot close session '{name}'"
                ));
            }
            let mut session = sessions.remove(name).unwrap();
            session.stop_child();
            fs::remove_dir_all(&session.paths.root).map_err(|e| e.to_string())?;
            Ok(format!("Closed and removed session '{name}'"))
        }
        "status" => {
            let Some(&name) = args.first() else {
                return Err("usage: status <name>".to_string());
            };
            validate_session_name(name).map_err(|e| e.to_string())?;
            let Some(session) = sessions.get(name) else {
                return Err(format!("session '{name}' not found"));
            };
            if !perm::caller_can_view_dir(&session.paths.root, uid).unwrap_or(false) {
                return Err(format!(
                    "permission denied: cannot access session '{name}'"
                ));
            }
            Ok(session.status_text())
        }
        "paths" => {
            let Some(&name) = args.first() else {
                return Err("usage: paths <name>".to_string());
            };
            validate_session_name(name).map_err(|e| e.to_string())?;
            let Some(session) = sessions.get(name) else {
                return Err(format!("session '{name}' not found"));
            };
            if !perm::caller_can_view_dir(&session.paths.root, uid).unwrap_or(false) {
                return Err(format!(
                    "permission denied: cannot access session '{name}'"
                ));
            }
            Ok(session.paths.root.to_string_lossy().into_owned())
        }
        "send" => {
            let Some(&name) = args.first() else {
                return Err("usage: send <name> <line...>".to_string());
            };
            validate_session_name(name).map_err(|e| e.to_string())?;
            let line = args.get(1).copied().unwrap_or("");
            let Some(session) = sessions.get_mut(name) else {
                return Err(format!("session '{name}' not found"));
            };
            session.handle_send(line, uid)
        }
        "cancel" => {
            let Some(&name) = args.first() else {
                return Err("usage: cancel <name>".to_string());
            };
            validate_session_name(name).map_err(|e| e.to_string())?;
            let Some(session) = sessions.get_mut(name) else {
                return Err(format!("session '{name}' not found"));
            };
            session.handle_cancel(uid)
        }
        "retry" => {
            let Some(&name) = args.first() else {
                return Err("usage: retry <name> [on|off|delay <ms>|times <n>|show]".to_string());
            };
            validate_session_name(name).map_err(|e| e.to_string())?;
            let Some(session) = sessions.get_mut(name) else {
                return Err(format!("session '{name}' not found"));
            };
            session.handle_retry(&args[1..], uid)
        }
        "autostart" => {
            let Some(&name) = args.first() else {
                return Err("usage: autostart <name> [on|off]".to_string());
            };
            validate_session_name(name).map_err(|e| e.to_string())?;
            let Some(session) = sessions.get_mut(name) else {
                return Err(format!("session '{name}' not found"));
            };
            session.handle_autostart(&args[1..], uid)
        }
        "user" => {
            let Some(&name) = args.first() else {
                return Err("usage: user <name> [username|default]".to_string());
            };
            validate_session_name(name).map_err(|e| e.to_string())?;
            let Some(session) = sessions.get_mut(name) else {
                return Err(format!("session '{name}' not found"));
            };
            session.handle_user(&args[1..], uid)
        }
        "workdir" => {
            let Some(&name) = args.first() else {
                return Err("usage: workdir <name> [path|default]".to_string());
            };
            validate_session_name(name).map_err(|e| e.to_string())?;
            let Some(session) = sessions.get_mut(name) else {
                return Err(format!("session '{name}' not found"));
            };
            session.handle_workdir(&args[1..], uid)
        }
        "perm" => {
            let Some(&name) = args.first() else {
                return Err("usage: perm <name> [grant|revoke ...]".to_string());
            };
            validate_session_name(name).map_err(|e| e.to_string())?;
            let Some(session) = sessions.get_mut(name) else {
                return Err(format!("session '{name}' not found"));
            };
            session.handle_perm(&args[1..], uid)
        }
        _ => Err(format!("unknown manager command '{cmd}'")),
    }
}

pub fn run_manager() -> io::Result<()> {
    SHUTDOWN.store(false, Ordering::SeqCst);
    install_signal_handlers();

    let sock_path = manager_socket_path();
    let sessions_root = sessions_root_dir();

    let manager_is_root = current_euid() == 0;
    fs::create_dir_all(&sessions_root)?;
    fs::set_permissions(
        &sessions_root,
        fs::Permissions::from_mode(if manager_is_root { 0o755 } else { 0o700 }),
    )?;

    if let Some(parent) = sock_path.parent() {
        fs::create_dir_all(parent)?;
        fs::set_permissions(
            parent,
            fs::Permissions::from_mode(if manager_is_root { 0o755 } else { 0o700 }),
        )?;
    }

    if sock_path.exists() {
        if UnixStream::connect(&sock_path).is_ok() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("manager daemon already running at {}", sock_path.display()),
            ));
        }
        let _ = fs::remove_file(&sock_path);
    }

    let listener = UnixListener::bind(&sock_path)?;
    fs::set_permissions(
        &sock_path,
        fs::Permissions::from_mode(if manager_is_root { 0o666 } else { 0o600 }),
    )?;

    let (tx, rx) = mpsc::channel::<ManagerEvent>();

    // Load existing sessions from disk and autostart any marked autostart=on.
    let mut sessions: HashMap<String, ManagedSession> = HashMap::new();
    if let Ok(entries) = fs::read_dir(&sessions_root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if validate_session_name(&name).is_err() {
                continue;
            }
            let paths = SessionPaths::new(path);
            if let Ok(mut session) = ManagedSession::open_existing(name.clone(), paths, tx.clone()) {
                if read_autostart(&session.paths) {
                    if let Some(target) = session.last_target.clone() {
                        let _ = session.spawn_target(target, false);
                    }
                }
                sessions.insert(name, session);
            }
        }
    }

    eprintln!(
        "kioskses manager listening on {} (sessions: {})",
        sock_path.display(),
        sessions_root.display()
    );

    listener.set_nonblocking(true)?;
    let tx_accept = tx.clone();
    thread::spawn(move || loop {
        if SHUTDOWN.load(Ordering::SeqCst) {
            break;
        }
        match listener.accept() {
            Ok((stream, _)) => {
                let tx_conn = tx_accept.clone();
                thread::spawn(move || handle_client_connection(stream, tx_conn));
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(20));
            }
            Err(_) => {
                thread::sleep(Duration::from_millis(50));
            }
        }
    });

    while !SHUTDOWN.load(Ordering::SeqCst) {
        let has_countdown = sessions
            .values()
            .any(|s| matches!(s.state, RunState::Countdown { .. }));
        let timeout = if has_countdown {
            Duration::from_millis(50)
        } else {
            Duration::from_millis(200)
        };
        match rx.recv_timeout(timeout) {
            Ok(ManagerEvent::Request {
                cred,
                fields,
                reply,
            }) => {
                let res = dispatch_request(&mut sessions, &sessions_root, &tx, cred, fields);
                let _ = reply.send(res);
            }
            Ok(ManagerEvent::ProcessExited { name, gen, status }) => {
                if let Some(session) = sessions.get_mut(&name) {
                    session.handle_exit(gen, status);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        for session in sessions.values_mut() {
            session.check_countdown();
        }
    }

    for session in sessions.values_mut() {
        session.stop_child();
    }
    let _ = fs::remove_file(&sock_path);
    Ok(())
}

/// Quote an argv item so `split_args` reconstructs it losslessly.
fn quote_arg(arg: &str) -> String {
    if !arg.is_empty()
        && !arg
            .chars()
            .any(|c| matches!(c, ' ' | '\t' | '\'' | '"' | '\\'))
    {
        return arg.to_string();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('\'');
    for c in arg.chars() {
        if c == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(c);
        }
    }
    out.push('\'');
    out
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
                    match qc {
                        '"' => {
                            closed = true;
                            break;
                        }
                        '\\' => {
                            if let Some(esc) = chars.next() {
                                current.push(esc);
                            }
                        }
                        _ => current.push(qc),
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

    #[test]
    fn parses_program_lines() {
        match ExecTarget::from_program_line("shell=/bin/bash") {
            Some(ExecTarget::Shell(s)) => assert_eq!(s, "/bin/bash"),
            other => panic!("unexpected {other:?}"),
        }
        match ExecTarget::from_program_line("exec=sh -c 'echo hi'") {
            Some(ExecTarget::Exec(args)) => assert_eq!(args, vec!["sh", "-c", "echo hi"]),
            other => panic!("unexpected {other:?}"),
        }
        let target = ExecTarget::Exec(vec![
            "sh".to_string(),
            "-c".to_string(),
            "echo RETRY_OK".to_string(),
        ]);
        let line = target.to_program_line();
        assert_eq!(line, "exec=sh -c 'echo RETRY_OK'");
        match ExecTarget::from_program_line(&line) {
            Some(ExecTarget::Exec(args)) => {
                assert_eq!(args, vec!["sh", "-c", "echo RETRY_OK"]);
            }
            other => panic!("unexpected {other:?}"),
        }
    }
}
