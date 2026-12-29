use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

struct TestManager {
    root: PathBuf,
    socket: PathBuf,
    sessions_dir: PathBuf,
    child: Option<Child>,
}

impl TestManager {
    fn new_unstarted(label: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "kioskses-mgr-test-{label}-{}-{nanos}",
            std::process::id()
        ));
        let sessions_dir = root.join("sessions");
        let socket = root.join("control.sock");
        fs::create_dir_all(&sessions_dir).unwrap();
        Self {
            root,
            socket,
            sessions_dir,
            child: None,
        }
    }

    fn start(&mut self) {
        assert!(self.child.is_none(), "manager already started");
        let child = Command::new(bin())
            .arg("manager")
            .env("KIOSKSES_SOCKET", &self.socket)
            .env("KIOSKSES_SESSIONS_DIR", &self.sessions_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        self.child = Some(child);

        let deadline = Instant::now() + Duration::from_secs(3);
        while !self.socket.exists() {
            if Instant::now() >= deadline {
                panic!("timed out waiting for manager socket at {}", self.socket.display());
            }
            thread::sleep(Duration::from_millis(15));
        }
        // Small grace wait so listener is accepting.
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if self.run(&["list"]).status.success() {
                return;
            }
            if Instant::now() >= deadline {
                panic!("manager socket never became ready");
            }
            thread::sleep(Duration::from_millis(15));
        }
    }

    fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            unsafe {
                libc::kill(child.id() as i32, libc::SIGTERM);
            }
            let _ = child.wait();
        }
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(bin())
            .args(args)
            .env("KIOSKSES_SOCKET", &self.socket)
            .env("KIOSKSES_SESSIONS_DIR", &self.sessions_dir)
            .output()
            .unwrap()
    }

    fn session_dir(&self, name: &str) -> PathBuf {
        self.sessions_dir.join(name)
    }
}

