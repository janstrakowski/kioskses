use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::session::{current_euid, resolve_uid_groups, resolve_user, SessionPaths};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermAction {
    Grant,
    Revoke,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermSubject {
    Owner,
    Group,
    Others,
    User(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermAccess {
    Read,
    Write,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermTarget {
    Retry,
    Autostart,
    Program,
    Console,
    Permissions,
    User,
    Workdir,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermCommand {
    pub action: PermAction,
    pub subject: PermSubject,
    pub access: PermAccess,
    pub target: PermTarget,
}

impl PermAccess {
    pub fn as_str(self) -> &'static str {
        match self {
            PermAccess::Read => "read",
            PermAccess::Write => "write",
        }
    }
}

impl PermTarget {
    pub fn as_str(self) -> &'static str {
        match self {
            PermTarget::Retry => "retry",
            PermTarget::Autostart => "autostart",
            PermTarget::Program => "program",
            PermTarget::Console => "console",
            PermTarget::Permissions => "permissions",
            PermTarget::User => "user",
            PermTarget::Workdir => "workdir",
        }
    }
}

pub const PERM_USAGE: &str =
    "usage: perm [grant|revoke <owner|group|others|user <name>> <read|write> <retry|autostart|program|console|permissions|user|workdir>]";

/// Parse arguments after the `perm` keyword.
/// Returns `Ok(None)` when no arguments are given (list permissions).
pub fn parse_perm_args(args: &[&str]) -> Result<Option<PermCommand>, String> {
    if args.is_empty() {
        return Ok(None);
    }

    let action = match args[0] {
        "grant" => PermAction::Grant,
        "revoke" => PermAction::Revoke,
        _ => return Err(PERM_USAGE.to_string()),
    };

    let (subject, rest_idx) = match args.get(1).copied() {
        Some("owner") => (PermSubject::Owner, 2),
        Some("group") => (PermSubject::Group, 2),
        Some("others") => (PermSubject::Others, 2),
        Some("user") => {
            let Some(name) = args.get(2).copied().filter(|s| !s.is_empty()) else {
                return Err(PERM_USAGE.to_string());
            };
            (PermSubject::User(name.to_string()), 3)
        }
        _ => return Err(PERM_USAGE.to_string()),
    };

    if args.len() != rest_idx + 2 {
        return Err(PERM_USAGE.to_string());
    }

    let access = match args[rest_idx] {
        "read" => PermAccess::Read,
        "write" => PermAccess::Write,
        _ => return Err(PERM_USAGE.to_string()),
    };

    let target = match args[rest_idx + 1] {
        "retry" => PermTarget::Retry,
        "autostart" => PermTarget::Autostart,
        "program" => PermTarget::Program,
        "console" => PermTarget::Console,
        "permissions" => PermTarget::Permissions,
        "user" => PermTarget::User,
        "workdir" => PermTarget::Workdir,
        _ => return Err(PERM_USAGE.to_string()),
    };

    Ok(Some(PermCommand {
        action,
        subject,
        access,
        target,
    }))
}

/// Map a logical permission target + access kind to its backing file(s).
pub fn target_files(paths: &SessionPaths, target: PermTarget, access: PermAccess) -> Vec<PathBuf> {
    match target {
        PermTarget::Retry => vec![paths.retry_file.clone()],
        PermTarget::Autostart => vec![paths.autostart_file.clone()],
        PermTarget::Program => vec![paths.program_file.clone()],
        PermTarget::Permissions => vec![paths.permissions_file.clone()],
        PermTarget::User => vec![paths.user_file.clone()],
        PermTarget::Workdir => vec![paths.workdir_file.clone()],
        PermTarget::Console => match access {
            PermAccess::Read => vec![
                paths.stdout_log.clone(),
                paths.stderr_log.clone(),
                paths.index_log.clone(),
            ],
            PermAccess::Write => vec![paths.stdin_pipe.clone()],
        },
    }
}

fn ensure_file_with_mode(path: &Path, mode: u32) -> io::Result<()> {
    if !path.exists() {
        fs::write(path, "")?;
        fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

/// Ensure all setting/permission backing files exist inside a session directory.
pub fn ensure_setting_files(paths: &SessionPaths) -> io::Result<()> {
    ensure_file_with_mode(&paths.retry_file, 0o600)?;
    ensure_file_with_mode(&paths.autostart_file, 0o600)?;
    ensure_file_with_mode(&paths.program_file, 0o600)?;
    ensure_file_with_mode(&paths.permissions_file, 0o600)?;
    ensure_file_with_mode(&paths.user_file, 0o600)?;
    ensure_file_with_mode(&paths.workdir_file, 0o600)?;
    Ok(())
}

fn mode_bit(subject: &PermSubject, access: PermAccess) -> Option<u32> {
    match (subject, access) {
        (PermSubject::Owner, PermAccess::Read) => Some(0o400),
        (PermSubject::Owner, PermAccess::Write) => Some(0o200),
        (PermSubject::Group, PermAccess::Read) => Some(0o040),
        (PermSubject::Group, PermAccess::Write) => Some(0o020),
        (PermSubject::Others, PermAccess::Read) => Some(0o004),
        (PermSubject::Others, PermAccess::Write) => Some(0o002),
        (PermSubject::User(_), _) => None,
    }
}

/// Check if the given caller UID has `access` on `path`.
/// Uses named-user POSIX ACL entries when present, then owner / group (including supplementary
/// groups) / other mode bits.
pub fn caller_has_access(path: &Path, access: PermAccess, caller_uid: u32) -> io::Result<bool> {
    if caller_uid == 0 {
        return Ok(true);
    }

    let meta = fs::metadata(path)?;
    let mode = meta.mode();
    let needed = match access {
        PermAccess::Read => 0b100,
        PermAccess::Write => 0b010,
    };

    // Named-user POSIX ACL entries take precedence over group bits on Linux.
    if let Some((r, w)) = get_user_acl_bits(path, caller_uid)? {
        let bits = (if r { 0b100 } else { 0 }) | (if w { 0b010 } else { 0 });
        return Ok((bits & needed) == needed);
    }

    if meta.uid() == caller_uid {
        let owner_bits = (mode >> 6) & 0b111;
        return Ok((owner_bits & needed) == needed);
    }

    if current_euid() == caller_uid {
        let flag = match access {
            PermAccess::Read => libc::R_OK,
            PermAccess::Write => libc::W_OK,
        };
        let c_path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL byte"))?;
        // SAFETY: c_path is a valid NUL-terminated C string.
        let rc = unsafe { libc::access(c_path.as_ptr(), flag) };
        return Ok(rc == 0);
    }

    let groups = resolve_uid_groups(caller_uid);
    if groups.contains(&meta.gid()) {
        let group_bits = (mode >> 3) & 0b111;
        return Ok((group_bits & needed) == needed);
    }

    let other_bits = mode & 0b111;
    Ok((other_bits & needed) == needed)
}

/// Check whether `caller_uid` has read OR execute permission on the session directory.
pub fn caller_can_view_dir(dir: &Path, caller_uid: u32) -> io::Result<bool> {
    if caller_uid == 0 {
        return Ok(true);
    }
    let meta = fs::metadata(dir)?;
    let mode = meta.mode();
    let bits = if meta.uid() == caller_uid {
        (mode >> 6) & 0b111
    } else if resolve_uid_groups(caller_uid).contains(&meta.gid()) {
        (mode >> 3) & 0b111
    } else {
        mode & 0b111
    };
    Ok((bits & 0b101) != 0)
}

/// Check whether `caller_uid` is the directory owner (or root) or has write permission on `dir`.
pub fn caller_can_close_dir(dir: &Path, caller_uid: u32) -> io::Result<bool> {
    if caller_uid == 0 {
        return Ok(true);
    }
    let meta = fs::metadata(dir)?;
    if meta.uid() == caller_uid {
        return Ok(true);
    }
    caller_has_access(dir, PermAccess::Write, caller_uid)
}

/// Read an explicit `user:<uid>:` or `user:<name>:` ACL entry via `getfacl`, if present.
/// Returns `Ok(Some((read, write)))` if a matching named-user entry exists.
fn get_user_acl_bits(path: &Path, uid: u32) -> io::Result<Option<(bool, bool)>> {
    let output = match Command::new("getfacl")
        .args(["-cpn"])
        .arg(path)
        .output()
    {
        Ok(o) if o.status.success() => o,
        _ => return Ok(None),
    };

    let prefix = format!("user:{uid}:");
    let text = String::from_utf8_lossy(&output.stdout);
    for line in text.lines() {
        if let Some(perms) = line.strip_prefix(&prefix) {
            let perms = perms.trim();
            let r = perms.contains('r');
            let w = perms.contains('w');
            return Ok(Some((r, w)));
        }
    }
    Ok(None)
}

fn update_user_acl(
    path: &Path,
    action: PermAction,
    uid: u32,
    username: &str,
    access: PermAccess,
) -> io::Result<()> {
    let (mut r, mut w) = get_user_acl_bits(path, uid)?.unwrap_or((false, false));
    match (action, access) {
        (PermAction::Grant, PermAccess::Read) => r = true,
        (PermAction::Grant, PermAccess::Write) => w = true,
        (PermAction::Revoke, PermAccess::Read) => r = false,
        (PermAction::Revoke, PermAccess::Write) => w = false,
    }

    let status = if !r && !w {
        Command::new("setfacl")
            .arg("-x")
            .arg(format!("u:{username}"))
            .arg(path)
            .status()
    } else {
        let mut perms = String::with_capacity(3);
        perms.push(if r { 'r' } else { '-' });
        perms.push(if w { 'w' } else { '-' });
        perms.push('-');
        Command::new("setfacl")
            .arg("-m")
            .arg(format!("u:{username}:{perms}"))
            .arg(path)
            .status()
    }
    .map_err(|e| {
        io::Error::new(
            e.kind(),
            format!("failed to run setfacl (is the 'acl' package installed?): {e}"),
        )
    })?;

    if !status.success() {
        return Err(io::Error::other(format!(
            "setfacl failed for '{}' on {}",
            username,
            path.display()
        )));
    }
    Ok(())
}

/// Apply a `perm grant|revoke` command on behalf of `caller_uid`.
///
/// Rules:
/// - Non-root callers must have `write` on `permissions` (`permissions.txt`).
/// - Non-root callers must already hold `access` on the target file(s)
///   ("Permission write allows to change permissions the user already have").
pub fn apply_perm(paths: &SessionPaths, cmd: &PermCommand, caller_uid: u32) -> io::Result<()> {
    ensure_setting_files(paths)?;

    let target_user_spec = match &cmd.subject {
        PermSubject::User(name) => Some(resolve_user(name)?),
        _ => None,
    };

    let files = target_files(paths, cmd.target, cmd.access);

    if caller_uid != 0 {
        if !caller_has_access(&paths.permissions_file, PermAccess::Write, caller_uid)? {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "permission denied: you do not have write access to 'permissions'",
            ));
        }
        for file in &files {
            if !caller_has_access(file, cmd.access, caller_uid)? {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "permission denied: you do not have {} access to '{}'",
                        cmd.access.as_str(),
                        cmd.target.as_str()
                    ),
                ));
            }
        }
    }

    for file in &files {
        if let Some(bit) = mode_bit(&cmd.subject, cmd.access) {
            let meta = fs::metadata(file)?;
            let mut mode = meta.mode() & 0o7777;
            match cmd.action {
                PermAction::Grant => mode |= bit,
                PermAction::Revoke => mode &= !bit,
            }
            fs::set_permissions(file, fs::Permissions::from_mode(mode))?;
        } else if let Some(ref spec) = target_user_spec {
            update_user_acl(file, cmd.action, spec.uid, &spec.name, cmd.access)?;
        }
    }

    Ok(())
}

