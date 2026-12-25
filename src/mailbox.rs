//! The file-mailbox: an addressable, crash-safe on-disk queue for `baton serve`.
//!
//! Where [`crate::participant`] answers one envelope in memory, a mailbox gives
//! that answer an *asynchronous, addressable* home on disk: a sender drops a
//! `baton.message/v1` request file into `pending/` and a `baton serve` daemon
//! picks it up later, answers it through the [`Participant`](crate::participant)
//! seam, and writes the reply to an outbox. Everything is a file — the "reach"
//! is the filesystem, not a socket.
//!
//! ## State machine
//!
//! Each message moves `pending → claimed → done`, one atomic `rename(2)` per
//! transition (a rename within a directory is atomic on a local filesystem, so
//! a reader never observes a half-written or half-moved message):
//!
//! - **deliver** — write a temp file, then `rename` it into `pending/<id>.json`.
//! - **claim** — `rename(pending → claimed)`; the rename *is* the lock. A second
//!   claimant racing for the same file loses with `ENOENT` and moves on.
//!   Only a readable, well-formed file is claimed: malformed content goes
//!   straight to `done/`, and a file that cannot be read waits in `pending/`.
//! - **complete** — `rename(claimed → done)`; `done/` doubles as the dedup
//!   ledger, so a redelivered id already in `done/` is dropped, not reprocessed.
//!   Nothing prunes it on its own: the ledger is bounded only by an explicit
//!   prune — an operator's [`prune_done`] (`baton mailbox prune`) or the
//!   daemon's own `serve --retention` — which trades ledger size for the
//!   length of the redelivery-dedup window.
//! - **reclaim** — on startup the sole live instance moves any `claimed/` entry
//!   a prior crash abandoned back to `pending/`, so no in-flight message is lost.
//!
//! ## Single-instance lock
//!
//! [`Mailbox::open`] takes an exclusive advisory lock ([`std::fs::File::try_lock`])
//! on a lockfile at the mailbox root; a second `serve` on the same root fails to
//! open. This is what makes [`reclaim_stale`](Mailbox::reclaim_stale) safe:
//! reclaim runs only at the start of the one live instance, so it can never move
//! a `claimed/` message another daemon is mid-`respond()` on. The lock is
//! advisory and per-host — reliable on a local filesystem, not across NFS.
//!
//! ## Delivery semantics
//!
//! Processing is **at-least-once**, not exactly-once: an abrupt kill (SIGKILL /
//! OOM / power loss) between `respond()` and `complete()` leaves the message in
//! `claimed/`, and the next start reclaims and reprocesses it — a repeat provider
//! call and possibly a second response. Response files are keyed by the *request*
//! id (see [`deliver_response`](Mailbox::deliver_response)) so a reprocess
//! overwrites its own not-yet-consumed reply rather than appending a second;
//! consumers still correlate/dedup on `in_reply_to` / `conversation_id`.

use std::cell::RefCell;
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use crate::error::{BatonError, Result};
use crate::identity::process_scope_id;
use crate::message::MessageEnvelope;

/// Name of the lockfile at the mailbox root guarding single-instance access.
const LOCK_FILE: &str = "serve.lock";

/// How many times [`lock_single_instance`] retries a contended lock, and how
/// long it waits between attempts (nine 20 ms pauses, ≈190 ms of waiting). A
/// lock *probe* — `status`, `--stop` — holds the lockfile only for an instant,
/// so a starting `serve` out-waits that instant instead of refusing itself as
/// a duplicate, and `--stop` does not drop a sentinel for a probe's phantom
/// hold. The window is sized to absorb scheduler jitter on slow CI hosts while
/// re-acquiring within one pause of the hold's release.
const LOCK_RETRY_ATTEMPTS: usize = 10;
const LOCK_RETRY_PAUSE: Duration = Duration::from_millis(20);

/// Name of the cooperative-stop sentinel at the mailbox root. A `baton serve
/// --stop` drops this file; the live daemon consumes it between messages and
/// exits 0 (Option C graceful shutdown). It sits at the root — never inside
/// `pending/` — so the message scanners never mistake it for an envelope.
const STOP_FILE: &str = "serve.stop";

/// Process-local sequence making temp filenames unique, so two writes to the
/// same key never collide on their pre-`rename` temp file.
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// A file-backed mailbox rooted at a directory, holding the single-instance lock
/// for its lifetime (released when dropped).
pub struct Mailbox {
    pending: PathBuf,
    claimed: PathBuf,
    done: PathBuf,
    /// The cooperative-stop sentinel path (`<root>/serve.stop`), consumed by
    /// [`poll_stop`](Mailbox::poll_stop).
    stop: PathBuf,
    /// Keys of `pending/` files the last scan could not read, so
    /// [`claim_next`](Mailbox::claim_next) warns once per file, not per poll.
    unreadable: RefCell<HashSet<String>>,
    /// The locked lockfile handle. Held only to keep the advisory lock alive;
    /// dropping the [`Mailbox`] closes it and releases the lock.
    _lock: File,
}

/// A message claimed out of `pending/` and awaiting completion.
///
/// `key` is the request's stable id (its `message_id`, equal to the reply's
/// `in_reply_to`); it names the on-disk file across every state and keys the
/// outbox write. `request` is the parsed envelope to answer.
pub struct Claimed {
    /// Stable request id — the on-disk filename stem and the outbox key.
    pub key: String,
    /// The parsed request envelope to answer.
    pub request: MessageEnvelope,
}

/// Liveness of a mailbox's worker, derived from claim presence and the
/// single-instance lock.
///
/// The naive `idle = pending empty AND claimed empty` test cannot tell a
/// legitimately long run from a crash: both leave a `claimed/` entry. This
/// three-state signal splits that ambiguity by the **lock**: `serve` holds
/// `serve.lock` for its whole lifetime, so a claim under a held lock is a
/// live worker mid-turn, and a claim under a free lock is a crash the
/// [`reclaim_stale`](Mailbox::reclaim_stale) on the next start would recover —
/// independent of how long the claim has sat.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MailboxState {
    /// No message is claimed — the worker is not mid-run.
    IdleDone,
    /// A claim exists while a daemon holds the lock — a worker is actively
    /// processing it.
    Busy,
    /// A claim exists while the lock is free — the daemon that took it died
    /// mid-run, and the message awaits reclaim.
    CrashedStale,
}

/// Whether a live `baton serve` holds the mailbox's single-instance lock —
/// the probe [`status`] reports and [`MailboxState`] is decided against.
/// Advisory and per-host: reliable on a local filesystem, not across NFS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MailboxDaemon {
    /// A daemon holds `serve.lock`.
    Live,
    /// The lock is free — no daemon is running (or it crashed).
    Absent,
}

/// A point-in-time liveness snapshot of a mailbox: its worker [`MailboxState`],
/// the depth of `pending/`, the age of the oldest outstanding claim, and the
/// `serve.lock` probe verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MailboxStatus {
    /// Worker liveness from claim presence plus the daemon-lock probe — never
    /// from claim age.
    pub state: MailboxState,
    /// Number of `baton.message/v1` envelopes waiting in `pending/`.
    pub queue_depth: usize,
    /// Age of the oldest `claimed/` entry, or `None` when nothing is claimed.
    /// Informational: it feeds `overdue`, never `state`.
    pub claim_age_ms: Option<u64>,
    /// Whether the oldest claim has run past `max_runtime` — an advisory alert
    /// on a suspiciously long (but possibly live) turn; it does not affect
    /// `state`. Decided at the reported millisecond precision, so it always
    /// agrees with `claim_age_ms > max_runtime_ms`.
    pub overdue: bool,
    /// Whether a live daemon holds the single-instance lock.
    pub daemon: MailboxDaemon,
}

impl Mailbox {
    /// Opens (creating if absent) the mailbox at `root` and acquires the
    /// exclusive single-instance lock.
    ///
    /// Fails if another live `baton serve` already holds the lock on `root`, so
    /// the caller can exit non-zero rather than run a second daemon
    /// concurrently. The acquisition retries a contended lock for a bounded
    /// window first: a `status`/`--stop` probe holds the lockfile only for an
    /// instant, and that instant must never make a starting daemon refuse
    /// itself as a duplicate.
    pub fn open(root: impl AsRef<Path>) -> Result<Self> {
        let root = root.as_ref();
        let pending = root.join("pending");
        let claimed = root.join("claimed");
        let done = root.join("done");
        for dir in [root, &pending, &claimed, &done] {
            fs::create_dir_all(dir).map_err(|err| {
                BatonError::Io(format!("could not create mailbox directory {dir:?}: {err}"))
            })?;
        }

        let lock = open_lock_file(root).map_err(|err| {
            BatonError::Io(format!(
                "could not open mailbox lock {}: {err}",
                root.join(LOCK_FILE).display()
            ))
        })?;
        if !lock_single_instance(&lock, root)? {
            return Err(BatonError::Io(format!(
                "another baton serve already holds the mailbox at {root:?}"
            )));
        }

        Ok(Self {
            pending,
            claimed,
            done,
            stop: root.join(STOP_FILE),
            unreadable: RefCell::new(HashSet::new()),
            _lock: lock,
        })
    }

    /// Checks for and consumes the cooperative-stop sentinel in one atomic step,
    /// returning whether it was present.
    ///
    /// The single `remove_file` *is* the check-and-consume: `Ok(())` means the
    /// sentinel existed (and is now gone), `NotFound` means it never did. There
    /// is no TOCTOU gap between an existence test and the removal, and — because
    /// the caller holds the single-instance lock — no other process removes it
    /// concurrently. `serve` calls this once at startup to discard any stale
    /// sentinel, then between messages so a stop is observed without ever
    /// interrupting an in-flight `respond()`.
    pub fn poll_stop(&self) -> Result<bool> {
        match fs::remove_file(&self.stop) {
            Ok(()) => Ok(true),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(BatonError::Io(format!(
                "could not consume stop sentinel {:?}: {err}",
                self.stop
            ))),
        }
    }

    /// Delivers `envelope` into `pending/` atomically (temp file, then `rename`).
    ///
    /// The request-side counterpart of a sender dropping a message; also the
    /// entry point tests use to seed the mailbox. A producer that does not hold
    /// (and must not acquire) the single-instance lock uses the free-standing
    /// [`deliver_to`] instead — both share [`deliver_into_pending`].
    pub fn deliver(&self, envelope: &MessageEnvelope) -> Result<()> {
        deliver_into_pending(&self.pending, envelope)
    }

