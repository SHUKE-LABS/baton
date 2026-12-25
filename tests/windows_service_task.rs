#![cfg(windows)]

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use windows_sys::Win32::Foundation::{CloseHandle, FALSE, FILETIME, WAIT_OBJECT_0};
use windows_sys::Win32::System::JobObjects::{
    JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JobObjectBasicAccountingInformation, OpenJobObjectW,
    QueryInformationJobObject,
};
use windows_sys::Win32::System::SystemServices::JOB_OBJECT_QUERY;
use windows_sys::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    WaitForSingleObject,
};

fn baton(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_baton"))
        .args(args)
        .output()
        .expect("run baton")
}

fn wait_for_service(control: &str) {
    for _ in 0..100 {
        let output = baton(&["service", "status", "--control", control]);
        if output.status.success()
            && String::from_utf8_lossy(&output.stdout).contains("\"service_running\":true")
        {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    panic!("Windows baton service did not acquire its control lock");
}

/// Numbers temporary paths and supervisor stderr files.
static NAME_SEQ: AtomicU32 = AtomicU32::new(0);

/// A temporary path that no other call returns. The clock alone does not
/// ensure that: tests that start together can read the same time.
fn fresh_temp_path(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock before epoch")
        .as_nanos();
    std::env::temp_dir().join(format!(
        "{name}-{}-{nanos}-{}",
        std::process::id(),
        NAME_SEQ.fetch_add(1, Ordering::Relaxed)
    ))
}

/// Which test used which service root, and when: `(root, event)` in order.
static ROOT_EVENTS: Mutex<Vec<(PathBuf, String)>> = Mutex::new(Vec::new());

fn epoch_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock before epoch")
        .as_millis()
}

fn note_root_event(root: &Path, event: &str) {
    let test = thread::current().name().unwrap_or("unnamed").to_string();
    ROOT_EVENTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push((
            root.to_path_buf(),
            format!("{} {test}: {event}", epoch_ms()),
        ));
}

struct ServiceGuard {
    root: PathBuf,
    control: PathBuf,
    /// Supervisor stderr files. Kept outside `root` so that nothing which
    /// removes the root can remove the evidence of it.
    diagnostics: PathBuf,
    run: Option<Child>,
}

impl ServiceGuard {
    /// A `baton service run` command on this guard's control directory, with
    /// its stderr captured in a file of its own.
    fn supervisor(&self) -> Command {
        let sequence = NAME_SEQ.fetch_add(1, Ordering::Relaxed);
        let stderr = self
            .diagnostics
            .join(format!("supervisor-{sequence:04}.stderr"));
        let mut command = Command::new(env!("CARGO_BIN_EXE_baton"));
        command.args(["service", "run", "--control"]);
        command.arg(&self.control);
        command.stdout(Stdio::null());
        command.stderr(File::create(&stderr).expect("create supervisor stderr file"));
        command
    }

    /// What is known about `task_id`, for the panic message of a wait that
    /// gave up. Dropping the guard then adds [`Self::describe_service`].
    fn describe_task(&self, task_id: &str) -> String {
        let mut report = String::new();
        let record_path = self.control.join("tasks").join(format!("{task_id}.json"));
        match fs::read_to_string(&record_path) {
            Ok(raw) => {
                report.push_str(&format!("task record: {raw}\n"));
                match serde_json::from_str::<serde_json::Value>(&raw) {
                    Ok(record) => {
                        let pid = record["pid"].as_u64().unwrap_or_default() as u32;
                        report.push_str(&format!(
                            "recorded pid {pid}: {}\nrecorded job: {}\n",
                            describe_pid(pid, record["started_at"].as_str()),
                            describe_job(record["job"].as_str()),
                        ));
                    }
                    Err(err) => report.push_str(&format!("task record is not JSON: {err}\n")),
                }
            }
            Err(err) => report.push_str(&format!("task record {record_path:?}: {err}\n")),
        }
        report
    }

    /// Who used this guard's service root, what is left in its control
    /// directory, and what its supervisors wrote to stderr.
    fn describe_service(&self) -> String {
        let mut report = format!("tests on service root {}:\n", self.root.display());
        for (_, event) in ROOT_EVENTS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .filter(|(root, _)| *root == self.root)
        {
            report.push_str(&format!("  {event}\n"));
        }
        report.push_str("control directory:\n");
        list_files(&self.control, &mut report);
        for path in sorted_entries(&self.diagnostics).unwrap_or_default() {
            report.push_str(&format!(
                "{}:\n{}\n",
                path.file_name().unwrap_or_default().to_string_lossy(),
                fs::read_to_string(&path).unwrap_or_else(|err| format!("unreadable: {err}")),
            ));
        }
        report
    }
}

fn sorted_entries(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut paths = fs::read_dir(dir)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    paths.sort();
    Ok(paths)
}

fn list_files(dir: &Path, report: &mut String) {
    match sorted_entries(dir) {
        Ok(paths) => {
            for path in paths {
                if path.is_dir() {
                    list_files(&path, report);
                } else {
                    report.push_str(&format!("  {}\n", path.display()));
                }
            }
        }
        Err(err) => report.push_str(&format!("  {}: {err}\n", dir.display())),
    }
}

/// Says whether `pid` is gone, unreadable, or live, and for a live process
/// whether its creation key is the `expected` one a task record stores.
fn describe_pid(pid: u32, expected: Option<&str>) -> String {
    // SAFETY: the access mask only queries and waits on the process.
    let process = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            FALSE,
            pid,
        )
    };
    if process == 0 {
        let error = std::io::Error::last_os_error();
        // The codes the service itself takes as proof that no such PID exists.
        return match error.raw_os_error() {
            Some(2 | 3 | 87) => format!("gone ({error})"),
            _ => format!("unreadable, cannot be opened: {error}"),
        };
    }
    let zero = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
    // SAFETY: `process` is the live handle opened above.
    let has_exited = unsafe { WaitForSingleObject(process, 0) } == WAIT_OBJECT_0;
    // SAFETY: every FILETIME pointer is writable and `process` is valid.
    let read =
        unsafe { GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user) };
    let error = std::io::Error::last_os_error();
    // SAFETY: close the handle opened above exactly once.
    unsafe { CloseHandle(process) };
    if has_exited {
        return "gone (exited, but a handle keeps its PID)".to_string();
    }
    if read == FALSE {
        return format!("unreadable, creation time cannot be read: {error}");
    }
    let key = format!(
        "{:08x}{:08x}",
        created.dwHighDateTime, created.dwLowDateTime
    );
    let matches = expected == Some(key.as_str());
    format!("live, creation key {key}, recorded {expected:?}, same process: {matches}")
}