fn format_mode(mode: u32) -> String {
    let mut s = String::with_capacity(9);
    for shift in [6, 3, 0] {
        let bits = (mode >> shift) & 0b111;
        s.push(if bits & 0b100 != 0 { 'r' } else { '-' });
        s.push(if bits & 0b010 != 0 { 'w' } else { '-' });
        s.push(if bits & 0b001 != 0 { 'x' } else { '-' });
    }
    s
}

fn format_file_perms(label: &str, path: &Path) -> String {
    let Ok(meta) = fs::metadata(path) else {
        return format!("{label}: (missing)");
    };
    let mode_str = format_mode(meta.mode());
    let acl_extras = read_named_user_acls(path);
    if acl_extras.is_empty() {
        format!("{label}: {mode_str} (uid={}, gid={})", meta.uid(), meta.gid())
    } else {
        format!(
            "{label}: {mode_str} (uid={}, gid={}) [{}]",
            meta.uid(),
            meta.gid(),
            acl_extras.join(", ")
        )
    }
}

fn read_named_user_acls(path: &Path) -> Vec<String> {
    let Ok(output) = Command::new("getfacl").args(["-cp"]).arg(path).output() else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut entries = Vec::new();
    for line in text.lines() {
        // Named user ACL entries look like `user:alice:rw-` (non-empty middle field).
        if let Some(rest) = line.strip_prefix("user:") {
            if let Some((name, perms)) = rest.split_once(':') {
                if !name.is_empty() {
                    entries.push(format!("user:{name}:{perms}"));
                }
            }
        }
    }
    entries
}

