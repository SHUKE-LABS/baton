//! `baton mat adhoc-breaker`: the counter operation behind mat's adhoc
//! circuit breaker.
//!
//! The consumer owns the bounds, the client owns the state. The verb applies
//! one counter event to the flat `key=value` state file under the lock file
//! the caller names, rewrites the file atomically and prints the fields it
//! wrote. A non-zero exit means the state could not be persisted; the
//! consumer then fails its budget closed instead of spending an event it
//! cannot account for.
//!
//! The `turns` counter carries the turn's progress with it: the client
//! derives the idle counter from the observed HEAD and PR, so the turn and
//! the idle accounting are one native operation rather than two.
//!
//! The contract is specified in `docs/mat-adapter.md`.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::error::{BatonError, Result};

/// The counters the verb can spend.
pub const COUNTERS: [&str; 3] = ["turns", "ci-waits", "renewals"];

/// How long the verb waits for the caller's lock before it gives up.
const LOCK_WAIT: Duration = Duration::from_secs(10);

/// How long the verb sleeps between two attempts at the lock.
const LOCK_POLL: Duration = Duration::from_millis(25);

/// Usage text for `baton mat adhoc-breaker`.
pub const USAGE: &str = concat!(
    "baton mat adhoc-breaker --state <file> --lock <file> --counter <counter>\n",
    "    [--head-before <sha> --head-after <sha> --pr <id>]\n",
    "    Spend one event of a counter on a flat key=value state file, under the caller's lock.\n",
    "    Counters: turns, ci-waits, renewals. The turns counter derives the idle counter from the\n",
    "    observed HEAD and PR. Prints the fields it wrote; a non-zero exit means the state could\n",
    "    not be persisted.\n",
);

/// Parsed `baton mat adhoc-breaker` arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BreakerArgs {
    /// Path of the flat `key=value` state file.
    pub state: PathBuf,
    /// Path of the lock file that serialises the state file.
    pub lock: PathBuf,
    /// Which counter to spend: `turns`, `ci-waits` or `renewals`.
    pub counter: String,
    /// The HEAD the turn started from.
    pub head_before: Option<String>,
    /// The HEAD the turn ended on.
    pub head_after: Option<String>,
    /// The PR the turn ran on.
    pub pr: Option<String>,
}

/// Parses `baton mat adhoc-breaker` arguments.
pub fn parse(args: &[String]) -> Result<BreakerArgs> {
    let mut state = None;
    let mut lock = None;
    let mut counter = None;
    let mut head_before = None;
    let mut head_after = None;
    let mut pr = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let mut take = |flag: &str| {
            iter.next()
                .cloned()
                .ok_or_else(|| usage(&format!("{flag} requires a value")))
        };
        match arg.as_str() {
            "--state" => state = Some(PathBuf::from(take("--state")?)),
            "--lock" => lock = Some(PathBuf::from(take("--lock")?)),
            "--counter" => counter = Some(take("--counter")?),
            "--head-before" => head_before = Some(take("--head-before")?),
            "--head-after" => head_after = Some(take("--head-after")?),
            "--pr" => pr = Some(take("--pr")?),
            other => return Err(usage(&format!("unknown argument {other:?}"))),
        }
    }
    let state = state.ok_or_else(|| usage("--state is required"))?;
    let lock = lock.ok_or_else(|| usage("--lock is required"))?;
    let counter = counter.ok_or_else(|| usage("--counter is required"))?;
    if !COUNTERS.contains(&counter.as_str()) {
        return Err(usage(&format!(
            "unknown counter {counter:?}; expected one of {}",
            COUNTERS.join(", ")
        )));
    }
    Ok(BreakerArgs {
        state,
        lock,
        counter,
        head_before,
        head_after,
        pr,
    })
}

/// Runs `baton mat adhoc-breaker`: take the lock, spend the counter, write
/// the state file atomically, then print the fields that were written.
pub fn spend(args: &BreakerArgs, mut out: impl Write) -> Result<()> {
    let lock = take_lock(&args.lock)?;
    let mut fields = read_fields(&args.state)?;
    let count = counter_value(&fields, &args.counter) + 1;
    let written = if args.counter == "turns" {
        turn_fields(&fields, args, count)
    } else {
        vec![(args.counter.clone(), count.to_string())]
    };
    apply(&mut fields, &written);
    write_fields(&args.state, &fields)?;
    for (key, value) in &written {
        writeln!(out, "{key}={value}")
            .map_err(|err| BatonError::Io(format!("could not write the counter state: {err}")))?;
    }
    drop(lock);
    Ok(())
}

