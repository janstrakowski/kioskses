use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct SessionPaths {
    pub root: PathBuf,
    pub stdout_log: PathBuf,
    pub stderr_log: PathBuf,
    pub index_log: PathBuf,
    pub stdin_pipe: PathBuf,
    pub stdin_lock: PathBuf,
    pub daemon_pid: PathBuf,
    pub shell_info: PathBuf,
    pub state_info: PathBuf,
}

impl SessionPaths {
    pub fn new<P: AsRef<Path>>(root: P) -> Self {
        let root = root.as_ref().to_path_buf();
        Self {
            stdout_log: root.join("stdout.log"),
            stderr_log: root.join("stderr.log"),
            index_log: root.join("index.log"),
            stdin_pipe: root.join("stdin.pipe"),
            stdin_lock: root.join("stdin.lock"),
            daemon_pid: root.join("daemon.pid"),
            shell_info: root.join("shell.info"),
            state_info: root.join("state.info"),
            root,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionMode {
    Idle,
    Running,
    Countdown,
}

#[derive(Debug, Clone)]
pub struct SessionState {
    pub mode: SessionMode,
    pub target: String,
    pub retry_enabled: bool,
    pub retry_delay_ms: u64,
    pub retry_times: u32,
    pub retries_used: u32,
    pub countdown_until_ms: u64,
}

impl Default for SessionState {
    fn default() -> Self {
        Self {
            mode: SessionMode::Idle,
            target: String::new(),
            retry_enabled: false,
            retry_delay_ms: 1000,
            retry_times: 3,
            retries_used: 0,
            countdown_until_ms: 0,
        }
    }
}

pub fn read_session_state(paths: &SessionPaths) -> SessionState {
    let mut state = SessionState::default();
    let Ok(content) = fs::read_to_string(&paths.state_info) else {
        return state;
    };
    for line in content.lines() {
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        match k.trim() {
            "mode" => {
                state.mode = match v.trim() {
                    "running" => SessionMode::Running,
                    "countdown" => SessionMode::Countdown,
                    _ => SessionMode::Idle,
                };
            }
            "target" => state.target = v.to_string(),
            "retry" => state.retry_enabled = v.trim() == "on",
            "retry_delay_ms" => {
                if let Ok(n) = v.trim().parse::<u64>() {
                    state.retry_delay_ms = n;
                }
            }
            "retry_times" => {
                if let Ok(n) = v.trim().parse::<u32>() {
                    state.retry_times = n;
                }
            }
            "retries_used" => {
                if let Ok(n) = v.trim().parse::<u32>() {
                    state.retries_used = n;
                }
            }
            "countdown_until_ms" => {
                if let Ok(n) = v.trim().parse::<u64>() {
                    state.countdown_until_ms = n;
                }
            }
            _ => {}
        }
    }
    state
}

pub fn default_shell() -> String {
    std::env::var("SHELL")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/bin/sh".to_string())
}

pub fn validate_session(dir: &Path) -> io::Result<SessionPaths> {
    if !dir.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("session directory does not exist: {}", dir.display()),
        ));
    }
    let paths = SessionPaths::new(dir);
    if !paths.stdin_pipe.exists() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("missing stdin pipe: {}", paths.stdin_pipe.display()),
        ));
    }
    if !paths.stdin_lock.exists() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("missing stdin lock: {}", paths.stdin_lock.display()),
        ));
    }
    Ok(paths)
}

pub fn read_daemon_pid(paths: &SessionPaths) -> Option<i32> {
    let mut contents = String::new();
    File::open(&paths.daemon_pid)
        .ok()?
        .read_to_string(&mut contents)
        .ok()?;
    contents.trim().parse::<i32>().ok()
}

pub fn is_pid_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    // SAFETY: kill(pid, 0) sends no signal, only checks process existence/permission.
    let rc = unsafe { libc::kill(pid, 0) };
    if rc == 0 {
        true
    } else {
        io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
}

pub fn is_daemon_running(paths: &SessionPaths) -> bool {
    read_daemon_pid(paths).map(is_pid_alive).unwrap_or(false)
}

fn create_fifo(path: &Path, mode: libc::mode_t) -> io::Result<()> {
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    // SAFETY: c_path is a valid NUL-terminated C string.
    let rc = unsafe { libc::mkfifo(c_path.as_ptr(), mode) };
    if rc != 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::EEXIST) {
            return Err(err);
        }
    }
    Ok(())
}

fn ensure_file(path: &Path) -> io::Result<()> {
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map(|_| ())
}