/// Says whether the named Job Object is absent, and otherwise how many
/// active processes it has.
fn describe_job(name: Option<&str>) -> String {
    let Some(name) = name else {
        return "none recorded".to_string();
    };
    let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: `wide` is a valid, NUL-terminated UTF-16 string.
    let job = unsafe { OpenJobObjectW(JOB_OBJECT_QUERY, FALSE, wide.as_ptr()) };
    if job == 0 {
        let error = std::io::Error::last_os_error();
        return match error.raw_os_error() {
            Some(2 | 3) => format!("{name} is absent ({error})"),
            _ => format!("{name} cannot be opened: {error}"),
        };
    }
    let mut info = std::mem::MaybeUninit::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>::zeroed();
    // SAFETY: `info` is writable storage of the exact structure requested.
    let read = unsafe {
        QueryInformationJobObject(
            job,
            JobObjectBasicAccountingInformation,
            info.as_mut_ptr().cast(),
            std::mem::size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
            std::ptr::null_mut(),
        )
    };
    let error = std::io::Error::last_os_error();
    // SAFETY: close the handle opened above exactly once.
    unsafe { CloseHandle(job) };
    if read == FALSE {
        return format!("{name} cannot be queried: {error}");
    }
    // SAFETY: zeroed storage, filled in by the successful query.
    let active = unsafe { info.assume_init() }.ActiveProcesses;
    format!("{name} has {active} active processes")
}

impl Drop for ServiceGuard {
    fn drop(&mut self) {
        if thread::panicking() {
            eprintln!("{}", self.describe_service());
        }
        note_root_event(&self.root, "teardown begins");
        let control = self.control.to_string_lossy().into_owned();
        let _ = baton(&["service", "teardown", "--control", &control, "--force"]);
        if let Some(mut run) = self.run.take() {
            let _ = run.kill();
            let _ = run.wait();
        }
        let _ = fs::remove_dir_all(&self.root);
        let _ = fs::remove_dir_all(&self.diagnostics);
    }
}

fn start_service() -> ServiceGuard {
    start_service_with_env(None)
}

fn start_service_with_env(environment: Option<(&str, &PathBuf)>) -> ServiceGuard {
    let root = fresh_temp_path("baton-windows-service");
    let control = root.join("control");
    // Fails if the directory exists, so two tests can never share a root.
    fs::create_dir(&root).expect("create Windows service test root");
    note_root_event(&root, "service starts");
    let diagnostics = fresh_temp_path("baton-windows-service-diagnostics");
    fs::create_dir(&diagnostics).expect("create Windows service diagnostics directory");
    let mut guard = ServiceGuard {
        root,
        control,
        diagnostics,
        run: None,
    };
    let mut run = guard.supervisor();
    if let Some((name, value)) = environment {
        run.env(name, value);
    }
    guard.run = Some(run.spawn().expect("spawn Windows baton service"));
    wait_for_service(guard.control.to_str().unwrap());
    guard
}

fn wait_for_task_record<F>(control: &Path, matches: F) -> (PathBuf, serde_json::Value)
where
    F: Fn(&serde_json::Value) -> bool,
{
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(entries) = fs::read_dir(control.join("tasks")) {
            for path in entries
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("json"))
            {
                let Ok(data) = fs::read(&path) else { continue };
                let Ok(record) = serde_json::from_slice::<serde_json::Value>(&data) else {
                    continue;
                };
                if matches(&record) {
                    return (path, record);
                }
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "matching Windows task record was not persisted"
        );
        thread::sleep(Duration::from_millis(25));
    }
}

fn task_status(control: &str) -> serde_json::Value {
    let output = baton(&["task", "status", "--control", control]);
    assert!(
        output.status.success(),
        "task status failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("task status is JSON")
}

fn wait_for_process_gone(pid: u32) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        // SAFETY: the access mask only queries and waits on the process named
        // by the durable PID. A zero handle means Windows no longer exposes
        // the test-owned process, which is the expected path after Job Object
        // termination.
        let process = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                FALSE,
                pid,
            )
        };
        if process == 0 {
            return;
        }
        // SAFETY: `process` is the live handle returned by OpenProcess.
        let exited = unsafe { WaitForSingleObject(process, 0) } == WAIT_OBJECT_0;
        // SAFETY: close the handle opened in this iteration exactly once.
        unsafe { CloseHandle(process) };
        if exited {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "Windows task process {pid} remained live after admission rollback"
        );
        thread::sleep(Duration::from_millis(25));
    }
}

fn wait_for_task_request(control: &Path) -> PathBuf {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        for directory in ["task-requests", "task-processing"] {
            if let Ok(entries) = fs::read_dir(control.join(directory))
                && let Some(path) = entries
                    .filter_map(Result::ok)
                    .map(|entry| entry.path())
                    .find(|path| path.extension().and_then(|ext| ext.to_str()) == Some("json"))
            {
                return path;
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "Windows task-start request was not written"
        );
        thread::sleep(Duration::from_millis(25));
    }
}

/// Reads and parses a u32 PID file with bounded retries. PowerShell's
/// `Set-Content` truncates before close, so a concurrent reader can hit a
/// sharing violation (os error 32) or read an empty/partial buffer while the
/// agent is still writing. Tolerate read failure and not-yet-parseable
/// content; surface the last read error in the deadline assert.
fn read_pid_bounded(path: &Path) -> u32 {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    #[allow(unused_assignments)]
    let mut last_err = String::new();
    loop {
        match fs::read_to_string(path) {
            Ok(contents) => match contents.trim().parse::<u32>() {
                Ok(pid) => return pid,
                Err(err) => last_err = format!("parse: {err}"),
            },
            Err(err) => last_err = format!("read: {err}"),
        }
        assert!(
            std::time::Instant::now() < deadline,
            "agent pid file {path:?} was not readable as a u32 within deadline (last error: {last_err})"
        );
        thread::sleep(Duration::from_millis(25));
    }
}

/// Runs `baton task start` with bounded retries while admission rejects the
/// start as not naming a live managed session. The supervisor's admission
/// gate probes session liveness once per start; on Windows a single transient
/// probe failure under parallel CI load can map to `Unresolved` and reject a
/// fresh, healthy session. The rejection fires before task-id / log-dir
/// creation, so re-issuing the command is safe.
fn start_task_bounded(control: &str, args: &[&str]) -> std::process::Output {
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        let mut cmd_args = vec!["task", "start", "--control", control];
        cmd_args.extend_from_slice(args);
        let output = baton(&cmd_args);
        if output.status.success() {
            return output;
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !stderr.contains("does not name a live managed session") {
            return output;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "task start kept reporting a dead session within deadline; last stderr: {}",
            stderr
        );
        thread::sleep(Duration::from_millis(250));
    }
}

/// Starts a live managed session the task tests can own tasks under. The
/// session's serve child stays alive polling its (empty) inbox.
fn start_session(guard: &ServiceGuard) -> String {
    let control = guard.control.to_string_lossy().into_owned();
    let inbox = guard.root.join("session-inbox");
    let outbox = guard.root.join("session-outbox");
    let start = baton(&[
        "service",
        "start",
        "--control",
        &control,
        "--inbox",
        inbox.to_str().unwrap(),
        "--outbox",
        outbox.to_str().unwrap(),
        "--agent-cmd",
        "cmd.exe",
        "--agent-arg",
        "/D",
        "--agent-arg",
        "/C",
        "--agent-arg",
        "exit 0",
    ]);
    assert!(
        start.status.success(),
        "service start failed: {}",
        String::from_utf8_lossy(&start.stderr)
    );
    let session = String::from_utf8_lossy(&start.stdout).trim().to_string();
    assert!(!session.is_empty(), "service start returned a session id");
    session
}

