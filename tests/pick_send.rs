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

/// A service running one idle session. The service is torn down
/// before its files are removed.
struct LiveSession {
    service: ServiceGuard,
    root: TempDir,
    id: String,
}

impl LiveSession {
    fn start(tag: &str, role: Option<&str>) -> Self {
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
            ])
            .args(role.into_iter().flat_map(|role| ["--role", role]))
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

    fn pick(&self) -> PtySession {
        let mut command = Command::new(&self.service.exe);
        command
            .args(["pick", "--control"])
            .arg(&self.service.control)
            .env_clear()
            .env("BATON_HOME", &self.service.home)
            .env("TERM", "xterm-256color");
        PtySession::spawn(command, 110, 24)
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
    let session = LiveSession::start("killed-session", Some("reviewer"));
    let mut picker = session.pick();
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
    let mut session = LiveSession::start("send-integration", Some("reviewer"));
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

#[test]
fn role_less_session_receives_a_message_and_shows_the_exchange() {
    let session = LiveSession::start("role-less-send", None);
    let mut picker = session.pick();
    // The end of the label, which is what a long path keeps.
    let label = format!("role-less-send-{}", std::process::id());
    picker.wait_for("live session", |screen| {
        let row = screen_rows(screen).swap_remove(3);
        if row.starts_with("> [idle  ] ") && row.contains(&format!("{label} ")) {
            Ok(())
        } else {
            Err(format!("no idle session called {label}: {row:?}"))
        }
    });
    picker.send("\rmhello there\r");
    picker.wait_for("request and reply", |screen| {
        let rows = screen_rows(screen);
        let shown = |start: &str| rows.iter().any(|row| row.starts_with(start));
        if shown("status: sent ") && shown("  > hello there") && shown("  < stub reply") {
            Ok(())
        } else {
            Err("the exchange is not in the tail".to_string())
        }
    });
    picker.send("q");
    assert!(picker.wait_for_exit().success(), "picker failed");

    let captured = fs::read_to_string(session.root.path.join("received-body"));
    assert_eq!(captured.expect("stub captured the body"), "hello there");
    let requests = fs::read_dir(session.root.path.join("inbox/done"))
        .expect("list done requests")
        .map(|entry| fs::read(entry.expect("done entry").path()).expect("read request"))
        .collect::<Vec<_>>();
    assert_eq!(requests.len(), 1);
    let request: serde_json::Value = serde_json::from_slice(&requests[0]).expect("request is JSON");
    assert_eq!(request["from"], "operator");
    assert_eq!(request["origin"], "operator");
}

#[test]
fn pasted_lines_are_one_message_that_only_enter_sends() {
    let session = LiveSession::start("paste-send", Some("reviewer"));
    let mut picker = session.pick();
    picker.wait_for("live session", |screen| {
        if screen_rows(screen)[3].starts_with("> [idle  ] reviewer ") {
            Ok(())
        } else {
            Err("the session is not idle".to_string())
        }
    });
    let count = |child: &str| {
        let dir = session.root.path.join("inbox").join(child);
        fs::read_dir(dir).map_or(0, |entries| entries.count())
    };
    picker.send("\rm");
    picker.send("\u{1b}[200~Please do not deploy:\rmain is broken\rquestions first\u{1b}[201~");
    picker.wait_for("pasted lines", |screen| {
        let rows = screen_rows(screen);
        let shown = rows[3..6].iter().map(|row| row.trim_end());
        if shown.eq([
            "message: Please do not deploy:",
            "main is broken",
            "questions first",
        ]) {
            Ok(())
        } else {
            Err("the prompt does not show the three lines".to_string())
        }
    });
    // Many polls of the session, so a message would have been taken by now.
    thread::sleep(Duration::from_millis(300));
    let sent = ["pending", "claimed", "done"].map(count);
    assert_eq!(sent, [0; 3], "the paste sent a message");

    picker.send("\r");
    picker.wait_for("reply", |screen| {
        let rows = screen_rows(screen);
        if rows.iter().any(|row| row.starts_with("  < stub reply")) {
            Ok(())
        } else {
            Err("no reply in the tail".to_string())
        }
    });
    let sent = ["pending", "claimed", "done"].map(count);
    assert_eq!(sent, [0, 0, 1], "not exactly one message");
    let captured = fs::read_to_string(session.root.path.join("received-body"));
    assert_eq!(
        captured.expect("stub captured the body"),
        "Please do not deploy:\nmain is broken\nquestions first"
    );
    picker.send("q");
    assert!(picker.wait_for_exit().success(), "picker failed");
}

#[test]
fn tail_follows_the_transcript_of_the_running_turn() {
    let session = LiveSession::start("transcript", None);
    let root = &session.root.path;
    // Each message is the name of a turn: the agent logs to `<turn>.jsonl`, adds
    // a line when `<turn>.more` appears, and replies when `<turn>.end` does.
    let stub = r#"#!/bin/sh
set -eu
turn="$(dirname "$BATON_PICK_CAPTURE")/$(cat)"
say() {
    printf '{"message":{"role":"assistant","content":[{"type":"text","text":"%s %s"}]}}\n' "${turn##*/}" "$1" >>"$turn.jsonl"
}
say 'started'
echo "$turn.jsonl" >"$BATON_TRANSCRIPT_FILE"
while [ ! -e "$turn.more" ]; do sleep 0.05; done
say 'still working'
while [ ! -e "$turn.end" ]; do sleep 0.05; done
printf 'reply of %s' "${turn##*/}"
"#;
    fs::write(root.join("participant-stub"), stub).expect("replace the stub");

    let mut picker = session.pick();
    picker.wait_for("live session", |screen| {
        if screen_rows(screen)[3].starts_with("> [idle  ] ") {
            Ok(())
        } else {
            Err("the session is not idle".to_string())
        }
    });
    picker.send("\r");
    for turn in ["one", "two"] {
        // The rows below the request of this turn, without the service's stderr.
        let request = format!("  > {turn}");
        let wait = |picker: &mut PtySession, expected: &[&str]| {
            picker.wait_for(&format!("{turn}: {expected:?}"), |screen| {
                let rows = screen_rows(screen);
                let shown = rows
                    .iter()
                    .map(|row| row.trim_end())
                    .skip_while(|row| *row != request)
                    .skip(1)
                    .take_while(|row| !row.starts_with("[service stderr: "))
                    .filter(|row| !row.is_empty())
                    .collect::<Vec<_>>();
                let matches = shown.len() == expected.len()
                    && shown
                        .iter()
                        .zip(expected)
                        .all(|(row, start)| row.starts_with(start));
                if matches {
                    Ok(())
                } else {
                    Err(format!("the tail shows {shown:?}"))
                }
            });
        };
        let header = format!("[agent transcript: {}", root.join(turn).display());
        let header = header.chars().take(100).collect::<String>();
        let started = format!("  {turn} started");
        let working = format!("  {turn} still working");
        picker.send(&format!("m{turn}\r"));
        wait(&mut picker, &[&header, &started]);
        fs::write(root.join(format!("{turn}.more")), "").expect("let the agent go on");
        wait(&mut picker, &[&header, &started, &working]);
        fs::write(root.join(format!("{turn}.end")), "").expect("let the turn end");
        wait(&mut picker, &[&format!("  < reply of {turn}")]);
    }
    picker.send("q");
    assert!(picker.wait_for_exit().success(), "picker failed");
}