/// Format a human-readable summary of all session permissions.
pub fn format_perms(paths: &SessionPaths) -> String {
    let lines = [
        format_file_perms("retry       ", &paths.retry_file),
        format_file_perms("autostart   ", &paths.autostart_file),
        format_file_perms("program     ", &paths.program_file),
        format_file_perms("console(out)", &paths.stdout_log),
        format_file_perms("console(err)", &paths.stderr_log),
        format_file_perms("console(idx)", &paths.index_log),
        format_file_perms("console(in) ", &paths.stdin_pipe),
        format_file_perms("permissions ", &paths.permissions_file),
        format_file_perms("user        ", &paths.user_file),
        format_file_perms("workdir     ", &paths.workdir_file),
    ];
    lines.join("\n")
}

/// Describe a `PermCommand` for logging/output.
pub fn describe_command(cmd: &PermCommand) -> String {
    let action = match cmd.action {
        PermAction::Grant => "granted",
        PermAction::Revoke => "revoked",
    };
    let subject = match &cmd.subject {
        PermSubject::Owner => "owner".to_string(),
        PermSubject::Group => "group".to_string(),
        PermSubject::Others => "others".to_string(),
        PermSubject::User(name) => format!("user {name}"),
    };
    let prep = match cmd.action {
        PermAction::Grant => "to",
        PermAction::Revoke => "from",
    };
    format!(
        "{action} {} on '{}' {prep} {subject}",
        cmd.access.as_str(),
        cmd.target.as_str()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_list_command() {
        assert_eq!(parse_perm_args(&[]).unwrap(), None);
    }

    #[test]
    fn parses_owner_group_others() {
        let cmd = parse_perm_args(&["grant", "group", "read", "console"])
            .unwrap()
            .unwrap();
        assert_eq!(cmd.action, PermAction::Grant);
        assert_eq!(cmd.subject, PermSubject::Group);
        assert_eq!(cmd.access, PermAccess::Read);
        assert_eq!(cmd.target, PermTarget::Console);

        let cmd = parse_perm_args(&["revoke", "others", "write", "retry"])
            .unwrap()
            .unwrap();
        assert_eq!(cmd.action, PermAction::Revoke);
        assert_eq!(cmd.subject, PermSubject::Others);
        assert_eq!(cmd.access, PermAccess::Write);
        assert_eq!(cmd.target, PermTarget::Retry);
    }

    #[test]
    fn parses_named_user() {
        let cmd = parse_perm_args(&["grant", "user", "bob", "write", "autostart"])
            .unwrap()
            .unwrap();
        assert_eq!(cmd.action, PermAction::Grant);
        assert_eq!(cmd.subject, PermSubject::User("bob".to_string()));
        assert_eq!(cmd.access, PermAccess::Write);
        assert_eq!(cmd.target, PermTarget::Autostart);
    }

    #[test]
    fn rejects_invalid_args() {
        assert!(parse_perm_args(&["grant"]).is_err());
        assert!(parse_perm_args(&["grant", "user", "read", "retry"]).is_err());
        assert!(parse_perm_args(&["grant", "owner", "exec", "program"]).is_err());
        assert!(parse_perm_args(&["grant", "owner", "read", "unknown"]).is_err());
    }
}