/// Issue #464: a session that dies at startup, or whose inbox is already
/// served, fails the start and leaves no session behind.
#[test]
fn windows_service_start_reports_startup_failures() {
    let guard = start_service();
    let control = guard.control.to_str().unwrap();
    let start = |inbox: &Path, extra: &[&str]| {
        let outbox = guard.root.join("session-outbox");
        let mut args = vec!["service", "start", "--control", control];
        args.extend(["--inbox", inbox.to_str().unwrap()]);
        args.extend(["--outbox", outbox.to_str().unwrap()]);
        args.extend(["--agent-cmd", "cmd.exe"]);
        args.extend(extra);
        baton(&args)
    };
    let sessions = || {
        let output = baton(&["service", "status", "--control", control]);
        let status: serde_json::Value =
            serde_json::from_slice(&output.stdout).expect("service status is JSON");
        status["sessions"].clone()
    };
    let entries = || match fs::read_dir(guard.control.join("sessions")) {
        Ok(entries) => entries.count(),
        Err(_) => 0,
    };

    let missing = guard.root.join("missing.json");
    let dead = start(
        &guard.root.join("dead-inbox"),
        &["--role", "a", "--registry", missing.to_str().unwrap()],
    );
    let stderr = String::from_utf8_lossy(&dead.stderr);
    assert!(!dead.status.success(), "a dead session is not a success");
    assert!(
        stderr.contains("exited during startup (exit code: "),
        "the error holds the exit status: {stderr}"
    );
    assert_eq!(sessions(), serde_json::json!([]));
    assert_eq!(entries(), 0, "the failed start leaves no record");

    let session = start_session(&guard);
    let inbox = guard.root.join("session-inbox");
    let before = sessions();
    let entries_before = entries();
    let held = start(&inbox, &[]);
    let stderr = String::from_utf8_lossy(&held.stderr);
    assert!(!held.status.success(), "a held inbox is refused");
    assert!(
        stderr.contains("already holds the inbox") && stderr.contains(inbox.to_str().unwrap()),
        "the error names the inbox: {stderr}"
    );
    let after = sessions();
    assert_eq!(after.as_array().map(Vec::len), Some(1));
    assert_eq!(after[0]["id"], session.as_str());
    assert_eq!(after[0]["liveness"], "live");
    assert_eq!(after[0]["pid"], before[0]["pid"]);
    assert_eq!(entries(), entries_before);
}

/// Issue #477: stopping the record of a dead session leaves the live session
/// that now serves the same inbox alone. Stopping that live one still works.
#[test]
fn windows_service_stop_of_a_dead_session_spares_the_live_one_on_its_inbox() {
    let guard = start_service();
    let control = guard.control.to_str().unwrap();
    let inbox = guard.root.join("session-inbox");
    let sessions = || {
        let output = baton(&["service", "status", "--control", control]);
        let status: serde_json::Value =
            serde_json::from_slice(&output.stdout).expect("service status is JSON");
        status["sessions"].clone()
    };
    let start = || {
        let id = start_session(&guard);
        let pid = sessions()
            .as_array()
            .and_then(|sessions| sessions.iter().find(|session| session["id"] == id.as_str()))
            .and_then(|session| session["pid"].as_u64())
            .expect("status reports the session's PID") as u32;
        (id, pid)
    };
    let stop = |id: &str, extra: &[&str]| {
        let mut args = vec!["service", "stop", "--control", control, "--session", id];
        args.extend(extra);
        let stop = baton(&args);
        assert!(
            stop.status.success(),
            "service stop failed: {}",
            String::from_utf8_lossy(&stop.stderr)
        );
    };

    for (round, extra) in [&[][..], &["--force"][..]].into_iter().enumerate() {
        let (dead, dead_pid) = start();
        let kill = Command::new("taskkill")
            .args(["/F", "/PID", &dead_pid.to_string()])
            .output()
            .expect("run taskkill");
        assert!(
            kill.status.success(),
            "taskkill failed: {}",
            String::from_utf8_lossy(&kill.stderr)
        );
        wait_for_process_gone(dead_pid);

        let (live, live_pid) = start();
        stop(&dead, extra);
        assert!(
            !inbox.join("serve.stop").exists(),
            "no stop request is left in the shared inbox"
        );

        let key = format!("svc-shared-inbox-win-{round}");
        let request = baton::message::MessageEnvelope::new(
            key.as_str(),
            "conv-svc-shared-inbox-win",
            "agent-a",
            "agent-b",
            baton::message::MessageKind::Request,
            "are you still there",
            1_700_000_000_000,
        );
        baton::mailbox::deliver_to(&inbox, &request).expect("deliver to the live session");
        let answer = guard
            .root
            .join("session-outbox")
            .join(format!("{key}.json"));
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while !answer.is_file() {
            assert!(
                std::time::Instant::now() < deadline,
                "the live session still answers after the dead one is stopped"
            );
            thread::sleep(Duration::from_millis(25));
        }
        let remaining = sessions();
        assert_eq!(remaining.as_array().map(Vec::len), Some(1));
        assert_eq!(remaining[0]["id"], live.as_str());
        assert_eq!(remaining[0]["pid"], live_pid);
        assert_eq!(remaining[0]["liveness"], "live");

        stop(&live, extra);
        wait_for_process_gone(live_pid);
        assert_eq!(sessions(), serde_json::json!([]));
    }
}

/// Polls `task status` until the task leaves `running`, returning its
/// terminal state, exit code, and elapsed milliseconds. Giving up panics
/// with every status change seen and [`ServiceGuard::describe_task`].
fn wait_for_terminal_task(
    guard: &ServiceGuard,
    task_id: &str,
) -> (String, Option<i64>, Option<u64>) {
    let control = guard.control.to_str().unwrap();
    let mut last_status = String::new();
    let mut changes = String::new();
    for _ in 0..200 {
        let status = baton(&["task", "status", "--control", control, "--task", task_id]);
        let current = format!(
            "{}{}",
            String::from_utf8_lossy(&status.stdout).trim_end(),
            String::from_utf8_lossy(&status.stderr).trim_end()
        );
        if current != last_status {
            changes.push_str(&format!("  {} {current}\n", epoch_ms()));
            last_status = current;
        }
        if let Ok(json) = serde_json::from_slice::<serde_json::Value>(&status.stdout) {
            let state = json["tasks"][0]["state"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            // An empty state means the record was not listed on this read
            // (e.g. mid-rewrite by the supervisor), not that it is terminal.
            if !state.is_empty() && state != "running" {
                return (
                    state,
                    json["tasks"][0]["exit_code"].as_i64(),
                    json["tasks"][0]["elapsed_ms"].as_u64(),
                );
            }
        }
        thread::sleep(Duration::from_millis(100));
    }
    panic!(
        "task {task_id} did not reach a terminal state in time; last status: {last_status}\n\
         status changes:\n{changes}{}",
        guard.describe_task(task_id)
    );
}

/// #386: `task start --env` never persists a credential value. The client
/// drops it before writing the request and names it on stderr; the task
/// inherits the variable from the service env (unset here), while empty and
/// non-credential pairs pass through to the record.
#[test]
fn windows_task_start_does_not_persist_credential_env_values() {
    const NAME: &str = "BATON_ISSUE_386_TEST_TOKEN";
    const FAKE: &str = "fake-credential-386";
    assert!(
        std::env::var_os(NAME).is_none(),
        "test env must not carry {NAME}"
    );
    let guard = start_service();
    let session = start_session(&guard);
    let control = guard.control.to_string_lossy().into_owned();
    let callback = guard.root.join("callback");
    let credential = format!("{NAME}={FAKE}");
    let probe = format!("if defined {NAME} (echo set) else (echo unset)");
    let start = baton(&[
        "task",
        "start",
        "--control",
        &control,
        "--session",
        &session,
        "--command",
        "cmd.exe",
        "--arg",
        "/D",
        "--arg",
        "/C",
        "--arg",
        &probe,
        "--env",
        "PLAIN=kept",
        "--env",
        "GH_TOKEN=",
        "--env",
        &credential,
        "--max-duration-ms",
        "60000",
        "--callback-inbox",
        callback.to_str().unwrap(),
    ]);
    let stderr = String::from_utf8_lossy(&start.stderr);
    assert!(start.status.success(), "task start failed: {stderr}");
    assert!(
        stderr.contains(NAME) && !stderr.contains(FAKE),
        "stderr names the dropped credential, never its value: {stderr}"
    );
    let task_id = String::from_utf8_lossy(&start.stdout).trim().to_string();
    let (state, _, _) = wait_for_terminal_task(&guard, &task_id);
    assert_eq!(state, "completed");

    let record: serde_json::Value = serde_json::from_slice(
        &fs::read(guard.control.join("tasks").join(format!("{task_id}.json")))
            .expect("read task record"),
    )
    .expect("task record is JSON");
    assert_eq!(
        record["spec"]["env"],
        serde_json::json!([["PLAIN", "kept"], ["GH_TOKEN", ""]])
    );
    let stdout = fs::read_to_string(record["stdout_path"].as_str().expect("stdout path"))
        .expect("read task stdout");
    assert_eq!(stdout.trim(), "unset", "task inherits the service env");
    assert_tree_lacks(&guard.control, FAKE);
}

fn assert_tree_lacks(root: &Path, needle: &str) {
    for entry in fs::read_dir(root).expect("read control dir") {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            assert_tree_lacks(&path, needle);
        } else if let Ok(data) = fs::read_to_string(&path) {
            assert!(
                !data.contains(needle),
                "{path:?} persists a credential value"
            );
        }
    }
}

