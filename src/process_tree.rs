//! Ends an agent's whole process tree when its turn times out.
//!
//! On Windows the agent runs in its own Job Object, nested in the session's
//! job if there is one. On Unix it stays in serve's process group, which
//! `service stop` signals and Ctrl-C reaches, so its descendants are found by
//! parent PID instead. A descendant already reparented away from the agent (a
//! double fork) is therefore not found there.

use std::fmt::Display;
use std::io;
use std::process::{Child, Command};
use std::thread;
use std::time::{Duration, Instant};

/// How long [`Tree::kill`] may take before it warns and gives up.
const KILL_BOUND: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 5 });
const POLL: Duration = Duration::from_millis(5);

pub(crate) use imp::Tree;

/// Reports what could not be ended. The turn's own error is returned anyway.
fn warn(message: impl Display) {
    let line = format!("warning: agent timeout: {message}");
    eprintln!("{line}");
    #[cfg(test)]
    testing::record(line);
}

/// Whether the killed `child` has been reaped, or cannot be.
fn reaped(child: &mut Child) -> bool {
    !matches!(child.try_wait(), Ok(None))
}

#[cfg(unix)]
mod imp {
    use std::collections::HashMap;

    use super::*;

    /// The agent's process tree, looked up only when it has to be killed.
    pub(crate) struct Tree;

    struct Process {
        parent: u32,
        /// Tells apart two processes that had the same PID.
        started: String,
    }

    /// The process table, as far as it could be read.
    #[derive(Default)]
    struct Scan {
        processes: HashMap<u32, Process>,
        error: Option<String>,
    }

    impl Tree {
        pub(crate) fn spawn(command: &mut Command) -> io::Result<(Child, Self)> {
            Ok((command.spawn()?, Self))
        }

        /// Kills the agent and its descendants, and returns once their PIDs are
        /// gone or [`KILL_BOUND`] has passed.
        pub(crate) fn kill(self, child: &mut Child) {
            let started = Instant::now();
            let descendants = freeze(child.id(), started + KILL_BOUND / 2);

            #[cfg(target_os = "linux")]
            let _subreaper = Subreaper::enter();
            let mut remaining = Vec::new();
            for pid in descendants {
                match signal(pid, libc::SIGKILL) {
                    Err(err) if err.raw_os_error() != Some(libc::ESRCH) => {
                        warn(format!("could not kill descendant {pid}: {err}"));
                    }
                    _ => remaining.push(pid),
                }
            }
            if let Err(err) = child.kill() {
                warn(format!("could not kill agent {}: {err}", child.id()));
            }
            #[cfg(test)]
            remaining.extend(testing::survivor());

            loop {
                let agent_reaped = reaped(child);
                remaining.retain(|&pid| is_present(pid));
                if agent_reaped && remaining.is_empty() {
                    return;
                }
                if started.elapsed() >= KILL_BOUND {
                    if !agent_reaped {
                        remaining.push(child.id());
                    }
                    warn(format!("still present after {KILL_BOUND:?}: {remaining:?}"));
                    return;
                }
                thread::sleep(POLL);
            }
        }
    }

    /// Stops the agent and all its descendants, and returns the descendants.
    ///
    /// A stopped process can neither fork nor reap a child. So once a scan
    /// finds nobody new the tree is complete, and no PID in it can be reused
    /// before it is killed.
    fn freeze(agent: u32, deadline: Instant) -> Vec<u32> {
        // A failure to stop a process shows again, and is reported, when it is
        // killed.
        let _ = signal(agent, libc::SIGSTOP);
        let mut descendants: HashMap<u32, String> = HashMap::new();
        let mut error = None;
        loop {
            let scan = scan();
            let complete = scan.error.is_none();
            error = error.or(scan.error);
            descendants.retain(|pid, started| match scan.processes.get(pid) {
                Some(process) => process.started == *started,
                None => !complete,
            });
            let found: Vec<_> = scan
                .processes
                .into_iter()
                .filter(|(pid, process)| {
                    (process.parent == agent || descendants.contains_key(&process.parent))
                        && !descendants.contains_key(pid)
                })
                .collect();
            if found.is_empty() {
                break;
            }
            for (pid, process) in found {
                let _ = signal(pid, libc::SIGSTOP);
                descendants.insert(pid, process.started);
            }
            if Instant::now() >= deadline {
                warn(format!("agent {agent} still has new descendants"));
                break;
            }
        }
        if let Some(error) = error {
            warn(format!(
                "could not list every descendant of agent {agent}: {error}"
            ));
        }
        descendants.into_keys().collect()
    }

