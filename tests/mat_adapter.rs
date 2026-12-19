//! `baton mat send` through the real binary (#383); built only with `mat`.
#![cfg(feature = "mat")]

use std::fs::OpenOptions;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use baton::message::MessageEnvelope;

#[test]
fn mat_send_enqueues_records_queued_and_prints_one_id() {
    let dir = std::env::temp_dir().join(format!("baton-matcli-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let queue = dir.join("duo-recovery").join("s").join("queue");
    let inbox = queue.join("mailbox").join("dev").join("inbox");
    std::fs::create_dir_all(&inbox).expect("create inbox");
    let state = dir.join("baton.state");
    std::fs::write(
        &state,
        format!(
            "session_name=s\nqueue_root={}\nmailbox_root={}\n",
            queue.display(),
            queue.join("mailbox").display()
        ),
    )
    .expect("write state");
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(inbox.join("serve.lock"))
        .expect("open serve.lock");
    lock.try_lock().expect("hold serve.lock");

    let out = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "mat",
            "send",
            "--state",
            state.to_str().unwrap(),
            "--to",
            "dev",
            "--from",
            "operator",
            "--body",
            "go",
        ])
        .env_clear()
        .output()
        .expect("run baton mat send");
    drop(lock);

    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let pending: Vec<PathBuf> = std::fs::read_dir(inbox.join("pending"))
        .map(|rd| rd.filter_map(|e| e.ok()).map(|e| e.path()).collect())
        .unwrap_or_default();
    let envelopes: Vec<String> = pending
        .iter()
        .filter_map(|p| std::fs::read_to_string(p).ok())
        .collect();
    let record = std::fs::read_to_string(
        queue
            .join("transitions")
            .join(format!("{}.json", stdout.trim_end())),
    );
    let _ = std::fs::remove_dir_all(&dir);

    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        stdout.lines().count(),
        1,
        "exactly one stdout line: {stdout:?}"
    );
    assert_eq!(envelopes.len(), 1);
    let envelope: MessageEnvelope = serde_json::from_str(&envelopes[0]).expect("envelope");
    assert_eq!(envelope.message_id, stdout.trim_end());
    assert_eq!(envelope.origin.as_deref(), Some("operator"));
    let record: serde_json::Value =
        serde_json::from_str(&record.expect("queued record")).expect("json");
    assert_eq!(record["state"], "queued");
    assert_eq!(record["message_id"], envelope.message_id);
}