    /// Moves any `claimed/` entry a prior crash abandoned back to `pending/`.
    ///
    /// Safe only because [`open`](Self::open) holds the single-instance lock:
    /// with exactly one live daemon, nothing else is mid-`respond()` on a
    /// `claimed/` file, so reclaiming it cannot race a concurrent processor.
    pub fn reclaim_stale(&self) -> Result<()> {
        for entry in read_dir(&self.claimed)? {
            let path = dir_entry(entry, &self.claimed)?.path();
            let Some(key) = json_key(&path) else { continue };
            let dest = self.pending.join(file_name(&key));
            fs::rename(&path, &dest).map_err(|err| {
                BatonError::Io(format!("could not reclaim {path:?} to {dest:?}: {err}"))
            })?;
        }
        Ok(())
    }

    /// Claims the next available request, transitioning it `pending → claimed`.
    ///
    /// Returns `Ok(None)` when `pending/` holds nothing claimable. A redelivered
    /// id already in `done/` is dropped (dedup).
    ///
    /// Each file is read in `pending/` and renamed only once its fate is known,
    /// so one bad file never wedges the messages behind it: malformed content
    /// is moved to `done/` with a warning, while a file that cannot be *read*
    /// stays in `pending/` for a later scan, warned about once. Reading before
    /// the claim is safe because the single-instance lock excludes any other
    /// claimant.
    ///
    /// Entries are visited in delivery order — ascending `(mtime, file name)` —
    /// not `read_dir`'s filesystem-defined order, so a handoff followed by a
    /// correction is never answered in reverse. `rename(2)` preserves the
    /// delivery mtime `baton send` sets on write, and `stamp_claim_time` only
    /// touches files already moved into `claimed/`, so neither disturbs this
    /// ordering. A path whose metadata can't be read by the time it's sorted
    /// (raced away by another claimant) is dropped from the scan rather than
    /// failing the whole call.
    pub fn claim_next(&self) -> Result<Option<Claimed>> {
        let mut candidates: Vec<(SystemTime, PathBuf)> = Vec::new();
        for entry in read_dir(&self.pending)? {
            let path = dir_entry(entry, &self.pending)?.path();
            let Ok(metadata) = fs::metadata(&path) else {
                continue;
            };
            let Ok(mtime) = metadata.modified() else {
                continue;
            };
            candidates.push((mtime, path));
        }
        candidates.sort_by(|(a_mtime, a_path), (b_mtime, b_path)| {
            a_mtime.cmp(b_mtime).then_with(|| a_path.cmp(b_path))
        });

        let mut unreadable = self.unreadable.borrow_mut();
        unreadable.retain(|key| {
            candidates
                .iter()
                .any(|(_, path)| json_key(path).as_ref() == Some(key))
        });

        for (_, path) in candidates {
            let Some(key) = json_key(&path) else { continue };

            // Dedup: already answered ⇒ drop the redelivered duplicate. An
            // unreadable ledger is an error, not a "never answered".
            let done_path = self.done.join(file_name(&key));
            let already_done = done_path
                .try_exists()
                .map_err(|err| BatonError::Io(format!("could not check {done_path:?}: {err}")))?;
            if already_done {
                let _ = fs::remove_file(&path);
                continue;
            }

            let request = match read_envelope(&path) {
                Ok(request) => request,
                Err(BatonError::Io(_)) if matches!(path.try_exists(), Ok(false)) => continue,
                Err(err @ BatonError::Io(_)) => {
                    if unreadable.insert(key.clone()) {
                        eprintln!(
                            "warning: leaving unreadable mailbox message {key:?} in pending: {err}"
                        );
                    }
                    continue;
                }
                Err(err) => {
                    if self.take_pending(&path, &done_path)? {
                        eprintln!("warning: dropping unparseable mailbox message {key:?}: {err}");
                    }
                    continue;
                }
            };
            unreadable.remove(&key);

            let claimed_path = self.claimed.join(file_name(&key));
            if self.take_pending(&path, &claimed_path)? {
                // Stamp the claim time onto the file so `status`'s
                // informational fields (`claim_age_ms`/`overdue`) measure
                // from *when it was claimed*, not when it was delivered —
                // `rename(2)` preserves the delivery mtime, so a message
                // that waited in `pending/` would otherwise look older
                // than the run that claimed it. Best-effort: a failed
                // stamp only costs age precision, never the claim.
                stamp_claim_time(&claimed_path);
                return Ok(Some(Claimed { key, request }));
            }
        }
        Ok(None)
    }

    /// Renames a `pending/` file to `dest`, returning `false` when the file
    /// vanished first. A `NotFound` caused by a missing mailbox directory is an
    /// error: skipping it would leave a daemon alive that can claim nothing.
    fn take_pending(&self, path: &Path, dest: &Path) -> Result<bool> {
        match fs::rename(path, dest) {
            Ok(()) => Ok(true),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound && !self.is_gone() => Ok(false),
            Err(err) => Err(BatonError::Io(format!(
                "could not move {path:?} to {dest:?}: {err}"
            ))),
        }
    }

    /// Whether a state directory no longer exists. A running daemon never
    /// recreates one, so an error with the mailbox gone cannot be retried away.
    pub(crate) fn is_gone(&self) -> bool {
        [&self.pending, &self.claimed, &self.done]
            .into_iter()
            .any(|dir| matches!(dir.try_exists(), Ok(false)))
    }

    /// Whether `key`'s claimed file alone is missing, so completing it can
    /// never succeed while the mailbox itself is intact.
    pub(crate) fn claim_lost(&self, key: &str) -> bool {
        !self.is_gone() && matches!(self.claimed.join(file_name(key)).try_exists(), Ok(false))
    }

    /// Completes a claimed message, transitioning it `claimed → done`.
    pub fn complete(&self, claimed: Claimed) -> Result<()> {
        self.complete_key(&claimed.key)
    }

    /// [`complete`](Self::complete) by key, so a failed attempt can be repeated.
    pub(crate) fn complete_key(&self, key: &str) -> Result<()> {
        let from = self.claimed.join(file_name(key));
        let to = self.done.join(file_name(key));
        fs::rename(&from, &to)
            .map_err(|err| BatonError::Io(format!("could not complete {from:?} to {to:?}: {err}")))
    }

    /// Writes `response` to `outbox`, keyed by `request_key` (the request id),
    /// atomically (temp file, then `rename`).
    ///
    /// Keying on the *request* id — not the response's own `message_id`, which is
    /// freshly minted per call and so changes on every reprocess — is what makes
    /// a reclaimed reprocess **overwrite** its earlier, not-yet-consumed reply
    /// instead of leaving a second file behind.
    pub fn deliver_response(
        &self,
        outbox: &Path,
        request_key: &str,
        response: &MessageEnvelope,
    ) -> Result<()> {
        let key = safe_key(request_key)?;
        fs::create_dir_all(outbox).map_err(|err| {
            BatonError::Io(format!(
                "could not create outbox directory {outbox:?}: {err}"
            ))
        })?;
        let json = serialize(response)?;
        atomic_write(outbox, &file_name(&key), &json)
    }
}

/// The outcome of a cooperative [`request_stop`].
pub enum StopRequest {
    /// A live `serve` holds the lock; the stop sentinel was dropped for it to
    /// observe between messages.
    Signalled,
    /// No live `serve` holds the lock on this root, so no sentinel was written.
    NoDaemon,
}

/// Requests a cooperative shutdown of the `serve` daemon on `root`, if one is
/// running.
///
/// A live daemon is detected by probing the single-instance lock, *not* by
/// looking for a process: if the lock is free the caller acquires (and at once
/// releases) it, which proves no daemon is running — so it drops **no** sentinel
/// and returns [`StopRequest::NoDaemon`]. This is what keeps a fresh `serve`
/// from being killed by a stale stop file: a stop is only ever written while a
/// daemon holds the lock. If the lock stays held through the bounded retry
/// window, a daemon is live (a momentary probe hold is out-waited, not
/// mistaken for one), so the sentinel is written and
/// [`StopRequest::Signalled`] returned. Either outcome is a success —
/// cooperative stop is idempotent, so a supervisor's stop hook never fails
/// just because the daemon already exited.
///
/// A root that does not exist yet (so the lockfile's parent is missing) likewise
/// means no daemon has ever run there, and so resolves to [`StopRequest::NoDaemon`]
/// rather than an error — `--stop` never creates the mailbox it is stopping.
pub fn request_stop(root: impl AsRef<Path>) -> Result<StopRequest> {
    let root = root.as_ref();
    let lock = match open_lock_file(root) {
        Ok(lock) => lock,
        // No mailbox directory ⇒ nothing was ever served here.
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(StopRequest::NoDaemon);
        }
        Err(err) => {
            return Err(BatonError::Io(format!(
                "could not open mailbox lock {}: {err}",
                root.join(LOCK_FILE).display()
            )));
        }
    };
    if lock_single_instance(&lock, root)? {
        // Lock acquired ⇒ no live daemon; nothing to stop. Dropping `lock`
        // releases it as this returns.
        Ok(StopRequest::NoDaemon)
    } else {
        // Lock held through the retry window ⇒ a daemon is live; drop the
        // sentinel for it.
        atomic_write(root, STOP_FILE, "")?;
        Ok(StopRequest::Signalled)
    }
}

/// Opens the single-instance lockfile at `root`, creating the file if absent
/// (a missing root still surfaces as [`std::io::ErrorKind::NotFound`] — the
/// `create` covers only the file, never the directory).
fn open_lock_file(root: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(root.join(LOCK_FILE))
}

/// Opens an existing mailbox lock without creating a new root or lockfile.
/// Read-only status consumers use this variant so inspecting an address that
/// has never been served remains side-effect free.
fn open_existing_lock_file(root: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(false)
        .open(root.join(LOCK_FILE))
}

