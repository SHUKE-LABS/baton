//! The client-facing control plane shared by `Run`'s supervisor loop and
//! every CLI-facing operation (`Start`, `Status`, `Stop`, `Teardown`, and
//! their task equivalents).
//!
//! Everything here was, before this extraction, duplicated byte-for-byte (or
//! near enough) between the Unix and Windows `imp` modules. Platform-specific
//! liveness/signal primitives (process probing, PID/Job-Object termination,
//! process spawning) remain in each platform's own `imp` module and are
//! imported here by name; this module holds the request protocol, admission
//! bookkeeping, and CLI dispatch targets built on top of them.

use super::admission;
#[cfg(unix)]
use super::records::sessions_dir;
use super::records::{
    AwaitConfig, SessionRecord, StartResponse, TaskStartResponse, control_channel,
    control_responses_dir, discard_pending_task_start_request, fresh_request_id, fresh_session_id,
    list_session_records, list_session_records_with, list_task_record_ids, list_task_records,
    mark_task_start_rollback, read_session_record, read_task_record, reclaim_control_responses,
    reclaim_stale_requests, remove_session_record, responses_dir, session_records, start_channel,
    take_task_start_response_locked, task_cancel_dir, task_channel, task_start_ack_exists,
    task_start_response_boundary_exists, task_start_response_id, write_session_record,
    write_start_response,
};
use super::task_tick::{self, Liveness, ServicePlatform, remove_reaped_task_record};
use super::*;

#[cfg(windows)]
use super::imp::{
    JobHandle, active_job_processes, assign_job_to_child, cleanup_liveness_after_pid_signal,
    create_job, force_terminate_record_job, fresh_job_name, is_task_alive, open_job,
    record_job_available, recorded_start_identity, resume_initial_thread, serve_process_liveness,
    session_liveness, spawn_serve_child, spawn_start_key_ok, terminate_job,
    terminate_record_job_or_pid, wait_while_alive, wait_while_task_alive,
};
#[cfg(unix)]
use super::imp::{
    process_group_may_exist, recorded_group_signal_proved, recorded_start_identity,
    session_liveness, signal_group, spawn_serve_child_with_isolation, spawn_start_key_ok,
    task_execution_liveness, task_execution_liveness_after_retry, wait_while_alive,
    wait_while_task_alive,
};

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions, TryLockError};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
#[cfg(unix)]
use std::os::unix::process::ExitStatusExt;
use std::process::{Child, ExitStatus};
use std::time::{Duration, Instant};

use crate::mailbox;
use crate::task::{SystemClock, TaskRecord, TaskSpec, TaskState};

/// Name of the control-plane lockfile at the control root, mirroring
/// [`mailbox`]'s `serve.lock`.
pub(super) const CONTROL_LOCK_FILE: &str = "service.lock";
/// Short-lived lock serializing task admission with session cleanup.
/// Separate from [`CONTROL_LOCK_FILE`], which `Run` holds for its whole
/// lifetime and therefore cannot be used by `service stop`.
pub(super) const ADMISSION_LOCK_FILE: &str = "service.admission.lock";
/// Serializes taking the control lock against probing it.
///
/// A probe can only answer "is a `Run` live?" by *trying to take*
/// [`CONTROL_LOCK_FILE`] — so while it holds that lock it is
/// indistinguishable from a live supervisor. Without this guard, a
/// client polling `service status` during a supervisor's startup makes
/// [`acquire_control_lock`]'s single non-blocking attempt fail with a
/// spurious "another baton service already holds the control lock", and
/// the supervisor exits. A normal probe holds it only across the control
/// lock's open-and-try. During startup, [`run_service`] keeps it through
/// stale-`service.stop` cleanup, then drops it before writing service info or
/// entering admission reconciliation, so a teardown signal cannot land in
/// that cleanup window and be discarded. It never nests with the admission
/// lock, so blocking on it remains bounded by a handful of syscalls.
pub(super) const CONTROL_PROBE_LOCK_FILE: &str = "service.probe.lock";
/// Name of the cooperative-stop sentinel at the control root, mirroring
/// [`mailbox`]'s `serve.stop`.
pub(super) const CONTROL_STOP_FILE: &str = "service.stop";
/// Name of the live daemon's self-recorded identity file at the control
/// root, written by [`run_service`] and read by [`execute_status`] so a
/// client can tell "the service owns this endpoint but is not my binary"
/// without attempting `service start`.
pub(super) const CONTROL_INFO_FILE: &str = "service.info.json";
/// Interval between `Run`'s request-directory scans, and between polls of
/// a pending await (start response, stop/kill grace).
pub(super) const POLL_INTERVAL_MS: u64 = 100;
/// Bound on how long `Start` waits for a live `Run` to answer.
pub(super) const START_AWAIT_MS: u64 = 10_000;
/// Bound on how long `Run` watches a new session's startup before it answers
/// the start request. Must stay well below [`START_AWAIT_MS`] and
/// [`CONTROL_RELEASE_TIMEOUT_MS`]: `Run` does nothing else meanwhile.
const STARTUP_WAIT_MS: u64 = 2_000;
/// Interval between startup checks of a new session.
const STARTUP_POLL_MS: u64 = 20;
/// Bound on how long a namespace-side status/stop/task request waits for the
/// host `Run` loop. Stop can consume STOP_GRACE_MS + KILL_GRACE_MS twice
/// before it writes its response, so this must exceed that whole ladder.
pub(super) const CONTROL_AWAIT_MS: u64 = 30_000;
/// Retention for a response whose namespace-side caller disappeared (most
/// notably when `service stop` stops the session containing its own caller).
pub(super) const CONTROL_RESPONSE_RETENTION_MS: u64 = 60_000;
/// Default milliseconds the record of a dead session is kept, when
/// `baton service run` omits `--session-retention`.
pub(super) const DEFAULT_SESSION_RETENTION_MS: u64 = 7 * 24 * 60 * 60 * 1_000;
/// Interval between [`prune_dead_sessions`] passes. Each pass probes every
/// recorded session, which spawns `ps` on macOS, so it does not run on every
/// tick.
const SESSION_PRUNE_INTERVAL: Duration = Duration::from_secs(60);
/// Bound on the cooperative `serve --stop` grace before escalating to the
/// platform's forceful termination (`SIGTERM`/`SIGKILL` on Unix,
/// `TerminateJobObject` on Windows).
pub(super) const STOP_GRACE_MS: u64 = 5_000;
/// Bound on the escalation grace after the first forceful termination
/// attempt.
pub(super) const KILL_GRACE_MS: u64 = 2_000;
/// Bound on how long teardown waits for `Run` to release the control
/// lock before continuing with record cleanup.
pub(super) const CONTROL_RELEASE_TIMEOUT_MS: u64 = 10_000;

/// A live session's platform-specific process handle: a bare
/// [`std::process::Child`] on Unix (a signal reaches the whole process group
/// via its `pid`), or a [`RunningSession`] on Windows (paired with its Job
/// Object so descendant termination remains possible even after `Child` is
/// dropped).
#[cfg(unix)]
pub(super) type SessionHandle = std::process::Child;
#[cfg(windows)]
pub(super) type SessionHandle = RunningSession;

/// Opens any service lock with close-on-exec set on Unix (`Run` holds the
/// control lock while it spawns sessions and tasks; descendants must not
/// retain that lock after the supervisor is killed, or a restart is blocked
/// by the descendant's lifetime). Windows process handles are not inherited
/// by `std::process::Command` unless explicitly requested, so no equivalent
/// flag is needed there.
#[cfg(unix)]
fn service_lock_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(libc::O_CLOEXEC);
    options
}

#[cfg(windows)]
fn service_lock_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    options
}

/// Whether a live `Run` holds the control lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ControlLiveness {
    Live,
    NotRunning,
}

/// Maps an [`std::io::Error`] encountered writing to `out` to a
/// [`BatonError::Io`].
pub(super) fn io_err(err: std::io::Error) -> BatonError {
    BatonError::Io(format!("could not write service output: {err}"))
}

// -- Run ------------------------------------------------------------

/// Runs the supervisor loop: holds the control lock, drains `requests/`
/// into spawned sessions, reaps exited children, and exits cooperatively
/// once `Teardown` drops the stop sentinel.
pub(super) fn run_service<P: ServicePlatform>(
    control: &Path,
    task_retention_ms: u64,
    session_retention_ms: u64,
    mut out: impl Write,
) -> Result<()> {
    fs::create_dir_all(control).map_err(|err| {
        BatonError::Io(format!(
            "could not create control directory {control:?}: {err}"
        ))
    })?;
    // Probe before taking the live-service lock. Once the lock is held,
    // clients can observe `service_running:true`; keeping a potentially slow
    // capability probe outside that window prevents them from racing the
    // startup reconciliation below.
    let session_isolation = super::probe_session_isolation();
    // Keep the probe guard through stale-stop cleanup. A teardown request
    // waits on the same guard before it can write `service.stop`; without
    // this hand-off, a request can land after the lock becomes live but
    // before the startup cleanup below and be mistaken for a stale marker.
    let startup_probe_guard = acquire_control_probe_guard(control)?;
    let lock = acquire_control_lock_under_probe_guard(control)?;
    // Discard any stale sentinel a prior instance left, so a fresh start
    // is never killed by a stop meant for an earlier run. Keep this cleanup
    // under the probe guard, then release the guard before any startup work
    // that can wait on admission or reconciliation barriers.
    let _ = fs::remove_file(control.join(CONTROL_STOP_FILE));
    drop(startup_probe_guard);
    let info = DaemonInfo {
        exe: current_baton_exe()?.display().to_string(),
        version: format!("baton {}", env!("CARGO_PKG_VERSION")),
        pid_isolation: session_isolation.status().to_string(),
        pid_isolation_launcher: session_isolation
            .launcher()
            .map(|path| path.display().to_string()),
        pid_namespace: crate::identity::pid_namespace_id(),
    };
    let info_json = serde_json::to_string(&info)
        .map_err(|err| BatonError::Io(format!("could not serialize daemon info: {err}")))?;
    mailbox::atomic_write(control, CONTROL_INFO_FILE, &info_json)?;
    // Reconcile task admissions while the startup instance is the only
    // possible request processor. The short-lived lock also serializes
    // this pass with a submitting client writing a rollback marker after
    // observing the previous supervisor disappear.
    let _admission = acquire_admission_lock(control)?;
    let (reconciled_records, reconcile_mutated) =
        admission::reconcile_task_admissions::<P>(control)?;
    // A request left mid-`processing/` by a crash between claim and
    // response is returned to `requests/`, mirroring
    // `Mailbox::reclaim_stale` — reprocessed harmlessly under a fresh
    // session id on this restart: the reprocessed spec spawns a *second*
    // `baton serve` on the same inbox/outbox, but `serve`'s own
    // single-instance mailbox lock refuses the duplicate immediately, so
    // it exits at once, leaving only a transient stale session record
    // behind (reaped the next time it's inspected).
    reclaim_stale_requests(control)?;
    // A prior supervisor can have died after claiming a host-control request.
    // Return it to the pending directory before this instance starts polling.
    control_channel(control).reclaim_stale()?;
    admission::reclaim_stale_task_requests(control)?;
    drop(_admission);
    let clock = SystemClock;
    #[cfg(windows)]
    let mut sessions = rehydrate_sessions(control)?;
    #[cfg(unix)]
    let mut sessions: HashMap<String, SessionHandle> = HashMap::new();
    // Reuse reconciliation's own `tasks/` listing when it changed
    // nothing, so the common (nothing-to-reconcile) restart parses each
    // record exactly once instead of walking `tasks/` twice.
    let records = if reconcile_mutated {
        None
    } else {
        Some(reconciled_records)
    };
    let mut tasks = task_tick::rehydrate_tasks::<P>(control, &clock, task_retention_ms, records)?;
    writeln!(out, "baton service running on {}", control.display()).map_err(io_err)?;
    let session_retention = Duration::from_millis(session_retention_ms);
    let mut last_session_prune: Option<Instant> = None;

    loop {
        // A failure to check the stop sentinel (as opposed to a clean
        // present/absent read) must not crash the loop either — the same
        // "one bad thing can't wedge the daemon" posture as the request
        // arms below.
        match consume_stop_sentinel(control) {
            Ok(true) => break,
            Ok(false) => {}
            Err(err) => {
                eprintln!("warning: baton service failed to check its stop sentinel: {err}");
            }
        }
        reap_exited(&mut sessions);
        task_tick::tick_tasks::<P>(control, &mut tasks, &clock);
        if last_session_prune.is_none_or(|at| at.elapsed() >= SESSION_PRUNE_INTERVAL) {
            last_session_prune = Some(Instant::now());
            if let Err(err) = prune_dead_sessions(control, session_retention) {
                eprintln!("warning: baton service failed to remove dead session records: {err}");
            }
        }

        // One request's failure (a malformed spec, a transient spawn
        // error) must not crash the loop out from under every other
        // session/task this instance already owns — warn and keep
        // polling, the same "one bad message can't wedge the daemon"
        // posture `Mailbox::claim_next` takes for a malformed mailbox
        // entry.
        let mut did_work = false;
        match process_one_request(control, &session_isolation) {
            Ok(Some((session_id, session))) => {
                sessions.insert(session_id, session);
                did_work = true;
            }
            Ok(None) => {}
            Err(err) => {
                eprintln!(
                    "warning: baton service failed to process a session-start request: {err}"
                );
            }
        }
        match admission::process_one_task_request::<P>(control, &clock) {
            Ok(Some((task_id, running))) => {
                tasks.insert(task_id, running.with_retention_ms(task_retention_ms));
                did_work = true;
            }
            Ok(None) => {}
            Err(err) => {
                eprintln!("warning: baton service failed to process a task-start request: {err}");
            }
        }
        // Host-control mutations run inline deliberately: the stop/cancel
        // ladder is bounded, and the namespace-side await is 30 seconds,
        // which covers the full grace window while keeping record mutation
        // serialized with the rest of this loop.
        match process_one_control_request::<P>(control) {
            Ok(Some(())) => {
                did_work = true;
            }
            Ok(None) => {}
            Err(err) => {
                eprintln!("warning: baton service failed to process a host-control request: {err}");
            }
        }
        if let Err(err) = reclaim_control_responses(
            control,
            Duration::from_millis(CONTROL_RESPONSE_RETENTION_MS),
        ) {
            eprintln!("warning: baton service failed to reclaim host-control responses: {err}");
        }
        if !did_work {
            std::thread::sleep(Duration::from_millis(POLL_INTERVAL_MS));
        }
    }

    // Keep the last numeric namespace identity as a routing hint for a
    // client that remains inside a session after this supervisor exits. The
    // status renderer still gates `daemon` on the live control lock, so this
    // file is never presented as a live daemon identity after teardown.
    // `service teardown` waits for this lock to be released before it
    // snapshots and stops session records. Waiting for children here would
    // delay that admission barrier while the sessions are still live; the
    // teardown client owns their PID-based drain after this lock is dropped.
    drop(lock);
    Ok(())
}

