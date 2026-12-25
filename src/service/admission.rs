//! The task-admission transactional core shared by both platform adapters:
//! the `Prepared` -> `Committed` -> `Responded` state machine a task-start
//! request moves through, its startup reconciliation, and the rollback path
//! that aborts and reclaims an admission a restart interrupted. Generic over
//! [`ServicePlatform`] so [`super::imp::UnixServicePlatform`] and
//! [`super::imp::WindowsServicePlatform`] route spawn/liveness/kill through
//! the trait instead of keeping a private copy each.

use std::fs;
use std::path::Path;
use std::process::Child;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::records::{
    TEST_TASK_ROLLBACK_RECONCILE_BARRIER, TEST_TASK_ROLLBACK_REQUEST_BARRIER, TaskStartResponse,
    discard_pending_task_start_request, fresh_task_id, list_task_records, list_task_start_acks,
    list_task_start_response_claims, list_task_start_rollbacks, read_session_record,
    remove_task_logs_dir, remove_task_record, remove_task_start_ack,
    remove_task_start_response_files, remove_task_start_rollback,
    restore_task_start_response_claim, task_channel, task_logs_dir, task_requests_dir,
    task_start_ack_exists, task_start_response_claim_path, task_start_response_path,
    task_start_rollback_exists, wait_for_test_task_admission_barrier,
    wait_for_test_task_response_phase_barrier, wait_for_test_task_rollback_cleanup_barrier,
    write_task_record, write_task_start_response,
};
use super::task_tick::{Liveness, RunningTask, ServicePlatform};
use super::{BatonError, Result};
use crate::mailbox;
use crate::task::{
    Clock, TaskAdmissionPhase, TaskRecord, TaskSpec, TaskState, first_non_ascending_milestone,
};

/// Bound on the kill-signal (or Windows Job Object) escalation grace
/// [`abort_task_admission`] gives a running task before giving up on it.
const KILL_GRACE_MS: u64 = 2_000;

/// How long admission waits for a child with no readable start identity to
/// turn out to have exited. An exiting process can be unreadable shortly
/// before it can be waited for.
const EXIT_CONFIRM_MS: u64 = 100;

/// Start identity recorded for a command that exited before its own could be
/// read. No process has it, so whatever holds the PID later is never taken
/// for the task. An absent identity would not do: it selects the fallbacks
/// for old records, which accept a process with the same command line.
const EXITED_STARTED_AT: &str = "exited-before-probe";
const EXITED_START_EPOCH_SECS: i64 = 0;

/// A freshly spawned, not-yet-delivered task: its durable record, its child
/// process, its platform-specific handle, and the clock reading taken at
/// spawn time.
type SpawnedTask<P> = (TaskRecord, Child, <P as ServicePlatform>::TaskHandle, u64);

/// Directory holding one durable "a stop owns this session" marker per
/// session, read by [`session_stop_in_progress`].
pub(super) fn session_stop_markers_dir(control: &Path) -> std::path::PathBuf {
    control.join("session-stopping")
}

pub(super) fn session_stop_marker_path(control: &Path, id: &str) -> Result<std::path::PathBuf> {
    if !mailbox::is_safe_key(id) {
        return Err(BatonError::Io(format!(
            "session id is not usable as a filename: {id:?}"
        )));
    }
    Ok(session_stop_markers_dir(control).join(mailbox::file_name(id)))
}

/// The durable "a stop owns this session" marker a live `service
/// stop`/`teardown` writes under the admission lock for the length of one
/// session's cleanup (see each platform's `SessionStopGuard`), read here so
/// a racing task start rejects a session that is mid-stop even while its
/// process still probes `Live`.
#[derive(Serialize, Deserialize)]
struct SessionStopMarker {
    pid: u32,
    #[serde(default)]
    started_at: Option<String>,
    #[serde(default)]
    start_epoch_secs: Option<i64>,
}