#[test]
fn windows_task_job_owns_and_terminates_command_tree() {
    let guard = start_service();
    let control = guard.control.to_string_lossy().into_owned();
    let inbox = guard.root.join("session-inbox");
    let outbox = guard.root.join("session-outbox");
    let callback = guard.root.join("callback");
    let start = baton(&[
        "service",
        "start",
        "--control",
        &control,
        "--inbox",
        inbox.to_str().unwrap(),
        "--outbox",
        outbox.to_str().unwrap(),
        "--agent-cmd",
        "cmd.exe",
        "--agent-arg",
        "/D",
        "--agent-arg",
        "/C",
        "--agent-arg",
        "exit 0",
    ]);
    assert!(
        start.status.success(),
        "service start failed: {}",
        String::from_utf8_lossy(&start.stderr)
    );
    let session = String::from_utf8_lossy(&start.stdout).trim().to_string();
    assert!(!session.is_empty(), "service start returned a session id");

    let task = baton(&[
        "task",
        "start",
        "--control",
        &control,
        "--session",
        &session,
        "--command",
        "cmd.exe",
        "--arg",
        "/D",
        "--arg",
        "/C",
        "--arg",
        "ping -n 60 127.0.0.1 > NUL",
        "--max-duration-ms",
        "60000",
        "--callback-inbox",
        callback.to_str().unwrap(),
    ]);
    assert!(
        task.status.success(),
        "task start failed: {}",
        String::from_utf8_lossy(&task.stderr)
    );
    let task_id = String::from_utf8_lossy(&task.stdout).trim().to_string();
    assert!(!task_id.is_empty(), "task start returned a task id");

    let mut running = false;
    for _ in 0..100 {
        let status = baton(&["task", "status", "--control", &control, "--task", &task_id]);
        if let Ok(json) = serde_json::from_slice::<serde_json::Value>(&status.stdout)
            && json["tasks"][0]["state"] == "running"
        {
            running = true;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(running, "suspended task was not admitted as running");

    let cancel = baton(&["task", "cancel", "--control", &control, "--task", &task_id]);
    assert!(
        cancel.status.success(),
        "task cancel failed: {}",
        String::from_utf8_lossy(&cancel.stderr)
    );
    for _ in 0..100 {
        let status = baton(&["task", "status", "--control", &control, "--task", &task_id]);
        if let Ok(json) = serde_json::from_slice::<serde_json::Value>(&status.stdout)
            && json["tasks"][0]["state"] != "running"
        {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    panic!("Windows Job Object did not terminate the task command tree");
}

/// A restarted supervisor must retain control of a task whose process
/// creation key still matches even though the original supervisor no longer
/// owns its Job Object handle. Cancellation uses the re-adopted Job Object
/// when the inherited task handle kept it named; timeout remains effective
/// through the same rehydrated PID tracker.
#[test]
fn windows_rehydrated_tasks_remain_live_and_controllable() {
    let mut guard = start_service();
    let session = start_session(&guard);
    let control = guard.control.to_string_lossy().into_owned();
    let callback = guard.root.join("callback");
    let command = "cmd.exe";

    let cancel_task = start_task_bounded(
        &control,
        &[
            "--session",
            &session,
            "--command",
            command,
            "--arg",
            "/D",
            "--arg",
            "/C",
            "--arg",
            "ping -n 60 127.0.0.1 > NUL",
            "--max-duration-ms",
            "60000",
            "--callback-inbox",
            callback.to_str().unwrap(),
        ],
    );
    assert!(
        cancel_task.status.success(),
        "cancel task start failed: {}",
        String::from_utf8_lossy(&cancel_task.stderr)
    );
    let cancel_task_id = String::from_utf8_lossy(&cancel_task.stdout)
        .trim()
        .to_string();
    assert!(!cancel_task_id.is_empty(), "cancel task returned an id");

    let timeout_task = start_task_bounded(
        &control,
        &[
            "--session",
            &session,
            "--command",
            command,
            "--arg",
            "/D",
            "--arg",
            "/C",
            "--arg",
            "ping -n 60 127.0.0.1 > NUL",
            "--max-duration-ms",
            "1000",
            "--callback-inbox",
            callback.to_str().unwrap(),
        ],
    );
    assert!(
        timeout_task.status.success(),
        "timeout task start failed: {}",
        String::from_utf8_lossy(&timeout_task.stderr)
    );
    let timeout_task_id = String::from_utf8_lossy(&timeout_task.stdout)
        .trim()
        .to_string();
    assert!(!timeout_task_id.is_empty(), "timeout task returned an id");

    for task_id in [&cancel_task_id, &timeout_task_id] {
        let mut running = false;
        for _ in 0..100 {
            let status = baton(&["task", "status", "--control", &control, "--task", task_id]);
            if let Ok(json) = serde_json::from_slice::<serde_json::Value>(&status.stdout)
                && json["tasks"][0]["state"] == "running"
            {
                running = true;
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        assert!(running, "task {task_id} was not running before restart");
    }

    let mut old_run = guard.run.take().expect("initial service supervisor");
    old_run.kill().expect("kill initial service supervisor");
    let old_status = old_run.wait().expect("initial service supervisor exits");
    assert!(!old_status.success(), "initial supervisor was interrupted");

    let mut restarted = guard.supervisor();
    guard.run = Some(
        restarted
            .spawn()
            .expect("spawn restarted service supervisor"),
    );
    wait_for_service(&control);

    let status = baton(&[
        "task",
        "status",
        "--control",
        &control,
        "--task",
        &cancel_task_id,
    ]);
    let status_json: serde_json::Value =
        serde_json::from_slice(&status.stdout).expect("rehydrated task status is JSON");
    assert_eq!(status_json["tasks"][0]["state"], "running");
    assert_eq!(status_json["tasks"][0]["live"], true);
    assert_eq!(status_json["tasks"][0]["liveness"], "live");

    let cancel = baton(&[
        "task",
        "cancel",
        "--control",
        &control,
        "--task",
        &cancel_task_id,
    ]);
    assert!(
        cancel.status.success(),
        "rehydrated task cancel failed: {}",
        String::from_utf8_lossy(&cancel.stderr)
    );
    let (state, _, _) = wait_for_terminal_task(&guard, &cancel_task_id);
    assert_eq!(state, "cancelled");

    let (state, _, _) = wait_for_terminal_task(&guard, &timeout_task_id);
    assert_eq!(state, "timeout");
}

/// A direct task child may have exited and left a descendant in its Job
/// Object when the supervisor stops. The inherited Job Object handle lets a
/// restarted supervisor continue the descendant drain and reach a terminal
/// result instead of leaving the task permanently unresolved. The direct
/// child's exit code is intentionally unavailable after restart.
#[test]
fn windows_rehydrated_descendant_drain_reaches_terminal_state() {
    let mut guard = start_service();
    let session = start_session(&guard);
    let control = guard.control.to_string_lossy().into_owned();
    let callback = guard.root.join("callback");
    let task = baton(&[
        "task",
        "start",
        "--control",
        &control,
        "--session",
        &session,
        "--command",
        env!("CARGO_BIN_EXE_windows_job_probe_child"),
        "--arg",
        "--spawn-descendant",
        "--arg",
        "3000",
        "--arg",
        "0",
        "--max-duration-ms",
        "60000",
        "--callback-inbox",
        callback.to_str().unwrap(),
    ]);
    assert!(
        task.status.success(),
        "descendant task start failed: {}",
        String::from_utf8_lossy(&task.stderr)
    );
    let task_id = String::from_utf8_lossy(&task.stdout).trim().to_string();
    assert!(!task_id.is_empty(), "descendant task returned an id");

    let mut descendant_started = false;
    for _ in 0..100 {
        let status = baton(&["task", "status", "--control", &control, "--task", &task_id]);
        if let Ok(json) = serde_json::from_slice::<serde_json::Value>(&status.stdout)
            && let Some(stdout_path) = json["tasks"][0]["stdout_path"].as_str()
            && std::fs::read_to_string(stdout_path)
                .map(|stdout| !stdout.trim().is_empty())
                .unwrap_or(false)
        {
            descendant_started = true;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(descendant_started, "task descendant did not start in time");
    // Allow the service tick to reap the direct child and park on the
    // descendant before the supervisor is interrupted.
    thread::sleep(Duration::from_millis(250));

    let mut old_run = guard.run.take().expect("initial service supervisor");
    old_run.kill().expect("kill initial service supervisor");
    let old_status = old_run.wait().expect("initial service supervisor exits");
    assert!(!old_status.success(), "initial supervisor was interrupted");

    let mut restarted = guard.supervisor();
    guard.run = Some(
        restarted
            .spawn()
            .expect("spawn restarted service supervisor"),
    );
    wait_for_service(&control);

    let (state, exit_code, _) = wait_for_terminal_task(&guard, &task_id);
    assert_eq!(state, "failed");
    assert_eq!(exit_code, None);
}

/// A task whose entire process tree exits while the supervisor is down
/// must still finalize after restart. Unlike the surviving-descendant case
/// above, nothing is left running: the Job Object is fully destroyed once
/// every member process (and the last handle keeping it alive) is gone, so
/// its name no longer resolves on restart. Before the fix underlying this
/// test, that made the task permanently `running`/`unresolved`.
#[test]
fn windows_task_finished_during_downtime_finalizes_after_restart() {
    let mut guard = start_service();
    let session = start_session(&guard);
    let control = guard.control.to_string_lossy().into_owned();
    let callback = guard.root.join("callback");
    let task = baton(&[
        "task",
        "start",
        "--control",
        &control,
        "--session",
        &session,
        "--command",
        "cmd.exe",
        "--arg",
        "/D",
        "--arg",
        "/C",
        "--arg",
        "ping -n 2 127.0.0.1 > NUL",
        "--max-duration-ms",
        "60000",
        "--callback-inbox",
        callback.to_str().unwrap(),
    ]);
    assert!(
        task.status.success(),
        "short-lived task start failed: {}",
        String::from_utf8_lossy(&task.stderr)
    );
    let task_id = String::from_utf8_lossy(&task.stdout).trim().to_string();
    assert!(!task_id.is_empty(), "short-lived task returned an id");

    let mut old_run = guard.run.take().expect("initial service supervisor");
    old_run.kill().expect("kill initial service supervisor");
    let old_status = old_run.wait().expect("initial service supervisor exits");
    assert!(!old_status.success(), "initial supervisor was interrupted");

    // Let the whole tree (cmd.exe and the ping it waits on) exit while the
    // supervisor is down, so the Job Object is fully destroyed before
    // restart.
    thread::sleep(Duration::from_millis(3000));

    let mut restarted = guard.supervisor();
    guard.run = Some(
        restarted
            .spawn()
            .expect("spawn restarted service supervisor"),
    );
    wait_for_service(&control);

    let (state, exit_code, _) = wait_for_terminal_task(&guard, &task_id);
    assert_eq!(state, "failed");
    assert_eq!(exit_code, None);
}

/// Starts a task whose direct command spawns a short-lived descendant and
/// then exits `0`. The descendant outlives the parent inside the shared Job
/// Object, so the service must park the reap until the tree drains — and must
/// then record `completed` with the real exit code, not a code-less failure.
#[test]
fn windows_task_successful_direct_child_with_surviving_descendant_completes() {
    let guard = start_service();
    let session = start_session(&guard);
    let control = guard.control.to_string_lossy().into_owned();
    let callback = guard.root.join("callback");

    let task = baton(&[
        "task",
        "start",
        "--control",
        &control,
        "--session",
        &session,
        "--command",
        env!("CARGO_BIN_EXE_windows_job_probe_child"),
        "--arg",
        "--spawn-descendant",
        "--arg",
        "2000",
        "--arg",
        "0",
        "--max-duration-ms",
        "60000",
        "--callback-inbox",
        callback.to_str().unwrap(),
    ]);
    assert!(
        task.status.success(),
        "task start failed: {}",
        String::from_utf8_lossy(&task.stderr)
    );
    let task_id = String::from_utf8_lossy(&task.stdout).trim().to_string();
    assert!(!task_id.is_empty(), "task start returned a task id");

    let (state, exit_code, elapsed_ms) = wait_for_terminal_task(&guard, &task_id);
    assert_eq!(state, "completed", "successful direct child must complete");
    assert_eq!(exit_code, Some(0), "real exit code must be recorded");
    assert!(
        elapsed_ms.is_some_and(|ms| ms >= 1000),
        "elapsed must span the descendant drain, got {elapsed_ms:?}"
    );
}

/// The failing mirror: the direct command exits `7` while its descendant
/// still holds the Job Object. The task must record `failed` *with* exit
/// code 7 — the fix for the code-less `failed` regression.
#[test]
fn windows_task_failed_direct_child_with_surviving_descendant_keeps_exit_code() {
    let guard = start_service();
    let session = start_session(&guard);
    let control = guard.control.to_string_lossy().into_owned();
    let callback = guard.root.join("callback");

    let task = baton(&[
        "task",
        "start",
        "--control",
        &control,
        "--session",
        &session,
        "--command",
        env!("CARGO_BIN_EXE_windows_job_probe_child"),
        "--arg",
        "--spawn-descendant",
        "--arg",
        "2000",
        "--arg",
        "7",
        "--max-duration-ms",
        "60000",
        "--callback-inbox",
        callback.to_str().unwrap(),
    ]);
    assert!(
        task.status.success(),
        "task start failed: {}",
        String::from_utf8_lossy(&task.stderr)
    );
    let task_id = String::from_utf8_lossy(&task.stdout).trim().to_string();
    assert!(!task_id.is_empty(), "task start returned a task id");

    let (state, exit_code, _elapsed_ms) = wait_for_terminal_task(&guard, &task_id);
    assert_eq!(state, "failed", "non-zero direct child must fail");
    assert_eq!(exit_code, Some(7), "real exit code must be recorded");
}

/// If the supervisor dies after persisting a prepared task record but before
/// publishing the task-start response, the client records rollback and the
/// next Windows supervisor must terminate the inherited Job Object and remove
/// the unadmitted record instead of rehydrating it.
#[test]
fn windows_task_start_rolls_back_prepared_record_after_supervisor_loss() {
    let admission_barrier = fresh_temp_path("baton-windows-task-admission");
    fs::write(&admission_barrier, "hold").expect("create admission barrier");
    let mut guard = start_service_with_env(Some((
        "BATON_TEST_TASK_ADMISSION_BARRIER",
        &admission_barrier,
    )));
    let session = start_session(&guard);
    let control = guard.control.to_string_lossy().into_owned();
    let callback = guard.root.join("callback");

    let mut client = Command::new(env!("CARGO_BIN_EXE_baton"));
    client.args([
        "task",
        "start",
        "--control",
        &control,
        "--session",
        &session,
        "--command",
        env!("CARGO_BIN_EXE_windows_job_probe_child"),
        "--arg",
        "--sleep-ms",
        "--arg",
        "30000",
        "--max-duration-ms",
        "60000",
        "--callback-inbox",
        callback.to_str().unwrap(),
    ]);
    client.stdout(Stdio::piped());
    client.stderr(Stdio::piped());
    let client = client
        .spawn()
        .expect("spawn task start client at prepared boundary");

    let (task_record_path, task_record) =
        wait_for_task_record(&guard.control, |record| record["admission"] == "prepared");
    let task_pid = task_record["pid"]
        .as_u64()
        .expect("prepared task record has a PID") as u32;
    let request_id = task_record["request_id"]
        .as_str()
        .expect("prepared task record has a request id")
        .to_string();
    assert!(
        task_record["job"].as_str().is_some(),
        "prepared Windows task records its Job Object name"
    );

    let mut run = guard.run.take().expect("initial service supervisor");
    run.kill().expect("kill initial service supervisor");
    assert!(
        !run.wait()
            .expect("initial service supervisor exits")
            .success(),
        "initial supervisor was interrupted"
    );

    let output = client
        .wait_with_output()
        .expect("wait for task start after supervisor loss");
    let message = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !output.status.success(),
        "task start must fail after supervisor loss"
    );
    assert!(
        message.contains("task start request was not admitted"),
        "failure explains the lost admission: {message}"
    );
    let rollback_path = guard
        .control
        .join("task-start-rollback")
        .join(format!("{request_id}.json"));
    assert!(
        rollback_path.is_file(),
        "client persists a rollback marker before restart"
    );
    assert!(
        !guard
            .control
            .join("task-requests")
            .join(format!("{request_id}.json"))
            .exists()
            && !guard
                .control
                .join("task-processing")
                .join(format!("{request_id}.json"))
                .exists(),
        "lost task-start request is removed from both pending states"
    );

    let mut restarted = guard.supervisor();
    guard.run = Some(
        restarted
            .spawn()
            .expect("spawn restarted service supervisor"),
    );
    wait_for_service(&control);

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let status = task_status(&control);
        if status["tasks"]
            .as_array()
            .is_some_and(|tasks| tasks.is_empty())
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "prepared task was rehydrated after Windows rollback"
        );
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        !task_record_path.exists(),
        "rollback removes the prepared Windows task record"
    );
    // Cleanup removes the marker only after the record, so `task status` can
    // already report no tasks while the marker removal is still pending.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while rollback_path.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "rollback cleanup removes the marker after the record is gone"
        );
        thread::sleep(Duration::from_millis(25));
    }
    wait_for_process_gone(task_pid);

    let teardown = baton(&["service", "teardown", "--control", &control, "--force"]);
    assert!(
        teardown.status.success(),
        "teardown succeeds: {}",
        String::from_utf8_lossy(&teardown.stderr)
    );
    assert!(
        guard
            .run
            .take()
            .expect("restarted service supervisor")
            .wait()
            .expect("restarted supervisor exits")
            .success(),
        "restarted supervisor exits cleanly"
    );
    let _ = fs::remove_file(admission_barrier);
}

/// Startup reconciliation must keep a rollback marker until the task record
/// and both pending request locations are gone. Killing the Windows
/// supervisor at that boundary proves a later startup can finish cleanup and
/// cannot replay the request.
#[test]
fn windows_task_start_reconcile_keeps_rollback_marker_until_cleanup() {
    let mut guard = start_service();
    let control = guard.control.to_string_lossy().into_owned();
    let callback = guard.root.join("callback");
    let barrier = guard.root.join("rollback-reconcile.barrier");
    let request_id = "windows-rollback-reconcile-request";
    let task_id = "windows-rollback-reconcile-task";
    let request_file = guard
        .control
        .join("task-requests")
        .join(format!("{request_id}.json"));
    let processing_file = guard
        .control
        .join("task-processing")
        .join(format!("{request_id}.json"));
    let rollback_file = guard
        .control
        .join("task-start-rollback")
        .join(format!("{request_id}.json"));
    let task_record_file = guard.control.join("tasks").join(format!("{task_id}.json"));
    let task_spec = serde_json::json!({
        "schema": "baton.task-spec/v1",
        "session": "session-not-needed-for-reconciliation",
        "command": "cmd.exe",
        "args": ["/D", "/C", "exit 0"],
        "cwd": null,
        "env": [],
        "milestones_ms": [],
        "max_duration_ms": 60000,
        "callback": {"inbox": callback, "role": null}
    });
    let task_request = serde_json::json!({
        "schema": "baton.task-spec/v1",
        "session": "session-not-needed-for-reconciliation",
        "command": "cmd.exe",
        "args": ["/D", "/C", "exit 0"],
        "cwd": null,
        "env": [],
        "milestones_ms": [],
        "max_duration_ms": 60000,
        "callback": {"inbox": callback, "role": null}
    });
    let task_record = serde_json::json!({
        "id": task_id,
        "request_id": request_id,
        "admission": "committed",
        "spec": task_spec,
        "pid": 0,
        "started_at": null,
        "started_ms": null,
        "state": "completed",
        "exit_code": 0,
        "elapsed_ms": 1,
        "stdout_path": "",
        "stderr_path": "",
        "delivered_milestones": 0
    });

    // Stopped before the files are written: a running supervisor would
    // answer the request itself and consume the rollback marker.
    let mut old_run = guard.run.take().expect("initial service supervisor");
    old_run
        .kill()
        .expect("stop initial service before barrier run");
    let _ = old_run.wait();

    fs::create_dir_all(guard.control.join("task-requests")).expect("create task requests");
    fs::create_dir_all(guard.control.join("task-processing")).expect("create task processing");
    fs::create_dir_all(guard.control.join("task-start-rollback")).expect("create rollback markers");
    fs::create_dir_all(guard.control.join("tasks")).expect("create task records");
    fs::write(&request_file, serde_json::to_vec(&task_request).unwrap())
        .expect("write pending task request");
    fs::write(&processing_file, b"{}").expect("write claimed task request");
    fs::write(&rollback_file, b"").expect("write rollback marker");
    fs::write(&task_record_file, serde_json::to_vec(&task_record).unwrap())
        .expect("write task record");
    fs::write(&barrier, b"hold").expect("create rollback barrier");

    let mut run = guard.supervisor();
    run.env("BATON_TEST_TASK_ROLLBACK_RECONCILE_BARRIER", &barrier);
    let mut run_child = run.spawn().expect("spawn reconciliation service");
    wait_for_service(&control);

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        assert!(
            std::time::Instant::now() < deadline,
            "Windows reconciliation did not reach the rollback cleanup boundary"
        );
        if rollback_file.exists()
            && !task_record_file.exists()
            && !request_file.exists()
            && !processing_file.exists()
        {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    run_child.kill().expect("kill service at rollback boundary");
    assert!(
        !run_child
            .wait()
            .expect("service at barrier exits")
            .success(),
        "service was interrupted at the rollback boundary"
    );

    let mut restarted = guard.supervisor();
    guard.run = Some(restarted.spawn().expect("spawn restarted service"));
    wait_for_service(&control);

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while rollback_file.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "restart did not clear the completed Windows rollback marker"
        );
        thread::sleep(Duration::from_millis(25));
    }
    let status = task_status(&control);
    assert!(
        status["tasks"]
            .as_array()
            .is_some_and(|tasks| tasks.is_empty()),
        "a rollback request is not replayed after Windows startup cleanup"
    );

    let teardown = baton(&["service", "teardown", "--control", &control, "--force"]);
    assert!(teardown.status.success(), "teardown succeeds");
    assert!(
        guard
            .run
            .take()
            .expect("restarted service")
            .wait()
            .expect("restarted service exits")
            .success(),
        "restarted service exits cleanly"
    );
}

/// A failed response publication leaves a committed Windows task durable. A
/// new supervisor must restore the response and finalize the admission phase
/// without spawning a second task.
#[test]
fn windows_task_start_response_write_failure_retries_committed_record() {
    let failure_marker = fresh_temp_path("baton-windows-response-failure");
    fs::write(&failure_marker, "fail once").expect("create response failure marker");
    let mut guard = start_service_with_env(Some((
        "BATON_TEST_TASK_START_RESPONSE_WRITE_FAILURE",
        &failure_marker,
    )));
    let session = start_session(&guard);
    let control = guard.control.to_string_lossy().into_owned();
    let callback = guard.root.join("callback");
    let request_id = "windows-response-write-failure-request";
    let task_request = serde_json::json!({
        "schema": "baton.task-spec/v1",
        "session": session,
        "command": env!("CARGO_BIN_EXE_windows_job_probe_child"),
        "args": ["--sleep-ms", "30000"],
        "cwd": null,
        "env": [],
        "milestones_ms": [],
        "max_duration_ms": 60000,
        "callback": {"inbox": callback, "role": null}
    });
    let task_requests = guard.control.join("task-requests");
    fs::create_dir_all(&task_requests).expect("create task requests");
    fs::write(
        task_requests.join(format!("{request_id}.json")),
        serde_json::to_vec(&task_request).expect("serialize task request"),
    )
    .expect("write task request");

    let (task_record_path, committed) = wait_for_task_record(&guard.control, |record| {
        record["request_id"] == request_id && record["admission"] == "committed"
    });
    let response_path = guard
        .control
        .join("task-responses")
        .join(format!("{request_id}.json"));
    // The record is committed before the response write consumes the
    // failure marker, so the committed record can be observed first.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while failure_marker.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "response failure marker is consumed"
        );
        thread::sleep(Duration::from_millis(25));
    }
    assert!(!response_path.exists(), "failed response is not published");

    let mut old_run = guard.run.take().expect("initial service supervisor");
    old_run.kill().expect("kill service after response failure");
    assert!(
        !old_run
            .wait()
            .expect("service after response failure exits")
            .success(),
        "service after response failure was interrupted"
    );

    let mut restarted = guard.supervisor();
    guard.run = Some(restarted.spawn().expect("spawn response retry service"));
    wait_for_service(&control);

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let record: serde_json::Value = serde_json::from_slice(
            &fs::read(&task_record_path).expect("read restored task record"),
        )
        .expect("restored task record is JSON");
        if response_path.is_file() && record["admission"] == "responded" {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "Windows restart did not restore and finalize the response"
        );
        thread::sleep(Duration::from_millis(25));
    }
    let status = task_status(&control);
    let tasks = status["tasks"].as_array().expect("tasks array");
    assert_eq!(tasks.len(), 1, "response retry retains one Windows task");
    assert_eq!(tasks[0]["id"], committed["id"]);

    let teardown = baton(&["service", "teardown", "--control", &control, "--force"]);
    assert!(teardown.status.success(), "teardown succeeds");
    assert!(
        guard
            .run
            .take()
            .expect("response retry service")
            .wait()
            .expect("response retry service exits")
            .success(),
        "response retry service exits cleanly"
    );
    let _ = fs::remove_file(failure_marker);
}