/// The fields a `turns` event writes: the turn counter, the idle counter the
/// turn's progress derives, and the observed HEAD and PR.
///
/// Progress is the HEAD advancing, or the open PR changing: a turn that
/// moved neither is idle, and consecutive idle turns are what the idle cap
/// bounds. A PR whose STATE advances without a new commit is not locally
/// observable without a call per turn, so the CI-wait bound covers that tail.
fn turn_fields(
    fields: &[(String, String)],
    args: &BreakerArgs,
    count: u64,
) -> Vec<(String, String)> {
    let head_before = args.head_before.clone().unwrap_or_default();
    let head_after = args.head_after.clone().unwrap_or_default();
    let pr = args.pr.clone().unwrap_or_default();
    let recorded_pr = field_value(fields, "pr").unwrap_or_default();
    let idle = counter_value(fields, "idle-turns");
    let progressed = (!head_after.is_empty() && head_after != head_before)
        || (!pr.is_empty() && !recorded_pr.is_empty() && pr != recorded_pr);
    let idle = if progressed { 0 } else { idle + 1 };
    vec![
        ("turns".to_string(), count.to_string()),
        ("idle-turns".to_string(), idle.to_string()),
        ("head".to_string(), head_after),
        ("pr".to_string(), pr),
    ]
}

/// Reads the flat `key=value` state file. A missing file is an empty state.
fn read_fields(path: &Path) -> Result<Vec<(String, String)>> {
    let raw = match fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            return Err(BatonError::Io(format!(
                "mat breaker state {} could not be read: {err}",
                path.display()
            )));
        }
    };
    Ok(raw
        .lines()
        .filter_map(|line| {
            let line = line.trim_end_matches('\r');
            let (key, value) = line.split_once('=')?;
            Some((key.to_string(), value.to_string()))
        })
        .collect())
}

/// The stored value of `key`; the first occurrence wins.
fn field_value(fields: &[(String, String)], key: &str) -> Option<String> {
    fields
        .iter()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.clone())
}

/// The stored value of `key` as a counter; a missing or malformed value is
/// zero.
fn counter_value(fields: &[(String, String)], key: &str) -> u64 {
    field_value(fields, key)
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

/// Applies the written fields to the state: a field the state already
/// carries takes the new value, a field it does not carry is appended.
fn apply(fields: &mut Vec<(String, String)>, written: &[(String, String)]) {
    for (key, value) in written {
        for (name, current) in fields.iter_mut() {
            if name == key {
                *current = value.clone();
            }
        }
        if !fields.iter().any(|(name, _)| name == key) {
            fields.push((key.clone(), value.clone()));
        }
    }
}

/// Writes the state file atomically. The budget's start is recorded with the
/// state itself: a state file that carries a counter but no `started-at`
/// would make the elapsed-time bound read as "spent since the epoch" and
/// refuse the very first wait.
fn write_fields(path: &Path, fields: &[(String, String)]) -> Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            BatonError::Io(format!(
                "mat breaker state {} has no usable filename",
                path.display()
            ))
        })?;
    fs::create_dir_all(parent).map_err(|err| {
        BatonError::Io(format!(
            "mat breaker state {} could not be created: {err}",
            parent.display()
        ))
    })?;
    let mut body = String::new();
    for (key, value) in fields {
        body.push_str(key);
        body.push('=');
        body.push_str(value);
        body.push('\n');
    }
    if !fields.iter().any(|(key, _)| key == "started-at") {
        body.push_str("started-at=");
        body.push_str(&now_secs().to_string());
        body.push('\n');
    }
    crate::mailbox::atomic_write(parent, name, &body).map_err(|err| {
        BatonError::Io(format!(
            "mat breaker state {} could not be written: {err}",
            path.display()
        ))
    })
}

/// The current epoch second, used for the `started-at` field.
fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or(0)
}

/// Takes the caller's lock file, waiting for a peer that holds it. The lock
/// is released when the returned file is dropped.
fn take_lock(path: &Path) -> Result<File> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|err| {
            BatonError::Io(format!(
                "mat breaker lock {} could not be created: {err}",
                parent.display()
            ))
        })?;
    }
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(|err| {
            BatonError::Io(format!(
                "mat breaker lock {} could not be opened: {err}",
                path.display()
            ))
        })?;
    let deadline = Instant::now() + LOCK_WAIT;
    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(lock),
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                sleep(LOCK_POLL);
            }
            Err(TryLockError::WouldBlock) => {
                return Err(BatonError::Io(format!(
                    "mat breaker lock {} is held by another process",
                    path.display()
                )));
            }
            Err(TryLockError::Error(err)) => {
                return Err(BatonError::Io(format!(
                    "mat breaker lock {} could not be acquired: {err}",
                    path.display()
                )));
            }
        }
    }
}

/// A usage error for the verb.
fn usage(detail: &str) -> BatonError {
    BatonError::Usage(format!(
        "{detail}\nrun 'baton mat adhoc-breaker --help' for usage."
    ))
}