/// Whether some live `service stop`/`teardown` currently owns `id`'s
/// cleanup. Removes a stale marker as a side effect, so one orphaned by a
/// killed stop costs at most one rejected start.
pub(super) fn session_stop_in_progress<P: ServicePlatform>(
    control: &Path,
    id: &str,
) -> Result<bool> {
    let path = session_stop_marker_path(control, id)?;
    let data = match fs::read_to_string(&path) {
        Ok(data) => data,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(BatonError::Io(format!("could not read {path:?}: {err}"))),
    };
    // A malformed marker is not evidence of a live stop, and leaving it
    // would wedge admission for good.
    let Ok(marker) = serde_json::from_str::<SessionStopMarker>(&data) else {
        let _ = fs::remove_file(&path);
        return Ok(false);
    };
    let (started_at, start_epoch_secs) = P::recorded_start_identity(marker.pid);
    if started_at == marker.started_at && start_epoch_secs == marker.start_epoch_secs {
        return Ok(true);
    }
    let _ = fs::remove_file(&path);
    Ok(false)
}

/// Renders `err` for a start-response `error` field. The client re-wraps
/// that text in [`BatonError::Io`], so the rendered form must not repeat the
/// kind prefix `Display` already adds.
pub(super) fn admission_error_text(err: &BatonError) -> String {
    match err {
        BatonError::Io(msg) => msg.clone(),
        other => other.to_string(),
    }
}