/// A task-start client that dies after durable acknowledgement leaves both a
/// private response claim and the acknowledgement marker. Windows startup
/// reconciliation must remove both without replaying or duplicating the task.
#[test]
fn windows_task_start_claim_ack_cleanup_survives_client_loss() {
    let mut guard = start_service();
    let session = start_session(&guard);
    let control = guard.control.to_string_lossy().into_owned();
    let callback = guard.root.join("callback");
    let ack_barrier = guard.root.join("task-start-ack.barrier");
    fs::write(&ack_barrier, "hold").expect("create task-start ack barrier");

    let admission_lock = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(guard.control.join("service.admission.lock"))
        .expect("open service admission lock");
    admission_lock.lock().expect("hold service admission lock");

    let mut client = Command::new(env!("CARGO_BIN_EXE_baton"));
    client.args([
        "task",
        "start",
        "--control",
        &control,
        "--session",
        &session,
        "--command",
        env!("CARGO_BIN_EXE_windows_job_probe_child"),
        "--arg",
        "--sleep-ms",
        "--arg",
        "30000",
        "--max-duration-ms",
        "60000",
        "--callback-inbox",
        callback.to_str().unwrap(),
    ]);
    client.env("BATON_TEST_TASK_START_ACK_BARRIER", &ack_barrier);
    client.stdout(Stdio::null());
    client.stderr(Stdio::null());
    let mut client = client.spawn().expect("spawn task-start client");

    let request_path = wait_for_task_request(&guard.control);
    let request_name = request_path
        .file_name()
        .expect("task request filename")
        .to_string_lossy()
        .into_owned();
    let request_id = request_name
        .strip_suffix(".json")
        .expect("task request has a JSON suffix")
        .to_string();
    drop(admission_lock);

    let response_path = guard.control.join("task-responses").join(&request_name);
    let ack_path = guard.control.join("task-start-ack").join(&request_name);
    let claim_path = guard
        .control
        .join("task-responses")
        .join(format!(".{request_name}.claimed"));
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        if ack_path.is_file() && claim_path.is_file() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "Windows task-start client did not reach the durable acknowledgement boundary"
        );
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        !response_path.exists(),
        "claimed response is no longer public"
    );
    client
        .kill()
        .expect("kill task-start client at claim boundary");
    assert!(
        !client.wait().expect("task-start client exits").success(),
        "task-start client was interrupted at the claim boundary"
    );
    assert!(ack_path.is_file(), "acknowledgement survives client loss");
    assert!(claim_path.is_file(), "private claim survives client loss");
    let (_, task_record) =
        wait_for_task_record(&guard.control, |record| record["request_id"] == request_id);
    let task_id = task_record["id"].clone();

    let mut old_run = guard.run.take().expect("initial service supervisor");
    old_run.kill().expect("kill service after client loss");
    assert!(
        !old_run
            .wait()
            .expect("service after client loss exits")
            .success(),
        "service after client loss was interrupted"
    );

    let mut restarted = guard.supervisor();
    guard.run = Some(restarted.spawn().expect("spawn restarted service"));
    wait_for_service(&control);
    // `service_running` flips once the control lock is held, before the
    // startup admission reconcile that removes these files has run.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while ack_path.exists() || claim_path.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "restart cleans the durable acknowledgement (ack: {}) and private claim (claim: {})",
            ack_path.exists(),
            claim_path.exists()
        );
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        !response_path.exists(),
        "restart does not recreate the consumed response"
    );

    let status = task_status(&control);
    let tasks = status["tasks"].as_array().expect("tasks array");
    assert_eq!(tasks.len(), 1, "client-loss cleanup retains one task");
    assert_eq!(
        tasks[0]["id"], task_id,
        "client-loss cleanup keeps the original task"
    );

    let teardown = baton(&["service", "teardown", "--control", &control, "--force"]);
    assert!(teardown.status.success(), "teardown succeeds");
    assert!(
        guard
            .run
            .take()
            .expect("restarted service")
            .wait()
            .expect("restarted service exits")
            .success(),
        "restarted service exits cleanly"
    );
}