impl Drop for TestManager {
    fn drop(&mut self) {
        self.stop();
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_kioskses")
}

fn current_username() -> String {
    let out = Command::new("id").arg("-un").output().unwrap();
    assert!(out.status.success());
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn wait_for_stdout_contains(session: &Path, needle: &str, timeout: Duration) -> String {
    let stdout_log = session.join("stdout.log");
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(content) = fs::read_to_string(&stdout_log) {
            if content.contains(needle) {
                return content;
            }
        }
        if Instant::now() >= deadline {
            let content = fs::read_to_string(&stdout_log).unwrap_or_default();
            panic!("timed out waiting for '{needle}' in stdout.log; got:\n{content}");
        }
        thread::sleep(Duration::from_millis(25));
    }
}

fn wait_for_status_code(mgr: &TestManager, name: &str, expected_code: i32, timeout: Duration) -> Output {
    let deadline = Instant::now() + timeout;
    loop {
        let out = mgr.run(&["status", name]);
        if out.status.code() == Some(expected_code) {
            return out;
        }
        if Instant::now() >= deadline {
            panic!(
                "timed out waiting for status code {expected_code} for '{name}'; last code={:?}, stdout={}",
                out.status.code(),
                String::from_utf8_lossy(&out.stdout)
            );
        }
        thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn errors_clearly_when_manager_is_not_running() {
    let mgr = TestManager::new_unstarted("down");
    let out = mgr.run(&["list"]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("manager daemon is not running"),
        "unexpected stderr: {stderr}"
    );
    // Must not auto-spawn anything.
    assert!(!mgr.socket.exists());
}

#[test]
fn named_session_lifecycle_list_and_exec() {
    let mut mgr = TestManager::new_unstarted("lifecycle");
    mgr.start();

    let open = mgr.run(&["open", "alpha"]);
    assert!(
        open.status.success(),
        "open failed: {}",
        String::from_utf8_lossy(&open.stderr)
    );
    assert!(mgr.run(&["open", "beta"]).status.success());

    let list = mgr.run(&["list"]);
    assert!(list.status.success());
    assert_eq!(String::from_utf8_lossy(&list.stdout).trim(), "alpha\nbeta");

    // Idle session returns exit code 1.
    let status = mgr.run(&["status", "alpha"]);
    assert_eq!(status.status.code(), Some(1));
    let st = String::from_utf8_lossy(&status.stdout);
    assert!(st.contains("name=alpha"));
    assert!(st.contains("status=idle"));
    assert!(st.contains("autostart=off"));

    // Reject path traversal in session names.
    let bad = mgr.run(&["open", "../escape"]);
    assert!(!bad.status.success());

    // Execute command via BIOS and verify output in stdout.log.
    assert!(mgr.run(&["send", "alpha", "exec sh -c 'echo HELLO_MANAGER'"]).status.success());
    wait_for_stdout_contains(&mgr.session_dir("alpha"), "HELLO_MANAGER", Duration::from_secs(3));
    wait_for_status_code(&mgr, "alpha", 1, Duration::from_secs(3));

    assert!(mgr.run(&["close", "alpha"]).status.success());
    assert!(!mgr.session_dir("alpha").exists());
    let list2 = mgr.run(&["list"]);
    assert_eq!(String::from_utf8_lossy(&list2.stdout).trim(), "beta");
}

#[test]
fn autostart_persists_across_manager_restart() {
    let mut mgr = TestManager::new_unstarted("autostart");
    mgr.start();

    assert!(mgr.run(&["open", "svc"]).status.success());
    assert!(mgr.run(&["autostart", "svc", "on"]).status.success());
    assert!(mgr.run(&["send", "svc", "exec sh -c 'echo BOOT_TICK'"]).status.success());
    wait_for_stdout_contains(&mgr.session_dir("svc"), "BOOT_TICK", Duration::from_secs(3));
    wait_for_status_code(&mgr, "svc", 1, Duration::from_secs(3));

    // Restart the manager explicitly.
    mgr.stop();
    mgr.start();

    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        let content = fs::read_to_string(mgr.session_dir("svc").join("stdout.log")).unwrap_or_default();
        if content.matches("BOOT_TICK").count() >= 2 {
            break;
        }
        if Instant::now() >= deadline {
            panic!("expected autostart to run BOOT_TICK a second time; got:\n{content}");
        }
        thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn retry_settings_persist_in_retry_txt_and_restart() {
    let mut mgr = TestManager::new_unstarted("retry");
    mgr.start();

    assert!(mgr.run(&["open", "worker"]).status.success());
    assert!(mgr.run(&["retry", "worker", "on"]).status.success());
    assert!(mgr.run(&["retry", "worker", "delay", "50"]).status.success());
    assert!(mgr.run(&["retry", "worker", "times", "1"]).status.success());

    let retry_txt = fs::read_to_string(mgr.session_dir("worker").join("retry.txt")).unwrap();
    assert!(retry_txt.contains("enabled=on"));
    assert!(retry_txt.contains("delay_ms=50"));
    assert!(retry_txt.contains("times=1"));

    assert!(mgr.run(&["send", "worker", "exec sh -c 'echo RETRY_TICK'"]).status.success());
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let content = fs::read_to_string(mgr.session_dir("worker").join("stdout.log")).unwrap_or_default();
        if content.matches("RETRY_TICK").count() >= 2 {
            break;
        }
        if Instant::now() >= deadline {
            panic!("expected at least 2 RETRY_TICK occurrences; got:\n{content}");
        }
        thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn user_and_perm_commands_via_manager() {
    let mut mgr = TestManager::new_unstarted("user-perm");
    mgr.start();
    let me = current_username();

    assert!(mgr.run(&["open", "app"]).status.success());

    // Setting user to self succeeds.
    assert!(mgr.run(&["user", "app", &me]).status.success());
    let show = mgr.run(&["user", "app"]);
    assert_eq!(String::from_utf8_lossy(&show.stdout).trim(), format!("user={me}"));

    // Unknown user rejected.
    let bad = mgr.run(&["user", "app", "definitely_no_such_user_kioskses"]);
    assert!(!bad.status.success());

    // Mode bit grant/revoke via CLI.
    assert!(mgr.run(&["perm", "app", "grant", "group", "write", "retry"]).status.success());
    let list = mgr.run(&["perm", "app"]);
    assert!(String::from_utf8_lossy(&list.stdout).contains("retry       : rw--w----"));

    // BIOS perm command works too.
    assert!(mgr.run(&["send", "app", "perm grant group read program"]).status.success());
    let list2 = mgr.run(&["perm", "app"]);
    assert!(String::from_utf8_lossy(&list2.stdout).contains("program     : rw-r-----"));

    // Named-user ACL grant/revoke if setfacl is installed.
    if Command::new("which")
        .arg("setfacl")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
    {
        assert!(mgr
            .run(&["perm", "app", "grant", "user", &me, "read", "autostart"])
            .status
            .success());
        let list3 = mgr.run(&["perm", "app"]);
        assert!(String::from_utf8_lossy(&list3.stdout).contains(&format!("user:{me}:r--")));
        assert!(mgr
            .run(&["perm", "app", "revoke", "user", &me, "read", "autostart"])
            .status
            .success());
    }

    // Non-root user cannot grant permission they don't hold.
    let uid_out = Command::new("id").arg("-u").output().unwrap();
    let is_root = String::from_utf8_lossy(&uid_out.stdout).trim() == "0";
    if !is_root {
        assert!(mgr.run(&["perm", "app", "revoke", "owner", "write", "retry"]).status.success());
        let denied = mgr.run(&["perm", "app", "grant", "group", "write", "retry"]);
        assert!(!denied.status.success());
        assert!(
            String::from_utf8_lossy(&denied.stderr).contains("do not have write access to 'retry'")
        );
    }
}

#[test]
fn user_namespace_root_manager_works() {
    let probe = Command::new("unshare")
        .args(["--user", "--map-root-user", "true"])
        .output();
    if !matches!(probe, Ok(o) if o.status.success()) {
        eprintln!("skipping user namespace test: unshare --user --map-root-user unavailable");
        return;
    }

    let mgr = TestManager::new_unstarted("userns");
    let script = format!(
        "set -e\n\
         export KIOSKSES_SOCKET='{sock}'\n\
         export KIOSKSES_SESSIONS_DIR='{sdir}'\n\
         '{bin}' manager &\n\
         MPID=$!\n\
         trap 'kill -TERM $MPID 2>/dev/null || true; wait $MPID 2>/dev/null || true' EXIT\n\
         for i in $(seq 1 60); do\n\
           '{bin}' list >/dev/null 2>&1 && break\n\
           sleep 0.05\n\
         done\n\
         '{bin}' open ns-app\n\
         '{bin}' perm ns-app revoke owner write permissions\n\
         '{bin}' perm ns-app grant group read autostart\n\
         '{bin}' perm ns-app grant owner write permissions\n\
         '{bin}' send ns-app \"exec sh -c 'echo NS_MGR_UID=$(id -u)'\"\n\
         for i in $(seq 1 60); do\n\
           grep -q 'NS_MGR_UID=0' '{sdir}/ns-app/stdout.log' 2>/dev/null && break\n\
           sleep 0.05\n\
         done\n\
         grep -q 'NS_MGR_UID=0' '{sdir}/ns-app/stdout.log'\n\
         '{bin}' close ns-app\n",
        bin = bin(),
        sock = mgr.socket.display(),
        sdir = mgr.sessions_dir.display(),
    );

    let out = Command::new("unshare")
        .args(["--user", "--map-root-user", "sh", "-c", &script])
        .output()
        .unwrap();

    assert!(
        out.status.success(),
        "userns manager test failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn workdir_setting_persists_and_applies_to_exec() {
    let mut mgr = TestManager::new_unstarted("workdir");
    mgr.start();

    let target_dir = mgr.root.join("custom workdir");
    fs::create_dir_all(&target_dir).unwrap();
    let target_str = target_dir.to_string_lossy().into_owned();

    assert!(mgr.run(&["open", "wd"]).status.success());

    // Default status shows workdir=(default).
    let status = mgr.run(&["status", "wd"]);
    let st = String::from_utf8_lossy(&status.stdout);
    assert!(st.contains("workdir=(default)"), "unexpected status:\n{st}");

    // Relative and non-existent paths are rejected.
    assert!(!mgr.run(&["workdir", "wd", "relative/path"]).status.success());
    let missing = mgr.root.join("does-not-exist");
    assert!(!mgr
        .run(&["workdir", "wd", &missing.to_string_lossy()])
        .status
        .success());

    // Setting a valid absolute directory (including spaces) persists and applies.
    let set = mgr.run(&["workdir", "wd", &target_str]);
    assert!(
        set.status.success(),
        "workdir set failed: {}",
        String::from_utf8_lossy(&set.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&set.stdout).trim(),
        format!("workdir={target_str}")
    );

    let wd_file = fs::read_to_string(mgr.session_dir("wd").join("workdir.txt")).unwrap();
    assert_eq!(wd_file.trim(), target_str);

    // perm supports workdir target.
    assert!(mgr
        .run(&["perm", "wd", "grant", "group", "read", "workdir"])
        .status
        .success());
    let perms = mgr.run(&["perm", "wd"]);
    assert!(String::from_utf8_lossy(&perms.stdout).contains("workdir     : rw-r-----"));

    // Spawned process runs in the configured directory.
    assert!(mgr
        .run(&["send", "wd", "exec sh -c 'echo CWD=$(pwd)'"])
        .status
        .success());
    wait_for_stdout_contains(
        &mgr.session_dir("wd"),
        &format!("CWD={target_str}"),
        Duration::from_secs(3),
    );
    wait_for_status_code(&mgr, "wd", 1, Duration::from_secs(3));

    // Resetting via BIOS and CLI works.
    assert!(mgr
        .run(&["send", "wd", "workdir default"])
        .status
        .success());
    let show = mgr.run(&["workdir", "wd"]);
    assert_eq!(
        String::from_utf8_lossy(&show.stdout).trim(),
        "workdir=(default)"
    );
}
