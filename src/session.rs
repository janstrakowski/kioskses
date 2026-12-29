use std::ffi::{CStr, CString};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct SessionPaths {
    pub root: PathBuf,
    pub stdout_log: PathBuf,
    pub stderr_log: PathBuf,
    pub index_log: PathBuf,
    pub stdin_pipe: PathBuf,
    pub shell_info: PathBuf,
    pub state_info: PathBuf,
    pub retry_file: PathBuf,
    pub autostart_file: PathBuf,
    pub program_file: PathBuf,
    pub permissions_file: PathBuf,
    pub user_file: PathBuf,
    pub workdir_file: PathBuf,
}

impl SessionPaths {
    pub fn new<P: AsRef<Path>>(root: P) -> Self {
        let root = root.as_ref().to_path_buf();
        Self {
            stdout_log: root.join("stdout.log"),
            stderr_log: root.join("stderr.log"),
            index_log: root.join("index.log"),
            stdin_pipe: root.join("stdin.pipe"),
            shell_info: root.join("shell.info"),
            state_info: root.join("state.info"),
            retry_file: root.join("retry.txt"),
            autostart_file: root.join("autostart.txt"),
            program_file: root.join("program.txt"),
            permissions_file: root.join("permissions.txt"),
            user_file: root.join("user.txt"),
            workdir_file: root.join("workdir.txt"),
            root,
        }
    }
}

/// Resolve the manager control socket path.
/// Precedence:
/// 1. `KIOSKSES_SOCKET` env var (for isolated tests / per-user or custom deployments)
/// 2. `/run/kioskses/control.sock` (system-wide daemon socket)
pub fn manager_socket_path() -> PathBuf {
    if let Ok(p) = std::env::var("KIOSKSES_SOCKET") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    PathBuf::from("/run/kioskses/control.sock")
}

/// Resolve the root directory containing named session subdirectories.
/// Precedence:
/// 1. `KIOSKSES_SESSIONS_DIR` env var
/// 2. `/var/lib/kioskses/sessions` when running as root (uid 0)
/// 3. `$XDG_STATE_HOME/kioskses/sessions` (or `$HOME/.local/state/kioskses/sessions`)
pub fn sessions_root_dir() -> PathBuf {
    if let Ok(p) = std::env::var("KIOSKSES_SESSIONS_DIR") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    if current_euid() == 0 {
        return PathBuf::from("/var/lib/kioskses/sessions");
    }
    if let Ok(xdg) = std::env::var("XDG_STATE_HOME") {
        if !xdg.is_empty() {
            return PathBuf::from(xdg).join("kioskses").join("sessions");
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() {
            return PathBuf::from(home)
                .join(".local")
                .join("state")
                .join("kioskses")
                .join("sessions");
        }
    }
    PathBuf::from(format!("/tmp/kioskses-{}/sessions", current_euid()))
}

/// Validate a session name strictly to prevent path traversal or ambiguous names.
pub fn validate_session_name(name: &str) -> io::Result<()> {
    if name.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "session name cannot be empty",
        ));
    }
    if name == "." || name == ".." {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid session name '{name}'"),
        ));
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-')
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "invalid session name '{name}': use only ASCII letters, digits, '.', '_', or '-'"
            ),
        ));
    }
    Ok(())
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
    pub user: Option<String>,
    pub workdir: Option<String>,
    pub autostart: bool,
    pub retry_enabled: bool,
    pub retry_delay_ms: u64,
    pub retry_times: u32,
    pub retries_used: u32,
    pub countdown_remaining_ms: u64,
}

impl Default for SessionState {
    fn default() -> Self {
        Self {
            mode: SessionMode::Idle,
            target: String::new(),
            user: None,
            workdir: None,
            autostart: false,
            retry_enabled: false,
            retry_delay_ms: 1000,
            retry_times: 3,
            retries_used: 0,
            countdown_remaining_ms: 0,
        }
    }
}

pub fn parse_session_state(content: &str) -> SessionState {
    let mut state = SessionState::default();
    for line in content.lines() {
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let v = v.trim();
        match k.trim() {
            "status" | "mode" => {
                state.mode = match v {
                    "running" => SessionMode::Running,
                    "countdown" => SessionMode::Countdown,
                    _ => SessionMode::Idle,
                };
            }
            "target" => state.target = v.to_string(),
            "user" => {
                state.user = if v.is_empty() || v == "(default)" {
                    None
                } else {
                    Some(v.to_string())
                };
            }
            "workdir" => {
                state.workdir = if v.is_empty() || v == "(default)" {
                    None
                } else {
                    Some(v.to_string())
                };
            }
            "autostart" => state.autostart = v == "on",
            "retry" => state.retry_enabled = v == "on",
            "retry_delay_ms" => {
                if let Ok(n) = v.parse::<u64>() {
                    state.retry_delay_ms = n;
                }
            }
            "retry_times" => {
                if let Ok(n) = v.parse::<u32>() {
                    state.retry_times = n;
                }
            }
            "retries_used" => {
                if let Ok(n) = v.parse::<u32>() {
                    state.retries_used = n;
                }
            }
            "countdown_remaining_ms" => {
                if let Ok(n) = v.parse::<u64>() {
                    state.countdown_remaining_ms = n;
                }
            }
            _ => {}
        }
    }
    state
}

