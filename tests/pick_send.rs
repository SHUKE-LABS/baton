//! Checks `baton pick` against a real service with one live session.
#![cfg(target_os = "linux")]

mod common {
    pub mod pty;
}

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::Duration;

use common::pty::{PtySession, screen_rows};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!("baton-pick-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create picker integration root");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct ServiceGuard {
    exe: PathBuf,
    home: PathBuf,
    control: PathBuf,
    child: Option<Child>,
}

impl ServiceGuard {
    fn teardown(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        let _ = Command::new(&self.exe)
            .args([
                "service",
                "teardown",
                "--control",
                self.control.to_str().expect("utf-8 control path"),
            ])
            .env_clear()
            .env("BATON_HOME", &self.home)
            .output();
        let _ = child.wait();
    }
}

impl Drop for ServiceGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = Command::new(&self.exe)
                .args([
                    "service",
                    "teardown",
                    "--control",
                    self.control.to_str().expect("utf-8 control path"),
                ])
                .env_clear()
                .env("BATON_HOME", &self.home)
                .output();
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn write_stub(path: &Path) {
    fs::write(
        path,
        "#!/bin/sh\nset -eu\ncat > \"$BATON_PICK_CAPTURE\"\nprintf 'stub reply'\n",
    )
    .expect("write participant stub");
    let mut permissions = fs::metadata(path)
        .expect("stat participant stub")
        .permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(path, permissions).expect("make participant stub executable");
}

