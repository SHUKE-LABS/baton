//! An agent timeout ends the agent's whole process tree (#428).
//!
//! The agent, its child and its grandchild are this test binary re-executed
//! through [`fixture_process`], so one fixture runs on every platform without a
//! shell.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use std::{env, fs, process, thread};

use baton::message::{MessageEnvelope, MessageKind};

const DIR_ENV: &str = "BATON_TREE_DIR";
const ROLE_ENV: &str = "BATON_TREE_ROLE";
const TREE: [&str; 3] = ["agent", "child", "grandchild"];
/// How long after its start a child or grandchild writes its marker.
const MARKER_DELAY: Duration = Duration::from_secs(3);
/// Bounds the fixture's life if a test fails to end it.
const FIXTURE_LIFE: Duration = Duration::from_secs(45);
const PATIENCE: Duration = Duration::from_secs(20);

/// Not a test of its own: a no-op unless a test below runs it as a member of
/// the agent's process tree. The agent answers any body but `hang`.
#[test]
fn fixture_process() {
    let Some(dir) = env::var_os(DIR_ENV).map(PathBuf::from) else {
        return;
    };
    let role = env::var(ROLE_ENV).unwrap_or_else(|_| "agent".to_string());
    if role == "agent" {
        let mut body = String::new();
        std::io::stdin()
            .read_to_string(&mut body)
            .expect("read request body");
        if body != "hang" {
            println!("answered: {body}");
            process::exit(0);
        }
    }
    let next = TREE.iter().skip_while(|name| **name != role).nth(1);
    let child = next.map(|next| {
        Command::new(env::current_exe().expect("own path"))
            .args(["--exact", "fixture_process", "--nocapture"])
            .env(ROLE_ENV, next)
            .stdin(Stdio::null())
            .spawn()
            .expect("spawn descendant")
    });
    live(&dir, &role);
    if let Some(mut child) = child {
        let _ = child.wait();
    }
    process::exit(0);
}

/// Records the PID, then grows a heartbeat file, and writes the marker once
/// [`MARKER_DELAY`] has passed.
fn live(dir: &Path, role: &str) {
    let started = Instant::now();
    let staged = dir.join(format!("{role}.pid.tmp"));
    fs::write(&staged, process::id().to_string()).expect("write pid");
    fs::rename(&staged, dir.join(format!("{role}.pid"))).expect("publish pid");
    let mut beats = String::new();
    while started.elapsed() < FIXTURE_LIFE {
        beats.push('.');
        fs::write(dir.join(format!("{role}.beat")), &beats).expect("write heartbeat");
        if started.elapsed() >= MARKER_DELAY {
            fs::write(dir.join(format!("{role}.marker")), "").expect("write marker");
        }
        thread::sleep(Duration::from_millis(50));
    }
}

/// A test's directory and the Baton process it runs; both go away on drop.
struct Fixture {
    root: PathBuf,
    baton: Child,
    control: Option<PathBuf>,
}

impl Fixture {
    /// Starts `baton <args>`; `args` receives the fixture's root.
    fn start(tag: &str, args: impl FnOnce(&Path) -> Vec<String>) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock after epoch")
            .as_nanos();
        let root = env::temp_dir().join(format!("baton-{tag}-{}-{nanos}", process::id()));
        fs::create_dir_all(&root).expect("create test root");
        let stderr = fs::File::create(root.join("stderr")).expect("create stderr capture");
        let baton = Command::new(env!("CARGO_BIN_EXE_baton"))
            .args(args(&root))
            .env(DIR_ENV, &root)
            .env_remove("BATON_EVENT_LOG")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(stderr)
            .spawn()
            .expect("spawn baton");
        Self {
            root,
            baton,
            control: None,
        }
    }

    fn send(&self, id: &str, body: &str) {
        let request = MessageEnvelope::new(
            id,
            "conv-tree",
            "boss",
            "worker",
            MessageKind::Request,
            body,
            1_700_000_000_000,
        );
        baton::mailbox::deliver_to(self.root.join("inbox"), &request).expect("deliver request");
    }

    fn wait_for(&self, what: &str, mut ready: impl FnMut() -> bool) {
        let deadline = Instant::now() + PATIENCE;
        while !ready() {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}; stderr: {}",
                fs::read_to_string(self.root.join("stderr")).unwrap_or_default()
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// Waits until the reply to `id` is visible, and returns it.
    fn reply(&self, id: &str) -> serde_json::Value {
        let path = self.root.join("outbox").join(format!("{id}.json"));
        self.wait_for(&format!("the reply to {id}"), || path.is_file());
        serde_json::from_slice(&fs::read(path).expect("read reply")).expect("reply is JSON")
    }

    fn pid(&self, role: &str) -> u32 {
        fs::read_to_string(self.root.join(format!("{role}.pid")))
            .unwrap_or_else(|err| panic!("{role} did not start within the turn: {err}"))
            .parse()
            .expect("pid is a number")
    }

    fn beats(&self) -> Vec<u64> {
        TREE.iter()
            .map(|role| {
                fs::metadata(self.root.join(format!("{role}.beat"))).map_or(0, |meta| meta.len())
            })
            .collect()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(control) = &self.control {
            let _ = run_baton(&["service", "teardown", "--force", "--control", path(control)]);
        }
        let _ = self.baton.kill();
        let _ = self.baton.wait();
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn path(path: &Path) -> &str {
    path.to_str().expect("test path is UTF-8")
}

fn run_baton(args: &[&str]) -> process::Output {
    Command::new(env!("CARGO_BIN_EXE_baton"))
        .args(args)
        .output()
        .expect("run baton")
}

/// The flags shared by `serve` and `service start`.
fn serve_args(root: &Path, timeout_ms: &str) -> Vec<String> {
    let exe = env::current_exe().expect("own path");
    [
        "--inbox",
        path(&root.join("inbox")),
        "--outbox",
        path(&root.join("outbox")),
        "--poll-ms",
        "10",
        "--agent-timeout-ms",
        timeout_ms,
        "--agent-cmd",
        path(&exe),
        "--agent-arg",
        "--exact",
        "--agent-arg",
        "fixture_process",
        "--agent-arg",
        "--nocapture",
    ]
    .map(String::from)
    .to_vec()
}

/// Whether `pid` has left the process table; a zombie has not.
#[cfg(unix)]
fn is_gone(pid: u32) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    let result = unsafe { libc::kill(pid as libc::pid_t, 0) };
    result != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

/// Whether `pid` no longer runs.
#[cfg(windows)]
fn is_gone(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, FALSE, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };
    // SAFETY: the access mask only permits waiting on the process.
    let process = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, FALSE, pid) };
    if process == 0 {
        return true;
    }
    // SAFETY: `process` is the live handle opened above, closed exactly once.
    unsafe {
        let exited = WaitForSingleObject(process, 0) == WAIT_OBJECT_0;
        CloseHandle(process);
        exited
    }
}