#[derive(Debug, Clone)]
pub struct RetrySettings {
    pub enabled: bool,
    pub delay_ms: u64,
    pub times: u32,
}

impl Default for RetrySettings {
    fn default() -> Self {
        Self {
            enabled: false,
            delay_ms: 1000,
            times: 3,
        }
    }
}

pub fn read_retry_settings(paths: &SessionPaths) -> RetrySettings {
    let mut cfg = RetrySettings::default();
    let Ok(content) = fs::read_to_string(&paths.retry_file) else {
        return cfg;
    };
    for line in content.lines() {
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let v = v.trim();
        match k.trim() {
            "enabled" | "retry" => cfg.enabled = matches!(v, "on" | "true" | "1"),
            "delay_ms" => {
                if let Ok(n) = v.parse::<u64>() {
                    cfg.delay_ms = n;
                }
            }
            "times" => {
                if let Ok(n) = v.parse::<u32>() {
                    cfg.times = n;
                }
            }
            _ => {}
        }
    }
    cfg
}

pub fn write_retry_settings(paths: &SessionPaths, cfg: &RetrySettings) -> io::Result<()> {
    let content = format!(
        "enabled={}\ndelay_ms={}\ntimes={}\n",
        if cfg.enabled { "on" } else { "off" },
        cfg.delay_ms,
        cfg.times
    );
    fs::write(&paths.retry_file, content)
}

pub fn read_autostart(paths: &SessionPaths) -> bool {
    fs::read_to_string(&paths.autostart_file)
        .map(|s| matches!(s.trim(), "on" | "true" | "1"))
        .unwrap_or(false)
}

pub fn write_autostart(paths: &SessionPaths, enabled: bool) -> io::Result<()> {
    fs::write(&paths.autostart_file, if enabled { "on\n" } else { "off\n" })
}

pub fn read_user_file(paths: &SessionPaths) -> Option<String> {
    fs::read_to_string(&paths.user_file)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub fn write_user_file(paths: &SessionPaths, user: Option<&str>) -> io::Result<()> {
    let content = match user {
        Some(u) if !u.is_empty() => format!("{u}\n"),
        _ => String::new(),
    };
    fs::write(&paths.user_file, content)
}

pub fn read_workdir_file(paths: &SessionPaths) -> Option<String> {
    fs::read_to_string(&paths.workdir_file)
        .ok()
        .map(|s| s.trim_end_matches(&['\n', '\r'][..]).to_string())
        .filter(|s| !s.is_empty())
}

pub fn write_workdir_file(paths: &SessionPaths, workdir: Option<&str>) -> io::Result<()> {
    let content = match workdir {
        Some(d) if !d.is_empty() => format!("{d}\n"),
        _ => String::new(),
    };
    fs::write(&paths.workdir_file, content)
}

pub fn read_program_file(paths: &SessionPaths) -> Option<String> {
    fs::read_to_string(&paths.program_file)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub fn write_program_file(paths: &SessionPaths, program: &str) -> io::Result<()> {
    fs::write(&paths.program_file, format!("{program}\n"))
}

pub fn default_shell() -> String {
    std::env::var("SHELL")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/bin/sh".to_string())
}

#[derive(Debug, Clone)]
pub struct UserSpec {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
    pub home: String,
    pub shell: String,
    pub groups: Vec<libc::gid_t>,
}

pub fn current_euid() -> u32 {
    // SAFETY: geteuid() is always safe and cannot fail.
    unsafe { libc::geteuid() }
}

/// Resolve a system username via getpwnam_r and fetch its supplementary groups.
pub fn resolve_user(name: &str) -> io::Result<UserSpec> {
    if name.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "username cannot be empty",
        ));
    }
    let c_name = CString::new(name)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "username contains NUL byte"))?;

    let mut pwd = std::mem::MaybeUninit::<libc::passwd>::zeroed();
    let mut buf = vec![0u8; 4096];
    let mut result: *mut libc::passwd = std::ptr::null_mut();

    loop {
        // SAFETY: pwd, buf, c_name, and result are all valid pointers for the call.
        let rc = unsafe {
            libc::getpwnam_r(
                c_name.as_ptr(),
                pwd.as_mut_ptr(),
                buf.as_mut_ptr().cast::<libc::c_char>(),
                buf.len(),
                &mut result,
            )
        };
        if rc == libc::ERANGE {
            if buf.len() >= 1024 * 1024 {
                return Err(io::Error::other("buffer limit exceeded resolving user"));
            }
            buf.resize(buf.len() * 2, 0);
            continue;
        }
        if rc != 0 {
            return Err(io::Error::from_raw_os_error(rc));
        }
        break;
    }

    if result.is_null() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("user '{name}' not found"),
        ));
    }

    // SAFETY: result is non-null and points into initialized pwd/buf.
    let pw = unsafe { &*result };
    let uid = pw.pw_uid;
    let gid = pw.pw_gid;
    let resolved_name = if pw.pw_name.is_null() {
        name.to_string()
    } else {
        unsafe { CStr::from_ptr(pw.pw_name) }
            .to_string_lossy()
            .into_owned()
    };
    let home = if pw.pw_dir.is_null() {
        "/".to_string()
    } else {
        unsafe { CStr::from_ptr(pw.pw_dir) }
            .to_string_lossy()
            .into_owned()
    };
    let shell = if pw.pw_shell.is_null() {
        "/bin/sh".to_string()
    } else {
        unsafe { CStr::from_ptr(pw.pw_shell) }
            .to_string_lossy()
            .into_owned()
    };

    let groups = get_groups_for_user(&c_name, gid)?;

    Ok(UserSpec {
        name: resolved_name,
        uid,
        gid,
        home,
        shell,
        groups,
    })
}