/// Attempts to acquire the single-instance lock with a bounded retry, returning
/// whether it was acquired.
///
/// A [`TryLockError::WouldBlock`] is retried [`LOCK_RETRY_ATTEMPTS`] times,
/// [`LOCK_RETRY_PAUSE`] apart, before reporting "genuinely held": a `status`/
/// `--stop` probe holds the lockfile only for an instant, and that instant must
/// neither make a starting `serve` refuse itself as a duplicate nor make
/// `--stop` drop a sentinel for a phantom daemon.
fn lock_single_instance(lock: &File, root: &Path) -> Result<bool> {
    for attempt in 0..LOCK_RETRY_ATTEMPTS {
        match lock.try_lock() {
            Ok(()) => return Ok(true),
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(err)) => {
                return Err(BatonError::Io(format!(
                    "could not lock mailbox {root:?}: {err}"
                )));
            }
        }
        if attempt + 1 < LOCK_RETRY_ATTEMPTS {
            std::thread::sleep(LOCK_RETRY_PAUSE);
        }
    }
    Ok(false)
}

/// Delivers `envelope` into `<root>/pending/` atomically, **without** taking the
/// single-instance lock — the producer path used by `baton send`.
///
/// A sender posts to a mailbox a `baton serve` consumer owns the lock on, so it
/// must not open a [`Mailbox`] (which would be refused while the daemon is
/// live). It creates `<root>/pending/` if absent, then uses the identical temp
/// file + `rename(2)` write as [`Mailbox::deliver`] — the atomic delivery is
/// single-sourced in [`deliver_into_pending`]. Producer and consumer never race
/// on the same file: the request lands in `pending/` and `serve` claims it out.
pub fn deliver_to(root: impl AsRef<Path>, envelope: &MessageEnvelope) -> Result<()> {
    deliver_into_pending(&root.as_ref().join("pending"), envelope)
}

/// The core `baton send` delivery: validates `envelope`, optionally requires a
/// live `baton serve` on `root`, then [`deliver_to`]s it, returning the
/// `message_id` only once the atomic enqueue has landed. Prints nothing — each
/// caller reports the id its own way.
///
/// A present-but-blank `origin` is a [`BatonError::Config`]. With
/// `require_live`, a one-shot [`serve_live`] probe runs immediately before the
/// write; no live serve is a [`BatonError::Io`]. Either failure leaves
/// `pending/` untouched. The probe is point-in-time: a serve stopping right
/// after it is not atomic with the delivery.
pub fn send_to(
    root: impl AsRef<Path>,
    envelope: &MessageEnvelope,
    require_live: bool,
) -> Result<String> {
    let root = root.as_ref();
    if envelope
        .origin
        .as_deref()
        .is_some_and(|o| o.trim().is_empty())
    {
        return Err(BatonError::Config(
            "message origin must not be empty or whitespace".to_string(),
        ));
    }
    if require_live && !serve_live(root)? {
        return Err(BatonError::Io(format!(
            "no live baton serve holds {}; message not sent",
            root.join(LOCK_FILE).display()
        )));
    }
    deliver_to(root, envelope)?;
    Ok(envelope.message_id.clone())
}

/// Whether a live `baton serve` holds the single-instance lock at `root` right
/// now — the one-shot probe behind `status`'s `daemon` and `send
/// --require-live`. Never blocks; per-host like the lock itself.
pub fn serve_live(root: impl AsRef<Path>) -> Result<bool> {
    daemon_live(root.as_ref())
}

/// Whether a live `baton serve` keeps the single-instance lock at `root` for
/// the whole retry window a starting `serve` allows, i.e. whether a `serve`
/// started now would refuse itself as a duplicate.
///
/// Unlike the one-shot [`serve_live`], another probe's instant hold does not
/// read as a live daemon.
pub(crate) fn serve_holds(root: impl AsRef<Path>) -> Result<bool> {
    let root = root.as_ref();
    match open_existing_lock_file(root) {
        Ok(lock) => Ok(!lock_single_instance(&lock, root)?),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(BatonError::Io(format!(
            "could not open mailbox lock {}: {err}",
            root.join(LOCK_FILE).display()
        ))),
    }
}

/// Reports the mailbox at `root`'s liveness **without taking a lasting hold** on
/// the single-instance lock, so it can probe a mailbox a live `baton serve` owns.
///
/// `queue_depth` counts the pending envelopes. The worker [`MailboxState`] is
/// decided by claim presence plus a one-shot `serve.lock` probe (`daemon`): no
/// claim ⇒ [`MailboxState::IdleDone`]; a claim while a daemon holds the lock ⇒
/// [`MailboxState::Busy`]; a claim while the lock is free ⇒
/// [`MailboxState::CrashedStale`] — independent of claim age. `max_runtime` only
/// calibrates the advisory `overdue` flag (`claim_age_ms > max_runtime_ms`),
/// an alert on a suspiciously long live turn.
///
/// Concurrency-safe against a live daemon: the probe opens the lockfile,
/// `try_lock`s it once, and releases immediately if acquired (acquiring it
/// proves no daemon is live), so it never waits on a daemon's lock. A directory
/// that does not exist yet is read as empty, and a claim file that a concurrent
/// `complete`/`reclaim` moves between the listing and the stat is skipped (its
/// `ENOENT` is not an error) — so a mailbox mutating under the probe never
/// makes it flake.
pub fn status(root: impl AsRef<Path>, max_runtime: Duration) -> Result<MailboxStatus> {
    let root = root.as_ref();
    let queue_depth = count_envelopes(&root.join("pending"))?;
    let oldest = oldest_claim_age(&root.join("claimed"))?;
    let daemon = if daemon_live(root)? {
        MailboxDaemon::Live
    } else {
        MailboxDaemon::Absent
    };
    let state = match oldest {
        None => MailboxState::IdleDone,
        Some(_) if daemon == MailboxDaemon::Live => MailboxState::Busy,
        Some(_) => MailboxState::CrashedStale,
    };
    // `overdue` is decided at the *reported* precision: comparing the unrounded
    // duration would let an age in `(max_runtime, max_runtime + 1ms)` report
    // `claim_age_ms == max_runtime_ms` together with `overdue: true`,
    // contradicting the documented contract.
    let claim_age_ms = oldest.map(|age| age.as_millis() as u64);
    Ok(MailboxStatus {
        state,
        queue_depth,
        claim_age_ms,
        overdue: claim_age_ms.is_some_and(|ms| ms > max_runtime.as_millis() as u64),
        daemon,
    })
}

/// Whether a live `baton serve` holds the single-instance lock at `root`.
///
/// One shot, like `request_stop`'s probe: open the lockfile (a missing root or
/// lockfile ⇒ no daemon), `try_lock`, and release at once if acquired —
/// acquiring it *proves* no daemon is live. Never blocks: a genuinely held
/// lock reads live on the first attempt, so `status` stays cheap to poll.
/// Like the lock itself, the verdict is **per-host**: on an NFS/network
/// filesystem another host's daemon is invisible.
fn daemon_live(root: &Path) -> Result<bool> {
    let lock = match open_existing_lock_file(root) {
        Ok(lock) => lock,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => {
            return Err(BatonError::Io(format!(
                "could not open mailbox lock {}: {err}",
                root.join(LOCK_FILE).display()
            )));
        }
    };
    Ok(match lock.try_lock() {
        // We held it, so nobody else does; dropping it below releases it.
        Ok(()) => false,
        Err(TryLockError::WouldBlock) => true,
        Err(TryLockError::Error(err)) => {
            return Err(BatonError::Io(format!(
                "could not probe mailbox lock {root:?}: {err}"
            )));
        }
    })
}

/// Deletes the `done/` ledger entries at `root` whose mtime is at least
/// `older_than` old, returning how many were removed.
///
/// The operator-invoked bound on the dedup ledger: `done/` grows by one file per
/// completed message and nothing else ever removes them, so a long-lived daemon
/// accumulates one permanent file per message. Pruning happens **only on an
/// explicit flag** — `baton mailbox prune`, or `serve --retention` — and never
/// on its own: it shortens the redelivery-dedup window, and only whoever sets
/// that window can decide that a duplicate arriving after the cutoff may be
/// reprocessed.
///
/// Scoped to `done/`: `pending/` and `claimed/` are never touched, so a prune can
/// neither drop an unanswered request nor abandon an in-flight one. Like
/// [`status`] it is **lock-free**, so it can prune a mailbox a live `baton serve`
/// owns; a file another process removes between the listing and the stat/unlink
/// is skipped rather than surfaced as an error, and only `<key>.json` entries are
/// considered so a stray file survives.
///
/// `older_than` **must be strictly positive**, and a zero duration is rejected
/// here as well as in argument parsing rather than being read as "prune
/// everything": the cutoff is `age >= older_than`, so a zero window matches every
/// entry — including a future-dated one, whose age clamps to zero — and would
/// wipe the ledger. Clearing it outright stays an explicit `rm` an operator
/// types.
pub fn prune_done(root: impl AsRef<Path>, older_than: Duration) -> Result<usize> {
    prune_json_entries(&root.as_ref().join("done"), older_than)
}

/// Deletes unconsumed reply files in `outbox` whose mtime is at least
/// `older_than` old, returning how many were removed.
///
/// The second half of the same prune: a fire-and-forget sender (or any `send`
/// without `--await`) never claims its reply, so outbox files otherwise live
/// forever alongside the `done/` ledger. The same window applies to both — a
/// reply older than the window is as unconsumable as its ledger entry is
/// dedup-expired.
///
/// Scoped like [`prune_done`]: only `<key>.json` entries are considered, so the
/// `.`-prefixed non-`.json` files an in-flight `send --await` claim renames to
/// (and atomic-write temp files) are never touched — a claim racing this prune
/// keeps its file. Lock-free for the same reason, and `older_than` carries the
/// same strictly-positive rule.
pub fn prune_outbox(outbox: impl AsRef<Path>, older_than: Duration) -> Result<usize> {
    prune_json_entries(outbox.as_ref(), older_than)
}