/// Removes the record, and on Unix the captured stderr, of every session that
/// has been dead for at least `retention`.
///
/// The record file's modification time is when the session was last seen
/// alive: each pass renews it for every session not proved dead. Mailbox times
/// cannot serve, because another session may use the same inbox by now. For
/// the same reason this only deletes the service's own files; it never
/// addresses the inbox or signals a process.
///
/// A session that still owns a task record is kept, because `service stop` and
/// `service teardown` reach a task through its session.
pub(super) fn prune_dead_sessions(control: &Path, retention: Duration) -> Result<()> {
    let records = session_records(control);
    let mut expired = Vec::new();
    // A malformed record is skipped silently: `service status` reports it, and
    // a warning here would repeat on every pass.
    for record in list_session_records_with(control, |_| {})? {
        if is_session_alive(&record) != Liveness::Dead {
            if let Err(err) = records.touch(&record.id) {
                eprintln!("warning: baton service could not renew a session record: {err}");
            }
        } else if records.age(&record.id).is_some_and(|age| age >= retention) {
            expired.push(record.id);
        }
    }
    if expired.is_empty() {
        return Ok(());
    }
    let mut admission = AdmissionGuard::acquire(control)?;
    for id in expired {
        if !admission.task_ids_for_session(&id)?.is_empty() {
            continue;
        }
        remove_session_record(control, &id)?;
        #[cfg(unix)]
        let _ = fs::remove_dir_all(session_logs_dir(control, &id));
        eprintln!("baton service removed the record of dead session {id}");
    }
    Ok(())
}

/// Pairs a session's direct child handle with the Job Object it was
/// assigned to, so a still-live grandchild (`baton serve`'s own
/// `agent-cmd`) remains reachable through the job after `Child` alone
/// would no longer see it.
#[cfg(windows)]
pub(super) struct RunningSession {
    child: Option<Child>,
    pub(super) job: Option<JobHandle>,
}

#[cfg(windows)]
pub(super) fn rehydrate_sessions(control: &Path) -> Result<HashMap<String, RunningSession>> {
    let mut sessions = HashMap::new();
    for record in list_session_records(control)? {
        let job = record.job.as_deref().map(open_job).transpose()?.flatten();
        sessions.insert(record.id, RunningSession { child: None, job });
    }
    Ok(sessions)
}

/// Removes every child whose exit status is already available, reaping
/// it. A still-running child (`Ok(None)`) is left in place.
#[cfg(unix)]
fn reap_exited(children: &mut HashMap<String, SessionHandle>) {
    children.retain(|_, child| !matches!(child.try_wait(), Ok(Some(_)) | Err(_)));
}

/// Reaps direct children, but retains each Job Object handle until its
/// active-process count reaches zero so a serve-exited grandchild remains
/// reachable through the same job.
#[cfg(windows)]
fn reap_exited(sessions: &mut HashMap<String, SessionHandle>) {
    sessions.retain(|_, running| {
        if let Some(child) = running.child.as_mut() {
            match child.try_wait() {
                Ok(Some(_)) | Err(_) => running.child = None,
                Ok(None) => {}
            }
        }
        match running.job.as_ref() {
            Some(job) => match active_job_processes(job) {
                Ok(0) => running.child.is_some(),
                Ok(_) | Err(_) => true,
            },
            None => running.child.is_some(),
        }
    });
}

/// Blocks until this process may touch `control`'s control lock, so an
/// acquisition and a liveness probe never overlap. See
/// [`CONTROL_PROBE_LOCK_FILE`].
///
/// Always taken *before* the control lock. Startup retains it only through
/// stale `service.stop` cleanup, then drops it before admission
/// reconciliation. No path may acquire the probe guard while holding the
/// admission lock.
fn acquire_control_probe_guard(control: &Path) -> Result<File> {
    let lock_path = control.join(CONTROL_PROBE_LOCK_FILE);
    let lock = service_lock_options().open(&lock_path).map_err(|err| {
        BatonError::Io(format!(
            "could not open service probe guard {lock_path:?}: {err}"
        ))
    })?;
    lock.lock().map_err(|err| {
        BatonError::Io(format!(
            "could not lock service probe guard {control:?}: {err}"
        ))
    })?;
    Ok(lock)
}

/// Takes the exclusive control-plane lock, refusing a second live `Run`
/// on the same `control`.
///
/// A `WouldBlock` here means a *supervisor* holds the lock, never a
/// passing probe: [`acquire_control_probe_guard`] keeps the two apart.
#[cfg(test)]
pub(super) fn acquire_control_lock(control: &Path) -> Result<File> {
    let _guard = acquire_control_probe_guard(control)?;
    acquire_control_lock_under_probe_guard(control)
}

/// Takes the control lock while the caller already owns the probe guard.
/// Keeping that guard alive lets startup discard only a stop marker left by a
/// prior supervisor; a new teardown cannot publish its marker until this
/// function's caller has finished that hand-off.
fn acquire_control_lock_under_probe_guard(control: &Path) -> Result<File> {
    let lock_path = control.join(CONTROL_LOCK_FILE);
    let lock = service_lock_options().open(&lock_path).map_err(|err| {
        BatonError::Io(format!("could not open service lock {lock_path:?}: {err}"))
    })?;
    match lock.try_lock() {
        Ok(()) => Ok(lock),
        Err(TryLockError::WouldBlock) => Err(BatonError::Io(format!(
            "another baton service already holds the control lock at {control:?}"
        ))),
        Err(TryLockError::Error(err)) => Err(BatonError::Io(format!(
            "could not lock service control {control:?}: {err}"
        ))),
    }
}

/// Takes the short-lived lock shared by task admission and session
/// cleanup. This must remain distinct from [`acquire_control_lock`]: the
/// long-lived `Run` process owns the control lock while `service stop`
/// still needs to run concurrently with it.
pub(super) fn acquire_admission_lock(control: &Path) -> Result<File> {
    fs::create_dir_all(control).map_err(|err| {
        BatonError::Io(format!(
            "could not create service control directory {control:?}: {err}"
        ))
    })?;
    let lock_path = control.join(ADMISSION_LOCK_FILE);
    let lock = service_lock_options().open(&lock_path).map_err(|err| {
        BatonError::Io(format!(
            "could not open service admission lock {lock_path:?}: {err}"
        ))
    })?;
    lock.lock().map_err(|err| {
        BatonError::Io(format!(
            "could not lock service admission {control:?}: {err}"
        ))
    })?;
    Ok(lock)
}

/// Owns the admission lock for a cleanup pass, and can lend it back for
/// the duration of a wall-clock grace wait.
///
/// The discipline is: every record read, signal, and record mutation runs
/// under the lock; only the sleeps of [`wait_while_alive`] /
/// [`wait_while_task_alive`] run outside it, and liveness is re-probed
/// after each re-acquisition. Holding the lock across those waits froze
/// the supervisor's request admission and every task-start client for up
/// to the sum of the grace windows.
///
/// Releasing it mid-cleanup is safe because of two facts:
///
/// 1. Task admission is gated on a *live* owner, and the whole request —
///    owner check, spawn, record write — runs inside one hold of this
///    lock. So while we hold it and observe the session `Dead`, no
///    admission can be part-way through: a racer either finished its
///    record write before we took the lock, or runs its owner check after
///    we release and is rejected. `Dead` is stable, since the record pins
///    a start identity rather than a bare PID.
/// 2. The session escalation ladder runs *before* task reaping, so on the
///    success path every task wait happens after the session was observed
///    `Dead` — a state in which nothing new can be admitted for it.
///
/// A racing record can therefore only appear on a path that already
/// fails, and [`rescan_owned_tasks`] accounts for it before the session
/// record is removed.
pub(super) struct AdmissionGuard<'a> {
    control: &'a Path,
    /// `Some` whenever the lock is held; `None` only inside
    /// [`AdmissionGuard::unlocked_wait`]. Dropping the `File` unlocks.
    lock: Option<File>,
    /// Every task record classified so far, keyed by id via
    /// `task_index`. Seeded once by [`AdmissionGuard::task_ids_for_session`]
    /// and grown only by [`AdmissionGuard::refresh_new_task_ids`] — an
    /// id already present here is never re-parsed.
    task_records: Vec<TaskRecord>,
    task_index: std::collections::HashMap<String, usize>,
    task_records_loaded: bool,
}

#[cfg(test)]
pub(super) static TASK_FULL_LISTINGS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
#[cfg(test)]
pub(super) static TASK_NEW_ID_PARSES: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
/// Counts direct `read_task_record` confirmations of a cached `Running`
/// entry inside [`reap_session_tasks_with_wait`] and
/// [`wait_then_recheck_terminal`] only. `rescan_owned_tasks` performs the
/// same kind of confirmation read for its own cached-`Running` entries
/// but deliberately does not add to this counter: it exists to bound the
/// reap pass's confirmation cost, and rescan only ever runs against ids
/// the reap pass has not already handled (a genuinely rare path — a
/// stop-owned rescan sees an untouched `Running` id only when
/// `refresh_new_task_ids` admitted it after the reap pass's own loop
/// already read past it).
#[cfg(test)]
pub(super) static TASK_CONFIRM_READS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

impl<'a> AdmissionGuard<'a> {
    pub(super) fn acquire(control: &'a Path) -> Result<Self> {
        Ok(Self {
            control,
            lock: Some(acquire_admission_lock(control)?),
            task_records: Vec::new(),
            task_index: std::collections::HashMap::new(),
            task_records_loaded: false,
        })
    }