#[test]
fn timeout_ends_the_agent_tree_before_the_reply() {
    let mut fixture = Fixture::start("agent-timeout", |root| {
        let mut args = vec!["serve".to_string()];
        args.extend(serve_args(root, "1500"));
        args
    });

    fixture.send("m-hang", "hang");
    let reply = fixture.reply("m-hang");
    let alive: Vec<_> = TREE
        .into_iter()
        .filter(|role| !is_gone(fixture.pid(role)))
        .collect();
    assert!(
        alive.is_empty(),
        "still present when the timeout reply appeared: {alive:?}"
    );
    assert_eq!(reply["kind"], "error");
    let body = reply["body"].as_str().expect("body");
    assert!(body.contains("timeout"), "body names the timeout: {body}");

    // Every descendant started before the reply, so its marker is due by now.
    thread::sleep(MARKER_DELAY + Duration::from_millis(500));
    for role in TREE {
        assert!(
            !fixture.root.join(format!("{role}.marker")).exists(),
            "{role} outlived the timeout"
        );
    }

    fixture.send("m-next", "again");
    let reply = fixture.reply("m-next");
    assert_eq!(reply["kind"], "response", "{reply}");
    let body = reply["body"].as_str().expect("body");
    assert!(body.contains("answered: again"), "{body}");
    assert!(
        fixture.baton.try_wait().expect("poll serve").is_none(),
        "the same serve process answered"
    );
}

/// The kill on timeout must not cost `service stop --force` its reach. The
/// tree is watched through its heartbeats because the PIDs it records are
/// local to the session's PID namespace where one is available.
#[test]
fn forced_service_stop_ends_the_agent_tree() {
    let mut fixture = Fixture::start("agent-force-stop", |root| {
        ["service", "run", "--control", path(&root.join("control"))]
            .map(String::from)
            .to_vec()
    });
    let control = fixture.root.join("control");
    fixture.control = Some(control.clone());
    fixture.wait_for("the service", || {
        let status = run_baton(&["service", "status", "--control", path(&control)]);
        String::from_utf8_lossy(&status.stdout).contains("\"service_running\":true")
    });

    let args = serve_args(&fixture.root, "0");
    let mut start = vec!["service", "start", "--control", path(&control)];
    start.extend(args.iter().map(String::as_str));
    let start = run_baton(&start);
    assert!(
        start.status.success(),
        "service start: {}",
        String::from_utf8_lossy(&start.stderr)
    );
    let session = String::from_utf8_lossy(&start.stdout).trim().to_string();

    fixture.send("m-hang", "hang");
    fixture.wait_for("the agent tree", || {
        fixture.beats().iter().all(|&beats| beats > 0)
    });
    let stop = run_baton(&[
        "service",
        "stop",
        "--control",
        path(&control),
        "--session",
        &session,
        "--force",
    ]);
    assert!(
        stop.status.success(),
        "service stop: {}",
        String::from_utf8_lossy(&stop.stderr)
    );
    fixture.wait_for("the agent tree to go quiet", || {
        let before = fixture.beats();
        thread::sleep(Duration::from_secs(1));
        fixture.beats() == before
    });
}