/// The shared prune scan behind [`prune_done`] and [`prune_outbox`]: delete the
/// `<key>.json` entries in `dir` whose mtime is at least `older_than` old.
fn prune_json_entries(dir: &Path, older_than: Duration) -> Result<usize> {
    if older_than.is_zero() {
        return Err(BatonError::Io(
            "mailbox prune window must be greater than zero".to_string(),
        ));
    }
    let rd = match fs::read_dir(dir) {
        Ok(rd) => rd,
        // No directory ⇒ nothing was ever written here; nothing to prune.
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(err) => {
            return Err(BatonError::Io(format!(
                "could not read mailbox directory {dir:?}: {err}"
            )));
        }
    };
    let now = SystemTime::now();
    let mut removed = 0;
    for entry in rd {
        let path = dir_entry(entry, dir)?.path();
        if json_key(&path).is_none() {
            continue;
        }
        let modified = match fs::metadata(&path).and_then(|meta| meta.modified()) {
            Ok(modified) => modified,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => {
                return Err(BatonError::Io(format!(
                    "could not stat ledger entry {path:?}: {err}"
                )));
            }
        };
        // A clock skew that dates the file in the future clamps to zero age, and
        // a zero age never reaches a strictly-positive cutoff — so a future-dated
        // entry always survives.
        let age = now.duration_since(modified).unwrap_or(Duration::ZERO);
        if age < older_than {
            continue;
        }
        match fs::remove_file(&path) {
            Ok(()) => removed += 1,
            // Someone else removed it first — the desired end state either way.
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => {
                return Err(BatonError::Io(format!(
                    "could not prune ledger entry {path:?}: {err}"
                )));
            }
        }
    }
    Ok(removed)
}

/// Counts the `<key>.json` envelopes in `dir`, treating an absent directory as
/// empty (a mailbox never opened has no `pending/`).
fn count_envelopes(dir: &Path) -> Result<usize> {
    let rd = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(err) => {
            return Err(BatonError::Io(format!(
                "could not read mailbox directory {dir:?}: {err}"
            )));
        }
    };
    let mut count = 0;
    for entry in rd {
        if json_key(&dir_entry(entry, dir)?.path()).is_some() {
            count += 1;
        }
    }
    Ok(count)
}

/// Returns the age of the oldest claimed envelope in `dir`, or `None` when none
/// is claimed (or the directory is absent).
///
/// A file whose stat fails with `ENOENT` was claimed/completed between the
/// listing and the stat — it is skipped, not surfaced as an error, so the probe
/// stays stable against a live daemon draining its `claimed/`.
fn oldest_claim_age(dir: &Path) -> Result<Option<Duration>> {
    let rd = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(BatonError::Io(format!(
                "could not read mailbox directory {dir:?}: {err}"
            )));
        }
    };
    let now = SystemTime::now();
    let mut oldest: Option<Duration> = None;
    for entry in rd {
        let path = dir_entry(entry, dir)?.path();
        if json_key(&path).is_none() {
            continue;
        }
        let modified = match fs::metadata(&path).and_then(|meta| meta.modified()) {
            Ok(modified) => modified,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => {
                return Err(BatonError::Io(format!(
                    "could not stat claimed message {path:?}: {err}"
                )));
            }
        };
        // A clock skew that dates the file in the future clamps to zero age.
        let age = now.duration_since(modified).unwrap_or(Duration::ZERO);
        if oldest.is_none_or(|current| age > current) {
            oldest = Some(age);
        }
    }
    Ok(oldest)
}

/// Best-effort update of `path`'s modification time to now, recording when a
/// message was claimed. A failure is swallowed: it only degrades `status`'s claim
/// age, never the claim itself.
fn stamp_claim_time(path: &Path) {
    if let Ok(file) = OpenOptions::new().write(true).open(path) {
        let _ = file.set_modified(SystemTime::now());
    }
}

/// Attempts to claim the reply for `request_key` from `outbox`, returning the
/// parsed envelope, or `Ok(None)` when no reply is present yet.
///
/// The claim is a single `rename(2)` of `<outbox>/<key>.json` to a private,
/// `.`-prefixed non-`.json` path: the rename *is* exclusive ownership. `ENOENT`
/// means either the reply has not appeared or a concurrent consumer (or a
/// reappearing reclaim-driven v2 racing an earlier await) already claimed it —
/// both resolve to `Ok(None)` so the caller keeps polling. The claim file is
/// best-effort removed after a successful read; a crash between the rename and
/// the removal leaves a `.`-prefixed orphan, which is expected and harmless —
/// [`json_key`] ignores it, so no scanner ever mistakes it for a message.
/// If reading or parsing fails after the rename, the claim file is removed
/// best-effort and the returned error names both the keyed reply and the
/// underlying cause; the malformed reply is not left as an orphan or restored
/// for retries.
pub fn try_claim_response(outbox: &Path, request_key: &str) -> Result<Option<MessageEnvelope>> {
    let key = safe_key(request_key)?;
    let src = outbox.join(file_name(&key));
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let claim = outbox.join(format!(".{key}.{}.{seq}.claimed", process_scope_id()));
    match fs::rename(&src, &claim) {
        Ok(()) => match read_envelope(&claim) {
            Ok(envelope) => {
                let _ = fs::remove_file(&claim);
                Ok(Some(envelope))
            }
            Err(err) => {
                let _ = fs::remove_file(&claim);
                Err(BatonError::Decode(format!(
                    "reply {src:?} claimed as {claim:?} was unreadable: {err}"
                )))
            }
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(BatonError::Io(format!(
            "could not claim response {src:?}: {err}"
        ))),
    }
}

/// Writes `envelope` into `pending` atomically, creating the directory if absent.
///
/// The single delivery implementation shared by [`Mailbox::deliver`] (locked
/// consumer seeding its own inbox) and [`deliver_to`] (lock-free producer).
fn deliver_into_pending(pending: &Path, envelope: &MessageEnvelope) -> Result<()> {
    fs::create_dir_all(pending).map_err(|err| {
        BatonError::Io(format!(
            "could not create mailbox directory {pending:?}: {err}"
        ))
    })?;
    let key = safe_key(&envelope.message_id)?;
    let json = serialize(envelope)?;
    atomic_write(pending, &file_name(&key), &json)
}

/// The on-disk filename for a message key.
pub(crate) fn file_name(key: &str) -> String {
    format!("{key}.json")
}

/// Serializes an envelope to a JSON string.
fn serialize(envelope: &MessageEnvelope) -> Result<String> {
    serde_json::to_string(envelope)
        .map_err(|err| BatonError::Io(format!("could not serialize envelope: {err}")))
}

#[cfg(test)]
thread_local! {
    /// How many times this thread called [`read_envelope`].
    pub(crate) static ENVELOPE_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Reads and parses one envelope file. Bad content — malformed JSON or invalid
/// UTF-8 — is a [`BatonError::Decode`]; a failed read is a [`BatonError::Io`].
pub(crate) fn read_envelope(path: &Path) -> Result<MessageEnvelope> {
    #[cfg(test)]
    ENVELOPE_READS.set(ENVELOPE_READS.get() + 1);
    let data = fs::read_to_string(path).map_err(|err| match err.kind() {
        std::io::ErrorKind::InvalidData => {
            BatonError::Decode(format!("malformed envelope in {path:?}: {err}"))
        }
        _ => BatonError::Io(format!("could not read {path:?}: {err}")),
    })?;
    serde_json::from_str(&data)
        .map_err(|err| BatonError::Decode(format!("malformed envelope in {path:?}: {err}")))
}

/// Reads a directory, mapping the open failure to a [`BatonError::Io`].
///
/// `pub(crate)`: also the directory-scan primitive for [`crate::service`]'s
/// control-plane request/session directories, which follow this same
/// atomic-rename-on-local-fs style.
pub(crate) fn read_dir(dir: &Path) -> Result<fs::ReadDir> {
    fs::read_dir(dir)
        .map_err(|err| BatonError::Io(format!("could not read mailbox directory {dir:?}: {err}")))
}

/// Unwraps one directory entry, mapping the per-entry read failure to a
/// [`BatonError::Io`] that names the directory being scanned.
pub(crate) fn dir_entry(entry: std::io::Result<fs::DirEntry>, dir: &Path) -> Result<fs::DirEntry> {
    entry.map_err(|err| BatonError::Io(format!("could not read an entry in {dir:?}: {err}")))
}

/// The path-safe message key for a `<key>.json` file, or `None` for anything
/// else (a non-`.json` file, a temp file, or an unsafe stem — guarding against
/// path traversal via a hostile filename).
pub(crate) fn json_key(path: &Path) -> Option<String> {
    if path.extension().and_then(|e| e.to_str()) != Some("json") {
        return None;
    }
    let stem = path.file_stem()?.to_str()?;
    is_safe_key(stem).then(|| stem.to_string())
}

/// Validates that `id` is safe to use as a mailbox filename stem.
fn safe_key(id: &str) -> Result<String> {
    if is_safe_key(id) {
        Ok(id.to_string())
    } else {
        Err(BatonError::Io(format!(
            "message id is not usable as a mailbox filename: {id:?}"
        )))
    }
}

/// A key is safe iff it names no path component that could escape the mailbox.
pub(crate) fn is_safe_key(key: &str) -> bool {
    !key.is_empty() && key != "." && key != ".." && !key.contains(['/', '\\', '\0'])
}

/// Writes `contents` to `dir/final_name` atomically: to a hidden temp file in
/// the same directory (so the `rename` stays on one filesystem and is atomic),
/// then `rename` over the destination. The temp name is `.`-prefixed and
/// `.tmp`-suffixed so [`json_key`] never mistakes it for a message.
///
/// `pub(crate)`: this atomic-write idiom is not envelope-specific (it takes
/// plain string contents), so [`crate::service`]'s control-plane files
/// (session-spec requests, responses, session records) reuse it directly
/// rather than duplicating the temp-file-then-rename dance.
pub(crate) fn atomic_write(dir: &Path, final_name: &str, contents: &str) -> Result<()> {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".{final_name}.{}.{seq}.tmp", process_scope_id()));
    let mut file = create_tmp_file(dir, &tmp)?;
    let written = file
        .write_all(contents.as_bytes())
        .and_then(|()| file.flush());
    drop(file);
    written.map_err(|err| {
        // A caller may retry on a full disk; do not leave a file per attempt.
        let _ = fs::remove_file(&tmp);
        BatonError::Io(format!("could not write {tmp:?}: {err}"))
    })?;
    let dest = dir.join(final_name);
    fs::rename(&tmp, &dest).map_err(|err| {
        let _ = fs::remove_file(&tmp);
        BatonError::Io(format!("could not rename {tmp:?} to {dest:?}: {err}"))
    })
}