    fn control(&self) -> &'a Path {
        self.control
    }

    /// Runs `wait` with the admission lock released, then re-acquires it
    /// before returning. Callers must re-probe any liveness they decided
    /// on before the wait. Also the sole point that refreshes the task
    /// cache for newly admitted ids: this is the only place the lock is
    /// ever released, so it is the only place a new admission could have
    /// landed.
    fn unlocked_wait<T>(&mut self, wait: impl FnOnce() -> T) -> Result<T> {
        self.lock = None;
        let value = wait();
        self.lock = Some(acquire_admission_lock(self.control)?);
        self.refresh_new_task_ids()?;
        Ok(value)
    }

    /// Picks up any task admitted while the lock was released: one cheap
    /// id-only directory scan (no JSON decode), then one parse per id not
    /// already cached. A no-op before the first `task_ids_for_session`
    /// call, since there is nothing to refresh yet — that call performs
    /// the one full listing this cache is seeded from, and nothing can be
    /// admitted before this guard's own first lock acquisition anyway.
    fn refresh_new_task_ids(&mut self) -> Result<()> {
        if !self.task_records_loaded {
            return Ok(());
        }
        for id in list_task_record_ids(self.control)? {
            if !self.task_index.contains_key(&id)
                && let Some(record) = read_task_record(self.control, &id)?
            {
                self.task_index.insert(id, self.task_records.len());
                self.task_records.push(record);
                #[cfg(test)]
                TASK_NEW_ID_PARSES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
        Ok(())
    }

    /// Ids currently known to belong to `session_id`. The first call
    /// across this guard's lifetime performs the one full `tasks/`
    /// listing+parse the whole cache is seeded from; every later call is
    /// a plain in-memory read — freshness for anything admitted since is
    /// already maintained by `unlocked_wait`, not by this accessor. An id
    /// already cached is never re-parsed here: a task's
    /// `spec`/`spec.session` never changes after creation (cleanup never
    /// rewrites a task record), so the classification this returns is
    /// always correct. The lifecycle fields (`state`/`exit_code`/...) a cached
    /// entry carries can go stale if the daemon's own supervisor tick
    /// (`task_tick::finalize_task`) terminalizes it later — callers must
    /// treat [`AdmissionGuard::cached_task`] accordingly (see its doc
    /// comment).
    fn task_ids_for_session(&mut self, session_id: &str) -> Result<Vec<String>> {
        if !self.task_records_loaded {
            self.task_records = list_task_records(self.control)?;
            self.task_index = self
                .task_records
                .iter()
                .enumerate()
                .map(|(i, r)| (r.id.clone(), i))
                .collect();
            self.task_records_loaded = true;
            #[cfg(test)]
            TASK_FULL_LISTINGS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        Ok(self
            .task_records
            .iter()
            .filter(|r| r.spec.session == session_id)
            .map(|r| r.id.clone())
            .collect())
    }

    /// The last-classified copy of `id`, if known. **Trust it directly
    /// only when it is already terminal** (a task's terminal state is
    /// final, so a cached terminal read is never stale in a way that
    /// changes a cleanup decision). Never use a cached `Running` copy to
    /// decide whether to probe or signal a process — confirm it first
    /// with a direct `read_task_record`, since the supervisor can
    /// terminalize it at any time this guard is not the one holding the
    /// lock exclusively.
    fn cached_task(&self, id: &str) -> Option<&TaskRecord> {
        self.task_index.get(id).map(|&i| &self.task_records[i])
    }
}

/// A session being stopped is not an admissible task owner, even while its
/// process is still live. `service stop` releases the admission lock across
/// its grace windows (so it never freezes this loop), which leaves a window
/// where the owner still probes `Live`; without this marker a start racing
/// that window would be answered with a task id for a process the very same
/// stop is about to kill.
///
/// This is distinct from the cooperative `serve.stop` sentinel, which the
/// daemon consumes as soon as it observes it, long before the process exits
/// — a start could otherwise land in the gap between sentinel consumption
/// and process exit and see neither a sentinel nor a dead owner. This marker
/// spans the whole cleanup instead.
///
/// It records the stopping process's own identity so a marker orphaned by
/// a killed `service stop` cannot wedge admission forever: a reader whose
/// identity no longer matches treats it as stale and removes it.
#[derive(Serialize, Deserialize)]
pub(super) struct SessionStopMarker {
    pub(super) pid: u32,
    #[serde(default)]
    pub(super) started_at: Option<String>,
    #[serde(default)]
    pub(super) start_epoch_secs: Option<i64>,
}

/// Owns a [`SessionStopMarker`] for the length of one session's cleanup,
/// removing it on every exit path including an early `?`.
pub(super) struct SessionStopGuard {
    path: std::path::PathBuf,
    pid: u32,
}

impl SessionStopGuard {
    pub(super) fn claim(control: &Path, id: &str) -> Result<Self> {
        let pid = std::process::id();
        let (started_at, start_epoch_secs) = recorded_start_identity(pid);
        let marker = SessionStopMarker {
            pid,
            started_at,
            start_epoch_secs,
        };
        let json = serde_json::to_string(&marker).map_err(|err| {
            BatonError::Io(format!("could not serialize session stop marker: {err}"))
        })?;
        let dir = admission::session_stop_markers_dir(control);
        fs::create_dir_all(&dir)
            .map_err(|err| BatonError::Io(format!("could not create {dir:?}: {err}")))?;
        mailbox::atomic_write(&dir, &mailbox::file_name(id), &json)?;
        Ok(Self {
            path: admission::session_stop_marker_path(control, id)?,
            pid,
        })
    }
}

impl Drop for SessionStopGuard {
    fn drop(&mut self) {
        // Only clear our own claim: a second stop of the same session
        // overwrites the marker, and it still needs it after we finish.
        let Ok(data) = fs::read_to_string(&self.path) else {
            return;
        };
        if serde_json::from_str::<SessionStopMarker>(&data)
            .is_ok_and(|marker| marker.pid == self.pid)
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Checks for and consumes the cooperative-stop sentinel in one atomic
/// step. Mirrors [`mailbox::Mailbox::poll_stop`] exactly.
fn consume_stop_sentinel(control: &Path) -> Result<bool> {
    match fs::remove_file(control.join(CONTROL_STOP_FILE)) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(BatonError::Io(format!(
            "could not consume service stop sentinel: {err}"
        ))),
    }
}

/// Probes whether a live `Run` holds `control`'s lock, leaving the
/// control plane untouched (`signal = false`) or, when `signal`,
/// dropping the stop sentinel for it to observe. Mirrors
/// [`mailbox::request_stop`].
///
/// The probe is a read only in its *result*: answering "not running"
/// requires actually taking the exclusive lock. That hold is invisible
/// to callers but not to a supervisor starting at the same instant, so
/// the whole attempt runs under
/// [`acquire_control_probe_guard`] — see [`CONTROL_PROBE_LOCK_FILE`].
pub(super) fn probe_or_signal_control(control: &Path, signal: bool) -> Result<ControlLiveness> {
    let lock_path = control.join(CONTROL_LOCK_FILE);
    let lock = match service_lock_options().open(&lock_path) {
        Ok(lock) => lock,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ControlLiveness::NotRunning);
        }
        Err(err) => {
            return Err(BatonError::Io(format!(
                "could not open service lock {lock_path:?}: {err}"
            )));
        }
    };
    let _guard = acquire_control_probe_guard(control)?;
    let outcome = lock.try_lock();
    // Release the probe's own hold *before* the guard is dropped at the
    // end of this function, so no acquirer can ever observe it.
    drop(lock);
    match outcome {
        Ok(()) => Ok(ControlLiveness::NotRunning),
        Err(TryLockError::WouldBlock) => {
            if signal {
                mailbox::atomic_write(control, CONTROL_STOP_FILE, "")?;
            }
            Ok(ControlLiveness::Live)
        }
        Err(TryLockError::Error(err)) => Err(BatonError::Io(format!(
            "could not probe service lock {control:?}: {err}"
        ))),
    }
}

pub(super) fn probe_control(control: &Path) -> Result<ControlLiveness> {
    probe_or_signal_control(control, false)
}

/// Requests a cooperative stop of a live `Run`; a no-op success when none
/// is running (idempotent, like [`mailbox::request_stop`]).
pub(super) fn request_control_stop(control: &Path) -> Result<ControlLiveness> {
    probe_or_signal_control(control, true)
}

// -- Start / control-plane request protocol --------------------------

/// Submits `spec` to a live `Run` and awaits its session id.
///
/// Fails fast (before writing anything) when no `Run` holds the control
/// lock, rather than waiting out the full await bound against a service
/// that was never started.
pub(super) fn submit_start_request(control: &Path, spec: &SessionSpec) -> Result<String> {
    let request_id = fresh_request_id();
    start_channel(control).submit(
        &request_id,
        spec,
        |control| Ok(probe_control(control)? == ControlLiveness::Live),
        |control| {
            format!(
                "no live baton service on {control:?}; start one with `baton service run [--control <dir>]` first"
            )
        },
        "session spec",
        || await_start_response(control, &request_id),
    )
}

pub(super) fn await_start_response(control: &Path, request_id: &str) -> Result<String> {
    let path = responses_dir(control).join(mailbox::file_name(request_id));
    start_channel(control).await_response(
        request_id,
        AwaitConfig::new(
            START_AWAIT_MS,
            POLL_INTERVAL_MS,
            format!("no live baton service on {control:?}; start request was not admitted"),
            "session",
        ),
        || {
            if let Ok(data) = fs::read_to_string(&path) {
                let _ = fs::remove_file(&path);
                let resp: StartResponse = serde_json::from_str(&data).map_err(|err| {
                    BatonError::Decode(format!("malformed service response {path:?}: {err}"))
                })?;
                if let Some(error) = resp.error {
                    return Err(BatonError::Io(error));
                }
                return resp
                    .session_id
                    .ok_or_else(|| {
                        BatonError::Decode(format!(
                            "service response {path:?} contained neither a session id nor an error"
                        ))
                    })
                    .map(Some);
            }
            Ok(None)
        },
        |control| Ok(probe_control(control)? == ControlLiveness::Live),
        || Ok(None),
    )
}

/// Claims and handles the next pending start request, if any.
fn process_one_request(
    control: &Path,
    isolation: &super::SessionIsolation,
) -> Result<Option<(String, SessionHandle)>> {
    start_channel(control).process_one(|request_id, claimed_path| {
        let outcome = handle_start_request(control, request_id, claimed_path, isolation)?;
        let Some((record, session)) = outcome else {
            return Ok(None);
        };
        Ok(Some((record.id, session)))
    })
}

/// The small control protocol used by a client running inside an isolated
/// session. The request is handled by the host-side `Run` process, where the
/// durable host PIDs can be probed and signalled safely.
#[derive(Debug, Serialize, Deserialize)]
enum ControlRequest {
    Status {
        session: Option<String>,
        pretty: bool,
    },
    Stop {
        session: String,
        force: bool,
    },
    TaskStatus {
        task: Option<String>,
        pretty: bool,
    },
    TaskCancel {
        task: String,
    },
}

#[derive(Debug, Serialize, Deserialize)]
struct ControlResponse {
    #[serde(default)]
    output: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

impl ControlResponse {
    fn success(output: Vec<u8>) -> Result<Self> {
        let output = String::from_utf8(output)
            .map_err(|err| BatonError::Io(format!("host-control output was not UTF-8: {err}")))?;
        Ok(Self {
            output,
            error: None,
        })
    }

    fn failure(error: BatonError) -> Self {
        Self {
            output: String::new(),
            error: Some(error.to_string()),
        }
    }
}

/// Claims and handles at most one namespace-side control request. Every
/// operation deliberately calls a local implementation, never the public
/// wrapper, so a host-side request cannot recurse back through the channel.
fn process_one_control_request<P: ServicePlatform>(control: &Path) -> Result<Option<()>> {
    control_channel(control).process_one(|request_id, claimed_path| {
        let response = match fs::read_to_string(claimed_path)
            .map_err(|err| {
                BatonError::Io(format!(
                    "could not read host-control request {claimed_path:?}: {err}"
                ))
            })
            .and_then(|data| {
                serde_json::from_str::<ControlRequest>(&data).map_err(|err| {
                    BatonError::Decode(format!(
                        "malformed host-control request {claimed_path:?}: {err}"
                    ))
                })
            }) {
            Ok(request) => {
                let mut output = Vec::new();
                let result = match request {
                    ControlRequest::Status { session, pretty } => {
                        execute_status_local(control, session.as_deref(), pretty, &mut output)
                    }
                    ControlRequest::Stop { session, force } => {
                        execute_stop_local(control, &session, force, &mut output)
                    }
                    ControlRequest::TaskStatus { task, pretty } => execute_task_status_local::<P>(
                        control,
                        task.as_deref(),
                        pretty,
                        &mut output,
                    ),
                    ControlRequest::TaskCancel { task } => {
                        execute_task_cancel_local(control, &task, &mut output)
                    }
                };
                match result {
                    Ok(()) => ControlResponse::success(output)?,
                    Err(err) => ControlResponse::failure(err),
                }
            }
            Err(err) => ControlResponse::failure(err),
        };
        control_channel(control).write_response(request_id, &response, "host-control response")?;
        Ok(Some(()))
    })
}

/// Answers a claimed start request with an admission failure the
/// supervisor can name, so the client fails immediately with the real
/// reason instead of waiting out [`START_AWAIT_MS`]. Only the response
/// write itself can still fail the request loop.
fn reject_start_request(
    control: &Path,
    request_id: &str,
    error: String,
) -> Result<Option<(SessionRecord, SessionHandle)>> {
    start_channel(control).reject(
        request_id,
        &StartResponse {
            session_id: None,
            error: Some(error),
        },
        "start response",
    )
}

/// Rejection text for a start on an inbox that a live `serve` already holds.
/// A probe that fails is not a refusal: the new `serve` meets the same fault
/// and reports it.
fn held_inbox_error(spec: &SessionSpec) -> Option<String> {
    mailbox::serve_holds(&spec.inbox)
        .unwrap_or(false)
        .then(|| format!("another baton serve already holds the inbox {}", spec.inbox))
}

/// Watches a just-spawned `serve` until it holds its inbox lock, which it
/// takes after its other startup steps, or until [`STARTUP_WAIT_MS`] passes.
/// Returns the exit status if it exited first.
///
/// Readiness needs two live reads in a row, because another probe's instant
/// hold can make one read live. A failed probe or `try_wait` counts as "not
/// known yet", so the caller keeps tracking the child.
fn startup_exit(child: &mut Child, inbox: &str) -> Option<ExitStatus> {
    let deadline = Instant::now() + Duration::from_millis(STARTUP_WAIT_MS);
    let mut was_live = false;
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            return Some(status);
        }
        let live = mailbox::serve_live(inbox).unwrap_or(false);
        if (live && was_live) || Instant::now() >= deadline {
            return None;
        }
        was_live = live;
        std::thread::sleep(Duration::from_millis(STARTUP_POLL_MS));
    }
}

/// The last non-empty line of a session's stderr log, if it has one.
#[cfg(unix)]
fn last_stderr_line(path: &Path) -> Option<String> {
    let data = fs::read(path).ok()?;
    String::from_utf8_lossy(&data)
        .lines()
        .map(str::trim)
        .rfind(|line| !line.is_empty())
        .map(str::to_string)
}

/// Error text for a `serve` that exited before its start was answered.
fn startup_exit_error(status: ExitStatus, last_stderr: Option<String>) -> String {
    let error = format!("baton serve exited during startup ({status})");
    match last_stderr {
        Some(line) => format!("{error}: {line}"),
        None => error,
    }
}

/// Error text for a live `serve` whose start identity cannot be read.
fn uncorroborated_error(pid: u32) -> String {
    format!(
        "baton serve (pid {pid}) could not be corroborated right after spawn; treating as a spawn failure"
    )
}

/// Kills and reaps a just-spawned `serve` whose start identity cannot be
/// read. Returns the exit status if it had already ended by itself.
///
/// A process that is exiting can be unreadable shortly before it can be
/// waited for. So a status from after the kill also counts as its own, unless
/// it is the kill itself.
#[cfg(unix)]
fn end_unidentified(child: &mut Child) -> Option<ExitStatus> {
    if let Ok(Some(status)) = child.try_wait() {
        return Some(status);
    }
    let _ = signal_group(child.id(), libc::SIGKILL);
    child
        .wait()
        .ok()
        .filter(|status| status.signal() != Some(libc::SIGKILL))
}

/// Kills and reaps a just-spawned `serve` whose start identity cannot be
/// read. Returns the exit status if it had already ended by itself.
///
/// The identity probe reports a process gone only once its handle is
/// signaled, so `try_wait` already sees that exit.
#[cfg(windows)]
fn end_unidentified(child: &mut Child, job: &JobHandle) -> Option<ExitStatus> {
    let exited = child.try_wait().ok().flatten();
    let _ = terminate_job(job);
    let _ = child.wait();
    exited
}

/// Answers a start request; see [`handle_start_request_with`].
pub(super) fn handle_start_request(
    control: &Path,
    request_id: &str,
    spec_path: &Path,
    isolation: &super::SessionIsolation,
) -> Result<Option<(SessionRecord, SessionHandle)>> {
    handle_start_request_with(
        control,
        request_id,
        spec_path,
        isolation,
        recorded_start_identity,
    )
}