pub fn open_session(dir: &Path, shell: Option<String>) -> io::Result<(SessionPaths, i32)> {
    fs::create_dir_all(dir)?;
    let abs_dir = fs::canonicalize(dir)?;
    let paths = SessionPaths::new(&abs_dir);

    if is_daemon_running(&paths) {
        let pid = read_daemon_pid(&paths).unwrap_or_default();
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "session already running at {} (pid {})",
                paths.root.display(),
                pid
            ),
        ));
    }

    // Clear stale PID file if present.
    let _ = fs::remove_file(&paths.daemon_pid);

    ensure_file(&paths.stdout_log)?;
    ensure_file(&paths.stderr_log)?;
    ensure_file(&paths.index_log)?;
    ensure_file(&paths.stdin_lock)?;
    create_fifo(&paths.stdin_pipe, 0o600)?;

    let shell_cmd = shell.unwrap_or_else(default_shell);
    fs::write(&paths.shell_info, format!("{shell_cmd}\n"))?;

    let exe = std::env::current_exe()?;
    let mut cmd = Command::new(exe);
    cmd.arg("__daemon")
        .arg(&paths.root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    // SAFETY: setsid() is async-signal-safe and detaches the daemon into its own session.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let mut child = cmd.spawn()?;

    // Wait briefly for the daemon to write daemon.pid so we know startup succeeded.
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if let Some(pid) = read_daemon_pid(&paths) {
            if is_pid_alive(pid) {
                return Ok((paths, pid));
            }
        }
        if let Ok(Some(status)) = child.try_wait() {
            return Err(io::Error::other(format!(
                "daemon exited prematurely with status {status}"
            )));
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "timed out waiting for daemon to start",
            ));
        }
        thread::sleep(Duration::from_millis(25));
    }
}

/// Guard holding an exclusive flock on the session's `stdin.lock` file.
pub struct StdinLock {
    file: File,
}

impl StdinLock {
    pub fn acquire(paths: &SessionPaths) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&paths.stdin_lock)?;

        let fd = file.as_raw_fd();
        loop {
            // SAFETY: fd is a valid open file descriptor.
            let rc = unsafe { libc::flock(fd, libc::LOCK_EX) };
            if rc == 0 {
                return Ok(Self { file });
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
    }
}

impl Drop for StdinLock {
    fn drop(&mut self) {
        let fd = self.file.as_raw_fd();
        // SAFETY: fd is valid and owned by self.file.
        unsafe {
            libc::flock(fd, libc::LOCK_UN);
        }
    }
}

/// Acquire the stdin lock, write one line to the session's stdin FIFO, and release the lock.
pub fn send_line(dir: &Path, line: &str) -> io::Result<()> {
    let paths = validate_session(dir)?;
    let _lock = StdinLock::acquire(&paths)?;

    let mut pipe = OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&paths.stdin_pipe)
        .map_err(|e| {
            if e.raw_os_error() == Some(libc::ENXIO) {
                io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    format!(
                        "no daemon reading stdin pipe at {} (session may have exited)",
                        paths.root.display()
                    ),
                )
            } else {
                e
            }
        })?;

    let mut payload = line.as_bytes().to_vec();
    if !payload.ends_with(b"\n") {
        payload.push(b'\n');
    }

    let mut written = 0;
    let deadline = Instant::now() + Duration::from_secs(5);
    while written < payload.len() {
        match pipe.write(&payload[written..]) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "failed to write line to stdin pipe",
                ));
            }
            Ok(n) => written += n,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                if Instant::now() >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "timed out writing to stdin pipe",
                    ));
                }
                thread::sleep(Duration::from_millis(5));
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    pipe.flush()?;
    Ok(())
}

/// Acquire the stdin lock, write a Ctrl-D cancel signal, and release the lock.
pub fn send_cancel(dir: &Path) -> io::Result<()> {
    send_line(dir, "\x04")
}

/// Stop a running session's daemon (if any) and delete its session directory.
pub fn close_session(dir: &Path) -> io::Result<Option<i32>> {
    let paths = validate_session(dir)?;
    let stopped_pid = match read_daemon_pid(&paths) {
        Some(pid) if is_pid_alive(pid) => {
            // Daemon was spawned in its own session via setsid(), so -pid targets its process group.
            let rc = unsafe { libc::kill(-pid, libc::SIGTERM) };
            if rc != 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                unsafe { libc::kill(pid, libc::SIGTERM) };
            }

            let deadline = Instant::now() + Duration::from_secs(2);
            while is_pid_alive(pid) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(25));
            }

            if is_pid_alive(pid) {
                let rc = unsafe { libc::kill(-pid, libc::SIGKILL) };
                if rc != 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                    unsafe { libc::kill(pid, libc::SIGKILL) };
                }
                let kill_deadline = Instant::now() + Duration::from_secs(1);
                while is_pid_alive(pid) && Instant::now() < kill_deadline {
                    thread::sleep(Duration::from_millis(25));
                }
            }
            Some(pid)
        }
        _ => None,
    };

    fs::remove_dir_all(&paths.root)?;
    Ok(stopped_pid)
}