/// Windows CI has been observed to transiently report `ERROR_PATH_NOT_FOUND`
/// (os error 3) creating a file in `dir` immediately after `create_dir_all`
/// reported it created — a filesystem-driver race outside this process
/// (baton#243), not a caller ordering bug: every `atomic_write` caller already
/// creates `dir` first. A handful of short retries, recreating `dir` each
/// time, absorbs that without masking a genuinely missing ancestor path past
/// the bound.
fn create_tmp_file(dir: &Path, tmp: &Path) -> Result<File> {
    const ATTEMPTS: u32 = 5;
    let mut last_err = None;
    for attempt in 0..ATTEMPTS {
        if attempt > 0 {
            let _ = fs::create_dir_all(dir);
            std::thread::sleep(Duration::from_millis(10 * u64::from(attempt)));
        }
        match File::create(tmp) {
            Ok(file) => {
                if attempt > 0 {
                    eprintln!(
                        "warning: baton::mailbox::atomic_write retried creating {tmp:?} \
                         {attempt} time(s) after a transient error: {}",
                        last_err.expect("a retry only happens after a recorded error")
                    );
                }
                return Ok(file);
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                last_err = Some(err);
            }
            Err(err) => {
                return Err(BatonError::Io(format!("could not create {tmp:?}: {err}")));
            }
        }
    }
    Err(BatonError::Io(format!(
        "could not create {tmp:?}: {}",
        last_err.expect("the attempts loop always records an error before exhausting ATTEMPTS")
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::MessageKind;
    use crate::test_support::serialize_forks_and_locks;

    /// A unique temp directory that cleans itself up on drop, mirroring the
    /// idiom in `tests/integration_test.rs`.
    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            let mut seq = String::new();
            seq.push_str(tag);
            let path = std::env::temp_dir().join(format!(
                "baton-mailbox-{}-{}-{}",
                std::process::id(),
                TMP_SEQ.fetch_add(1, Ordering::Relaxed),
                seq
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create temp mailbox dir");
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn request(id: &str) -> MessageEnvelope {
        MessageEnvelope::new(
            id,
            "conv-1",
            "agent-a",
            "agent-b",
            MessageKind::Request,
            "hello",
            1_700_000_000_000,
        )
    }

    fn response_for(request_id: &str) -> MessageEnvelope {
        let mut resp = MessageEnvelope::new(
            "resp-fresh-id",
            "conv-1",
            "agent-b",
            "agent-a",
            MessageKind::Response,
            "hi",
            1_700_000_000_001,
        );
        resp.in_reply_to = Some(request_id.to_string());
        resp
    }

    fn count_files(dir: &Path) -> usize {
        fs::read_dir(dir)
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .filter(|e| json_key(&e.path()).is_some())
                    .count()
            })
            .unwrap_or(0)
    }

    /// `atomic_write` recovers from a transient `NotFound` creating its temp
    /// file (baton#243's Windows CI flake) by recreating the directory and
    /// retrying, rather than failing on the first `ERROR_PATH_NOT_FOUND`.
    #[test]
    fn atomic_write_retries_past_a_missing_directory() {
        let dir = TempDir::new("retry");
        let missing = dir.path.join("requests");
        // Not created yet: the first `File::create` inside `atomic_write`
        // must see `NotFound`, and the retry loop's own `create_dir_all`
        // must recover it.
        assert!(!missing.exists());

        atomic_write(&missing, "req-1.json", "{}").expect("recovers past the missing directory");

        assert_eq!(
            fs::read_to_string(missing.join("req-1.json")).expect("written file"),
            "{}"
        );
    }

    /// deliver → claim round-trips the envelope and moves it out of `pending/`.
    #[test]
    fn deliver_then_claim_round_trips() {
        let dir = TempDir::new("rt");
        let mailbox = Mailbox::open(&dir.path).expect("open");
        mailbox.deliver(&request("m-1")).expect("deliver");

        let claimed = mailbox.claim_next().expect("claim").expect("some");
        assert_eq!(claimed.key, "m-1");
        assert_eq!(claimed.request.body, "hello");
        // Moved out of pending into claimed.
        assert_eq!(count_files(&dir.path.join("pending")), 0);
        assert_eq!(count_files(&dir.path.join("claimed")), 1);
    }

    /// An empty mailbox yields `None`.
    #[test]
    fn claim_next_none_when_empty() {
        let dir = TempDir::new("empty");
        let mailbox = Mailbox::open(&dir.path).expect("open");
        assert!(mailbox.claim_next().expect("claim").is_none());
    }

    /// `claim_next` orders by mtime, not by write (and so not by `read_dir`'s
    /// filesystem-defined) order: three envelopes are delivered `m-a, m-b,
    /// m-c`, then backdated to non-monotonic ages so the oldest-mtime entry
    /// (`m-c`) is the *last* one written. Three successive claims must still
    /// return oldest-mtime-first: `m-c`, `m-a`, `m-b`.
    #[test]
    fn claim_next_orders_by_mtime_not_write_order() {
        let dir = TempDir::new("fifo");
        let mailbox = Mailbox::open(&dir.path).expect("open");
        mailbox.deliver(&request("m-a")).expect("deliver a");
        mailbox.deliver(&request("m-b")).expect("deliver b");
        mailbox.deliver(&request("m-c")).expect("deliver c");

        let pending = dir.path.join("pending");
        backdate(&pending.join(file_name("m-a")), 50);
        backdate(&pending.join(file_name("m-b")), 10);
        backdate(&pending.join(file_name("m-c")), 100);

        let first = mailbox.claim_next().expect("claim").expect("some");
        let second = mailbox.claim_next().expect("claim").expect("some");
        let third = mailbox.claim_next().expect("claim").expect("some");

        assert_eq!(first.key, "m-c");
        assert_eq!(second.key, "m-a");
        assert_eq!(third.key, "m-b");
    }

    /// Completes a message, then backdates its ledger entry by `age_secs` —
    /// the shared setup for the prune tests.
    fn completed_and_aged(dir: &TempDir, mailbox: &Mailbox, id: &str, age_secs: u64) {
        mailbox.deliver(&request(id)).expect("deliver");
        let claimed = mailbox.claim_next().expect("claim").expect("some");
        mailbox.complete(claimed).expect("complete");
        backdate(&dir.path.join("done").join(file_name(id)), age_secs);
    }

    /// A ledger entry older than the window is pruned, and the count reports it.
    #[test]
    fn prune_removes_entries_past_the_window() {
        let dir = TempDir::new("prune-old");
        let mailbox = Mailbox::open(&dir.path).expect("open");
        completed_and_aged(&dir, &mailbox, "m-old", 3_600);

        let removed = prune_done(&dir.path, Duration::from_secs(60)).expect("prune");
        assert_eq!(removed, 1);
        assert_eq!(count_files(&dir.path.join("done")), 0);
    }

    /// An entry inside the window survives, and still deduplicates a redelivery —
    /// pruning shortens the dedup window, it does not disable dedup.
    #[test]
    fn prune_within_window_keeps_dedup() {
        let dir = TempDir::new("prune-young");
        let mailbox = Mailbox::open(&dir.path).expect("open");
        completed_and_aged(&dir, &mailbox, "m-young", 10);

        let removed = prune_done(&dir.path, Duration::from_secs(3_600)).expect("prune");
        assert_eq!(removed, 0);
        assert_eq!(count_files(&dir.path.join("done")), 1);

        // The redelivered duplicate is still dropped, not reprocessed.
        mailbox.deliver(&request("m-young")).expect("redeliver");
        assert!(mailbox.claim_next().expect("claim").is_none());
        assert_eq!(count_files(&dir.path.join("pending")), 0);
    }

    /// Once the entry is pruned, the same id is no longer deduplicated — the
    /// documented trade-off, pinned so it cannot regress silently.
    #[test]
    fn prune_past_window_reopens_the_id() {
        let dir = TempDir::new("prune-reopen");
        let mailbox = Mailbox::open(&dir.path).expect("open");
        completed_and_aged(&dir, &mailbox, "m-gone", 3_600);

        assert_eq!(
            prune_done(&dir.path, Duration::from_secs(60)).expect("prune"),
            1
        );

        mailbox.deliver(&request("m-gone")).expect("redeliver");
        let reclaimed = mailbox.claim_next().expect("claim").expect("some");
        assert_eq!(reclaimed.key, "m-gone");
    }

    /// Pruning is scoped to `done/`: an old `pending/` or `claimed/` entry is
    /// never removed, so a prune can neither drop an unanswered request nor
    /// abandon an in-flight one.
    #[test]
    fn prune_never_touches_pending_or_claimed() {
        let dir = TempDir::new("prune-scope");
        let mailbox = Mailbox::open(&dir.path).expect("open");

        // One waiting in pending, one held in claimed, both aged well past the
        // window.
        mailbox.deliver(&request("m-claimed")).expect("deliver");
        let _held = mailbox.claim_next().expect("claim").expect("some");
        mailbox.deliver(&request("m-pending")).expect("deliver");
        backdate(
            &dir.path.join("claimed").join(file_name("m-claimed")),
            3_600,
        );
        backdate(
            &dir.path.join("pending").join(file_name("m-pending")),
            3_600,
        );

        assert_eq!(
            prune_done(&dir.path, Duration::from_secs(60)).expect("prune"),
            0
        );
        assert_eq!(count_files(&dir.path.join("pending")), 1);
        assert_eq!(count_files(&dir.path.join("claimed")), 1);
    }

    /// A future-dated entry (clock skew) clamps to zero age, and a zero age never
    /// reaches a strictly-positive window — so it survives every prune.
    #[test]
    fn prune_keeps_future_dated_entries() {
        let dir = TempDir::new("prune-future");
        let mailbox = Mailbox::open(&dir.path).expect("open");
        mailbox.deliver(&request("m-future")).expect("deliver");
        let claimed = mailbox.claim_next().expect("claim").expect("some");
        mailbox.complete(claimed).expect("complete");
        let entry = dir.path.join("done").join(file_name("m-future"));
        let file = OpenOptions::new().write(true).open(&entry).expect("open");
        file.set_modified(SystemTime::now() + Duration::from_secs(3_600))
            .expect("post-date");

        assert_eq!(
            prune_done(&dir.path, Duration::from_millis(1)).expect("prune"),
            0
        );
        assert_eq!(count_files(&dir.path.join("done")), 1);
    }

    /// A zero window is refused at the API boundary, not just in argument
    /// parsing: `age >= 0` matches every entry, so it would wipe the ledger.
    #[test]
    fn prune_rejects_a_zero_window() {
        let dir = TempDir::new("prune-zero");
        let mailbox = Mailbox::open(&dir.path).expect("open");
        completed_and_aged(&dir, &mailbox, "m-any", 3_600);

        assert!(prune_done(&dir.path, Duration::ZERO).is_err());
        assert_eq!(count_files(&dir.path.join("done")), 1);
    }

    /// A mailbox that never completed anything has no `done/` — pruning it is a
    /// no-op, not an error.
    #[test]
    fn prune_absent_ledger_is_a_no_op() {
        let dir = TempDir::new("prune-absent");
        assert_eq!(
            prune_done(&dir.path, Duration::from_secs(60)).expect("prune"),
            0
        );
    }

    /// An outbox reply older than the window is pruned, a fresh one survives,
    /// and the count reports the removals.
    #[test]
    fn prune_outbox_removes_replies_past_the_window() {
        let dir = TempDir::new("prune-outbox");
        let outbox = dir.path.join("outbox");
        fs::create_dir_all(&outbox).expect("outbox");
        for id in ["m-old", "m-fresh"] {
            fs::write(outbox.join(file_name(id)), "{}").expect("write reply");
        }
        backdate(&outbox.join(file_name("m-old")), 3_600);

        let removed = prune_outbox(&outbox, Duration::from_secs(60)).expect("prune");
        assert_eq!(removed, 1);
        assert_eq!(count_files(&outbox), 1);
        assert!(outbox.join(file_name("m-fresh")).exists());
    }

    /// The `.`-prefixed non-`.json` file an in-flight `send --await` claim
    /// renames to is never touched — the prune cannot steal a claim a consumer
    /// is mid-read on.
    #[test]
    fn prune_outbox_never_touches_claim_files() {
        let dir = TempDir::new("prune-outbox-claim");
        let outbox = dir.path.join("outbox");
        fs::create_dir_all(&outbox).expect("outbox");
        let claim = outbox.join(".m-1.4242.0.claimed");
        fs::write(&claim, "{}").expect("write claim file");
        backdate(&claim, 3_600);

        let removed = prune_outbox(&outbox, Duration::from_secs(60)).expect("prune");
        assert_eq!(removed, 0);
        assert!(claim.exists(), "in-flight claim file must survive");
    }

    /// With `--outbox`, `pending/` and `claimed/` stay out of reach for both
    /// halves of the prune — the counts pin the scope.
    #[test]
    fn prune_with_outbox_never_touches_pending_or_claimed() {
        let dir = TempDir::new("prune-outbox-scope");
        let mailbox = Mailbox::open(&dir.path).expect("open");
        mailbox.deliver(&request("m-claimed")).expect("deliver");
        let _held = mailbox.claim_next().expect("claim").expect("some");
        mailbox.deliver(&request("m-pending")).expect("deliver");
        let outbox = dir.path.join("outbox");
        fs::create_dir_all(&outbox).expect("outbox");

        assert_eq!(
            prune_done(&dir.path, Duration::from_secs(60)).expect("prune done"),
            0
        );
        assert_eq!(
            prune_outbox(&outbox, Duration::from_secs(60)).expect("prune outbox"),
            0
        );
        assert_eq!(count_files(&dir.path.join("pending")), 1);
        assert_eq!(count_files(&dir.path.join("claimed")), 1);
    }

    /// The outbox prune carries the same strictly-positive window rule as the
    /// ledger prune.
    #[test]
    fn prune_outbox_rejects_a_zero_window() {
        let dir = TempDir::new("prune-outbox-zero");
        let outbox = dir.path.join("outbox");
        fs::create_dir_all(&outbox).expect("outbox");
        assert!(prune_outbox(&outbox, Duration::ZERO).is_err());
    }

    /// No outbox directory ⇒ nothing was ever replied; a no-op, not an error.
    #[test]
    fn prune_outbox_absent_directory_is_a_no_op() {
        let dir = TempDir::new("prune-outbox-absent");
        assert_eq!(
            prune_outbox(dir.path.join("outbox"), Duration::from_secs(60)).expect("prune"),
            0
        );
    }

    /// A redelivered id already in `done/` is dropped, not re-claimed.
    #[test]
    fn dedup_skips_already_done_id() {
        let dir = TempDir::new("dedup");
        let mailbox = Mailbox::open(&dir.path).expect("open");

        // Process m-1 to done.
        mailbox.deliver(&request("m-1")).expect("deliver");
        let c = mailbox.claim_next().expect("claim").expect("some");
        mailbox.complete(c).expect("complete");
        assert_eq!(count_files(&dir.path.join("done")), 1);

        // Redeliver the same id: it must not be processed again.
        mailbox.deliver(&request("m-1")).expect("redeliver");
        assert!(
            mailbox.claim_next().expect("claim").is_none(),
            "a done id is not re-claimed"
        );
        assert_eq!(
            count_files(&dir.path.join("pending")),
            0,
            "duplicate dropped"
        );
    }

    /// Sequential claims never hand out the same file twice.
    #[test]
    fn claims_are_exclusive_across_calls() {
        let dir = TempDir::new("excl");
        let mailbox = Mailbox::open(&dir.path).expect("open");
        mailbox.deliver(&request("m-1")).expect("deliver");
        mailbox.deliver(&request("m-2")).expect("deliver");

        let first = mailbox.claim_next().expect("claim").expect("some");
        let second = mailbox.claim_next().expect("claim").expect("some");
        assert_ne!(first.key, second.key, "distinct files");
        assert!(
            mailbox.claim_next().expect("claim").is_none(),
            "nothing left after both claimed"
        );
    }

    /// Malformed JSON and invalid UTF-8 are content errors: both are retired to
    /// `done/` and the message behind them is claimed.
    #[test]
    fn claim_next_retires_bad_content_to_done() {
        let dir = TempDir::new("bad-content");
        let mailbox = Mailbox::open(&dir.path).expect("open");
        fs::write(mailbox.pending.join("bad-json.json"), "{ nope").expect("write");
        fs::write(mailbox.pending.join("bad-utf8.json"), [0xff, 0xfe]).expect("write");
        mailbox.deliver(&request("m-ok")).expect("deliver");

        let claimed = mailbox.claim_next().expect("claim").expect("some");
        assert_eq!(claimed.key, "m-ok");
        assert!(mailbox.claim_next().expect("claim").is_none());
        assert!(mailbox.done.join("bad-json.json").exists());
        assert!(mailbox.done.join("bad-utf8.json").exists());
        assert_eq!(count_files(&mailbox.pending), 0);
    }

    /// A file that cannot be read stays in `pending/` without blocking the
    /// message behind it, and is claimed once readable. A directory stands in
    /// for the unreadable file: reading it fails on every platform and as root.
    #[test]
    fn claim_next_leaves_unreadable_file_pending() {
        let dir = TempDir::new("unreadable");
        let mailbox = Mailbox::open(&dir.path).expect("open");
        let blocked = mailbox.pending.join("m-blocked.json");
        fs::create_dir(&blocked).expect("block");
        mailbox.deliver(&request("m-ok")).expect("deliver");

        let claimed = mailbox.claim_next().expect("claim").expect("some");
        assert_eq!(claimed.key, "m-ok");
        assert!(mailbox.claim_next().expect("claim").is_none());
        assert!(blocked.exists(), "left in pending");
        assert_eq!(count_files(&mailbox.done), 0);
        assert!(mailbox.unreadable.borrow().contains("m-blocked"));

        fs::remove_dir(&blocked).expect("unblock");
        mailbox.deliver(&request("m-blocked")).expect("deliver");
        let claimed = mailbox.claim_next().expect("claim").expect("some");
        assert_eq!(claimed.key, "m-blocked");
        assert!(mailbox.unreadable.borrow().is_empty());
    }

    /// An inbox deleted and then recreated by a sender has no `claimed/`: the
    /// claim must fail rather than be skipped as a lost race forever.
    #[test]
    fn claim_next_errors_when_claimed_dir_is_gone() {
        let dir = TempDir::new("claimed-gone");
        let mailbox = Mailbox::open(&dir.path).expect("open");
        mailbox.deliver(&request("m-1")).expect("deliver");
        fs::remove_dir(&mailbox.claimed).expect("remove claimed");

        assert!(mailbox.claim_next().is_err());
        assert!(mailbox.is_gone());
        assert_eq!(count_files(&mailbox.pending), 1, "message kept");
    }

    /// `reclaim_stale` returns an abandoned `claimed/` message to `pending/`.
    #[test]
    fn reclaim_stale_returns_claimed_to_pending() {
        let dir = TempDir::new("reclaim");
        let mailbox = Mailbox::open(&dir.path).expect("open");
        mailbox.deliver(&request("m-1")).expect("deliver");

        // Claim but never complete — simulate a crash mid-answer.
        let _abandoned = mailbox.claim_next().expect("claim").expect("some");
        assert_eq!(count_files(&dir.path.join("claimed")), 1);

        mailbox.reclaim_stale().expect("reclaim");
        assert_eq!(count_files(&dir.path.join("claimed")), 0);
        assert_eq!(count_files(&dir.path.join("pending")), 1);
        // And it can be claimed again.
        let again = mailbox.claim_next().expect("claim").expect("some");
        assert_eq!(again.key, "m-1");
    }

    /// A second `open` on a locked root refuses (single-instance guarantee).
    #[test]
    fn second_open_on_locked_root_fails() {
        let dir = TempDir::new("lock");
        let _held = Mailbox::open(&dir.path).expect("first open");
        let second = Mailbox::open(&dir.path);
        assert!(second.is_err(), "a second instance must refuse to open");
    }

    /// Two responses keyed by the same request id collapse to one outbox file —
    /// a reprocess overwrites, never appends.
    #[test]
    fn keyed_outbox_write_overwrites_not_appends() {
        let dir = TempDir::new("outbox");
        let outbox = dir.path.join("outbox");
        let mailbox = Mailbox::open(&dir.path).expect("open");

        mailbox
            .deliver_response(&outbox, "m-1", &response_for("m-1"))
            .expect("first response");
        mailbox
            .deliver_response(&outbox, "m-1", &response_for("m-1"))
            .expect("reprocessed response");

        assert_eq!(count_files(&outbox), 1, "keyed by request id ⇒ one file");
    }

    /// An unsafe message id is rejected rather than allowed to escape the root.
    #[test]
    fn unsafe_message_id_is_rejected() {
        let dir = TempDir::new("unsafe");
        let mailbox = Mailbox::open(&dir.path).expect("open");
        assert!(mailbox.deliver(&request("../escape")).is_err());
    }

    /// `send_to` with `require_live` delivers while a serve holds the lock and
    /// returns the delivered id; with the lock free it refuses and writes
    /// nothing. A blank `origin` refuses before any probe or write.
    #[test]
    fn send_to_requires_live_serve_and_rejects_blank_origin() {
        let dir = TempDir::new("send-to");
        let pending = dir.path.join("pending");

        let err = send_to(&dir.path, &request("m-dead"), true).unwrap_err();
        assert!(matches!(err, BatonError::Io(_)), "got {err:?}");
        assert_eq!(count_files(&pending), 0, "no live serve ⇒ nothing written");

        let mut blank = request("m-blank");
        blank.origin = Some("  ".to_string());
        let err = send_to(&dir.path, &blank, false).unwrap_err();
        assert!(matches!(err, BatonError::Config(_)), "got {err:?}");
        assert_eq!(count_files(&pending), 0, "blank origin ⇒ nothing written");

        let _held = Mailbox::open(&dir.path).expect("serve holds the lock");
        let id = send_to(&dir.path, &request("m-live"), true).expect("live serve ⇒ sent");
        assert_eq!(id, "m-live");
        assert!(pending.join("m-live.json").is_file());
    }

    /// The lock-free producer seeds `pending/` even while a consumer holds the
    /// single-instance lock — the whole point of `baton send` posting to a live
    /// `serve`'s inbox — and the delivered message is then claimable.
    #[test]
    fn deliver_to_posts_without_the_lock_while_a_consumer_holds_it() {
        let dir = TempDir::new("deliver-to");
        let consumer = Mailbox::open(&dir.path).expect("consumer holds the lock");

        // Producer never opens the mailbox, so it never contends for the lock.
        deliver_to(&dir.path, &request("m-1")).expect("lock-free deliver");
        assert_eq!(count_files(&dir.path.join("pending")), 1);

        let claimed = consumer.claim_next().expect("claim").expect("some");
        assert_eq!(claimed.key, "m-1");
    }

    /// `deliver_to` creates `pending/` when the mailbox root does not exist yet
    /// (a producer racing ahead of the first `serve`).
    #[test]
    fn deliver_to_creates_pending_when_absent() {
        let dir = TempDir::new("deliver-to-fresh");
        let root = dir.path.join("nested-root");
        deliver_to(&root, &request("m-1")).expect("creates pending and delivers");
        assert_eq!(count_files(&root.join("pending")), 1);
    }

    /// An unsafe message id is rejected by the lock-free producer too.
    #[test]
    fn deliver_to_rejects_unsafe_message_id() {
        let dir = TempDir::new("deliver-to-unsafe");
        assert!(deliver_to(&dir.path, &request("../escape")).is_err());
    }

    /// A present reply is claimed once: the first call returns it and renames it
    /// out of the outbox, so a second call (a concurrent await, or a reappearing
    /// v2 racing this one) sees nothing.
    #[test]
    fn try_claim_response_claims_once_then_none() {
        let dir = TempDir::new("claim");
        let outbox = dir.path.join("outbox");
        let mailbox = Mailbox::open(&dir.path).expect("open");
        mailbox
            .deliver_response(&outbox, "m-1", &response_for("m-1"))
            .expect("seed reply");

        let first = try_claim_response(&outbox, "m-1").expect("claim");
        assert!(first.is_some(), "the reply is claimed");
        assert_eq!(first.unwrap().in_reply_to.as_deref(), Some("m-1"));

        let second = try_claim_response(&outbox, "m-1").expect("second claim");
        assert!(second.is_none(), "a claimed reply is not double-consumed");
    }

    /// An absent reply is `Ok(None)`, not an error — the poll-again signal.
    #[test]
    fn try_claim_response_absent_is_none() {
        let dir = TempDir::new("claim-absent");
        let outbox = dir.path.join("outbox");
        fs::create_dir_all(&outbox).expect("outbox");
        assert!(try_claim_response(&outbox, "m-1").expect("claim").is_none());
    }

    /// A malformed reply is consumed with a diagnostic, without leaving the
    /// private claim orphan behind.
    #[test]
    fn try_claim_response_removes_malformed_reply_claim() {
        let dir = TempDir::new("claim-malformed");
        let outbox = dir.path.join("outbox");
        fs::create_dir_all(&outbox).expect("outbox");
        let src = outbox.join(file_name("m-1"));
        fs::write(&src, "garbage").expect("malformed reply");

        let error = match try_claim_response(&outbox, "m-1") {
            Err(error) => error.to_string(),
            Ok(_) => panic!("malformed reply must return an error"),
        };
        assert!(error.contains(&format!("{src:?}")), "error: {error}");
        assert!(error.contains("malformed envelope"), "error: {error}");
        assert!(!src.exists(), "the keyed reply was consumed");
        assert_eq!(
            fs::read_dir(&outbox).expect("read outbox").count(),
            0,
            "the malformed claim was removed"
        );
    }

    /// `poll_stop` is `false` when no sentinel is present.
    #[test]
    fn poll_stop_absent_is_false() {
        let dir = TempDir::new("stop-absent");
        let mailbox = Mailbox::open(&dir.path).expect("open");
        assert!(!mailbox.poll_stop().expect("poll"), "no sentinel ⇒ false");
    }

    /// `poll_stop` returns `true` once for a present sentinel, then consumes it —
    /// a second poll is `false`, so a stop is observed exactly once.
    #[test]
    fn poll_stop_consumes_present_sentinel() {
        let dir = TempDir::new("stop-present");
        let mailbox = Mailbox::open(&dir.path).expect("open");
        fs::write(dir.path.join(STOP_FILE), "").expect("drop sentinel");

        assert!(mailbox.poll_stop().expect("poll"), "sentinel observed");
        assert!(
            !mailbox.poll_stop().expect("poll again"),
            "sentinel consumed ⇒ not observed twice"
        );
    }

    /// `request_stop` drops the sentinel for a live daemon (lock held), and the
    /// daemon then observes it via `poll_stop`.
    #[test]
    fn request_stop_signals_while_daemon_holds_lock() {
        let dir = TempDir::new("req-stop-live");
        let daemon = Mailbox::open(&dir.path).expect("daemon holds lock");

        assert!(
            matches!(
                request_stop(&dir.path).expect("stop"),
                StopRequest::Signalled
            ),
            "a live daemon is signalled"
        );
        assert!(
            daemon.poll_stop().expect("poll"),
            "the daemon observes the dropped sentinel"
        );
    }

    /// `request_stop` on an unlocked root reports `NoDaemon` and drops no
    /// sentinel — a stale stop file can never kill a later fresh `serve`.
    #[test]
    fn request_stop_no_daemon_when_unlocked() {
        let dir = TempDir::new("req-stop-dead");
        // No Mailbox open ⇒ the lock is free.
        assert!(
            matches!(
                request_stop(&dir.path).expect("stop"),
                StopRequest::NoDaemon
            ),
            "an unlocked root has no daemon to stop"
        );
        assert!(
            !dir.path.join(STOP_FILE).exists(),
            "no sentinel is written when nothing is running"
        );
    }

    /// `request_stop` on a root that does not exist yet is `NoDaemon`, not an
    /// error — a cooperative stop never creates the mailbox it is stopping.
    #[test]
    fn request_stop_no_daemon_when_root_absent() {
        let dir = TempDir::new("req-stop-absent");
        let missing = dir.path.join("never-served");
        assert!(
            matches!(request_stop(&missing).expect("stop"), StopRequest::NoDaemon),
            "a nonexistent root has no daemon to stop"
        );
        assert!(!missing.exists(), "the root is not created by --stop");
    }

    /// Backdates a file's modification time by `secs` seconds, simulating a claim
    /// that was taken long ago.
    fn backdate(path: &Path, secs: u64) {
        backdate_by(path, Duration::from_secs(secs));
    }

    /// Backdates a file's modification time by an exact [`Duration`], for
    /// boundary tests that need millisecond control.
    fn backdate_by(path: &Path, age: Duration) {
        let when = SystemTime::now() - age;
        let file = OpenOptions::new().write(true).open(path).expect("open");
        file.set_modified(when).expect("set mtime");
    }

    /// A test-only overdue threshold comfortably above any real claim age, so
    /// the `overdue: false` assertions are stable. It never classifies state.
    const GENEROUS: Duration = Duration::from_secs(3600);

    /// No claim ⇒ `idle-done` (whatever the lock probe says), and `queue_depth`
    /// counts pending envelopes.
    #[test]
    fn status_idle_done_reports_queue_depth() {
        let dir = TempDir::new("status-idle");
        let mailbox = Mailbox::open(&dir.path).expect("open");
        mailbox.deliver(&request("m-1")).expect("deliver");
        mailbox.deliver(&request("m-2")).expect("deliver");

        let s = status(&dir.path, GENEROUS).expect("status");
        assert_eq!(s.state, MailboxState::IdleDone);
        assert_eq!(s.queue_depth, 2);
        assert_eq!(s.claim_age_ms, None);
        assert!(!s.overdue);
        assert_eq!(
            s.daemon,
            MailboxDaemon::Live,
            "the open Mailbox holds the lock"
        );
    }

    /// A claim while the lock is held ⇒ `busy` (a live worker is on it), and it
    /// is not counted in `queue_depth` (it left `pending/`).
    #[test]
    fn status_busy_on_fresh_claim() {
        let dir = TempDir::new("status-busy");
        let mailbox = Mailbox::open(&dir.path).expect("open");
        mailbox.deliver(&request("m-1")).expect("deliver");
        let _claimed = mailbox.claim_next().expect("claim").expect("some");

        let s = status(&dir.path, GENEROUS).expect("status");
        assert_eq!(s.state, MailboxState::Busy);
        assert_eq!(s.queue_depth, 0);
        assert!(s.claim_age_ms.is_some());
        assert!(!s.overdue);
        assert_eq!(s.daemon, MailboxDaemon::Live);
    }

    /// A claim that has run past `max_runtime` while the lock is held is still
    /// `busy` — the age only raises the advisory `overdue` alert, it never
    /// classifies a live worker as crashed.
    #[test]
    fn status_held_lock_with_overdue_claim_is_busy() {
        let dir = TempDir::new("status-overdue-busy");
        let mailbox = Mailbox::open(&dir.path).expect("open");
        mailbox.deliver(&request("m-1")).expect("deliver");
        let _claimed = mailbox.claim_next().expect("claim").expect("some");
        backdate(&dir.path.join("claimed").join("m-1.json"), 3600);

        let s = status(&dir.path, Duration::from_secs(60)).expect("status");
        assert_eq!(s.state, MailboxState::Busy);
        assert!(s.overdue, "a claim past the threshold reads overdue");
        assert!(s.claim_age_ms.unwrap() >= 3_600_000);
        assert_eq!(s.daemon, MailboxDaemon::Live);
    }

    /// The `overdue` contract holds at the *reported* precision:
    /// `overdue` ⇔ `claim_age_ms > max_runtime_ms`. Exactly at the threshold
    /// the unrounded age has always run a few µs past the backdated mtime (the
    /// test's own elapsed time), so a duration comparison would wrongly read
    /// overdue while the reported `claim_age_ms` equals the threshold;
    /// truncation must happen before the comparison. One millisecond past the
    /// threshold reads overdue at that same reported precision.
    #[test]
    fn status_overdue_boundary_is_millisecond_precise() {
        let dir = TempDir::new("status-overdue-boundary");
        let mailbox = Mailbox::open(&dir.path).expect("open");
        mailbox.deliver(&request("m-1")).expect("deliver");
        let _claimed = mailbox.claim_next().expect("claim").expect("some");
        let claimed = dir.path.join("claimed").join("m-1.json");
        let threshold = Duration::from_millis(60_000);

        // Exactly at the threshold (60_000 ms backdate, 60_000 ms threshold):
        // `overdue` must agree with the reported `claim_age_ms`, never with
        // the unrounded duration. Under normal timing the µs of elapsed test
        // time truncate away, so the reported age equals the threshold and
        // reads not-overdue.
        backdate_by(&claimed, threshold);
        let s = status(&dir.path, threshold).expect("status");
        assert_eq!(s.state, MailboxState::Busy, "the held lock keeps it busy");
        assert_eq!(
            s.overdue,
            s.claim_age_ms.unwrap() > 60_000,
            "overdue must agree with the reported claim_age_ms"
        );

        // Deterministic equality case: a future-dated mtime clamps to age
        // zero, so `claim_age_ms == max_runtime_ms == 0` must read
        // `overdue: false` — no elapsed-time race can move either side.
        let file = OpenOptions::new().write(true).open(&claimed).expect("open");
        file.set_modified(SystemTime::now() + Duration::from_secs(60))
            .expect("set mtime");
        let s = status(&dir.path, Duration::ZERO).expect("status");
        assert_eq!(
            s.claim_age_ms,
            Some(0),
            "a future-dated claim clamps to zero"
        );
        assert!(!s.overdue, "claim_age_ms == max_runtime_ms is not overdue");

        // The first millisecond past the threshold reads overdue.
        backdate_by(&claimed, Duration::from_millis(60_001));
        let s = status(&dir.path, threshold).expect("status");
        assert!(s.overdue, "the first ms past the threshold reads overdue");
        assert!(s.claim_age_ms.unwrap() >= 60_001);
    }

    /// A claim while the lock is free ⇒ `crashed-stale`, however fresh the
    /// claim: the daemon that took it is gone. Distinctly from idle.
    #[test]
    fn status_free_lock_with_fresh_claim_is_crashed_stale() {
        let _serial = serialize_forks_and_locks();
        let dir = TempDir::new("status-stale-fresh");
        let mailbox = Mailbox::open(&dir.path).expect("open");
        mailbox.deliver(&request("m-1")).expect("deliver");
        let _claimed = mailbox.claim_next().expect("claim").expect("some");
        drop(mailbox); // release the lock: no daemon is running

        let s = status(&dir.path, GENEROUS).expect("status");
        assert_eq!(s.state, MailboxState::CrashedStale);
        assert!(!s.overdue, "the claim is younger than the threshold");
        assert_eq!(s.daemon, MailboxDaemon::Absent);
    }

    /// A claim older than the threshold while the lock is free ⇒
    /// `crashed-stale` (the free lock, not the age, is what makes it stale) and
    /// `overdue: true` (the age is past the threshold).
    #[test]
    fn status_crashed_stale_on_aged_claim() {
        let _serial = serialize_forks_and_locks();
        let dir = TempDir::new("status-stale");
        let mailbox = Mailbox::open(&dir.path).expect("open");
        mailbox.deliver(&request("m-1")).expect("deliver");
        let _claimed = mailbox.claim_next().expect("claim").expect("some");
        backdate(&dir.path.join("claimed").join("m-1.json"), 3600);
        drop(mailbox); // release the lock, as a crashed daemon would

        let s = status(&dir.path, Duration::from_secs(60)).expect("status");
        assert_eq!(s.state, MailboxState::CrashedStale);
        assert!(s.overdue);
        assert!(s.claim_age_ms.unwrap() >= 3_600_000);
        assert_eq!(s.daemon, MailboxDaemon::Absent);
    }

    /// A message that sat in `pending/` before being claimed still reads `busy`
    /// (the lock is held), and `claim_next`'s stamp keeps the informational age
    /// honest: measured from the claim, not the (old) delivery, so `overdue`
    /// reflects the run, not the queue wait.
    #[test]
    fn claim_stamps_time_so_late_claim_is_busy_not_stale() {
        let dir = TempDir::new("status-stamp");
        let mailbox = Mailbox::open(&dir.path).expect("open");
        mailbox.deliver(&request("m-1")).expect("deliver");
        // Simulate a long wait in pending: backdate the delivered file.
        backdate(&dir.path.join("pending").join("m-1.json"), 3600);

        let _claimed = mailbox.claim_next().expect("claim").expect("some");
        let s = status(&dir.path, Duration::from_secs(60)).expect("status");
        assert_eq!(
            s.state,
            MailboxState::Busy,
            "the held lock, not the age, keeps a late-claimed message busy"
        );
        assert!(
            !s.overdue,
            "the claim-time stamp reset the informational age"
        );
    }

    /// `status` probes a mailbox a live `serve` holds the lock on without ever
    /// blocking on it: the probe is a single `try_lock` that reports the held
    /// lock and moves on.
    #[test]
    fn status_is_lock_free_against_a_live_mailbox() {
        let dir = TempDir::new("status-lockfree");
        let _held = Mailbox::open(&dir.path).expect("live daemon holds the lock");
        deliver_to(&dir.path, &request("m-1")).expect("lock-free deliver");

        let s = status(&dir.path, GENEROUS).expect("status probes without the lock");
        assert_eq!(s.state, MailboxState::IdleDone);
        assert_eq!(s.queue_depth, 1);
        assert_eq!(s.daemon, MailboxDaemon::Live);
    }

    /// `status` on a root whose `pending/`/`claimed/` do not exist yet is empty,
    /// not an error, and reports no daemon.
    #[test]
    fn status_on_absent_mailbox_is_idle_empty() {
        let dir = TempDir::new("status-absent");
        let root = dir.path.join("never-served");
        fs::create_dir_all(&root).expect("create absent mailbox root");
        let s = status(&root, GENEROUS).expect("absent mailbox is not an error");
        assert_eq!(s.state, MailboxState::IdleDone);
        assert_eq!(s.queue_depth, 0);
        assert_eq!(s.claim_age_ms, None);
        assert_eq!(s.daemon, MailboxDaemon::Absent);
        assert!(
            !root.join(LOCK_FILE).exists(),
            "read-only status must not create a mailbox lock in an existing root"
        );
    }

    /// A starting `serve` out-waits a momentary lock probe: while an
    /// independent handle holds `serve.lock` briefly (what a concurrent
    /// `status` looks like), `Mailbox::open` retries through the hold and
    /// acquires the lock instead of refusing itself as a duplicate.
    #[test]
    fn open_outwaits_a_brief_probe_hold() {
        let _serial = serialize_forks_and_locks();
        let dir = TempDir::new("open-retry");
        let root = dir.path.to_path_buf();
        let (tx, rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let lock = open_lock_file(&root).expect("open lockfile");
            lock.try_lock().expect("hold the lockfile");
            tx.send(()).expect("signal: lockfile held");
            // Hold it well inside the ≈190 ms retry window (several retries
            // hit the hold; a CI scheduler's sleep jitter cannot plausibly
            // stretch 25 ms past the whole budget), then release.
            std::thread::sleep(Duration::from_millis(25));
            drop(lock);
        });
        // Synchronized on the held lock, not on scheduler timing.
        rx.recv().expect("holder signals once the lockfile is held");

        let mailbox = Mailbox::open(&dir.path).expect("bounded retry out-waits a probe hold");
        drop(mailbox);
        holder.join().expect("holder thread finishes");
    }

    /// A genuinely held lock still refuses a second `serve` after the retry
    /// window — the bounded retry must not weaken single-instance semantics.
    #[test]
    fn open_refuses_a_genuinely_held_lock() {
        let dir = TempDir::new("open-refusal");
        let _held = Mailbox::open(&dir.path).expect("first daemon holds the lock");

        // `Mailbox` is not `Debug`, so assert the error by hand.
        let err = match Mailbox::open(&dir.path) {
            Ok(_) => panic!("duplicate open is refused"),
            Err(err) => err,
        };
        assert!(
            err.to_string().contains("another baton serve"),
            "refusal names the live daemon: {err}"
        );
    }

    /// Only a lock held through the whole retry window reads as held: an
    /// absent root, a free lock, and a probe's short hold do not.
    #[test]
    fn serve_holds_reports_only_a_lasting_hold() {
        let _guard = serialize_forks_and_locks();
        let dir = TempDir::new("serve-holds");
        let absent = dir.path.join("absent");
        assert!(!serve_holds(&absent).expect("probe an absent root"));
        assert!(!absent.exists(), "the probe creates nothing");

        let held = Mailbox::open(&dir.path).expect("open mailbox");
        assert!(serve_holds(&dir.path).expect("probe a held lock"));
        drop(held);
        assert!(!serve_holds(&dir.path).expect("probe a free lock"));

        let short = open_lock_file(&dir.path).expect("open lock file");
        short.try_lock().expect("take the lock as a probe does");
        assert!(serve_live(&dir.path).expect("one-shot probe"));
        let release = std::thread::spawn(move || {
            std::thread::sleep(LOCK_RETRY_PAUSE);
            drop(short);
        });
        assert!(!serve_holds(&dir.path).expect("probe a short hold"));
        release.join().expect("release thread");
    }
}