/// Spawns the requested session, persists its [`SessionRecord`], watches its
/// startup, and answers the request with its session id. `start_identity`
/// reads the start identity of the spawned PID.
///
/// An admission failure after the request is claimed — an inbox already
/// served, a spawn failure, a post-spawn corroboration failure, a record-write
/// failure, an exit during startup — is answered as an error response and
/// reported as `Ok(None)`; only a failure to deliver a response at all is
/// propagated as `Err`.
#[cfg(unix)]
pub(super) fn handle_start_request_with(
    control: &Path,
    request_id: &str,
    spec_path: &Path,
    isolation: &super::SessionIsolation,
    start_identity: impl FnOnce(u32) -> (Option<String>, Option<i64>),
) -> Result<Option<(SessionRecord, SessionHandle)>> {
    let data = fs::read_to_string(spec_path)
        .map_err(|err| BatonError::Io(format!("could not read {spec_path:?}: {err}")))?;
    let spec: SessionSpec = serde_json::from_str(&data).map_err(|err| {
        BatonError::Decode(format!("malformed session spec {spec_path:?}: {err}"))
    })?;
    if let Err(err) = ensure_spawnable(&spec) {
        return reject_start_request(control, request_id, admission::admission_error_text(&err));
    }
    if let Some(error) = held_inbox_error(&spec) {
        return reject_start_request(control, request_id, error);
    }
    let session_id = fresh_session_id();
    let log_dir = session_logs_dir(control, &session_id);
    if let Err(err) = fs::create_dir_all(&log_dir) {
        return reject_start_request(
            control,
            request_id,
            format!("could not create {log_dir:?}: {err}"),
        );
    }
    let stderr_path = log_dir.join("stderr.log");
    let mut child = match spawn_serve_child_with_isolation(&spec, &stderr_path, isolation) {
        Ok(child) => child,
        Err(err) => {
            let _ = fs::remove_dir_all(&log_dir);
            return reject_start_request(
                control,
                request_id,
                admission::admission_error_text(&err),
            );
        }
    };
    let pid = child.id();
    let (started_at, start_epoch_secs) = start_identity(pid);
    // Everything below this point must kill+reap `child` before
    // returning: once this function stops tracking it, nothing else ever
    // does (it isn't inserted into `Run`'s `children` map, and `Drop` for
    // `std::process::Child` does not kill), so leaving it running here
    // would leak a live, unrecorded, unreapable `serve` process.
    if !spawn_start_key_ok(&started_at, &start_epoch_secs) {
        let error = match end_unidentified(&mut child) {
            Some(status) => startup_exit_error(status, last_stderr_line(&stderr_path)),
            None => uncorroborated_error(pid),
        };
        let _ = fs::remove_dir_all(&log_dir);
        return reject_start_request(control, request_id, error);
    }
    let record = SessionRecord {
        id: session_id,
        spec,
        pid,
        started_at,
        start_epoch_secs,
        stderr_path: stderr_path.display().to_string(),
    };
    if let Err(err) = write_session_record(control, &record) {
        let _ = signal_group(pid, libc::SIGKILL);
        let _ = child.wait();
        let _ = fs::remove_dir_all(&log_dir);
        return reject_start_request(control, request_id, admission::admission_error_text(&err));
    }
    // The record is already durable here, so a supervisor crash during the
    // wait leaves no untracked process.
    if let Some(status) = startup_exit(&mut child, &record.spec.inbox) {
        let error = startup_exit_error(status, last_stderr_line(&stderr_path));
        let _ = remove_session_record(control, &record.id);
        let _ = fs::remove_dir_all(&log_dir);
        return reject_start_request(control, request_id, error);
    }
    let respond = write_start_response(
        control,
        request_id,
        &StartResponse {
            session_id: Some(record.id.clone()),
            error: None,
        },
    );
    if let Err(err) = respond {
        let _ = signal_group(pid, libc::SIGKILL);
        let _ = child.wait();
        let _ = remove_session_record(control, &record.id);
        let _ = fs::remove_dir_all(&log_dir);
        return Err(err);
    }
    Ok(Some((record, child)))
}

/// Spawns the requested session, persists its [`SessionRecord`], watches its
/// startup, and answers the request with its session id. `start_identity`
/// reads the start identity of the spawned PID.
///
/// An admission failure after the request is claimed — an inbox already
/// served, a job/spawn failure, a post-spawn corroboration failure, a
/// record-write failure, an exit during startup — is answered as an error response and
/// reported as `Ok(None)`; only a failure to deliver a response at all is
/// propagated as `Err`.
#[cfg(windows)]
pub(super) fn handle_start_request_with(
    control: &Path,
    request_id: &str,
    spec_path: &Path,
    _isolation: &super::SessionIsolation,
    start_identity: impl FnOnce(u32) -> (Option<String>, Option<i64>),
) -> Result<Option<(SessionRecord, SessionHandle)>> {
    let data = fs::read_to_string(spec_path)
        .map_err(|err| BatonError::Io(format!("could not read {spec_path:?}: {err}")))?;
    let spec: SessionSpec = serde_json::from_str(&data).map_err(|err| {
        BatonError::Decode(format!("malformed session spec {spec_path:?}: {err}"))
    })?;
    if let Err(err) = ensure_spawnable(&spec) {
        return reject_start_request(control, request_id, admission::admission_error_text(&err));
    }
    if let Some(error) = held_inbox_error(&spec) {
        return reject_start_request(control, request_id, error);
    }
    let job_name = fresh_job_name("session");
    let job = match create_job(&job_name, false) {
        Ok(job) => job,
        Err(err) => {
            return reject_start_request(
                control,
                request_id,
                admission::admission_error_text(&err),
            );
        }
    };
    let mut child = match spawn_serve_child(&spec, &job_name) {
        Ok(child) => child,
        Err(err) => {
            drop(job);
            return reject_start_request(
                control,
                request_id,
                admission::admission_error_text(&err),
            );
        }
    };
    if let Err(err) =
        assign_job_to_child(&job, &child).and_then(|_| resume_initial_thread(child.id()))
    {
        let _ = terminate_job(&job);
        let _ = child.wait();
        return reject_start_request(control, request_id, admission::admission_error_text(&err));
    }
    let pid = child.id();
    let (started_at, start_epoch_secs) = start_identity(pid);
    // Everything below this point must kill+reap `child` before
    // returning: once this function stops tracking it, nothing else ever
    // does (it isn't inserted into `Run`'s `children` map, and `Drop` for
    // `std::process::Child` does not kill), so leaving it running here
    // would leak a live, unrecorded, unreapable `serve` process.
    if !spawn_start_key_ok(&started_at, &start_epoch_secs) {
        let error = match end_unidentified(&mut child, &job) {
            Some(status) => startup_exit_error(status, None),
            None => uncorroborated_error(pid),
        };
        return reject_start_request(control, request_id, error);
    }
    let record = SessionRecord {
        id: fresh_session_id(),
        spec,
        pid,
        started_at,
        start_epoch_secs,
        job: Some(job_name),
    };
    if let Err(err) = write_session_record(control, &record) {
        let _ = terminate_job(&job);
        let _ = child.wait();
        return reject_start_request(control, request_id, admission::admission_error_text(&err));
    }
    // The record is already durable here, so a supervisor crash during the
    // wait leaves no untracked process.
    if let Some(status) = startup_exit(&mut child, &record.spec.inbox) {
        let _ = terminate_job(&job);
        let _ = remove_session_record(control, &record.id);
        return reject_start_request(control, request_id, startup_exit_error(status, None));
    }
    let respond = write_start_response(
        control,
        request_id,
        &StartResponse {
            session_id: Some(record.id.clone()),
            error: None,
        },
    );
    if let Err(err) = respond {
        let _ = terminate_job(&job);
        let _ = child.wait();
        let _ = remove_session_record(control, &record.id);
        return Err(err);
    }
    Ok(Some((
        record,
        RunningSession {
            child: Some(child),
            job: Some(job),
        },
    )))
}

/// Resolves the currently-running `baton` binary, so `Run` spawns
/// `serve` sessions via the same executable rather than trusting `PATH`.
pub(super) fn current_baton_exe() -> Result<std::path::PathBuf> {
    std::env::current_exe().map_err(|err| {
        BatonError::Io(format!(
            "could not resolve the running baton executable: {err}"
        ))
    })
}

/// Builds the `baton serve` argv equivalent to `spec`.
pub(super) fn serve_argv(spec: &SessionSpec) -> Vec<String> {
    let mut argv = vec![
        "serve".to_string(),
        "--inbox".to_string(),
        spec.inbox.clone(),
        "--outbox".to_string(),
        spec.outbox.clone(),
    ];
    if let Some(poll_ms) = spec.poll_ms {
        argv.push("--poll-ms".to_string());
        argv.push(poll_ms.to_string());
    }
    if let Some(retention_ms) = spec.retention_ms {
        argv.push("--retention".to_string());
        argv.push(retention_ms.to_string());
    }
    if let Some(agent_cmd) = &spec.agent_cmd {
        argv.push("--agent-cmd".to_string());
        argv.push(agent_cmd.clone());
        for arg in &spec.agent_args {
            argv.push("--agent-arg".to_string());
            argv.push(arg.clone());
        }
        if let Some(cwd) = &spec.agent_cwd {
            argv.push("--agent-cwd".to_string());
            argv.push(cwd.clone());
        }
        if let Some(timeout_ms) = spec.agent_timeout_ms {
            argv.push("--agent-timeout-ms".to_string());
            argv.push(timeout_ms.to_string());
        }
        if let Some(output) = &spec.agent_output {
            argv.push("--agent-output".to_string());
            argv.push(output.clone());
            if let Some(key) = &spec.agent_result_key {
                argv.push("--agent-result-key".to_string());
                argv.push(key.clone());
            }
        }
        if let Some(batch_max) = spec.agent_batch_max {
            argv.push("--agent-batch-max".to_string());
            argv.push(batch_max.to_string());
        }
        if let Some(input) = &spec.agent_input {
            argv.push("--agent-input".to_string());
            argv.push(input.clone());
        }
    }
    if let Some(role) = &spec.role {
        argv.push("--role".to_string());
        argv.push(role.clone());
    }
    if let Some(registry) = &spec.registry {
        argv.push("--registry".to_string());
        argv.push(registry.clone());
    }
    argv
}

/// Rejects a claimed start request whose spec has no `agent_cmd` in a
/// build with no local provider — such a `serve` would still spawn as a
/// process and only usage-error internally, turning a rejected start into
/// what looks like a crashed session. Called from both platforms'
/// [`handle_start_request`], the sole path into [`spawn_serve_child`], so a
/// legacy `agent_cmd: null` record is rejected the same way as a fresh one.
#[cfg(not(feature = "local"))]
pub(super) fn ensure_spawnable(spec: &SessionSpec) -> Result<()> {
    if spec.agent_cmd.is_none() {
        return Err(BatonError::Usage(
            "session spec has no agent_cmd; this build is harness-only (the \
             `local` feature is disabled) and cannot run the in-process \
             participant fallback — resubmit with --agent-cmd, or rebuild \
             with --features local"
                .to_string(),
        ));
    }
    Ok(())
}

#[cfg(feature = "local")]
pub(super) fn ensure_spawnable(_spec: &SessionSpec) -> Result<()> {
    Ok(())
}

// -- Task control-plane request protocol -------------------------------
//
// A `baton task` reaches the live `Run` loop through the identical
// atomic-rename request protocol as a session `Start` (its own
// `task-requests/`/`task-processing/`/`task-responses/` directories, so
// the two schemas — `SessionSpec` and `TaskSpec` — are never comingled in
// the same request file). `Run`'s own tick is the sole writer of a
// task's terminal state and the sole deliverer of its events; `Cancel`
// (below, alongside `Status`) instead acts directly on the durable
// `TaskRecord`'s PID, exactly like `Stop` does for a session, so both
// keep working even when `Run` itself is not currently alive.

/// Submits `spec` through the shared request channel and awaits its task
/// id. The task response claim and rollback transaction remain specific
/// to this caller. Credential values are scrubbed first, so they never
/// reach the request file; the task inherits them from the service.
pub(super) fn submit_task_start_request(control: &Path, spec: &TaskSpec) -> Result<String> {
    let mut spec = spec.clone();
    let dropped = spec.scrub_credential_env();
    if !dropped.is_empty() {
        eprintln!(
            "warning: task start does not forward credential env {}; the task inherits them from the service environment",
            dropped.join(", ")
        );
    }
    let request_id = fresh_request_id();
    task_channel(control).submit(
        &request_id,
        &spec,
        |control| Ok(probe_control(control)? == ControlLiveness::Live),
        |control| {
            format!(
                "no live baton service on {control:?}; start one with `baton service run [--control <dir>]` first"
            )
        },
        "task spec",
        || await_task_start_response(control, &request_id),
    )
}

fn await_task_start_response(control: &Path, request_id: &str) -> Result<String> {
    task_channel(control).await_response(
        request_id,
        AwaitConfig::new(
            START_AWAIT_MS,
            POLL_INTERVAL_MS,
            format!("no live baton service on {control:?}; task start request was not admitted"),
            "task",
        ),
        || {
            take_task_start_response(control, request_id).and_then(|response| {
                response.map_or(Ok(None), |response| {
                    task_start_response_id(control, request_id, response).map(Some)
                })
            })
        },
        |control| Ok(probe_control(control)? == ControlLiveness::Live),
        || {
            // The supervisor can write its response just before dropping
            // the control lock. Re-check the response after observing the
            // released lock so a successful admission wins this race. The
            // admission lock keeps a newly-started supervisor from
            // processing the request between this check and the rollback
            // marker.
            let _admission = acquire_admission_lock(control)?;
            if let Some(response) = take_task_start_response_locked(control, request_id)? {
                return task_start_response_id(control, request_id, response).map(Some);
            }
            if task_start_ack_exists(control, request_id)? {
                return Err(BatonError::Io(format!(
                    "task start response for {request_id} was already consumed"
                )));
            }
            mark_task_start_rollback(control, request_id)?;
            discard_pending_task_start_request(control, request_id)?;
            Err(BatonError::Io(format!(
                "no live baton service on {control:?}; task start request was not admitted"
            )))
        },
    )
}

/// Takes a task-start response if the supervisor has written one.
///
/// The admission lock serializes the claim with response publication,
/// phase persistence, and startup reconciliation. The acknowledgement is
/// durable before the private claim is removed.
pub(super) fn take_task_start_response(
    control: &Path,
    request_id: &str,
) -> Result<Option<TaskStartResponse>> {
    if !task_start_response_boundary_exists(control, request_id)? {
        return Ok(None);
    }
    let _admission = acquire_admission_lock(control)?;
    take_task_start_response_locked(control, request_id)
}

// -- Task records -------------------------------------------------------

#[derive(Debug, PartialEq, Eq)]
pub(super) struct CleanupResidue {
    pub(super) kind: &'static str,
    pub(super) id: String,
    pid: u32,
    pub(super) liveness: Liveness,
    argv: String,
    pub(super) disposition: CleanupDisposition,
}