fn wait_for_service(exe: &Path, home: &Path, control: &Path) {
    for _ in 0..120 {
        let status = Command::new(exe)
            .args([
                "service",
                "status",
                "--control",
                control.to_str().expect("utf-8 control path"),
            ])
            .env_clear()
            .env("BATON_HOME", home)
            .output()
            .expect("run service status");
        if status.status.success()
            && serde_json::from_slice::<serde_json::Value>(&status.stdout)
                .ok()
                .is_some_and(|json| json["service_running"] == true)
        {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    panic!("service supervisor did not become live");
}

fn wait_for_live_session(exe: &Path, home: &Path, control: &Path, inbox: &Path, id: &str) {
    for _ in 0..120 {
        let status = Command::new(exe)
            .args([
                "service",
                "status",
                "--control",
                control.to_str().expect("utf-8 control path"),
            ])
            .env_clear()
            .env("BATON_HOME", home)
            .output()
            .expect("run service status");
        let mailbox = Command::new(exe)
            .args([
                "status",
                "--mailbox",
                inbox.to_str().expect("utf-8 inbox path"),
            ])
            .env_clear()
            .env("BATON_HOME", home)
            .output()
            .expect("run mailbox status");
        let service_live = serde_json::from_slice::<serde_json::Value>(&status.stdout)
            .ok()
            .and_then(|json| {
                json["sessions"]
                    .as_array()
                    .map(|sessions| sessions.to_vec())
            })
            .is_some_and(|sessions| {
                sessions
                    .iter()
                    .any(|session| session["id"] == id && session["liveness"] == "live")
            });
        let mailbox_live = serde_json::from_slice::<serde_json::Value>(&mailbox.stdout)
            .ok()
            .is_some_and(|json| json["daemon"] == "live");
        if service_live && mailbox_live {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    panic!("service session or mailbox did not become live: {id}");
}

fn wait_for_file(path: &Path) {
    for _ in 0..120 {
        if path.is_file() {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    panic!("participant did not receive a message: {}", path.display());
}

fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
}

/// A service running one idle `reviewer` session. The service is torn down
/// before its files are removed.
struct LiveSession {
    service: ServiceGuard,
    root: TempDir,
    id: String,
}

impl LiveSession {
    fn start(tag: &str) -> Self {
        let root = TempDir::new(tag);
        let exe = PathBuf::from(env!("CARGO_BIN_EXE_baton"));
        let home = root.path.join("home");
        let control = root.path.join("control");
        let inbox = root.path.join("inbox");
        let outbox = root.path.join("outbox");
        let stub = root.path.join("participant-stub");
        let captured = root.path.join("received-body");
        write_stub(&stub);

        let run = Command::new(&exe)
            .args([
                "service",
                "run",
                "--control",
                control.to_str().expect("utf-8 control path"),
            ])
            .env_clear()
            .env("BATON_HOME", &home)
            .env("BATON_PICK_CAPTURE", &captured)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn service run");
        let service = ServiceGuard {
            exe: exe.clone(),
            home: home.clone(),
            control: control.clone(),
            child: Some(run),
        };
        wait_for_service(&exe, &home, &control);

        let start = Command::new(&exe)
            .args([
                "service",
                "start",
                "--control",
                control.to_str().expect("utf-8 control path"),
                "--inbox",
                inbox.to_str().expect("utf-8 inbox path"),
                "--outbox",
                outbox.to_str().expect("utf-8 outbox path"),
                "--poll-ms",
                "20",
                "--agent-cmd",
                stub.to_str().expect("utf-8 stub path"),
                "--role",
                "reviewer",
            ])
            .env_clear()
            .env("BATON_HOME", &home)
            .env("BATON_PICK_CAPTURE", &captured)
            .output()
            .expect("start managed participant");
        assert!(
            start.status.success(),
            "service start failed: {}",
            String::from_utf8_lossy(&start.stderr)
        );
        let id = String::from_utf8_lossy(&start.stdout).trim().to_string();
        assert!(!id.is_empty(), "service start returned a session id");
        wait_for_live_session(&exe, &home, &control, &inbox, &id);
        Self { service, root, id }
    }

    fn pid(&self) -> libc::pid_t {
        let status = Command::new(&self.service.exe)
            .args(["service", "status", "--session", &self.id, "--control"])
            .arg(&self.service.control)
            .env_clear()
            .env("BATON_HOME", &self.service.home)
            .output()
            .expect("run service status");
        let json: serde_json::Value =
            serde_json::from_slice(&status.stdout).expect("service status is JSON");
        let pid = json["sessions"][0]["pid"].as_i64().expect("session pid");
        libc::pid_t::try_from(pid).expect("pid fits pid_t")
    }
}

#[test]
fn killed_session_turns_failed_without_a_key_press() {
    let session = LiveSession::start("killed-session");
    let mut command = Command::new(&session.service.exe);
    command
        .args(["pick", "--control"])
        .arg(&session.service.control)
        .env_clear()
        .env("BATON_HOME", &session.service.home)
        .env("TERM", "xterm-256color");
    let mut picker = PtySession::spawn(command, 110, 24);
    let shows = |state: &'static str| {
        move |screen: &vt100::Screen| {
            let row = screen_rows(screen).swap_remove(3);
            if row.starts_with(&format!("> [{state:<6}] reviewer ")) {
                Ok(())
            } else {
                Err(format!("the session row should be {state}: {row:?}"))
            }
        }
    };
    picker.wait_for("live session", shows("idle"));

    // SAFETY: plain syscall; the pid is this test's own session process.
    let killed = unsafe { libc::kill(session.pid(), libc::SIGKILL) };
    assert_eq!(killed, 0, "kill: {}", std::io::Error::last_os_error());
    picker.wait_for_within(Duration::from_secs(7), "dead session", shows("failed"));

    picker.send("q");
    assert!(picker.wait_for_exit().success(), "picker failed");
}

#[test]
fn picker_message_reaches_the_live_stub_participant() {
    let mut session = LiveSession::start("send-integration");
    let captured = session.root.path.join("received-body");
    let transcript = session.root.path.join("picker-transcript");

    let command = format!(
        "{} pick --control {}",
        shell_quote(&session.service.exe),
        shell_quote(&session.service.control)
    );
    let mut picker = Command::new("script")
        .args([
            "-q",
            "-E",
            "never",
            "-e",
            "-c",
            &command,
            transcript.to_str().expect("utf-8 transcript path"),
        ])
        .env_clear()
        .env("BATON_HOME", &session.service.home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn picker under a pseudo-terminal");
    let mut picker_input = picker.stdin.take().expect("picker stdin");
    let input_thread = thread::spawn(move || {
        thread::sleep(Duration::from_millis(200));
        picker_input.write_all(b"\r").expect("open picker tail");
        thread::sleep(Duration::from_millis(100));
        picker_input
            .write_all(b"mhello qjk\r")
            .expect("send picker message");
        thread::sleep(Duration::from_millis(300));
        picker_input.write_all(b"q").expect("quit picker");
    });
    let picker_output = picker.wait_with_output().expect("wait for picker");
    input_thread.join().expect("picker input thread");
    wait_for_file(&captured);
    session.service.teardown();

    assert!(
        picker_output.status.success(),
        "picker failed: stdout={} stderr={}",
        String::from_utf8_lossy(&picker_output.stdout),
        String::from_utf8_lossy(&picker_output.stderr)
    );
    assert_eq!(
        fs::read_to_string(&captured).expect("stub captured the next turn body"),
        "hello qjk"
    );
}