/// `baton mat adhoc-breaker` through the real binary: the turn counter is
/// spent, the idle counter is derived from the turn's progress, and the
/// fields the state already carried survive.
#[test]
fn mat_adhoc_breaker_spends_the_turn_counter_and_derives_the_idle_counter() {
    let dir = std::env::temp_dir().join(format!("baton-matbreaker-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create dir");
    let state = dir.join("issue-6464");
    let lock = dir.join("lock");
    std::fs::write(
        &state,
        "turns=1\nidle-turns=0\nci-waits=2\nstarted-at=1700000000\npr=42\n",
    )
    .expect("write state");

    let out = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "mat",
            "adhoc-breaker",
            "--state",
            state.to_str().unwrap(),
            "--lock",
            lock.to_str().unwrap(),
            "--counter",
            "turns",
            "--head-before",
            "aaa111",
            "--head-after",
            "bbb222",
            "--pr",
            "42",
        ])
        .env_clear()
        .output()
        .expect("run baton mat adhoc-breaker");

    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(stdout.contains("turns=2"), "stdout: {stdout:?}");
    assert!(stdout.contains("idle-turns=0"), "stdout: {stdout:?}");

    let state_text = std::fs::read_to_string(&state).expect("read state");
    assert!(state_text.contains("turns=2"), "state: {state_text:?}");
    // The HEAD advanced: the turn is not idle.
    assert!(state_text.contains("idle-turns=0"), "state: {state_text:?}");
    assert!(state_text.contains("head=bbb222"), "state: {state_text:?}");
    // The fields the verb does not own survive.
    assert!(state_text.contains("ci-waits=2"), "state: {state_text:?}");
    assert!(
        state_text.contains("started-at=1700000000"),
        "state: {state_text:?}"
    );
    assert!(state_text.contains("pr=42"), "state: {state_text:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A turn that moves neither the HEAD nor the PR is an idle turn.
#[test]
fn mat_adhoc_breaker_counts_an_idle_turn_when_the_head_does_not_move() {
    let dir = std::env::temp_dir().join(format!("baton-matbreaker-idle-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create dir");
    let state = dir.join("issue-6464");
    let lock = dir.join("lock");
    std::fs::write(&state, "turns=3\nidle-turns=1\npr=42\n").expect("write state");

    let out = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "mat",
            "adhoc-breaker",
            "--state",
            state.to_str().unwrap(),
            "--lock",
            lock.to_str().unwrap(),
            "--counter",
            "turns",
            "--head-before",
            "aaa111",
            "--head-after",
            "aaa111",
            "--pr",
            "42",
        ])
        .env_clear()
        .output()
        .expect("run baton mat adhoc-breaker");

    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let state_text = std::fs::read_to_string(&state).expect("read state");
    assert!(state_text.contains("turns=4"), "state: {state_text:?}");
    assert!(state_text.contains("idle-turns=2"), "state: {state_text:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A first-seen PR does not count as progress, while a later PR change does,
/// even when the HEAD stays put.
#[test]
fn mat_adhoc_breaker_uses_pr_changes_to_derive_progress() {
    let dir = std::env::temp_dir().join(format!("baton-matbreaker-pr-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create dir");
    let state = dir.join("issue-6464");
    let lock = dir.join("lock");

    std::fs::write(&state, "turns=0\nidle-turns=0\n").expect("write empty state");
    let first = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "mat",
            "adhoc-breaker",
            "--state",
            state.to_str().unwrap(),
            "--lock",
            lock.to_str().unwrap(),
            "--counter",
            "turns",
            "--head-before",
            "aaa111",
            "--head-after",
            "aaa111",
            "--pr",
            "42",
        ])
        .env_clear()
        .output()
        .expect("run first turn");
    assert!(
        first.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    let first_state = std::fs::read_to_string(&state).expect("read first state");
    assert!(
        first_state.contains("idle-turns=1"),
        "first-seen PR state: {first_state:?}"
    );

    std::fs::write(&state, "turns=1\nidle-turns=1\npr=41\n").expect("write prior PR state");
    let changed = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "mat",
            "adhoc-breaker",
            "--state",
            state.to_str().unwrap(),
            "--lock",
            lock.to_str().unwrap(),
            "--counter",
            "turns",
            "--head-before",
            "aaa111",
            "--head-after",
            "aaa111",
            "--pr",
            "42",
        ])
        .env_clear()
        .output()
        .expect("run changed PR turn");
    assert!(
        changed.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&changed.stderr)
    );
    let changed_state = std::fs::read_to_string(&state).expect("read changed state");
    assert!(
        changed_state.contains("idle-turns=0"),
        "changed PR state: {changed_state:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A counter that is not the turn counter is spent on its own, and the turn
/// counters are untouched.
#[test]
fn mat_adhoc_breaker_spends_a_wait_counter_on_its_own() {
    let dir = std::env::temp_dir().join(format!("baton-matbreaker-wait-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create dir");
    let state = dir.join("issue-6464");
    let lock = dir.join("lock");
    std::fs::write(&state, "turns=5\nci-waits=1\n").expect("write state");

    let out = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "mat",
            "adhoc-breaker",
            "--state",
            state.to_str().unwrap(),
            "--lock",
            lock.to_str().unwrap(),
            "--counter",
            "ci-waits",
        ])
        .env_clear()
        .output()
        .expect("run baton mat adhoc-breaker");

    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(stdout.contains("ci-waits=2"), "stdout: {stdout:?}");
    let state_text = std::fs::read_to_string(&state).expect("read state");
    assert!(state_text.contains("ci-waits=2"), "state: {state_text:?}");
    assert!(state_text.contains("turns=5"), "state: {state_text:?}");
    // A state file that carries a counter but no start gets one.
    assert!(state_text.contains("started-at="), "state: {state_text:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A caller holding the state lock makes the child wait; releasing it lets
/// the child spend the counter exactly once.
#[test]
fn mat_adhoc_breaker_waits_for_the_state_lock() {
    let dir = std::env::temp_dir().join(format!("baton-matbreaker-lock-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create dir");
    let state = dir.join("issue-6464");
    let lock_path = dir.join("lock");
    std::fs::write(&state, "ci-waits=0\n").expect("write state");
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .expect("open lock");
    lock.try_lock().expect("hold lock");

    let mut child = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "mat",
            "adhoc-breaker",
            "--state",
            state.to_str().unwrap(),
            "--lock",
            lock_path.to_str().unwrap(),
            "--counter",
            "ci-waits",
        ])
        .env_clear()
        .spawn()
        .expect("spawn baton mat adhoc-breaker");
    std::thread::sleep(Duration::from_millis(300));
    let child_while_locked = child.try_wait().expect("poll child");
    let state_while_locked = std::fs::read_to_string(&state).expect("read locked state");
    drop(lock);

    let status = child.wait().expect("wait for child");
    assert!(
        child_while_locked.is_none(),
        "child must wait while the lock is held"
    );
    assert_eq!(state_while_locked, "ci-waits=0\n");
    assert!(status.success(), "child must succeed after lock release");
    let state_after = std::fs::read_to_string(&state).expect("read final state");
    assert!(state_after.contains("ci-waits=1"), "state: {state_after:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// An unknown counter is a usage error, and it spends nothing.
#[test]
fn mat_adhoc_breaker_rejects_an_unknown_counter() {
    let dir = std::env::temp_dir().join(format!("baton-matbreaker-bad-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create dir");
    let state = dir.join("issue-6464");
    let lock = dir.join("lock");
    std::fs::write(&state, "turns=5\n").expect("write state");

    let out = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "mat",
            "adhoc-breaker",
            "--state",
            state.to_str().unwrap(),
            "--lock",
            lock.to_str().unwrap(),
            "--counter",
            "nonsense",
        ])
        .env_clear()
        .output()
        .expect("run baton mat adhoc-breaker");

    assert!(!out.status.success(), "an unknown counter must fail");
    let state_text = std::fs::read_to_string(&state).expect("read state");
    assert!(state_text.contains("turns=5"), "state: {state_text:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A persistence failure is deterministic when the state's parent is a
/// regular file: the command fails without creating a target or changing the
/// occupied parent.
#[test]
fn mat_adhoc_breaker_leaves_state_unchanged_when_persistence_cannot_start() {
    let dir = std::env::temp_dir().join(format!("baton-matbreaker-write-{}/", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create dir");
    let occupied = dir.join("occupied");
    std::fs::write(&occupied, "keep me\n").expect("write occupied parent");
    let state = occupied.join("issue-6464");
    let lock = dir.join("lock");

    let out = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "mat",
            "adhoc-breaker",
            "--state",
            state.to_str().unwrap(),
            "--lock",
            lock.to_str().unwrap(),
            "--counter",
            "turns",
        ])
        .env_clear()
        .output()
        .expect("run baton mat adhoc-breaker");

    assert!(
        !out.status.success(),
        "a failed persistence must fail closed"
    );
    assert_eq!(
        std::fs::read_to_string(&occupied).expect("read occupied parent"),
        "keep me\n"
    );
    assert!(!state.exists(), "failed persistence must not create state");
    let _ = std::fs::remove_dir_all(&dir);
}