impl CleanupResidue {
    /// Whether this is a session kept because its `serve` could not be
    /// identified, which leaves the holder of its inbox unknown too.
    fn inbox_holder_unknown(&self) -> bool {
        self.kind == "session"
            && self.liveness == Liveness::Unresolved
            && self.disposition == CleanupDisposition::Kept
    }
}

/// What cleanup did with a record it could not simply finish.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CleanupDisposition {
    /// Still live or unresolved: the record stays on disk and the command
    /// fails, so a later stop can retry.
    Kept,
    /// `--force` with no proved target: the record was removed without
    /// signalling anything.
    DroppedUnsignalled,
    /// `--force` sent SIGTERM, then could not re-prove the target before
    /// SIGKILL. The record was removed (a retry could not prove it either)
    /// and the command fails, since descendants may survive.
    #[cfg_attr(windows, allow(dead_code))]
    DroppedAfterTerm,
}

/// Outcome of one forced Unix process-group signal sequence.
#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ForceSignal {
    /// Identity was not proved before SIGTERM; nothing was sent.
    NotSignalled,
    /// SIGTERM and SIGKILL were both sent, or SIGTERM was sent and the
    /// group was then gone.
    Signalled,
    /// SIGTERM was sent, but SIGKILL was skipped because identity could not
    /// be re-proved while the group may still have members.
    TermOnly,
}

#[cfg(unix)]
impl ForceSignal {
    /// The residue disposition this outcome leaves behind, if any.
    fn dropped(self) -> Option<CleanupDisposition> {
        match self {
            ForceSignal::NotSignalled => Some(CleanupDisposition::DroppedUnsignalled),
            ForceSignal::Signalled => None,
            ForceSignal::TermOnly => Some(CleanupDisposition::DroppedAfterTerm),
        }
    }
}

/// The forced SIGTERM/SIGKILL sequence with its probes injected: `prove`
/// is re-checked immediately before each signal, and `group_exists` (an
/// existence probe that sends nothing) decides whether a skipped SIGKILL
/// could have left anything behind.
#[cfg(unix)]
pub(super) fn force_signal_group_with(
    mut prove: impl FnMut() -> bool,
    group_exists: impl FnOnce() -> bool,
    mut signal: impl FnMut(libc::c_int),
) -> ForceSignal {
    if !prove() {
        return ForceSignal::NotSignalled;
    }
    signal(libc::SIGTERM);
    if prove() {
        signal(libc::SIGKILL);
        ForceSignal::Signalled
    } else if group_exists() {
        ForceSignal::TermOnly
    } else {
        ForceSignal::Signalled
    }
}

/// `--force` for one Unix record: signals its process group only while the
/// persisted start key proves the recorded leader (see
/// [`recorded_group_signal_proved`]).
#[cfg(unix)]
fn force_signal_group(
    pid: u32,
    started_at: Option<&str>,
    start_epoch_secs: Option<i64>,
) -> Option<CleanupDisposition> {
    force_signal_group_with(
        || recorded_group_signal_proved(pid, started_at, start_epoch_secs),
        || process_group_may_exist(pid),
        |sig| {
            let _ = signal_group(pid, sig);
        },
    )
    .dropped()
}

/// `--force` for one Windows record: terminates its resolvable Job Object,
/// else its recorded PID only when the creation-time key matches on the
/// termination handle. Returns `DroppedUnsignalled` when nothing was
/// terminated.
#[cfg(windows)]
fn force_terminate_record(
    kind: &str,
    id: &str,
    job: Option<&str>,
    pid: u32,
    started_at: Option<&str>,
) -> Option<CleanupDisposition> {
    let job_available = record_job_available(job);
    let term = matches!(
        force_terminate_record_job(job, pid, started_at, "-TERM"),
        Ok(true)
    );
    let kill = matches!(
        force_terminate_record_job(job, pid, started_at, "-KILL"),
        Ok(true)
    );
    if !(term || kill) {
        return Some(CleanupDisposition::DroppedUnsignalled);
    }
    if !job_available {
        eprintln!(
            "warning: forced Windows cleanup of {kind} {id} reached only recorded pid {pid}; descendants may survive"
        );
    }
    None
}

fn task_recorded_argv(record: &TaskRecord) -> String {
    std::iter::once(record.spec.command.as_str())
        .chain(record.spec.args.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join(" ")
}

fn session_recorded_argv(record: &SessionRecord) -> String {
    serve_argv(&record.spec).join(" ")
}

/// A report entry for a task record cleanup could not simply finish.
fn task_residue(
    record: &TaskRecord,
    liveness: Liveness,
    disposition: CleanupDisposition,
) -> CleanupResidue {
    CleanupResidue {
        kind: "task",
        id: record.id.clone(),
        pid: record.pid,
        liveness,
        argv: task_recorded_argv(record),
        disposition,
    }
}

fn session_residue(
    record: &SessionRecord,
    liveness: Liveness,
    disposition: CleanupDisposition,
) -> CleanupResidue {
    CleanupResidue {
        kind: "session",
        id: record.id.clone(),
        pid: record.pid,
        liveness,
        argv: session_recorded_argv(record),
        disposition,
    }
}

/// Cancels and reaps every task owned by `session_id`, regardless of
/// each task's own callback target — the callback mailbox/role is a
/// delivery target only, never the ownership or reaping boundary. Called
/// from [`stop_session_record_with_wait`], so this runs on both
/// `Stop <session>` and `Teardown` (which stops every session).
/// Unresolved records survive unless `force` is set.
///
/// `wait` is the grace-window sleep, injected so tests can drive the
/// escalation ladder without the wall clock. It runs through
/// [`AdmissionGuard::unlocked_wait`], so admission stays available for its
/// duration; every mutation around it holds the lock.
#[cfg(unix)]
pub(super) fn reap_session_tasks_with_wait(
    admission: &mut AdmissionGuard,
    session_id: &str,
    force: bool,
    wait: impl Fn(&TaskRecord, u64),
) -> Result<(Vec<CleanupResidue>, std::collections::HashSet<String>)> {
    let control = admission.control();
    let ids = admission.task_ids_for_session(session_id)?;
    let mut handled = std::collections::HashSet::new();
    let mut residue = Vec::new();
    for id in ids {
        handled.insert(id.clone());
        let Some(mut record) = admission.cached_task(&id).cloned() else {
            continue;
        };
        if record.state != TaskState::Running {
            remove_reaped_task_record(control, &record)?;
            continue;
        }
        // The cached copy says Running; confirm before acting on it —
        // the supervisor's own tick can have terminalized it since this
        // guard classified it.
        match read_task_record(control, &id)? {
            Some(fresh) => record = fresh,
            None => continue,
        }
        #[cfg(test)]
        TASK_CONFIRM_READS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if record.state != TaskState::Running {
            remove_reaped_task_record(control, &record)?;
            continue;
        }
        let mut liveness = task_execution_liveness(&record);
        if force {
            if liveness != Liveness::Dead
                && let Some(disposition) = force_signal_group(
                    record.pid,
                    record.started_at.as_deref(),
                    record.start_epoch_secs,
                )
            {
                residue.push(task_residue(&record, liveness, disposition));
            }
            remove_reaped_task_record(control, &record)?;
            continue;
        }
        if liveness == Liveness::Unresolved {
            residue.push(task_residue(&record, liveness, CleanupDisposition::Kept));
            continue;
        }
        let mut term_sent = false;
        if liveness == Liveness::Live {
            let _ = signal_group(record.pid, libc::SIGTERM);
            term_sent = true;
        }
        if liveness != Liveness::Dead
            && let Some(terminal) =
                wait_then_recheck_terminal(admission, &record, &mut liveness, KILL_GRACE_MS, &wait)?
        {
            remove_reaped_task_record(control, &terminal)?;
            continue;
        }
        if liveness == Liveness::Live && !term_sent {
            let _ = signal_group(record.pid, libc::SIGTERM);
            if let Some(terminal) =
                wait_then_recheck_terminal(admission, &record, &mut liveness, KILL_GRACE_MS, &wait)?
            {
                remove_reaped_task_record(control, &terminal)?;
                continue;
            }
        }
        if liveness == Liveness::Live {
            let _ = signal_group(record.pid, libc::SIGKILL);
            if let Some(terminal) =
                wait_then_recheck_terminal(admission, &record, &mut liveness, KILL_GRACE_MS, &wait)?
            {
                remove_reaped_task_record(control, &terminal)?;
                continue;
            }
        }
        if liveness == Liveness::Dead {
            remove_reaped_task_record(control, &record)?;
        } else {
            residue.push(task_residue(&record, liveness, CleanupDisposition::Kept));
        }
    }
    Ok((residue, handled))
}

/// Cancels and reaps every task owned by `session_id`, regardless of
/// each task's own callback target — the callback mailbox/role is a
/// delivery target only, never the ownership or reaping boundary. Called
/// from [`stop_session_record_with_wait`], so this runs on both
/// `Stop <session>` and `Teardown` (which stops every session).
/// Unresolved records survive unless `force` is set.
///
/// `wait` is the grace-window sleep, injected so tests can drive the
/// escalation ladder without the wall clock. It runs through
/// [`AdmissionGuard::unlocked_wait`], so admission stays available for its
/// duration; every mutation around it holds the lock.
#[cfg(windows)]
pub(super) fn reap_session_tasks_with_wait(
    admission: &mut AdmissionGuard,
    session_id: &str,
    force: bool,
    wait: impl Fn(&TaskRecord, u64),
) -> Result<(Vec<CleanupResidue>, std::collections::HashSet<String>)> {
    let control = admission.control();
    let ids = admission.task_ids_for_session(session_id)?;
    let mut handled = std::collections::HashSet::new();
    let mut residue = Vec::new();
    for id in ids {
        handled.insert(id.clone());
        let Some(mut record) = admission.cached_task(&id).cloned() else {
            continue;
        };
        if record.state != TaskState::Running {
            remove_reaped_task_record(control, &record)?;
            continue;
        }
        // The cached copy says Running; confirm before acting on it — the
        // supervisor's own tick can have terminalized it since this guard
        // classified it.
        match read_task_record(control, &id)? {
            Some(fresh) => record = fresh,
            None => continue,
        }
        #[cfg(test)]
        TASK_CONFIRM_READS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if record.state != TaskState::Running {
            remove_reaped_task_record(control, &record)?;
            continue;
        }
        let mut liveness = is_task_alive(&record);
        if force {
            if liveness != Liveness::Dead
                && let Some(disposition) = force_terminate_record(
                    "task",
                    &record.id,
                    record.job.as_deref(),
                    record.pid,
                    record.started_at.as_deref(),
                )
            {
                residue.push(task_residue(&record, liveness, disposition));
            }
            remove_reaped_task_record(control, &record)?;
            continue;
        }
        if liveness == Liveness::Unresolved {
            residue.push(task_residue(&record, liveness, CleanupDisposition::Kept));
            continue;
        }
        let mut term_sent = false;
        if liveness == Liveness::Live {
            let _ = terminate_record_job_or_pid(
                record.job.as_deref(),
                record.pid,
                record.started_at.as_deref(),
                "-TERM",
            );
            term_sent = true;
        }
        if liveness != Liveness::Dead
            && let Some(terminal) =
                wait_then_recheck_terminal(admission, &record, &mut liveness, KILL_GRACE_MS, &wait)?
        {
            remove_reaped_task_record(control, &terminal)?;
            continue;
        }
        if liveness == Liveness::Live && !term_sent {
            let _ = terminate_record_job_or_pid(
                record.job.as_deref(),
                record.pid,
                record.started_at.as_deref(),
                "-TERM",
            );
            if let Some(terminal) =
                wait_then_recheck_terminal(admission, &record, &mut liveness, KILL_GRACE_MS, &wait)?
            {
                remove_reaped_task_record(control, &terminal)?;
                continue;
            }
        }
        if liveness == Liveness::Live {
            let _ = terminate_record_job_or_pid(
                record.job.as_deref(),
                record.pid,
                record.started_at.as_deref(),
                "-KILL",
            );
            if let Some(terminal) =
                wait_then_recheck_terminal(admission, &record, &mut liveness, KILL_GRACE_MS, &wait)?
            {
                remove_reaped_task_record(control, &terminal)?;
                continue;
            }
        }
        if liveness == Liveness::Dead {
            remove_reaped_task_record(control, &record)?;
        } else {
            residue.push(task_residue(&record, liveness, CleanupDisposition::Kept));
        }
    }
    Ok((residue, handled))
}

/// Runs one grace wait like [`AdmissionGuard::unlocked_wait`], then
/// re-reads this one record directly: the daemon's own supervisor tick
/// can persist a terminal state for it while the lock was released
/// (`task_tick::finalize_task`), and a definitive terminal record beats
/// continuing the probe-based ladder on a now-stale `Running` copy,
/// whose pid could since have been reused by an unrelated process.
/// Returns the terminal record to remove without further signaling, or
/// `None` when the record is still genuinely `Running` and the wait's
/// own probe verdict (written back into `liveness`) should govern.
#[cfg(unix)]
fn wait_then_recheck_terminal(
    admission: &mut AdmissionGuard,
    record: &TaskRecord,
    liveness: &mut Liveness,
    grace_ms: u64,
    wait: &impl Fn(&TaskRecord, u64),
) -> Result<Option<TaskRecord>> {
    *liveness = admission.unlocked_wait(|| {
        wait(record, grace_ms);
        task_execution_liveness_after_retry(record, grace_ms)
    })?;
    #[cfg(test)]
    TASK_CONFIRM_READS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    match read_task_record(admission.control(), &record.id)? {
        Some(fresh) if fresh.state != TaskState::Running => Ok(Some(fresh)),
        _ => Ok(None),
    }
}

/// Runs one grace wait like [`AdmissionGuard::unlocked_wait`], then
/// re-reads this one record directly: the daemon's own supervisor tick can
/// persist a terminal state for it while the lock was released
/// (`task_tick::finalize_task`), and a definitive terminal record beats
/// continuing the probe-based ladder on a now-stale `Running` copy, whose
/// pid could since have been reused by an unrelated process. Returns the
/// terminal record to remove without further signaling, or `None` when the
/// record is still genuinely `Running` and the wait's own probe verdict
/// (written back into `liveness`) should govern.
#[cfg(windows)]
fn wait_then_recheck_terminal(
    admission: &mut AdmissionGuard,
    record: &TaskRecord,
    liveness: &mut Liveness,
    grace_ms: u64,
    wait: &impl Fn(&TaskRecord, u64),
) -> Result<Option<TaskRecord>> {
    *liveness = admission.unlocked_wait(|| {
        wait(record, grace_ms);
        cleanup_liveness_after_pid_signal(is_task_alive(record), record.pid)
    })?;
    #[cfg(test)]
    TASK_CONFIRM_READS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    match read_task_record(admission.control(), &record.id)? {
        Some(fresh) if fresh.state != TaskState::Running => Ok(Some(fresh)),
        _ => Ok(None),
    }
}

/// Accounts for every task record owned by `session_id` that the reaper's
/// snapshot could have missed, without ever releasing the admission lock.
///
/// A task start admitted while [`AdmissionGuard::unlocked_wait`] had the
/// lock released lands outside [`reap_session_tasks_with_wait`]'s
/// listing. This pass re-lists under the still-held lock and closes that
/// gap for every state
/// such a record can be in by now — including a terminal one, since the
/// supervisor can tick a racing task to `Completed`/`Failed`/`Cancelled`/
/// `Timeout` before we look.
///
/// It performs no waits, so nothing can be admitted while it runs and one
/// pass suffices. A record still `Running` and `Live`/`Unresolved` is
/// reported rather than put through the grace ladder: granting it grace
/// would mean releasing the lock again and reopening the race. That costs
/// nothing, because such a record can only exist on a path that already
/// fails (see [`AdmissionGuard`]), so the stop exits non-zero, the session
/// record is retained, and the next stop applies the full ladder. Under
/// `force` it mirrors the reaper's force branch instead, so `--force`
/// still leaves no record behind.
#[cfg(unix)]
pub(super) fn rescan_owned_tasks(
    admission: &mut AdmissionGuard,
    session_id: &str,
    force: bool,
    handled: &std::collections::HashSet<String>,
    residue: &mut Vec<CleanupResidue>,
) -> Result<()> {
    let control = admission.control();
    let ids = admission.task_ids_for_session(session_id)?;
    for id in ids {
        if handled.contains(&id) {
            continue;
        }
        let Some(cached) = admission.cached_task(&id).cloned() else {
            continue;
        };
        // A cached terminal entry is trusted directly, same rule as the
        // reaper; a cached Running entry was never handled by reap's own
        // pass, so it still needs one direct confirmation before this
        // pass decides anything from it.
        let record = if cached.state != TaskState::Running {
            cached
        } else {
            match read_task_record(control, &id)? {
                Some(fresh) => fresh,
                None => continue,
            }
        };
        if record.state != TaskState::Running {
            remove_reaped_task_record(control, &record)?;
            continue;
        }
        // The same probe the reaper's first pass uses, so a record that
        // only this pass sees is judged identically. The non-retrying
        // form: this pass must never sleep.
        let liveness = task_execution_liveness(&record);
        if force {
            if liveness != Liveness::Dead
                && let Some(disposition) = force_signal_group(
                    record.pid,
                    record.started_at.as_deref(),
                    record.start_epoch_secs,
                )
            {
                residue.push(task_residue(&record, liveness, disposition));
            }
            remove_reaped_task_record(control, &record)?;
            continue;
        }
        if liveness == Liveness::Dead {
            remove_reaped_task_record(control, &record)?;
        } else {
            residue.push(task_residue(&record, liveness, CleanupDisposition::Kept));
        }
    }
    Ok(())
}

/// Accounts for every task record owned by `session_id` that the reaper's
/// snapshot could have missed, without ever releasing the admission lock.
///
/// A task start admitted while [`AdmissionGuard::unlocked_wait`] had the
/// lock released lands outside [`reap_session_tasks_with_wait`]'s listing.
/// This pass re-lists under the still-held lock and closes that gap for
/// every state such a record can be in by now — including a terminal one,
/// since the supervisor can tick a racing task to
/// `Completed`/`Failed`/`Cancelled`/`Timeout` before we look.
///
/// It performs no waits, so nothing can be admitted while it runs and one
/// pass suffices. A record still `Running` and `Live`/`Unresolved` is
/// reported rather than put through the grace ladder: granting it grace
/// would mean releasing the lock again and reopening the race. That costs
/// nothing, because such a record can only exist on a path that already
/// fails (see [`AdmissionGuard`]), so the stop exits non-zero, the session
/// record is retained, and the next stop applies the full ladder. Under
/// `force` it mirrors the reaper's force branch instead, so `--force`
/// still leaves no record behind.
#[cfg(windows)]
pub(super) fn rescan_owned_tasks(
    admission: &mut AdmissionGuard,
    session_id: &str,
    force: bool,
    handled: &std::collections::HashSet<String>,
    residue: &mut Vec<CleanupResidue>,
) -> Result<()> {
    let control = admission.control();
    let ids = admission.task_ids_for_session(session_id)?;
    for id in ids {
        if handled.contains(&id) {
            continue;
        }
        let Some(cached) = admission.cached_task(&id).cloned() else {
            continue;
        };
        // A cached terminal entry is trusted directly, same rule as the
        // reaper; a cached Running entry was never handled by reap's own
        // pass, so it still needs one direct confirmation before this pass
        // decides anything from it.
        let record = if cached.state != TaskState::Running {
            cached
        } else {
            match read_task_record(control, &id)? {
                Some(fresh) => fresh,
                None => continue,
            }
        };
        if record.state != TaskState::Running {
            remove_reaped_task_record(control, &record)?;
            continue;
        }
        // The same probe the reaper's first pass uses, so a record that
        // only this pass sees is judged identically. The non-retrying
        // form: this pass must never sleep.
        let liveness = is_task_alive(&record);
        if force {
            if liveness != Liveness::Dead
                && let Some(disposition) = force_terminate_record(
                    "task",
                    &record.id,
                    record.job.as_deref(),
                    record.pid,
                    record.started_at.as_deref(),
                )
            {
                residue.push(task_residue(&record, liveness, disposition));
            }
            remove_reaped_task_record(control, &record)?;
            continue;
        }
        if liveness == Liveness::Dead {
            remove_reaped_task_record(control, &record)?;
        } else {
            residue.push(task_residue(&record, liveness, CleanupDisposition::Kept));
        }
    }
    Ok(())
}

// -- Task cancel sentinel -----------------------------------------------
//
// Mirrors `service.stop`/`serve.stop`: a per-task cooperative sentinel
// `Cancel` drops before signalling, so `Run`'s own tick — the sole
// writer of terminal state — can attribute the reap it later observes to
// `cancelled` rather than misreading a forced exit as `failed`.

pub(super) fn request_task_cancel_sentinel(control: &Path, task_id: &str) -> Result<()> {
    let dir = task_cancel_dir(control);
    fs::create_dir_all(&dir)
        .map_err(|err| BatonError::Io(format!("could not create {dir:?}: {err}")))?;
    mailbox::atomic_write(&dir, &mailbox::file_name(task_id), "")
}

// -- Liveness -----------------------------------------------------------

#[cfg(all(unix, target_os = "linux"))]
pub(super) fn is_session_alive(record: &SessionRecord) -> Liveness {
    session_liveness(record).0
}

#[cfg(all(unix, not(target_os = "linux")))]
pub(super) fn is_session_alive(record: &SessionRecord) -> Liveness {
    session_liveness(record).0
}

#[cfg(windows)]
pub(super) fn is_session_alive(record: &SessionRecord) -> Liveness {
    session_liveness(record).0
}

// -- Session records ------------------------------------------------------

#[cfg(unix)]
pub(super) fn session_logs_dir(control: &Path, session_id: &str) -> std::path::PathBuf {
    sessions_dir(control).join(session_id)
}

fn public_liveness(liveness: Liveness) -> SessionLiveness {
    match liveness {
        Liveness::Live => SessionLiveness::Live,
        Liveness::Dead => SessionLiveness::Dead,
        Liveness::Unresolved => SessionLiveness::Unresolved,
    }
}

/// Builds the durable session read model used by both `service status` and
/// read-only picker consumers. Keeping the record enumeration and process
/// identity probe here prevents a second caller from drifting from the
/// service-status safety rules.
pub(super) fn session_views(control: &Path, session: Option<&str>) -> Result<Vec<SessionView>> {
    let records = match session {
        Some(id) => read_session_record(control, id)?.into_iter().collect(),
        None => list_session_records(control)?,
    };
    Ok(records.into_iter().map(session_view).collect())
}

/// Every session, handing each malformed record it skips to `on_malformed`.
pub(super) fn session_views_with(
    control: &Path,
    on_malformed: impl FnMut(&str),
) -> Result<Vec<SessionView>> {
    let records = list_session_records_with(control, on_malformed)?;
    Ok(records.into_iter().map(session_view).collect())
}

fn session_view(record: SessionRecord) -> SessionView {
    let liveness = public_liveness(is_session_alive(&record));
    let stderr_path = {
        #[cfg(unix)]
        {
            Some(std::path::PathBuf::from(&record.stderr_path))
        }
        #[cfg(not(unix))]
        {
            None
        }
    };
    SessionView {
        id: record.id,
        pid: record.pid,
        spec: record.spec,
        liveness,
        stderr_path,
    }
}

// -- CLI-facing operations ---------------------------------------------

#[derive(Serialize)]
struct SessionStatusView<'a> {
    id: &'a str,
    pid: u32,
    live: bool,
    liveness: SessionLiveness,
    inbox: &'a str,
    #[cfg(unix)]
    stderr_path: String,
}