    fn signal(pid: u32, signal: libc::c_int) -> io::Result<()> {
        // SAFETY: `kill` takes no pointers.
        if unsafe { libc::kill(pid as libc::pid_t, signal) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    /// Whether `pid`, a killed descendant, is still in the process table. Reaps
    /// it first if its parent's death made it a child of this process.
    fn is_present(pid: u32) -> bool {
        #[cfg(test)]
        if testing::survivor() == Some(pid) {
            return true;
        }
        // SAFETY: a null status pointer is allowed. `pid` is never a child this
        // process spawned, so no `Child` loses its exit status.
        unsafe { libc::waitpid(pid as libc::pid_t, std::ptr::null_mut(), libc::WNOHANG) };
        !matches!(signal(pid, 0), Err(err) if err.raw_os_error() == Some(libc::ESRCH))
    }

    /// While held, orphans below this process become its children, so it can
    /// reap them even where PID 1 never does (some containers).
    #[cfg(target_os = "linux")]
    struct Subreaper {
        previous: libc::c_int,
    }

    #[cfg(target_os = "linux")]
    impl Subreaper {
        fn enter() -> Option<Self> {
            let mut previous: libc::c_int = 0;
            // SAFETY: PR_GET_CHILD_SUBREAPER writes one int to `previous`.
            let read = unsafe { libc::prctl(libc::PR_GET_CHILD_SUBREAPER, &mut previous) };
            if read != 0 || !Self::set(1) {
                return None;
            }
            Some(Self { previous })
        }

        fn set(value: libc::c_int) -> bool {
            // SAFETY: PR_SET_CHILD_SUBREAPER takes its argument by value.
            let set = unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, value as libc::c_ulong) };
            if set != 0 {
                let err = io::Error::last_os_error();
                warn(format!("could not set child subreaper to {value}: {err}"));
            }
            set == 0
        }
    }

    #[cfg(target_os = "linux")]
    impl Drop for Subreaper {
        fn drop(&mut self) {
            Self::set(self.previous);
        }
    }

    fn scan() -> Scan {
        #[cfg(test)]
        if let Some(error) = testing::scan_error() {
            return Scan {
                error: Some(error),
                ..Scan::default()
            };
        }
        read_processes()
    }

    #[cfg(target_os = "linux")]
    fn read_processes() -> Scan {
        let mut scan = Scan::default();
        let entries = match std::fs::read_dir("/proc") {
            Ok(entries) => entries,
            Err(err) => {
                scan.error = Some(format!("/proc: {err}"));
                return scan;
            }
        };
        for entry in entries {
            let pid = match entry {
                Ok(entry) => entry
                    .file_name()
                    .to_str()
                    .and_then(|name| name.parse().ok()),
                Err(err) => {
                    scan.error = Some(format!("/proc: {err}"));
                    continue;
                }
            };
            let Some(pid) = pid else { continue };
            let path = format!("/proc/{pid}/stat");
            let process = match std::fs::read(&path) {
                Ok(stat) => parse_stat(&String::from_utf8_lossy(&stat)),
                // It exited since the directory was listed.
                Err(err)
                    if err.kind() == io::ErrorKind::NotFound
                        || err.raw_os_error() == Some(libc::ESRCH) =>
                {
                    continue;
                }
                Err(err) => {
                    scan.error = Some(format!("{path}: {err}"));
                    continue;
                }
            };
            match process {
                Some(process) => {
                    scan.processes.insert(pid, process);
                }
                None => scan.error = Some(format!("{path}: unexpected content")),
            }
        }
        scan
    }

    /// Reads the parent PID and start time, fields 4 and 22. The command name
    /// before them may itself contain spaces and `)`.
    #[cfg(target_os = "linux")]
    fn parse_stat(stat: &str) -> Option<Process> {
        let fields: Vec<&str> = stat.rsplit_once(')')?.1.split_whitespace().collect();
        Some(Process {
            parent: fields.get(1)?.parse().ok()?,
            started: fields.get(19)?.to_string(),
        })
    }

    #[cfg(not(target_os = "linux"))]
    fn read_processes() -> Scan {
        let mut scan = Scan::default();
        let output = match run_ps() {
            Ok(output) if output.status.success() => output,
            Ok(output) => {
                scan.error = Some(format!(
                    "ps {}: {}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr).trim()
                ));
                return scan;
            }
            Err(err) => {
                scan.error = Some(format!("ps: {err}"));
                return scan;
            }
        };
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let process = match fields.as_slice() {
                [pid, parent, started @ ..] if !started.is_empty() => pid
                    .parse()
                    .ok()
                    .zip(parent.parse().ok())
                    .map(|(pid, parent)| {
                        let started = started.join(" ");
                        (pid, Process { parent, started })
                    }),
                _ => None,
            };
            match process {
                Some((pid, process)) => {
                    scan.processes.insert(pid, process);
                }
                None => scan.error = Some(format!("ps: unexpected line {line:?}")),
            }
        }
        scan
    }

    #[cfg(not(target_os = "linux"))]
    fn run_ps() -> io::Result<std::process::Output> {
        use std::process::Stdio;
        let mut command = Command::new("ps");
        command
            .args(["-axo", "pid=,ppid=,lstart="])
            .env("LC_ALL", "C")
            .env("TZ", "UTC")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let child = {
            #[cfg(test)]
            let _fork_guard = crate::test_support::serialize_forks_and_locks();
            command.spawn()?
        };
        child.wait_with_output()
    }
}