/// Resolve a UID to its primary username + supplementary group IDs.
pub fn resolve_uid_groups(uid: u32) -> Vec<libc::gid_t> {
    let mut pwd = std::mem::MaybeUninit::<libc::passwd>::zeroed();
    let mut buf = vec![0u8; 4096];
    let mut result: *mut libc::passwd = std::ptr::null_mut();

    loop {
        let rc = unsafe {
            libc::getpwuid_r(
                uid,
                pwd.as_mut_ptr(),
                buf.as_mut_ptr().cast::<libc::c_char>(),
                buf.len(),
                &mut result,
            )
        };
        if rc == libc::ERANGE {
            if buf.len() >= 1024 * 1024 {
                return Vec::new();
            }
            buf.resize(buf.len() * 2, 0);
            continue;
        }
        if rc != 0 || result.is_null() {
            return Vec::new();
        }
        break;
    }

    let pw = unsafe { &*result };
    if pw.pw_name.is_null() {
        return vec![pw.pw_gid];
    }
    let c_name = unsafe { CStr::from_ptr(pw.pw_name) };
    get_groups_for_user(c_name, pw.pw_gid).unwrap_or_else(|_| vec![pw.pw_gid])
}

fn get_groups_for_user(c_name: &CStr, gid: u32) -> io::Result<Vec<libc::gid_t>> {
    let mut ngroups: libc::c_int = 64;
    let mut groups: Vec<libc::gid_t> = vec![0; ngroups as usize];
    loop {
        let rc = unsafe {
            libc::getgrouplist(
                c_name.as_ptr(),
                gid as libc::gid_t,
                groups.as_mut_ptr(),
                &mut ngroups,
            )
        };
        if rc == -1 {
            if ngroups > 65536 {
                return Err(io::Error::other("too many supplementary groups"));
            }
            groups.resize(ngroups as usize, 0);
            continue;
        }
        groups.truncate(ngroups.max(0) as usize);
        break;
    }
    Ok(groups)
}

/// Resolve a user and ensure the current manager process is allowed to run programs as them.
pub fn validate_target_user(name: &str) -> io::Result<UserSpec> {
    let spec = resolve_user(name)?;
    let euid = current_euid();
    if spec.uid != euid && euid != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "switching to user '{}' (uid {}) requires the manager daemon to run as root",
                spec.name, spec.uid
            ),
        ));
    }
    Ok(spec)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_session_names() {
        assert!(validate_session_name("my-app_01.prod").is_ok());
        assert!(validate_session_name("").is_err());
        assert!(validate_session_name(".").is_err());
        assert!(validate_session_name("..").is_err());
        assert!(validate_session_name("../etc").is_err());
        assert!(validate_session_name("a/b").is_err());
        assert!(validate_session_name("has space").is_err());
    }
}
