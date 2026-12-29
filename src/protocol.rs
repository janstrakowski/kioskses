use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerCred {
    pub pid: i32,
    pub uid: u32,
    pub gid: u32,
}

/// Extract the kernel-authenticated peer credentials (`SO_PEERCRED`) from a Unix socket stream.
pub fn get_peer_cred(stream: &UnixStream) -> io::Result<PeerCred> {
    use std::os::unix::io::AsRawFd;
    let fd = stream.as_raw_fd();
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: fd is a valid UnixStream descriptor; cred and len are valid pointers.
    let rc = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast::<libc::c_void>(),
            &mut len,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(PeerCred {
        pid: cred.pid,
        uid: cred.uid,
        gid: cred.gid,
    })
}

/// Escape `\`, `\t`, `\n`, `\r` so arbitrary strings fit cleanly in a single tab-delimited line.
pub fn encode_field(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(ch),
        }
    }
    out
}

/// Reverse `encode_field`.
pub fn decode_field(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('\\') => out.push('\\'),
                Some('t') => out.push('\t'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

pub fn encode_request(cmd: &str, args: &[&str]) -> String {
    let mut parts = Vec::with_capacity(1 + args.len());
    parts.push(encode_field(cmd));
    for a in args {
        parts.push(encode_field(a));
    }
    let mut line = parts.join("\t");
    line.push('\n');
    line
}

pub fn decode_line(line: &str) -> Vec<String> {
    let trimmed = line.trim_end_matches(&['\n', '\r'][..]);
    if trimmed.is_empty() {
        return Vec::new();
    }
    trimmed.split('\t').map(decode_field).collect()
}

pub fn write_response(stream: &mut UnixStream, ok: bool, payload: &str) -> io::Result<()> {
    let tag = if ok { "OK" } else { "ERR" };
    let line = format!("{tag}\t{}\n", encode_field(payload));
    stream.write_all(line.as_bytes())?;
    stream.flush()
}

/// Send one request to the manager daemon socket. Never spawns the manager if it is down.
pub fn send_request(socket_path: &Path, cmd: &str, args: &[&str]) -> io::Result<Result<String, String>> {
    let mut stream = UnixStream::connect(socket_path).map_err(|e| match e.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => io::Error::new(
            e.kind(),
            format!(
                "manager daemon is not running (socket: {}) — start it explicitly with 'kioskses manager' or systemd",
                socket_path.display()
            ),
        ),
        _ => e,
    })?;

    let req = encode_request(cmd, args);
    stream.write_all(req.as_bytes())?;
    stream.flush()?;

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    let n = reader.read_line(&mut line)?;
    if n == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "manager daemon closed connection without responding",
        ));
    }

    let fields = decode_line(&line);
    match fields.first().map(String::as_str) {
        Some("OK") => Ok(Ok(fields.get(1).cloned().unwrap_or_default())),
        Some("ERR") => Ok(Err(fields
            .get(1)
            .cloned()
            .unwrap_or_else(|| "unknown error".to_string()))),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid response from manager daemon",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_special_chars() {
        let raw = "hello\tworld\nline2\\end\r";
        let enc = encode_field(raw);
        assert!(!enc.contains('\n'));
        assert!(!enc.contains('\t'));
        assert_eq!(decode_field(&enc), raw);
    }

    #[test]
    fn roundtrips_request_fields() {
        let req = encode_request("send", &["my-app", "echo 'a\tb'\n"]);
        let fields = decode_line(&req);
        assert_eq!(fields, vec!["send", "my-app", "echo 'a\tb'\n"]);
    }
}