#[cfg(windows)]
mod imp {
    use std::os::windows::process::CommandExt;

    use windows_sys::Win32::System::Threading::CREATE_SUSPENDED;

    use super::*;
    use crate::service::{
        JobHandle, active_job_processes, assign_job_to_child, create_job, fresh_job_name,
        job_process_ids, resume_initial_thread, terminate_job,
    };

    /// The Job Object holding the agent and everything it starts. Closing it
    /// leaves them running.
    pub(crate) struct Tree {
        job: JobHandle,
    }

    impl Tree {
        /// Spawns `command` in a new job. It is suspended until it is in the
        /// job, so nothing it starts can be outside. If that fails it never
        /// runs, because a timeout could not end what it started.
        pub(crate) fn spawn(command: &mut Command) -> io::Result<(Child, Self)> {
            let job = create_job(&fresh_job_name("agent"), false).map_err(io::Error::other)?;
            let mut child = command.creation_flags(CREATE_SUSPENDED).spawn()?;
            if let Err(err) =
                assign_job_to_child(&job, &child).and_then(|()| resume_initial_thread(child.id()))
            {
                let _ = child.kill();
                let _ = child.wait();
                return Err(io::Error::other(err));
            }
            Ok((child, Self { job }))
        }

        /// Terminates the job, and returns once it is empty or [`KILL_BOUND`]
        /// has passed.
        pub(crate) fn kill(self, child: &mut Child) {
            let started = Instant::now();
            let terminated = self.terminate();
            if let Err(err) = &terminated {
                warn(format!(
                    "could not end the descendants of agent {}: {err}",
                    child.id()
                ));
                let _ = child.kill();
            }
            loop {
                let agent_reaped = reaped(child);
                let remaining = match &terminated {
                    Ok(()) => self.remaining(),
                    Err(_) => Ok(Vec::new()),
                };
                if agent_reaped && matches!(&remaining, Ok(pids) if pids.is_empty()) {
                    return;
                }
                if started.elapsed() >= KILL_BOUND {
                    match remaining {
                        Ok(mut pids) => {
                            if !agent_reaped && !pids.contains(&child.id()) {
                                pids.push(child.id());
                            }
                            warn(format!("still present after {KILL_BOUND:?}: {pids:?}"));
                        }
                        Err(err) => warn(format!(
                            "could not list the descendants of agent {}: {err}",
                            child.id()
                        )),
                    }
                    return;
                }
                thread::sleep(POLL);
            }
        }

        fn terminate(&self) -> crate::error::Result<()> {
            #[cfg(test)]
            if let Some(error) = testing::scan_error() {
                return Err(crate::error::BatonError::Io(error));
            }
            terminate_job(&self.job)
        }

        /// The PIDs still active in the job.
        fn remaining(&self) -> crate::error::Result<Vec<u32>> {
            #[cfg(test)]
            if let Some(pid) = testing::survivor() {
                return Ok(vec![pid]);
            }
            if active_job_processes(&self.job)? == 0 {
                return Ok(Vec::new());
            }
            job_process_ids(&self.job)
        }
    }
}

/// Faults for tests of what serve does when the tree cannot be ended. They
/// apply to the calling thread, which is the one `drain_mailbox` runs a turn on.
#[cfg(test)]
pub(crate) mod testing {
    use std::cell::{Cell, RefCell};

    #[derive(Clone, Copy)]
    pub(crate) enum Fault {
        /// The process scan (Windows: terminating the job) fails.
        ScanError,
        /// This PID never goes away. It is never signalled.
        Survivor(u32),
    }

    pub(crate) const SCAN_ERROR: &str = "injected scan error";

    thread_local! {
        static FAULT: Cell<Option<Fault>> = const { Cell::new(None) };
        static WARNINGS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    }

    /// Clears the fault when dropped.
    pub(crate) struct Injected;

    pub(crate) fn inject(fault: Fault) -> Injected {
        FAULT.set(Some(fault));
        WARNINGS.take();
        Injected
    }

    impl Injected {
        /// The lines written to stderr since the fault was injected.
        pub(crate) fn warnings(&self) -> Vec<String> {
            WARNINGS.with_borrow(Vec::clone)
        }
    }

    impl Drop for Injected {
        fn drop(&mut self) {
            FAULT.set(None);
        }
    }

    pub(super) fn record(line: String) {
        WARNINGS.with_borrow_mut(|warnings| warnings.push(line));
    }

    pub(super) fn scan_error() -> Option<String> {
        matches!(FAULT.get(), Some(Fault::ScanError)).then(|| SCAN_ERROR.to_string())
    }

    pub(super) fn survivor() -> Option<u32> {
        match FAULT.get() {
            Some(Fault::Survivor(pid)) => Some(pid),
            _ => None,
        }
    }
}