/// A live daemon's self-recorded identity, written by [`run_service`] into
/// [`CONTROL_INFO_FILE`] and surfaced by [`execute_status`] so a client can
/// diff it against its own resolved binary.
#[derive(Serialize, Deserialize)]
struct DaemonInfo {
    exe: String,
    version: String,
    #[serde(default = "default_pid_isolation")]
    pid_isolation: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pid_isolation_launcher: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pid_namespace: Option<u64>,
}

fn default_pid_isolation() -> String {
    "unavailable".to_string()
}

#[derive(Serialize)]
struct ServiceStatusView<'a> {
    service_running: bool,
    control: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    daemon: Option<DaemonInfo>,
    sessions: Vec<SessionStatusView<'a>>,
}

/// Reads and parses [`CONTROL_INFO_FILE`], returning `None` on any failure
/// (missing file, truncated/invalid JSON) rather than erroring — a daemon
/// that crashed between acquiring the control lock and finishing this
/// write must never turn `service status` into a hard failure.
fn read_daemon_info(control: &Path) -> Option<DaemonInfo> {
    let contents = fs::read_to_string(control.join(CONTROL_INFO_FILE)).ok()?;
    serde_json::from_str(&contents).ok()
}

/// Returns whether this client is in a different PID namespace from the
/// live or last-known host service. An absent `pid_namespace` is an old
/// service.info.json, and therefore intentionally preserves the old
/// direct-launch behavior.
pub(super) fn control_request_requires_host_proxy(control: &Path) -> bool {
    let Some(info) = read_daemon_info(control) else {
        return false;
    };
    let Some(host_namespace) = info.pid_namespace else {
        return false;
    };
    crate::identity::pid_namespace_id()
        .is_some_and(|client_namespace| client_namespace != host_namespace)
}

fn take_control_response(control: &Path, request_id: &str) -> Result<Option<ControlResponse>> {
    let path = control_responses_dir(control).join(mailbox::file_name(request_id));
    let Ok(data) = fs::read_to_string(&path) else {
        return Ok(None);
    };
    let _ = fs::remove_file(&path);
    serde_json::from_str(&data).map(Some).map_err(|err| {
        BatonError::Decode(format!("malformed host-control response {path:?}: {err}"))
    })
}

fn await_control_response(control: &Path, request_id: &str) -> Result<ControlResponse> {
    control_channel(control).await_response(
        request_id,
        AwaitConfig::new(
            CONTROL_AWAIT_MS,
            POLL_INTERVAL_MS,
            format!("no live baton service on {control:?}; host-control request was not admitted"),
            "host-control request",
        ),
        || take_control_response(control, request_id),
        |control| Ok(probe_control(control)? == ControlLiveness::Live),
        || take_control_response(control, request_id),
    )
}

fn submit_control_request(control: &Path, request: &ControlRequest) -> Result<ControlResponse> {
    let request_id = fresh_request_id();
    control_channel(control).submit(
        &request_id,
        request,
        |control| Ok(probe_control(control)? == ControlLiveness::Live),
        |control| {
            format!("no live baton service on {control:?}; host-control request was not admitted")
        },
        "host-control request",
        || await_control_response(control, &request_id),
    )
}

fn write_control_response(response: ControlResponse, mut out: impl Write) -> Result<()> {
    if let Some(error) = response.error {
        return Err(BatonError::Io(error));
    }
    out.write_all(response.output.as_bytes()).map_err(io_err)
}

pub(super) fn execute_status(
    control: &Path,
    session: Option<&str>,
    pretty: bool,
    out: impl Write,
) -> Result<()> {
    if control_request_requires_host_proxy(control) {
        return write_control_response(
            submit_control_request(
                control,
                &ControlRequest::Status {
                    session: session.map(str::to_string),
                    pretty,
                },
            )?,
            out,
        );
    }
    execute_status_local(control, session, pretty, out)
}

fn execute_status_local(
    control: &Path,
    session: Option<&str>,
    pretty: bool,
    mut out: impl Write,
) -> Result<()> {
    let service_running = probe_control(control)? == ControlLiveness::Live;
    let daemon = service_running.then(|| read_daemon_info(control)).flatten();
    let records = session_views(control, session)?;
    let sessions = records
        .iter()
        .map(|record| SessionStatusView {
            id: &record.id,
            pid: record.pid,
            live: record.liveness.is_live(),
            liveness: record.liveness,
            inbox: &record.spec.inbox,
            #[cfg(unix)]
            stderr_path: record
                .stderr_path
                .as_ref()
                .map(|path| path.display().to_string())
                .unwrap_or_default(),
        })
        .collect();
    let view = ServiceStatusView {
        service_running,
        control: control.display().to_string(),
        daemon,
        sessions,
    };
    let json = crate::cli::to_user_json(&view, pretty, "service status")?;
    writeln!(out, "{json}").map_err(io_err)
}

