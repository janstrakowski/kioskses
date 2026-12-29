# KioskSes Documentation

**KioskSes** (`kioskses`) is a Linux session manager daemon, CLI, and TUI for running persistent named terminal processes that multiple clients can inspect and send input to concurrently.

It supports running as a **system-wide root daemon** (with per-session Unix user switching and multi-user isolation) or as a **regular user daemon**, and provides:
- Named persistent sessions backed by append-only `stdout`/`stderr` logs and an interleaving index
- A "BIOS" control mode when no process is running
- Automatic process restarts with configurable delay and retry limits
- Autostart of saved programs when the daemon starts
- Per-session Unix user privilege dropping (under a root daemon)
- Fine-grained per-feature permissions backed by Linux file modes and POSIX ACLs

---

## Table of Contents

1. [Architecture Overview](#architecture-overview)
2. [Deployment Modes & Paths](#deployment-modes--paths)
3. [Session Lifecycle & States](#session-lifecycle--states)
4. [CLI Reference](#cli-reference)
5. [BIOS Commands](#bios-commands)
6. [TUI Client (`kioskses enter`)](#tui-client-kioskses-enter)
7. [Automatic Retries](#automatic-retries)
8. [Autostart](#autostart)
9. [Per-User Execution](#per-user-execution)
10. [Permission System](#permission-system)
11. [On-Disk Layout & File Formats](#on-disk-layout--file-formats)
12. [Control Socket Protocol](#control-socket-protocol)
13. [Installation, Systemd & Building](#installation-systemd--building)
14. [Testing](#testing)
15. [Known Limitations & Notes](#known-limitations--notes)

---

## Architecture Overview

`kioskses` is a single Rust binary that serves two roles:

1. **Manager daemon (`kioskses manager`)** — Long-running foreground process (typically managed by `systemd`) that owns all session state, spawns and supervises child processes, pipes their `stdout`/`stderr` into log files, enforces permissions, and listens on a Unix domain socket.
2. **Client CLI / TUI (`kioskses <subcommand>`)** — Connects to the manager daemon's Unix socket for control operations. **Clients never auto-spawn the daemon**; if the daemon is not running, commands fail with an explicit error pointing to the expected socket path.

### How Child Processes Are Supervised

- Child processes are spawned with **piped `stdin`, `stdout`, and `stderr`** (not a PTY).
- Environment variables set for every child:
  - `TERM=xterm-256color`
  - `COLORTERM=truecolor`
  - `CLICOLOR=1`
  - When a session user is configured: `HOME`, `USER`, `LOGNAME`, and `SHELL` are populated from the target user's `passwd` entry.
- Each child calls `setpgid(0, 0)` before `exec`, placing it in its own process group. When a session is closed or the manager shuts down, the daemon sends `SIGTERM` to `-pid` (the entire process group, falling back to `pid`), waits up to 2 seconds, and escalates to `SIGKILL` if the process is still alive.
- Two dedicated reader threads per running child stream `stdout` and `stderr` in 8 KiB chunks to `stdout.log` and `stderr.log`, recording every chunk's stream tag, byte offset, and length in `index.log`. This allows multiple TUI clients to tail and page backward through heavily interleaved output without locking out the child process.

---

## Deployment Modes & Paths

### Control Socket Path Resolution

Resolved in order of precedence:
1. `KIOSKSES_SOCKET` environment variable (if set and non-empty)
2. `/run/kioskses/control.sock` when effective UID is `0` (root)
3. `$XDG_RUNTIME_DIR/kioskses/control.sock` when `XDG_RUNTIME_DIR` is set and non-empty
4. `/tmp/kioskses-<uid>/control.sock` as fallback

### Sessions Root Directory Resolution

Resolved in order of precedence:
1. `KIOSKSES_SESSIONS_DIR` environment variable (if set and non-empty)
2. `/var/lib/kioskses/sessions` when effective UID is `0` (root)
3. `$XDG_STATE_HOME/kioskses/sessions` when `XDG_STATE_HOME` is set and non-empty
4. `$HOME/.local/state/kioskses/sessions` when `HOME` is set and non-empty
5. `/tmp/kioskses-<uid>/sessions` as fallback

### Root vs. User Daemon Differences

| Aspect | Root Daemon (`euid == 0`) | User Daemon (`euid != 0`) |
| --- | --- | --- |
| Socket directory mode | `0755` | `0700` |
| Socket file mode | `0666` (clients authenticated via `SO_PEERCRED`) | `0600` |
| Sessions root mode | `0755` | `0700` |
| Session ownership | Owned by the creating user (`uid:gid` from `SO_PEERCRED`) | Owned by daemon user |
| `user.txt` ownership | `root:root`, mode `0644` (creator recorded automatically if non-root) | Daemon user, mode `0600` |
| Running as other users | Supported (`setgroups`, `setgid`, `setuid`) | Disallowed (own UID only) |

> **Note:** When a non-root user talks to a **root** daemon, the client must resolve the same socket path. Because `manager_socket_path()` checks `euid == 0`, non-root clients talking to a system-wide root daemon should have `KIOSKSES_SOCKET=/run/kioskses/control.sock` set in their environment if their own `XDG_RUNTIME_DIR` would otherwise point elsewhere.

---

## Session Lifecycle & States

### Session Naming Rules

Session names are validated strictly to prevent path traversal:
- Must be non-empty
- Must not be `.` or `..`
- May contain only ASCII letters (`a-z`, `A-Z`), digits (`0-9`), `.`, `_`, or `-`

### States

Every session is in one of three states:

1. **`idle` (BIOS mode)**
   - No child process is running.
   - Lines sent via `kioskses send` or the TUI are interpreted as [BIOS commands](#bios-commands).
   - Newly opened sessions start in `idle` mode.

2. **`running`**
   - A child process is active.
   - Lines sent via `kioskses send` or the TUI are echoed to `stdout.log` (prefixed with a green `$ `) and written to the child's `stdin` with a trailing newline.
   - Changing the session `user` is disallowed while `running`.

3. **`countdown`**
   - Entered when a process exits while `retry=on`, `retries_used < retry_times`, and a target is known.
   - Waits `retry_delay_ms` before automatically restarting the last target.
   - Input lines are still handled in BIOS mode.
   - Pressing `Ctrl-D` in the TUI (or sending `\x04` / `cancel`) cancels the countdown, sets `retries_used = retry_times`, returns to `idle`, and keeps `retry=on`.

### Daemon Startup & Shutdown

- **Startup:** The daemon checks for an existing live listener on the socket (failing with `AlreadyExists` if active, or removing a stale socket file). It then scans the sessions root directory, loads all valid session directories, and automatically starts any session with `autostart=on` and a saved `program.txt`.
- **Shutdown (`SIGTERM` / `SIGINT`):** Stops all running child process groups cleanly (`SIGTERM` → 2s wait → `SIGKILL`) and removes the control socket file. Session directories, settings, and logs persist on disk.

---

## CLI Reference

```
kioskses <COMMAND>
```

### `kioskses manager`
Run the manager daemon in the foreground. Intended to be launched by `systemd` or explicitly by a user.

### `kioskses list`
Print the sorted names of all sessions the caller has read or execute access to (one per line).

### `kioskses open <name> [--shell <shell>]`
Create a new named session in `idle` (BIOS) mode.
- `--shell <shell>`: default shell recorded in `shell.info` for the BIOS `shell` command (defaults to `$SHELL`, or `/bin/sh` if unset).

### `kioskses close <name>`
Stop any running process in `<name>` and permanently delete its session directory and logs.
- Requires root, directory ownership, or write access to the session directory.

### `kioskses status <name> [-q|--quiet]`
Query the current state of `<name>`.
- Prints key-value lines unless `-q`/`--quiet` is passed:
  ```text
  name=minecraft
  status=running
  target=java -Xmx4G -jar server.jar nogui
  user=mc
  autostart=on
  retry=on
  retry_delay_ms=1000
  retry_times=3
  retries_used=0
  pid=12345
  ```
  (When in `countdown` mode, `countdown_remaining_ms=<ms>` is included instead of `pid`.)
- **Exit codes:**
  - `0` — session is `running`
  - `1` — session is `idle` or in `countdown`
  - `2` — session not found, permission denied, or manager daemon unavailable

### `kioskses enter <name>`
Attach the interactive TUI client to `<name>`. See [TUI Client](#tui-client-kioskses-enter).

### `kioskses send <name> <line...>`
Send a line to `<name>` (trailing arguments are joined with spaces).
- When `running`: forwards to child `stdin` (requires `write` on `console`).
- When `idle` or `countdown`: executes as a BIOS command.
- Sending `"\x04"` cancels an active retry countdown.

### `kioskses retry <name> [SUBCOMMAND]`
Inspect or configure automatic retries, or trigger a manual retry:
- `kioskses retry <name>` — Immediately retry the last target (requires `retry=on`, session not running, and `write` on `retry`).
- `kioskses retry <name> show` — Show `retry`, `retry_delay_ms`, `retry_times`, `retries_used`.
- `kioskses retry <name> on` — Enable automatic retries.
- `kioskses retry <name> off` — Disable automatic retries (also stops an active countdown).
- `kioskses retry <name> delay <ms>` — Set delay in milliseconds between exit and restart.
- `kioskses retry <name> times <count>` — Set maximum automatic retry count.

### `kioskses autostart <name> [on | off]`
Show or configure whether `<name>` starts its saved program automatically when the manager daemon starts.

### `kioskses user <name> [username | default]`
Show or set the Unix user under which newly started processes run.
- Passing `default` resets to the daemon's own user (requires root).
- Cannot be changed while a process is running.

### `kioskses perm <name> [ARGS...]`
Show or modify fine-grained session permissions.
- `kioskses perm <name>` — Display POSIX modes, ownership, and named-user ACLs for all permission targets.
- `kioskses perm <name> <grant|revoke> <owner|group|others|user <username>> <read|write> <target>` — Modify a permission. See [Permission System](#permission-system).

---

## BIOS Commands

When a session is in `idle` or `countdown` mode, lines submitted via the TUI or `kioskses send` are echoed as `bios> <command>` and parsed by the built-in BIOS interpreter:

| Command | Description | Required Permission |
| --- | --- | --- |
| `help` | Print BIOS command summary and current settings to `stdout.log` | View session dir |
| `shell` | Start the session's default shell (`shell.info`) | `write` on `program` |
| `exec <cli...>` | Run a program with arguments (supports `'...'`, `"..."`, and `\` escapes; does not invoke a shell) | `write` on `program` |
| `user [name\|default]` | Show or set the execution user | `read` (or view dir) / `write` on `user` |
| `autostart [on\|off]` | Show or set autostart on manager boot | `read` (or view dir) / `write` on `autostart` |
| `perm [grant\|revoke ...]` | Show or modify session permissions | `read` (or view dir) / `write` on `permissions` + target access |
| `retry [on\|off\|delay <ms>\|times <n>\|show]` | Show or configure retry settings | `read` (or view dir) / `write` on `retry` |
| `retry` | Immediately retry the last target (when `retry=on` and not running) | `write` on `retry` |
| `Ctrl-D` (or `\x04`) | Cancel an active retry countdown | `write` on `retry` or `console` |

Starting a process with `shell` or `exec` resets `retries_used` to `0` and saves the command to `program.txt` for future retries and autostart.

---

## TUI Client (`kioskses enter`)

The TUI uses `ratatui` + `crossterm` in alternate-screen mode with mouse capture enabled. Detaching never stops the session.

### Layout

1. **Output viewport** (fills available height):
   - Displays interleaved `stdout` and `stderr` reconstructed from `index.log`.
   - `stdout` lines have a blank 1-column left gutter; `stderr` lines have a red `▏` gutter and light-red default foreground.
   - Renders ANSI SGR escape sequences: 16 basic/bright colors, 256-color (`38;5;n` / `48;5;n`), 24-bit truecolor (`38;2;r;g;b` / `48;2;r;g;b`), bold, dim, italic, underline, blink, reverse, hidden, and strikethrough. Strips OSC and non-SGR CSI sequences; expands tabs to 4-column stops.
   - Loads `max(viewport_height * 2, 100)` lines from the tail on attach, and lazily pages earlier history from disk as you scroll up.
   - When scrolled up, incoming output keeps your viewport steady (`SCROLL -N`). Submitting a line jumps back to `LIVE`.
2. **Status bar** (1 line):
   - State badge: `BIOS` (blue), `RUNNING` (green), `RETRY X.Xs (attempt/total)` (yellow), or `EXITED` (red, if daemon/session is unreachable).
   - Session name, scroll state (`LIVE` or `SCROLL -N`), and keybinding hints (temporarily replaced for 4 seconds by error/status messages when one occurs).
3. **Input line** (1 line):
   - Prompt is `> ` (cyan) when `RUNNING`, or `bios> ` (blue) in BIOS/countdown/exited states.

### Keybindings & Mouse

| Input | Action |
| --- | --- |
| `Enter` | Send input line to session and jump to live tail |
| `Esc` or `Ctrl-C` | Detach from TUI |
| `Ctrl-D` | Cancel active retry countdown (in `countdown` mode); otherwise detach |
| `Mouse Wheel Up` / `Down` | Scroll 3 lines up / down |
| `PageUp` / `PageDown` | Scroll up / down by one page (`viewport_height - 2`) |
| `Ctrl-End` | Jump to bottom (`LIVE`) |
| `Up` / `Down` | Navigate local input history (consecutive duplicates deduplicated) |
| `Left` / `Right` | Move cursor left / right (UTF-8 aware) |
| `Home` / `Ctrl-A` | Move cursor to start of input |
| `End` / `Ctrl-E` | Move cursor to end of input |
| `Backspace` / `Delete` | Delete character before / at cursor |
| `Ctrl-U` | Clear entire input line |
| `Ctrl-W` | Delete word before cursor |

---

## Automatic Retries

- Settings are stored in `retry.txt`:
  - `enabled`: `off` by default
  - `delay_ms`: `1000` (1 second) by default
  - `times`: `3` by default
- `retries_used` is tracked in memory while the daemon runs and resets to `0` whenever `shell` or `exec` starts a new target.
- When a child exits and `enabled=on`, `retries_used < times`, and a `last_target` exists:
  1. Session transitions to `countdown` for `delay_ms`.
  2. When the timer expires, `retries_used` is incremented and the last target is respawned.
- If `retries_used >= times`, the session logs `[kioskses] max retries reached` and returns to `idle`.
- Running `retry off` during a countdown stops the countdown and returns to `idle`.
- Canceling with `Ctrl-D` during a countdown returns to `idle`, sets `retries_used = times`, and leaves `retry=on`.
- Manual `retry` (no subcommand) immediately increments `retries_used` and restarts `last_target` as long as `retry=on` and no process is currently running.

---

## Autostart

- Stored in `autostart.txt` (`on` or `off`, default `off`).
- Relies on the saved command in `program.txt` (written automatically whenever `shell` or `exec` is run).
- When `kioskses manager` starts, every session directory with `autostart.txt` set to `on` (or `true`/`1`) and a valid `program.txt` is launched immediately.

---

## Per-User Execution

- Stored in `user.txt` (empty means run as the manager daemon's user).
- **Under a root daemon (`uid == 0`):**
  - When a non-root user opens a session, their username is automatically written to `user.txt`, and `user.txt` is owned by `root:root` (`0644`).
  - Only root can change `user.txt` to another user or reset it to `default`.
  - Before executing the child process, the daemon resolves the user via `getpwnam_r` and `getgrouplist`, sets `HOME`, `USER`, `LOGNAME`, and `SHELL`, and drops privileges via `setgroups`, `setgid`, and `setuid`.
- **Under a non-root daemon:**
  - Can only execute as its own UID; specifying a different user returns `PermissionDenied`.
- Changing `user` is rejected while a process is currently `running`.

---

## Permission System

Permissions are enforced by the manager daemon using kernel-authenticated Unix socket credentials (`SO_PEERCRED`) and backed directly by Linux filesystem metadata (owner/group/other mode bits and optional POSIX ACLs via `getfacl`/`setfacl`).

### Syntax

```
perm [grant|revoke <owner|group|others|user <name>> <read|write> <target>]
```

### Targets & Backing Files

| Target | Access | Backing File(s) | Default Mode | Governs |
| --- | --- | --- | --- | --- |
| `retry` | `read` / `write` | `retry.txt` | `0600` | Reading/modifying retry settings, triggering manual retry, canceling countdown |
| `autostart` | `read` / `write` | `autostart.txt` | `0600` | Reading/modifying autostart |
| `program` | `read` / `write` | `program.txt` | `0600` | Running `shell` or `exec` in BIOS (`write`) |
| `console` | `read` | `stdout.log`, `stderr.log`, `index.log` | `0640` | Reading session output logs |
| `console` | `write` | `stdin.pipe` | `0600` | Sending input to a running process; canceling countdown |
| `permissions` | `read` / `write` | `permissions.txt` | `0600` | Viewing/modifying permissions via `perm` |
| `user` | `read` / `write` | `user.txt` | `0600` (`0644` `root:root` under root daemon) | Viewing/modifying session execution user |

### Directory-Level Access

Each session directory is created with mode `0750` (owned by the session creator under a root daemon):
- **Viewing (`list`, `status`, `paths`/`enter`, BIOS `help`)**: requires `r` or `x` on the session directory.
- **Reading settings (`retry show`, `autostart`, `user`, `perm`)**: allowed if the caller can view the session directory **or** has `read` on the target file.
- **Closing (`close`)**: requires root, directory ownership, or `write` on the session directory.
- **TUI direct log reading**: `kioskses enter` opens `stdout.log`, `stderr.log`, and `index.log` directly as the local client user, so granting `console read` to another user also requires that user to have traverse (`x`) permission on the session directory (e.g., via group membership).

### Evaluation Order & Delegation Rules

1. **Root (`uid == 0`)** always has full access.
2. **Named-user POSIX ACL** (`user:<uid>:` via `getfacl -cpn`), if present, takes precedence over standard owner/group/other bits.
3. **Owner bits**, then **group bits** (checked against all supplementary groups via `getgrouplist`), then **other bits**.
4. **No privilege escalation when delegating**: a non-root user running `perm grant` or `perm revoke` must:
   - Have `write` access to `permissions` (`permissions.txt`), **and**
   - Already hold the exact `read` or `write` permission being granted/revoked on the target file(s).
5. Named-user subjects (`user <name>`) require `setfacl` and `getfacl` (typically provided by the `acl` package) on a filesystem mounted with POSIX ACL support.

### Examples

```bash
# Allow group members to read console output
kioskses perm minecraft grant group read console

# Allow user 'alice' to send commands to the running console
kioskses perm minecraft grant user alice write console

# Allow user 'bob' to inspect and toggle autostart
kioskses perm minecraft grant user bob read autostart
kioskses perm minecraft grant user bob write autostart

# Revoke bob's autostart write access
kioskses perm minecraft revoke user bob write autostart

# Inspect all current permissions
kioskses perm minecraft
```

---

## On-Disk Layout & File Formats

Each session lives in `<sessions_root>/<name>/`:

| File | Purpose & Format |
| --- | --- |
| `stdout.log` | Append-only raw stdout bytes, BIOS prompts/responses, and echoed `$ <input>` lines. |
| `stderr.log` | Append-only raw stderr bytes and `[kioskses]` lifecycle/error notices. |
| `index.log` | Interleaving index; one record per written chunk: `O <byte_offset> <byte_len>` (stdout) or `E <byte_offset> <byte_len>` (stderr). |
| `stdin.pipe` | Named FIFO used as the filesystem permission anchor for `console` write access. |
| `shell.info` | Single line containing the session's default shell path (e.g., `/bin/bash`). |
| `state.info` | Atomically replaced (`state.info.tmp` → `state.info`) snapshot of `status` key-value lines. |
| `retry.txt` | Key-value lines: `enabled=on\|off`, `delay_ms=<u64>`, `times=<u32>`. |
| `autostart.txt` | Single line: `on` or `off`. |
| `program.txt` | Saved target: `shell=<path>` or `exec=<shell-quoted argv>`. |
| `permissions.txt` | Empty marker file whose mode/ACLs govern `perm` write access. |
| `user.txt` | Target username on one line, or empty for daemon default. |

---

## Control Socket Protocol

Clients communicate with the manager daemon over the Unix stream socket (`control.sock`) using a simple single-request-per-connection line protocol:

- **Authentication:** Kernel `SO_PEERCRED` (`pid`, `uid`, `gid`) read on every accepted connection.
- **Framing:** Tab-delimited fields terminated by `\n`.
- **Escaping:** Inside each field, `\` → `\\`, `\t` → `\t`, `\n` → `\n`, `\r` → `\r`.
- **Request:** `<command>\t<arg1>\t<arg2>...\n`
- **Response:** `OK\t<payload>\n` or `ERR\t<error_message>\n`
- **Timeout:** 15 seconds per request on the daemon side.

### Protocol Commands

| Command | Arguments | Response Payload |
| --- | --- | --- |
| `ping` | *(none)* | `pong` |
| `list` | *(none)* | Newline-separated sorted session names |
| `open` | `<name> [shell]` | Confirmation message |
| `close` | `<name>` | Confirmation message |
| `status` | `<name>` | Key-value status block |
| `paths` | `<name>` | Absolute path to session directory |
| `send` | `<name> <line>` | `sent` / `started` / command output |
| `cancel` | `<name>` | `ok` |
| `retry` | `<name> [on\|off\|delay <ms>\|times <n>\|show]` | Updated setting or status |
| `autostart` | `<name> [on\|off]` | `autostart=on\|off` |
| `user` | `<name> [username\|default]` | `user=<name\|(default)>` |
| `perm` | `<name> [grant\|revoke ...]` | Formatted summary or action description |

---

## Installation, Systemd & Building

### AlmaLinux 8 / EL8 RPM

```bash
sudo dnf install -y https://github.com/janstrakowski/kioskses/releases/download/0.1.0/kioskses-0.1.0-1.el8.x86_64.rpm
sudo systemctl enable --now kioskses
sudo systemctl status kioskses
```

The RPM installs:
- `/usr/bin/kioskses`
- `/usr/lib/systemd/system/kioskses.service`
- Recommends the `acl` package (for named-user ACL support).

### Systemd Unit (`packaging/kioskses.service`)

```ini
[Unit]
Description=KioskSes persistent session manager daemon
After=local-fs.target network.target

[Service]
Type=simple
ExecStart=/usr/bin/kioskses manager
RuntimeDirectory=kioskses
RuntimeDirectoryMode=0755
StateDirectory=kioskses
StateDirectoryMode=0755
Restart=on-failure
RestartSec=2

[Install]
WantedBy=multi-user.target
```

### Building from Source

Requires Rust (2021 edition) and Cargo:

```bash
cargo build --release
# Binary is at target/release/kioskses
```

Runtime dependencies: standard Linux libc (`glibc` / `systemd` optional), and `acl` (`getfacl`/`setfacl`) if using `perm ... user <name>`.

---

## Testing

Run the full unit and integration test suite:

```bash
cargo test
```

Coverage includes:
- **Unit tests:** ANSI SGR/OSC parsing (`src/ansi.rs`), interleaved stdout/stderr log reconstruction & paging (`src/log_reader.rs`), shell-style argument splitting & quoting (`src/manager.rs`), permission argument parsing (`src/perm.rs`), wire protocol escaping (`src/protocol.rs`), and session name validation (`src/session.rs`).
- **Integration tests (`tests/user_daemon.rs`):** daemon-down error handling (no auto-spawn), session open/list/exec/status/close lifecycle, autostart across daemon restarts, retry persistence and execution, `user`/`perm` mode bits & ACLs, and root-mapped user namespace testing via `unshare --user --map-root-user`.

---

## Known Limitations & Notes

- **No PTY allocation:** Child processes receive standard pipes, not a pseudo-terminal. Interactive full-screen terminal apps (like `vim` or `htop`) or programs that detect `isatty()` to enable interactive prompts may behave differently than in a TTY.
- **No built-in log rotation:** `stdout.log`, `stderr.log`, and `index.log` grow append-only for the lifetime of a session. (If `index.log` is externally truncated, `LogReader` resets and re-reads cleanly.)
- **Named-user ACLs require `acl`:** `perm grant|revoke user <name> ...` shells out to `setfacl`/`getfacl` and requires filesystem ACL support.
- **License:** MIT-NC (see `LICENSE`).