/// Reconciles task-start transactions before the request loop can accept
/// new work. The caller holds the admission lock for the whole pass.
/// Prepared records are never safe to rehydrate; a rollback marker also
/// wins over a committed or responded record because the client observed
/// no response. A durable acknowledgement wins over any response file and
/// upgrades a committed record to responded. A committed record with a
/// response or a recoverable claim is finalized as responded, while a
/// committed record with neither is given one response before that phase
/// is persisted. Rollback, claim, and acknowledgement cleanup is
/// idempotent across interrupted startup passes. An unresolved prepared
/// record remains durable cleanup residue, including its rollback marker,
/// until a later liveness probe can prove that its process is dead.
/// Returns the `tasks/` records observed at the start of the pass,
/// alongside whether the pass mutated any of them (removed one via
/// [`abort_task_admission`] or promoted `Committed` to `Responded`). A
/// caller that finds `mutated == false` may reuse the returned records
/// as an accurate post-reconciliation snapshot instead of re-listing
/// `tasks/`.
pub(super) fn reconcile_task_admissions<P: ServicePlatform>(
    control: &Path,
) -> Result<(Vec<TaskRecord>, bool)> {
    let rollback_ids = list_task_start_rollbacks(control)?;
    let ack_ids = list_task_start_acks(control)?;
    let claim_ids = list_task_start_response_claims(control)?;
    let mut records = list_task_records(control)?;
    scrub_task_record_credentials(control, &mut records);
    let mut mutated = false;
    let mut seen_rollbacks = std::collections::HashSet::new();
    let mut retained_rollbacks = std::collections::HashSet::new();
    let mut seen_acks = std::collections::HashSet::new();

    for record in &records {
        if record.admission == TaskAdmissionPhase::Prepared {
            let request_id = record.request_id.as_deref();
            let rollback = request_id
                .map(|id| rollback_ids.iter().any(|rollback_id| rollback_id == id))
                .unwrap_or(false);
            if rollback && let Some(request_id) = request_id {
                seen_rollbacks.insert(request_id.to_string());
            }
            if let Some(request_id) = request_id {
                discard_pending_task_start_request(control, request_id)?;
            }
            // `abort_task_admission` may durably rewrite the record (e.g.
            // a macOS legacy-record epoch upgrade) even when it reports
            // the admission unresolved, so it counts as a mutation
            // regardless of its return value.
            let removed = abort_task_admission::<P>(control, record)?;
            mutated = true;
            if !removed {
                if rollback && let Some(request_id) = request_id {
                    retained_rollbacks.insert(request_id.to_string());
                }
                eprintln!(
                    "warning: task {} admission remains unresolved; preserving its record",
                    record.id
                );
                continue;
            }
            if let Some(request_id) = request_id {
                remove_task_start_response_files(control, request_id)?;
                remove_task_start_ack(control, request_id)?;
                if rollback {
                    wait_for_test_task_rollback_cleanup_barrier(
                        TEST_TASK_ROLLBACK_RECONCILE_BARRIER,
                    );
                }
                remove_task_start_rollback(control, request_id)?;
            }
            continue;
        }
        let Some(request_id) = record.request_id.as_deref() else {
            continue;
        };
        let rollback = rollback_ids.iter().any(|id| id == request_id);
        if rollback {
            seen_rollbacks.insert(request_id.to_string());
        }
        if rollback {
            // See the Prepared-admission arm above: this call may
            // durably rewrite the record even on an unresolved outcome.
            let removed = abort_task_admission::<P>(control, record)?;
            mutated = true;
            if !removed {
                retained_rollbacks.insert(request_id.to_string());
                eprintln!(
                    "warning: task {} rollback remains unresolved; preserving its record",
                    record.id
                );
                continue;
            }
            discard_pending_task_start_request(control, request_id)?;
            remove_task_start_response_files(control, request_id)?;
            remove_task_start_ack(control, request_id)?;
            wait_for_test_task_rollback_cleanup_barrier(TEST_TASK_ROLLBACK_RECONCILE_BARRIER);
            remove_task_start_rollback(control, request_id)?;
            continue;
        }

        discard_pending_task_start_request(control, request_id)?;
        if task_start_ack_exists(control, request_id)? {
            seen_acks.insert(request_id.to_string());
            remove_task_start_response_files(control, request_id)?;
            if record.admission == TaskAdmissionPhase::Committed {
                let mut responded = record.clone();
                responded.admission = TaskAdmissionPhase::Responded;
                if let Err(err) = write_task_record(control, &responded) {
                    eprintln!(
                        "warning: task {} acknowledgement was durable but responded phase could not be persisted: {err}",
                        record.id
                    );
                    continue;
                }
                mutated = true;
            }
            remove_task_start_ack(control, request_id)?;
            continue;
        }

        restore_task_start_response_claim(control, request_id)?;
        if record.admission == TaskAdmissionPhase::Committed {
            let response_path = task_start_response_path(control, request_id)?;
            if !response_path.is_file()
                && let Err(err) = write_task_start_response(
                    control,
                    request_id,
                    &TaskStartResponse {
                        task_id: Some(record.id.clone()),
                        error: None,
                    },
                )
            {
                eprintln!(
                    "warning: task {} response restoration failed; retaining committed admission: {err}",
                    record.id
                );
                continue;
            }
            let mut responded = record.clone();
            responded.admission = TaskAdmissionPhase::Responded;
            if let Err(err) = write_task_record(control, &responded) {
                eprintln!(
                    "warning: task {} restored response was written but responded phase could not be persisted: {err}",
                    record.id
                );
            } else {
                mutated = true;
            }
        }
    }

    for request_id in ack_ids {
        if !seen_acks.contains(&request_id) {
            discard_pending_task_start_request(control, &request_id)?;
            remove_task_start_response_files(control, &request_id)?;
            remove_task_start_ack(control, &request_id)?;
        }
    }

    for request_id in claim_ids {
        let claim_path = task_start_response_claim_path(control, &request_id)?;
        if !claim_path.is_file() {
            continue;
        }
        if task_start_ack_exists(control, &request_id)? {
            remove_task_start_response_files(control, &request_id)?;
            remove_task_start_ack(control, &request_id)?;
        } else {
            restore_task_start_response_claim(control, &request_id)?;
        }
    }

    for request_id in rollback_ids {
        if !seen_rollbacks.contains(&request_id) {
            discard_pending_task_start_request(control, &request_id)?;
            remove_task_start_response_files(control, &request_id)?;
            remove_task_start_ack(control, &request_id)?;
            wait_for_test_task_rollback_cleanup_barrier(TEST_TASK_ROLLBACK_RECONCILE_BARRIER);
        }
        if !retained_rollbacks.contains(&request_id) {
            remove_task_start_rollback(control, &request_id)?;
        }
    }
    Ok((records, mutated))
}

pub(super) fn abort_task_admission<P: ServicePlatform>(
    control: &Path,
    record: &TaskRecord,
) -> Result<bool> {
    if record.state == TaskState::Running {
        let liveness = P::escalate_task_to_death(record, KILL_GRACE_MS);
        if liveness != Liveness::Dead {
            return Ok(false);
        }
    }
    remove_task_record(control, &record.id)?;
    // The aborted admission is the last reference to this task's captured
    // output, so its log tree goes with the record rather than becoming
    // unidentifiable garbage under `task-logs/`.
    remove_task_logs_dir(control, &record.id);
    Ok(true)
}