/// Prints one session's serve outcome summary as JSON (`service outcome`,
/// #391). The summary lives in the session's own inbox, written by the serve
/// child as each invocation finishes — the client never reads the outbox
/// archive, so the read costs the same regardless of the archive's size.
/// An unknown session and a known session whose serve has not recorded any
/// outcome yet are distinct errors.
pub(super) fn execute_outcome(
    control: &Path,
    session: &str,
    pretty: bool,
    mut out: impl Write,
) -> Result<()> {
    let record = read_session_record(control, session)?.ok_or_else(|| {
        BatonError::Io(format!("no session {session:?} on {}", control.display()))
    })?;
    let inbox = std::path::Path::new(&record.spec.inbox);
    let summary = crate::outcome::read(inbox)?.ok_or_else(|| {
        BatonError::Io(format!(
            "no outcome summary for session {session:?} at {:?}: the serve has not recorded any invocation",
            inbox.join(crate::outcome::OUTCOME_FILE)
        ))
    })?;
    let json = crate::cli::to_user_json(&summary, pretty, "service outcome")?;
    writeln!(out, "{json}").map_err(io_err)
}

/// The operator-facing report line for one residue item.
pub(super) fn cleanup_residue_line(item: &CleanupResidue) -> String {
    let liveness = match item.liveness {
        Liveness::Live => "live",
        Liveness::Dead => "dead",
        Liveness::Unresolved => "unresolved",
    };
    match item.disposition {
        CleanupDisposition::Kept => format!(
            "baton cleanup kept {}: id={} pid={} liveness={} recorded_argv={:?}{}",
            item.kind,
            item.id,
            item.pid,
            liveness,
            item.argv,
            if item.inbox_holder_unknown() {
                " -- could not determine whether this process holds the session's inbox"
            } else {
                ""
            }
        ),
        CleanupDisposition::DroppedUnsignalled => format!(
            "baton cleanup dropped {}: id={} pid={} liveness={} recorded_argv={:?} -- not signalled; record dropped",
            item.kind, item.id, item.pid, liveness, item.argv
        ),
        CleanupDisposition::DroppedAfterTerm => format!(
            "baton cleanup incomplete {}: id={} pid={} -- SIGTERM sent; SIGKILL skipped because identity could not be re-proved; descendants may survive; record dropped",
            item.kind, item.id, item.pid
        ),
    }
}

/// Reports every residue item, then turns the set into the command result:
/// any kept record fails with `kept_error(count)`; otherwise any forced
/// cleanup that stopped after SIGTERM fails as incomplete. Records dropped
/// without a signal are reported but do not fail the command.
pub(super) fn finish_cleanup(
    residue: &[CleanupResidue],
    kept_error: impl FnOnce(usize) -> String,
) -> Result<()> {
    for item in residue {
        eprintln!("{}", cleanup_residue_line(item));
    }
    let count = |disposition| {
        residue
            .iter()
            .filter(|item| item.disposition == disposition)
            .count()
    };
    let kept = count(CleanupDisposition::Kept);
    if kept > 0 {
        return Err(BatonError::Io(kept_error(kept)));
    }
    let incomplete = count(CleanupDisposition::DroppedAfterTerm);
    if incomplete > 0 {
        return Err(BatonError::Io(format!(
            "forced cleanup incomplete: {incomplete} record(s) received SIGTERM but not SIGKILL; descendants may survive"
        )));
    }
    Ok(())
}

pub(super) fn execute_stop(
    control: &Path,
    session: &str,
    force: bool,
    out: impl Write,
) -> Result<()> {
    if control_request_requires_host_proxy(control) {
        return write_control_response(
            submit_control_request(
                control,
                &ControlRequest::Stop {
                    session: session.to_string(),
                    force,
                },
            )?,
            out,
        );
    }
    execute_stop_local(control, session, force, out)
}

fn execute_stop_local(
    control: &Path,
    session: &str,
    force: bool,
    mut out: impl Write,
) -> Result<()> {
    let mut admission = AdmissionGuard::acquire(control)?;
    match read_session_record(control, session)? {
        Some(record) => {
            let residue = stop_session_record(&mut admission, &record, force)?;
            finish_cleanup(&residue, |_| {
                let state = if residue.iter().any(CleanupResidue::inbox_holder_unknown) {
                    format!(
                        "was kept: could not determine whether its process (pid {}) holds the inbox {}",
                        record.pid, record.spec.inbox
                    )
                } else {
                    "remains live or unresolved".to_string()
                };
                format!(
                    "session {session} {state}; --force drops records whose identity cannot be proved without signalling them"
                )
            })?;
            writeln!(out, "stopped session {session}").map_err(io_err)
        }
        None => writeln!(
            out,
            "no session {session:?} on {}; nothing to stop",
            control.display()
        )
        .map_err(io_err),
    }
}

#[derive(Serialize)]
struct TaskStatusView<'a> {
    id: &'a str,
    session: &'a str,
    pid: u32,
    state: TaskState,
    live: bool,
    liveness: Liveness,
    exit_code: Option<i32>,
    elapsed_ms: Option<u64>,
    command: &'a str,
    stdout_path: &'a str,
    stderr_path: &'a str,
}

#[derive(Serialize)]
struct TaskStatusReport<'a> {
    control: String,
    tasks: Vec<TaskStatusView<'a>>,
}

pub(super) fn execute_task_status<P: ServicePlatform>(
    control: &Path,
    task: Option<&str>,
    pretty: bool,
    out: impl Write,
) -> Result<()> {
    if control_request_requires_host_proxy(control) {
        return write_control_response(
            submit_control_request(
                control,
                &ControlRequest::TaskStatus {
                    task: task.map(str::to_string),
                    pretty,
                },
            )?,
            out,
        );
    }
    execute_task_status_local::<P>(control, task, pretty, out)
}

fn execute_task_status_local<P: ServicePlatform>(
    control: &Path,
    task: Option<&str>,
    pretty: bool,
    mut out: impl Write,
) -> Result<()> {
    let records: Vec<TaskRecord> = match task {
        Some(id) => read_task_record(control, id)?.into_iter().collect(),
        None => list_task_records(control)?,
    };
    let tasks = records
        .iter()
        .map(|record| {
            let liveness = if record.state == TaskState::Running {
                P::task_liveness(record)
            } else {
                Liveness::Dead
            };
            TaskStatusView {
                id: &record.id,
                session: &record.spec.session,
                pid: record.pid,
                state: record.state,
                live: liveness.is_live(),
                liveness,
                exit_code: record.exit_code,
                elapsed_ms: record.elapsed_ms,
                command: &record.spec.command,
                stdout_path: &record.stdout_path,
                stderr_path: &record.stderr_path,
            }
        })
        .collect();
    let report = TaskStatusReport {
        control: control.display().to_string(),
        tasks,
    };
    let json = crate::cli::to_user_json(&report, pretty, "task status")?;
    writeln!(out, "{json}").map_err(io_err)
}

/// Cancels one task: idempotent — a task already terminal (or unknown)
/// is a no-op success. Acts directly on the durable [`TaskRecord`]'s
/// PID, exactly like [`stop_session_record`] does for a session, so this
/// works even when `Run` is not currently alive; `Run`'s own tick (if
/// alive) still performs the actual terminal-state write and event
/// delivery once it observes the exit.
#[cfg(unix)]
fn cancel_task_record(control: &Path, record: &TaskRecord) -> Result<()> {
    if record.state != TaskState::Running {
        return Ok(());
    }
    request_task_cancel_sentinel(control, &record.id)?;
    let mut liveness = task_execution_liveness_after_retry(record, KILL_GRACE_MS);
    if liveness == Liveness::Live {
        let _ = signal_group(record.pid, libc::SIGTERM);
        wait_while_task_alive(record, KILL_GRACE_MS);
        liveness = task_execution_liveness_after_retry(record, KILL_GRACE_MS);
        if liveness == Liveness::Live {
            let _ = signal_group(record.pid, libc::SIGKILL);
            wait_while_task_alive(record, KILL_GRACE_MS);
        }
    }
    Ok(())
}

/// Cancels one task: idempotent — a task already terminal (or unknown)
/// is a no-op success. Acts directly on the durable [`TaskRecord`]'s
/// PID, exactly like [`stop_session_record`] does for a session, so this
/// works even when `Run` is not currently alive; `Run`'s own tick (if
/// alive) still performs the actual terminal-state write and event
/// delivery once it observes the exit.
#[cfg(windows)]
fn cancel_task_record(control: &Path, record: &TaskRecord) -> Result<()> {
    if record.state != TaskState::Running {
        return Ok(());
    }
    request_task_cancel_sentinel(control, &record.id)?;
    if is_task_alive(record) == Liveness::Live {
        let _ = terminate_record_job_or_pid(
            record.job.as_deref(),
            record.pid,
            record.started_at.as_deref(),
            "-TERM",
        );
        wait_while_task_alive(record, KILL_GRACE_MS);
        if is_task_alive(record) == Liveness::Live {
            let _ = terminate_record_job_or_pid(
                record.job.as_deref(),
                record.pid,
                record.started_at.as_deref(),
                "-KILL",
            );
            wait_while_task_alive(record, KILL_GRACE_MS);
        }
    }
    Ok(())
}

pub(super) fn execute_task_cancel(control: &Path, task: &str, out: impl Write) -> Result<()> {
    if control_request_requires_host_proxy(control) {
        return write_control_response(
            submit_control_request(
                control,
                &ControlRequest::TaskCancel {
                    task: task.to_string(),
                },
            )?,
            out,
        );
    }
    execute_task_cancel_local(control, task, out)
}

fn execute_task_cancel_local(control: &Path, task: &str, mut out: impl Write) -> Result<()> {
    match read_task_record(control, task)? {
        Some(record) => {
            cancel_task_record(control, &record)?;
            writeln!(out, "cancelled task {task}").map_err(io_err)
        }
        None => writeln!(
            out,
            "no task {task:?} on {}; nothing to cancel",
            control.display()
        )
        .map_err(io_err),
    }
}

/// Stops one session: cooperative `serve --stop` on its inbox first,
/// bounded wait, then forceful termination if still alive, then reaps
/// every task this session owns ([`reap_session_tasks_with_wait`]) and
/// removes the session's own durable record. Idempotent — a session
/// already gone just gets its (possibly already-absent) record, and its
/// tasks', cleaned up. Returns every record cleanup could not simply
/// finish: those retained as live or unresolved, and under `force` those
/// dropped without a signal or after `SIGTERM` alone.
fn stop_session_record(
    admission: &mut AdmissionGuard,
    record: &SessionRecord,
    force: bool,
) -> Result<Vec<CleanupResidue>> {
    stop_session_record_with_wait(
        admission,
        record,
        force,
        wait_while_alive,
        wait_while_task_alive,
    )
}

/// [`stop_session_record`] with both grace waits injectable, so tests can
/// drive the racing-admission paths deterministically instead of against
/// the wall clock. Production goes through the wrapper above.
#[cfg(unix)]
pub(super) fn stop_session_record_with_wait(
    admission: &mut AdmissionGuard,
    record: &SessionRecord,
    force: bool,
    session_wait: impl Fn(&SessionRecord, u64),
    task_wait: impl Fn(&TaskRecord, u64),
) -> Result<Vec<CleanupResidue>> {
    let control = admission.control();
    let record = record.clone();
    // Claimed before the first `unlocked_wait`, so admission can tell a
    // still-live owner that is nonetheless committed to stopping.
    let _stopping = SessionStopGuard::claim(control, &record.id)?;
    let mut liveness = is_session_alive(&record);
    // The inbox may by now be served by another session. A live `serve` holds
    // its inbox lock until it exits, so only a record whose own process is
    // proved live may address the lock's holder.
    if liveness == Liveness::Live {
        let _ = mailbox::request_stop(&record.spec.inbox);
    }
    let mut forced = None;
    if force {
        // A `Dead` leader (gone or zombie) can still head a process group
        // with live descendants, so the group decides whether there is
        // anything to prove, signal, or report.
        if liveness != Liveness::Dead || process_group_may_exist(record.pid) {
            forced = force_signal_group(
                record.pid,
                record.started_at.as_deref(),
                record.start_epoch_secs,
            )
            .map(|disposition| session_residue(&record, liveness, disposition));
        }
        liveness = Liveness::Dead;
    } else {
        admission.unlocked_wait(|| session_wait(&record, STOP_GRACE_MS))?;
        liveness = is_session_alive(&record);
        if liveness == Liveness::Live {
            let _ = signal_group(record.pid, libc::SIGTERM);
            admission.unlocked_wait(|| session_wait(&record, KILL_GRACE_MS))?;
            liveness = is_session_alive(&record);
            if liveness == Liveness::Live {
                let _ = signal_group(record.pid, libc::SIGKILL);
                admission.unlocked_wait(|| session_wait(&record, KILL_GRACE_MS))?;
                liveness = is_session_alive(&record);
            }
        }
    }
    let (mut residue, handled) =
        reap_session_tasks_with_wait(admission, &record.id, force, task_wait)?;
    // From here to the session-record decision the admission lock is held
    // without interruption, so nothing can be admitted between the rescan
    // and `remove_session_record`.
    rescan_owned_tasks(admission, &record.id, force, &handled, &mut residue)?;
    let blocked = residue
        .iter()
        .any(|item| item.disposition == CleanupDisposition::Kept);
    if liveness == Liveness::Dead && !blocked {
        remove_session_record(control, &record.id)?;
        // The record was the only pointer to this session's captured
        // stderr, so the log tree is reclaimed with it. A session left as
        // residue keeps both, so the operator can still read why.
        let _ = fs::remove_dir_all(session_logs_dir(control, &record.id));
    } else if liveness != Liveness::Dead {
        residue.push(session_residue(&record, liveness, CleanupDisposition::Kept));
    }
    residue.extend(forced);
    Ok(residue)
}