/// Issue #355 regression: a no-deadline external-agent session
/// (`--agent-timeout-ms 0`) parked in an in-flight turn is terminated and
/// reaped — the serve session *and* the agent child process — by the
/// service-managed `service stop`, whose bounded grace escalates to
/// `TerminateJobObject` over the whole session Job Object tree. Direct
/// `baton serve --stop` stays sentinel-only between messages; this test
/// exercises the actual service-owned agent path.
#[test]
fn windows_service_stop_reaps_a_no_deadline_in_flight_agent_tree() {
    let guard = start_service();
    let control = guard.control.to_string_lossy().into_owned();
    let inbox = guard.root.join("session-inbox");
    let outbox = guard.root.join("session-outbox");
    let agent_pid_file = guard.root.join("agent-pid");

    // The agent drains its stdin request, records its own process id, then
    // sleeps far past any bounded default — the turn must survive until the
    // stop (never dying into a synthesized timeout error) and die with the
    // session's Job Object. A script file (`-File`) plus `[Console]::In`
    // keeps the fixture free of `-Command` quoting and piped-stdin
    // interpretation: `ReadToEnd` blocks until baton closes the pipe.
    let agent_script = guard.root.join("agent.ps1");
    fs::write(
        &agent_script,
        format!(
            "$null = [Console]::In.ReadToEnd()\n\
             $PID | Set-Content -LiteralPath '{}'\n\
             Start-Sleep -Seconds 30\n",
            agent_pid_file.display()
        ),
    )
    .expect("write agent script");
    let start = baton(&[
        "service",
        "start",
        "--control",
        &control,
        "--inbox",
        inbox.to_str().unwrap(),
        "--outbox",
        outbox.to_str().unwrap(),
        "--agent-timeout-ms",
        "0",
        "--agent-cmd",
        "powershell.exe",
        "--agent-arg",
        "-NoProfile",
        "--agent-arg",
        "-ExecutionPolicy",
        "--agent-arg",
        "Bypass",
        "--agent-arg",
        "-File",
        "--agent-arg",
        agent_script.to_str().unwrap(),
    ]);
    assert!(
        start.status.success(),
        "service start failed: {}",
        String::from_utf8_lossy(&start.stderr)
    );
    let session = String::from_utf8_lossy(&start.stdout).trim().to_string();
    assert!(!session.is_empty(), "service start returned a session id");

    let request = baton::message::MessageEnvelope::new(
        "svc-no-deadline-win-m1",
        "conv-svc-no-deadline-win",
        "agent-a",
        "agent-b",
        baton::message::MessageKind::Request,
        "hold this turn",
        1_700_000_000_000,
    );
    baton::mailbox::deliver_to(&inbox, &request).expect("deliver the in-flight request");

    // Generous budget: PowerShell cold start under parallel CI load can take
    // seconds before the script runs at all.
    let mut in_flight = false;
    for _ in 0..800 {
        if agent_pid_file.is_file() {
            in_flight = true;
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        in_flight,
        "session did not enter its in-flight no-deadline agent turn"
    );
    // The turn is still in flight: no response may have been delivered yet —
    // an early synthesized error here would mean the agent died before the
    // stop, invalidating the reaping assertion below. `serve` writes replies
    // keyed by request id straight into the outbox root.
    let delivered: Vec<_> = fs::read_dir(&outbox)
        .map(|entries| entries.filter_map(Result::ok).collect())
        .unwrap_or_default();
    assert!(
        delivered.is_empty(),
        "the no-deadline turn ended before the stop: {:?}",
        delivered.iter().map(|e| e.path()).collect::<Vec<_>>()
    );
    let agent_pid: u32 = read_pid_bounded(&agent_pid_file);

    let status = baton(&[
        "service",
        "status",
        "--control",
        &control,
        "--session",
        &session,
    ]);
    assert!(status.status.success(), "service status failed");
    let status_json: serde_json::Value = serde_json::from_slice(&status.stdout).expect("json");
    let session_pid = status_json["sessions"][0]["pid"]
        .as_u64()
        .expect("session pid") as u32;

    let stop = baton(&[
        "service",
        "stop",
        "--control",
        &control,
        "--session",
        &session,
    ]);
    assert!(
        stop.status.success(),
        "service stop failed: {}",
        String::from_utf8_lossy(&stop.stderr)
    );

    wait_for_process_gone(session_pid);
    wait_for_process_gone(agent_pid);

    let status = baton(&["service", "status", "--control", &control]);
    let status_json: serde_json::Value = serde_json::from_slice(&status.stdout).expect("json");
    assert_eq!(
        status_json["sessions"].as_array().expect("sessions").len(),
        0,
        "service stop removes the stopped session record"
    );
}