/// Drops credential values a record written before #386 still holds, on
/// disk and in `records`, so a rehydrated task's later record rewrites
/// cannot restore them. A failed rewrite is reported and leaves the disk
/// copy for the next startup.
fn scrub_task_record_credentials(control: &Path, records: &mut [TaskRecord]) {
    for record in records {
        if record.spec.scrub_credential_env().is_empty() {
            continue;
        }
        if let Err(err) = write_task_record(control, record) {
            eprintln!(
                "warning: task {} record still holds credential env values: {err}",
                record.id
            );
        }
    }
}

/// Returns any `task-processing/` entry a crash left mid-request to
/// `task-requests/` through the shared request channel, then scrubs
/// credential values from every pending request an older client wrote.
pub(super) fn reclaim_stale_task_requests(control: &Path) -> Result<()> {
    task_channel(control).reclaim_stale()?;
    scrub_pending_task_request_credentials(control)
}

fn scrub_pending_task_request_credentials(control: &Path) -> Result<()> {
    let requests = task_requests_dir(control);
    let entries = match fs::read_dir(&requests) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(BatonError::Io(format!(
                "could not read {requests:?}: {err}"
            )));
        }
    };
    for entry in entries {
        let path = mailbox::dir_entry(entry, &requests)?.path();
        let Some(key) = mailbox::json_key(&path) else {
            continue;
        };
        // An unreadable or malformed request is left for admission to
        // reject with its real reason.
        let Ok(data) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(mut spec) = serde_json::from_str::<TaskSpec>(&data) else {
            continue;
        };
        if spec.scrub_credential_env().is_empty() {
            continue;
        }
        // Admission scrubs the claimed spec again, so a failed rewrite
        // costs only the on-disk copy and must not block startup.
        let written = serde_json::to_string(&spec)
            .map_err(|err| BatonError::Io(format!("could not serialize task spec: {err}")))
            .and_then(|json| mailbox::atomic_write(&requests, &mailbox::file_name(&key), &json));
        if let Err(err) = written {
            eprintln!("warning: task request {key} still holds credential env values: {err}");
        }
    }
    Ok(())
}

/// Claims the next task-start request through the shared request channel,
/// then applies task-specific admission and lifecycle handling.
pub(super) fn process_one_task_request<P: ServicePlatform>(
    control: &Path,
    clock: &dyn Clock,
) -> Result<Option<(String, RunningTask<P>)>> {
    task_channel(control).process_one(|request_id, claimed_path| {
        // The lock is intentionally acquired after the request is
        // claimed but before owner validation and spawn. If session
        // cleanup wins the race, validation observes the removed/dead
        // owner; if admission wins, cleanup waits and reaps the newly
        // recorded task.
        let outcome = P::acquire_admission_lock(control).and_then(|_admission| {
            if task_start_rollback_exists(control, request_id)? {
                discard_pending_task_start_request(control, request_id)?;
                wait_for_test_task_rollback_cleanup_barrier(TEST_TASK_ROLLBACK_REQUEST_BARRIER);
                remove_task_start_rollback(control, request_id)?;
                return Ok(None);
            }
            handle_task_start_request::<P>(control, request_id, claimed_path, clock)
        });
        let Some((record, child, task_handle, started_ms)) = outcome? else {
            return Ok(None);
        };
        let id = record.id.clone();
        let running = RunningTask::new(record, Some(child), Some(task_handle), started_ms);
        Ok(Some((id, running)))
    })
}

/// Answers a claimed task-start request with an admission failure the
/// supervisor can name, mirroring `reject_start_request`.
pub(super) fn reject_task_start_request<P: ServicePlatform>(
    control: &Path,
    request_id: &str,
    error: String,
) -> Result<Option<SpawnedTask<P>>> {
    task_channel(control).reject(
        request_id,
        &TaskStartResponse {
            task_id: None,
            error: Some(error),
        },
        "task start response",
    )
}

/// Whether `child` has exited, waiting up to [`EXIT_CONFIRM_MS`] for it.
/// The exit status stays available from `child`.
fn confirm_exit(child: &mut Child) -> bool {
    let deadline = Instant::now() + Duration::from_millis(EXIT_CONFIRM_MS);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return true,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(None) | Err(_) => return false,
        }
    }
}