/// [`stop_session_record`] with both grace waits injectable, so tests can
/// drive the racing-admission paths deterministically instead of against
/// the wall clock. Production goes through the wrapper above.
#[cfg(windows)]
pub(super) fn stop_session_record_with_wait(
    admission: &mut AdmissionGuard,
    record: &SessionRecord,
    force: bool,
    session_wait: impl Fn(&SessionRecord, u64),
    task_wait: impl Fn(&TaskRecord, u64),
) -> Result<Vec<CleanupResidue>> {
    let control = admission.control();
    let record = record.clone();
    // Claimed before the first `unlocked_wait`, so admission can tell a
    // still-live owner that is nonetheless committed to stopping.
    let _stopping = SessionStopGuard::claim(control, &record.id)?;
    // The inbox may by now be served by another session. A live `serve` holds
    // its inbox lock until it exits, so only a record whose own process is
    // proved live may address the lock's holder.
    if serve_process_liveness(&record) == Liveness::Live {
        let _ = mailbox::request_stop(&record.spec.inbox);
    }
    let mut liveness = is_session_alive(&record);
    let mut forced = None;
    if force {
        if liveness != Liveness::Dead {
            forced = force_terminate_record(
                "session",
                &record.id,
                record.job.as_deref(),
                record.pid,
                record.started_at.as_deref(),
            )
            .map(|disposition| session_residue(&record, liveness, disposition));
        }
        liveness = Liveness::Dead;
    } else {
        admission.unlocked_wait(|| session_wait(&record, STOP_GRACE_MS))?;
        liveness = is_session_alive(&record);
        if liveness == Liveness::Live {
            let _ = terminate_record_job_or_pid(
                record.job.as_deref(),
                record.pid,
                record.started_at.as_deref(),
                "-TERM",
            );
            liveness = admission.unlocked_wait(|| {
                session_wait(&record, KILL_GRACE_MS);
                cleanup_liveness_after_pid_signal(is_session_alive(&record), record.pid)
            })?;
            if liveness == Liveness::Live {
                let _ = terminate_record_job_or_pid(
                    record.job.as_deref(),
                    record.pid,
                    record.started_at.as_deref(),
                    "-KILL",
                );
                liveness = admission.unlocked_wait(|| {
                    session_wait(&record, KILL_GRACE_MS);
                    cleanup_liveness_after_pid_signal(is_session_alive(&record), record.pid)
                })?;
            }
        }
    }
    let (mut residue, handled) =
        reap_session_tasks_with_wait(admission, &record.id, force, task_wait)?;
    // From here to the session-record decision the admission lock is held
    // without interruption, so nothing can be admitted between the rescan
    // and `remove_session_record`.
    rescan_owned_tasks(admission, &record.id, force, &handled, &mut residue)?;
    let blocked = residue
        .iter()
        .any(|item| item.disposition == CleanupDisposition::Kept);
    if liveness == Liveness::Dead && !blocked {
        remove_session_record(control, &record.id)?;
    } else if liveness != Liveness::Dead {
        residue.push(session_residue(&record, liveness, CleanupDisposition::Kept));
    }
    residue.extend(forced);
    Ok(residue)
}

pub(super) fn execute_teardown(control: &Path, force: bool, out: impl Write) -> Result<()> {
    if control_request_requires_host_proxy(control) {
        return Err(BatonError::Io(
            "baton service teardown must be run from the host, outside the session".to_string(),
        ));
    }
    let mut stderr = std::io::stderr();
    execute_teardown_with_timeout(
        control,
        force,
        out,
        Duration::from_millis(CONTROL_RELEASE_TIMEOUT_MS),
        &mut stderr,
    )
}

pub(super) fn execute_teardown_with_timeout(
    control: &Path,
    force: bool,
    mut out: impl Write,
    control_release_timeout: Duration,
    mut warning: impl Write,
) -> Result<()> {
    let service_liveness = request_control_stop(control)?;
    if service_liveness == ControlLiveness::Live {
        wait_for_control_release_with_timeout(control, control_release_timeout, &mut warning)?;
    }
    let mut admission = AdmissionGuard::acquire(control)?;
    let mut residue = Vec::new();
    for record in list_session_records(control)? {
        residue.extend(stop_session_record(&mut admission, &record, force)?);
    }
    let result = match service_liveness {
        ControlLiveness::Live => writeln!(
            out,
            "requested teardown of baton service on {}",
            control.display()
        ),
        ControlLiveness::NotRunning => writeln!(
            out,
            "no running baton service on {}; sessions reaped",
            control.display()
        ),
    }
    .map_err(io_err);
    finish_cleanup(&residue, |kept| {
        format!(
            "{kept} managed record(s) remain live or unresolved; --force drops records whose identity cannot be proved without signalling them"
        )
    })?;
    result
}

/// Waits for the supervisor's control lock with a bounded deadline. A
/// timeout is deliberately non-fatal: the admission lock is independent
/// from `service.lock`, so teardown can still drain the durable records.
pub(super) fn wait_for_control_release_with_timeout(
    control: &Path,
    timeout: Duration,
    mut warning: impl Write,
) -> Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        if probe_control(control)? == ControlLiveness::NotRunning {
            return Ok(());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            writeln!(
                warning,
                "warning: baton service supervisor did not release the control lock for {} within {}ms; continuing teardown. The supervisor may still hold {}; identify and terminate it before reusing the control directory",
                control.display(),
                timeout.as_millis(),
                control.join(CONTROL_LOCK_FILE).display(),
            )
            .map_err(io_err)?;
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(POLL_INTERVAL_MS).min(remaining));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// A unique self-cleaning temp control dir for the read-only outcome
    /// tests (the heavier liveness tests live in each platform's `imp`).
    struct TempDir {
        path: std::path::PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "baton-control-{}-{}-{tag}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed),
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create temp control dir");
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    /// A session record whose inbox is `inbox`; the platform-specific tail
    /// field is the only difference.
    fn outcome_session_record(id: &str, inbox: &str) -> SessionRecord {
        SessionRecord {
            id: id.to_string(),
            spec: SessionSpec {
                schema: SESSION_SPEC_SCHEMA.to_string(),
                inbox: inbox.to_string(),
                outbox: format!("{inbox}/../outbox"),
                poll_ms: None,
                retention_ms: None,
                agent_batch_max: None,
                agent_input: None,
                agent_cmd: None,
                agent_args: Vec::new(),
                agent_cwd: None,
                agent_timeout_ms: None,
                agent_output: None,
                agent_result_key: None,
                role: None,
                registry: None,
            },
            pid: u32::MAX - 1,
            started_at: None,
            start_epoch_secs: None,
            #[cfg(unix)]
            stderr_path: String::new(),
            #[cfg(windows)]
            job: None,
        }
    }

    fn residue(disposition: CleanupDisposition) -> CleanupResidue {
        CleanupResidue {
            kind: "task",
            id: "task-7".to_string(),
            pid: 4242,
            liveness: Liveness::Unresolved,
            argv: "sleep 60".to_string(),
            disposition,
        }
    }

    fn kept_error(count: usize) -> String {
        format!("{count} kept")
    }

    /// `service outcome` prints the summary the serve wrote into its inbox.
    #[test]
    fn execute_outcome_prints_the_recorded_summary() {
        let dir = TempDir::new("outcome-print");
        let inbox = dir.path.join("inbox");
        fs::create_dir_all(&inbox).expect("inbox");
        write_session_record(
            &dir.path,
            &outcome_session_record("svc-1", &inbox.to_string_lossy()),
        )
        .expect("write record");

        let mut summary = crate::outcome::ServeOutcomeSummary::zeroed(0);
        summary.record_invocation(
            &[crate::message::MessageEnvelope::new(
                "err-1".to_string(),
                "conv".to_string(),
                "svc".to_string(),
                "role".to_string(),
                crate::message::MessageKind::Error,
                "missing credential".to_string(),
                1_000,
            )],
            1_000,
        );
        crate::outcome::write(&inbox, &summary).expect("write summary");

        let mut out = Vec::new();
        execute_outcome(&dir.path, "svc-1", false, &mut out).expect("outcome");
        let json: serde_json::Value = serde_json::from_slice(&out).expect("json");
        assert_eq!(json["schema"], crate::outcome::OUTCOME_SCHEMA);
        assert_eq!(json["last_outcome"], "error");
        assert_eq!(json["error_streak"], 1);
        assert_eq!(json["identical_error_count"], 1);
        assert_eq!(json["last_error_diagnostic"], "missing credential");
        assert!(
            json["last_error_hash"]
                .as_str()
                .unwrap()
                .starts_with("sha256:")
        );
    }

    /// A session with no recorded outcome yet is a distinct error from an
    /// unknown session: the record exists, the summary file does not.
    #[test]
    fn execute_outcome_distinguishes_unknown_session_from_missing_summary() {
        let dir = TempDir::new("outcome-errors");
        let inbox = dir.path.join("inbox");
        fs::create_dir_all(&inbox).expect("inbox");
        write_session_record(
            &dir.path,
            &outcome_session_record("svc-1", &inbox.to_string_lossy()),
        )
        .expect("write record");

        let mut out = Vec::new();
        let err =
            execute_outcome(&dir.path, "svc-1", false, &mut out).expect_err("missing summary");
        assert!(
            err.to_string().contains("no outcome summary"),
            "missing-summary error names the cause: {err}"
        );

        let err = execute_outcome(&dir.path, "svc-unknown", false, &mut Vec::new())
            .expect_err("unknown session");
        assert!(
            err.to_string().contains("no session"),
            "unknown-session error names the session: {err}"
        );
    }

    #[test]
    fn dropped_unsignalled_line_names_the_record_and_the_skip() {
        let line = cleanup_residue_line(&residue(CleanupDisposition::DroppedUnsignalled));
        assert!(line.contains("id=task-7"), "{line}");
        assert!(line.contains("pid=4242"), "{line}");
        assert!(line.ends_with("not signalled; record dropped"), "{line}");
    }

    #[test]
    fn dropped_unsignalled_alone_succeeds() {
        finish_cleanup(
            &[residue(CleanupDisposition::DroppedUnsignalled)],
            kept_error,
        )
        .expect("records dropped without a signal do not fail the command");
    }

    #[test]
    fn dropped_after_term_fails_as_incomplete_and_is_never_reported_unsignalled() {
        let item = residue(CleanupDisposition::DroppedAfterTerm);
        let line = cleanup_residue_line(&item);
        assert!(line.contains("id=task-7"), "{line}");
        assert!(line.contains("pid=4242"), "{line}");
        assert!(line.contains("SIGKILL skipped"), "{line}");
        assert!(!line.contains("not signalled"), "{line}");
        let err = finish_cleanup(
            &[residue(CleanupDisposition::DroppedUnsignalled), item],
            kept_error,
        )
        .expect_err("a partial forced cleanup fails the command");
        assert!(
            err.to_string()
                .contains("forced cleanup incomplete: 1 record(s)"),
            "{err}"
        );
    }

    #[test]
    fn kept_records_fail_with_the_callers_error_first() {
        let err = finish_cleanup(
            &[
                residue(CleanupDisposition::DroppedAfterTerm),
                residue(CleanupDisposition::Kept),
            ],
            kept_error,
        )
        .expect_err("kept records fail the command");
        assert!(err.to_string().contains("1 kept"), "{err}");
    }

    /// Runs the forced signal sequence against scripted proof results and a
    /// group that still has members, returning the outcome and the signals
    /// actually sent.
    #[cfg(unix)]
    fn scripted_force(proofs: &[bool]) -> (ForceSignal, Vec<libc::c_int>) {
        let mut proofs = proofs.iter().copied();
        let mut sent = Vec::new();
        let outcome = force_signal_group_with(
            || proofs.next().expect("no unscripted proof check"),
            || true,
            |sig| sent.push(sig),
        );
        (outcome, sent)
    }

    #[cfg(unix)]
    #[test]
    fn force_signal_skips_sigkill_when_identity_is_lost_after_sigterm() {
        assert_eq!(
            scripted_force(&[true, false]),
            (ForceSignal::TermOnly, vec![libc::SIGTERM])
        );
        assert_eq!(
            ForceSignal::TermOnly.dropped(),
            Some(CleanupDisposition::DroppedAfterTerm)
        );
    }

    #[cfg(unix)]
    #[test]
    fn force_signal_sends_nothing_without_proof() {
        assert_eq!(
            scripted_force(&[false]),
            (ForceSignal::NotSignalled, vec![])
        );
        assert_eq!(
            ForceSignal::NotSignalled.dropped(),
            Some(CleanupDisposition::DroppedUnsignalled)
        );
    }

    #[cfg(unix)]
    #[test]
    fn force_signal_sends_both_signals_while_identity_holds() {
        assert_eq!(
            scripted_force(&[true, true]),
            (ForceSignal::Signalled, vec![libc::SIGTERM, libc::SIGKILL])
        );
        assert_eq!(ForceSignal::Signalled.dropped(), None);
    }

    #[cfg(unix)]
    #[test]
    fn force_signal_is_complete_when_the_group_is_gone_after_sigterm() {
        let mut proofs = [true, false].into_iter();
        let mut sent = Vec::new();
        let outcome = force_signal_group_with(
            || proofs.next().expect("no unscripted proof check"),
            || false,
            |sig| sent.push(sig),
        );
        assert_eq!(
            (outcome, sent),
            (ForceSignal::Signalled, vec![libc::SIGTERM])
        );
    }

    /// A teardown cannot publish a stop sentinel in the startup hand-off
    /// between taking `service.lock` and removing a prior sentinel.
    #[test]
    fn startup_probe_guard_keeps_teardown_signal_until_stop_cleanup() {
        let dir = TempDir::new("startup-stop-race");
        let startup_guard = acquire_control_probe_guard(&dir.path).expect("startup probe guard");
        let control_lock = acquire_control_lock_under_probe_guard(&dir.path)
            .expect("control lock under startup probe guard");
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let control = dir.path.clone();
        let request = std::thread::spawn(move || {
            ready_tx.send(()).expect("signal request thread started");
            done_tx
                .send(request_control_stop(&control))
                .expect("send stop request result");
        });
        ready_rx.recv().expect("wait for stop request thread");

        let blocked_until_startup_finishes =
            done_rx.recv_timeout(Duration::from_millis(100)).is_err();
        drop(startup_guard);
        let stop_result = done_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("stop request after startup guard release")
            .expect("request stop");
        request.join().expect("join stop request thread");

        assert!(
            blocked_until_startup_finishes,
            "teardown must wait for startup's probe guard"
        );
        assert_eq!(stop_result, ControlLiveness::Live);
        assert!(dir.path.join(CONTROL_STOP_FILE).is_file());
        drop(control_lock);
    }
}