/// Answers a task-start request; see [`handle_task_start_request_with`].
pub(super) fn handle_task_start_request<P: ServicePlatform>(
    control: &Path,
    request_id: &str,
    spec_path: &Path,
    clock: &dyn Clock,
) -> Result<Option<SpawnedTask<P>>> {
    handle_task_start_request_with::<P>(
        control,
        request_id,
        spec_path,
        clock,
        P::recorded_start_identity,
    )
}

/// Validates the requested owner, then spawns the task, persists its
/// [`TaskRecord`], and answers the request with its task id. It shares the
/// session handler's admission failure discipline while retaining the
/// task-only transaction phases.
/// kill-and-unwind-on-any-later-failure discipline until the committed
/// record is durable. After that point the task remains tracked when
/// response delivery or phase persistence fails, so restart reconciliation
/// can retry the response boundary without spawning again.
///
/// Every admission failure before that point — owner rejection, log-dir
/// creation, spawn, post-spawn corroboration, record write — is answered
/// as an error response and reported as `Ok(None)`, so the client fails
/// immediately with the real reason instead of waiting out `START_AWAIT_MS`.
/// Only a failure to deliver a response at all is propagated as `Err`.
///
/// `start_identity` reads the start identity of the spawned PID. A command
/// that exits before that read is still admitted, and the task tick finishes
/// it from its exit status.
fn handle_task_start_request_with<P: ServicePlatform>(
    control: &Path,
    request_id: &str,
    spec_path: &Path,
    clock: &dyn Clock,
    start_identity: impl FnOnce(u32) -> (Option<String>, Option<i64>),
) -> Result<Option<SpawnedTask<P>>> {
    let data = fs::read_to_string(spec_path)
        .map_err(|err| BatonError::Io(format!("could not read {spec_path:?}: {err}")))?;
    let mut spec: TaskSpec = serde_json::from_str(&data)
        .map_err(|err| BatonError::Decode(format!("malformed task spec {spec_path:?}: {err}")))?;
    // A request from an older client may still carry credential values;
    // the spawned task and its record take them from the service instead.
    spec.scrub_credential_env();
    if let Some((previous, current)) = first_non_ascending_milestone(&spec.milestones_ms) {
        return reject_task_start_request::<P>(
            control,
            request_id,
            format!(
                "task start rejected: --milestone-ms values must be strictly ascending: got {previous} followed by {current}"
            ),
        );
    }
    // A session being stopped is not an admissible owner, even while its
    // process is still live. `service stop` releases the admission lock
    // across its grace windows (so it never freezes this loop), which
    // leaves a window where the owner still probes `Live`; without this
    // gate a start racing that window would be answered with a task id
    // for a process the very same stop is about to kill.
    let owner_live = if mailbox::is_safe_key(&spec.session) {
        read_session_record(control, &spec.session)?
            .map(|record| P::session_liveness(&record) == Liveness::Live)
            .unwrap_or(false)
            && !session_stop_in_progress::<P>(control, &spec.session)?
    } else {
        false
    };
    if !owner_live {
        let error = format!(
            "task start rejected: --session {:?} does not name a live managed session on {:?} (the session record is absent, its process is no longer live, or it is draining a stop request)",
            spec.session, control
        );
        return reject_task_start_request::<P>(control, request_id, error);
    }
    let task_id = fresh_task_id();
    let log_dir = task_logs_dir(control, &task_id);
    if let Err(err) = fs::create_dir_all(&log_dir) {
        return reject_task_start_request::<P>(
            control,
            request_id,
            format!("could not create {log_dir:?}: {err}"),
        );
    }
    let stdout_path = log_dir.join("stdout.log");
    let stderr_path = log_dir.join("stderr.log");
    let (mut child, task_handle) = match P::spawn_task(&spec, &stdout_path, &stderr_path) {
        Ok(spawned) => spawned,
        Err(err) => {
            // Nothing ever ran under this id, so its just-created log
            // directory holds two empty files and no record refers to
            // it: drop it rather than leaking one per failed start.
            let _ = fs::remove_dir_all(&log_dir);
            return reject_task_start_request::<P>(control, request_id, admission_error_text(&err));
        }
    };
    let pid = child.id();
    let (mut started_at, mut start_epoch_secs) = start_identity(pid);
    if !P::start_identity_is_valid(&started_at, &start_epoch_secs) {
        if !confirm_exit(&mut child) {
            let _ = P::abort_uncommitted_spawn(pid, &task_handle);
            let _ = child.wait();
            remove_task_logs_dir(control, &task_id);
            return reject_task_start_request::<P>(
                control,
                request_id,
                format!(
                    "task command (pid {pid}) could not be corroborated right after spawn; treating as a spawn failure"
                ),
            );
        }
        started_at = Some(EXITED_STARTED_AT.to_string());
        start_epoch_secs = Some(EXITED_START_EPOCH_SECS);
    }
    let started_ms = clock.now_ms();
    let mut record = TaskRecord {
        id: task_id,
        request_id: Some(request_id.to_string()),
        admission: TaskAdmissionPhase::Prepared,
        spec,
        pid,
        started_at,
        start_epoch_secs,
        job: P::task_handle_identity(&task_handle),
        started_ms: Some(started_ms),
        state: TaskState::Running,
        exit_code: None,
        elapsed_ms: None,
        stdout_path: stdout_path.display().to_string(),
        stderr_path: stderr_path.display().to_string(),
        delivered_milestones: 0,
        timeout_at_ms: None,
        terminal_delivered_at_ms: None,
    };
    if let Err(err) = write_task_record(control, &record) {
        let _ = P::abort_uncommitted_spawn(pid, &task_handle);
        let _ = child.wait();
        remove_task_logs_dir(control, &record.id);
        return reject_task_start_request::<P>(control, request_id, admission_error_text(&err));
    }
    wait_for_test_task_admission_barrier();
    record.admission = TaskAdmissionPhase::Committed;
    if let Err(err) = write_task_record(control, &record) {
        let _ = P::abort_uncommitted_spawn(pid, &task_handle);
        let _ = child.wait();
        let _ = remove_task_record(control, &record.id);
        remove_task_logs_dir(control, &record.id);
        return reject_task_start_request::<P>(control, request_id, admission_error_text(&err));
    }
    let respond = write_task_start_response(
        control,
        request_id,
        &TaskStartResponse {
            task_id: Some(record.id.clone()),
            error: None,
        },
    );
    if let Err(err) = respond {
        eprintln!(
            "warning: task {id} admission response could not be written; retaining committed admission: {err}",
            id = record.id
        );
        return Ok(Some((record, child, task_handle, started_ms)));
    }
    wait_for_test_task_response_phase_barrier();
    record.admission = TaskAdmissionPhase::Responded;
    if let Err(err) = write_task_record(control, &record) {
        eprintln!(
            "warning: task {id} response was written but its responded phase could not be persisted: {err}",
            id = record.id
        );
        record.admission = TaskAdmissionPhase::Committed;
    }
    Ok(Some((record, child, task_handle, started_ms)))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::service::imp::UnixServicePlatform as Platform;
    #[cfg(windows)]
    use crate::service::imp::WindowsServicePlatform as Platform;
    use crate::service::records::{
        SessionRecord, read_task_record, sessions_dir, tasks_dir, write_session_record,
    };
    use crate::service::task_tick::{DEFAULT_TASK_RETENTION_MS, rehydrate_tasks, tick_one_task};
    use crate::task::{SystemClock, TASK_SPEC_SCHEMA, TaskCallback, TaskEventBody};
    use crate::test_support::serialize_forks_and_locks;
    use std::cell::RefCell;
    use std::path::PathBuf;

    type StartIdentity = (Option<String>, Option<i64>);

    /// A control directory whose session `svc-1` is this test process.
    struct Control(PathBuf);

    impl Control {
        fn new(tag: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("baton-admission-{}-{tag}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(sessions_dir(&path)).expect("create control dir");
            let pid = std::process::id();
            let (started_at, start_epoch_secs) = Platform::recorded_start_identity(pid);
            let spec = serde_json::json!({
                "schema": crate::service::SESSION_SPEC_SCHEMA,
                "inbox": path.join("in"),
                "outbox": path.join("out"),
            });
            write_session_record(
                &path,
                &SessionRecord {
                    id: "svc-1".to_string(),
                    spec: serde_json::from_value(spec).expect("decode session spec"),
                    pid,
                    started_at,
                    start_epoch_secs,
                    #[cfg(unix)]
                    stderr_path: String::new(),
                    #[cfg(windows)]
                    job: None,
                },
            )
            .expect("write session record");
            Self(path)
        }

        /// A task that runs `script` in the platform's shell.
        fn task_spec(&self, script: &str) -> TaskSpec {
            #[cfg(unix)]
            let (command, args) = ("sh", vec!["-c", script]);
            #[cfg(windows)]
            let (command, args) = ("cmd.exe", vec!["/D", "/C", script]);
            TaskSpec {
                schema: TASK_SPEC_SCHEMA.to_string(),
                session: "svc-1".to_string(),
                command: command.to_string(),
                args: args.into_iter().map(str::to_string).collect(),
                cwd: None,
                env: Vec::new(),
                milestones_ms: Vec::new(),
                max_duration_ms: 60_000,
                callback: TaskCallback {
                    inbox: self.0.join("callback").display().to_string(),
                    role: None,
                },
            }
        }

        fn start(
            &self,
            spec: &TaskSpec,
            start_identity: impl FnOnce(u32) -> StartIdentity,
        ) -> (Option<SpawnedTask<Platform>>, TaskStartResponse) {
            let spec_path = self.0.join("request.json");
            fs::write(&spec_path, serde_json::to_string(spec).expect("encode"))
                .expect("write task spec");
            let task = handle_task_start_request_with::<Platform>(
                &self.0,
                "request",
                &spec_path,
                &SystemClock,
                start_identity,
            )
            .expect("the request is answered");
            let response = task_start_response_path(&self.0, "request").expect("response path");
            let response = fs::read_to_string(response).expect("read response");
            (task, serde_json::from_str(&response).expect("decode"))
        }

        fn log_dirs(&self) -> usize {
            fs::read_dir(self.0.join("task-logs")).map_or(0, |entries| entries.count())
        }
    }

    impl Drop for Control {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const LIVE_SCRIPT: &str = if cfg!(windows) {
        "ping -n 60 127.0.0.1 > NUL"
    } else {
        "sleep 60"
    };

    /// Reads the identity of `pid` only once it has exited.
    fn identity_after_exit(pid: u32) -> StartIdentity {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let identity = Platform::recorded_start_identity(pid);
            if identity.0.is_none() {
                return identity;
            }
            assert!(Instant::now() < deadline, "the command exits");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Ticks `running` until its record is terminal.
    fn tick_until_terminal(control: &Path, running: &mut RunningTask<Platform>) {
        let id = running.record.id.clone();
        let deadline = Instant::now() + Duration::from_secs(30);
        while running.record.state == TaskState::Running {
            assert!(Instant::now() < deadline, "the task finishes");
            tick_one_task(control, &id, running, &SystemClock).expect("tick");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Issue #473: a command that exits before its identity is read is
    /// admitted, and its record and callback carry its exit code.
    #[test]
    fn command_that_exits_before_the_identity_read_is_admitted() {
        let _guard = serialize_forks_and_locks();
        for (code, state) in [(0, TaskState::Completed), (7, TaskState::Failed)] {
            let control = Control::new(&format!("exit-{code}"));
            let spec = control.task_spec(&format!("exit {code}"));
            let (task, response) = control.start(&spec, identity_after_exit);
            assert_eq!(response.error, None);
            let (record, child, handle, started_ms) = task.expect("the task is admitted");
            let id = record.id.clone();
            assert_eq!(response.task_id.as_ref(), Some(&id));

            let mut running = RunningTask::new(record, Some(child), Some(handle), started_ms);
            tick_until_terminal(&control.0, &mut running);
            let record = read_task_record(&control.0, &id)
                .expect("read record")
                .expect("the terminal record is kept");
            assert_eq!((record.state, record.exit_code), (state, Some(code)));

            let event = mailbox::Mailbox::open(control.0.join("callback"))
                .expect("open callback inbox")
                .claim_next()
                .expect("claim")
                .expect("a terminal event");
            let body: TaskEventBody =
                serde_json::from_str(&event.request.body).expect("decode event");
            assert_eq!(body.task_id, id);
            assert_eq!((body.state, body.exit_code), (Some(state), Some(code)));
        }
    }

    /// A live command with no readable identity is ended and refused, and
    /// leaves nothing behind.
    #[test]
    fn live_command_without_an_identity_is_refused() {
        let _guard = serialize_forks_and_locks();
        let control = Control::new("live");
        let child = RefCell::new((0, None));
        let (task, response) = control.start(&control.task_spec(LIVE_SCRIPT), |pid| {
            *child.borrow_mut() = (pid, Platform::recorded_start_identity(pid).0);
            (None, None)
        });
        let (pid, key) = child.into_inner();
        assert!(key.is_some(), "the command was alive");
        assert!(task.is_none());
        assert_eq!(response.task_id, None);
        assert_eq!(
            response.error,
            Some(format!(
                "task command (pid {pid}) could not be corroborated right after spawn; treating as a spawn failure"
            ))
        );
        // The PID can be reused, so compare the start key too.
        let now = Platform::recorded_start_identity(pid).0;
        assert!(now.is_none() || now != key, "the command is gone");
        assert!(list_task_records(&control.0).expect("list").is_empty());
        assert_eq!(control.log_dirs(), 0);
    }

    /// A start whose first record write fails leaves no log directory.
    #[test]
    fn failed_record_write_leaves_no_log_directory() {
        let _guard = serialize_forks_and_locks();
        let control = Control::new("record-write");
        fs::write(tasks_dir(&control.0), "not a directory").expect("block tasks dir");
        let (task, response) = control.start(
            &control.task_spec(LIVE_SCRIPT),
            Platform::recorded_start_identity,
        );
        assert!(task.is_none());
        let error = response.error.expect("the start is refused");
        assert!(error.contains("tasks"), "the write failed: {error}");
        assert_eq!(control.log_dirs(), 0);
    }

    /// After a supervisor crash, a live process that has the PID and the
    /// command line of an early-exited task is never signalled.
    #[test]
    fn restart_never_signals_a_process_that_reuses_an_exited_pid() {
        let _guard = serialize_forks_and_locks();
        let control = Control::new("restart");
        // The same command line exits at once without the gate file and keeps
        // running with it.
        let gate = control.0.join("gate");
        #[cfg(unix)]
        let script = format!("while [ -e '{}' ]; do sleep 1; done", gate.display());
        #[cfg(windows)]
        let script = format!("if exist {} {LIVE_SCRIPT}", gate.display());
        let mut spec = control.task_spec(&script);
        spec.max_duration_ms = 1;
        let (task, _) = control.start(&spec, identity_after_exit);
        let (mut record, child, handle, _) = task.expect("the task is admitted");
        drop((child, handle));

        fs::write(&gate, "").expect("write gate");
        let log = |name: &str| control.0.join(name);
        let (mut other, other_handle) =
            Platform::spawn_task(&spec, &log("out.log"), &log("err.log")).expect("spawn");
        record.pid = other.id();
        write_task_record(&control.0, &record).expect("write record");

        let mut tasks =
            rehydrate_tasks::<Platform>(&control.0, &SystemClock, DEFAULT_TASK_RETENTION_MS, None)
                .expect("rehydrate");
        let running = tasks.get_mut(&record.id).expect("the task is tracked");
        tick_until_terminal(&control.0, running);
        let ended = (running.record.state, running.record.exit_code);

        // A crash before the commit takes the reconciliation path instead.
        record.admission = TaskAdmissionPhase::Prepared;
        write_task_record(&control.0, &record).expect("write record");
        reconcile_task_admissions::<Platform>(&control.0).expect("reconcile");
        let left = read_task_record(&control.0, &record.id).expect("read record");

        // Long enough for a signal sent above to show.
        std::thread::sleep(Duration::from_millis(200));
        let exited = other.try_wait().expect("poll the other process");
        let _ = Platform::abort_uncommitted_spawn(other.id(), &other_handle);
        let _ = other.wait();
        assert_eq!(exited, None, "the other process is not signalled");
        assert_eq!(ended, (TaskState::Failed, None));
        assert_eq!(left, None, "the uncommitted task is removed");
    }
}
