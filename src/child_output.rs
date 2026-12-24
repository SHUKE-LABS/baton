//! Captures what a child process wrote to an output pipe before it exited.
//!
//! EOF cannot mark that point: a background process that inherited the pipe
//! keeps it open, and may keep writing to it, after the child is gone. Instead
//! [`ChildOutput::take`] keeps exactly the bytes already in the pipe when it is
//! called, and the reader thread discards everything after them.

use std::collections::VecDeque;
use std::io::{self, Read};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

/// Which end of the output survives when it exceeds its cap.
#[derive(Clone, Copy)]
pub(crate) enum Keep {
    Head,
    Tail,
}

/// Output retained from one pipe.
#[derive(Default)]
pub(crate) struct Captured {
    bytes: VecDeque<u8>,
    pub(crate) truncated: bool,
}

impl Captured {
    fn push(&mut self, chunk: &[u8], cap: usize, keep: Keep) {
        match keep {
            Keep::Head => {
                let kept = chunk.len().min(cap - self.bytes.len());
                self.bytes.extend(&chunk[..kept]);
                self.truncated |= kept < chunk.len();
            }
            Keep::Tail => {
                self.bytes.extend(chunk);
                let overflow = self.bytes.len().saturating_sub(cap);
                self.bytes.drain(..overflow);
                self.truncated |= overflow > 0;
            }
        }
    }

    pub(crate) fn into_text(self) -> String {
        String::from_utf8_lossy(&Vec::from(self.bytes)).into_owned()
    }
}

struct State {
    pipe: Box<dyn Read + Send>,
    cap: usize,
    keep: Keep,
    /// `None` once taken: later reads are discarded.
    captured: Option<Captured>,
}

impl State {
    /// Reads at most `limit` bytes; 0 is EOF.
    fn read_chunk(&mut self, limit: usize) -> io::Result<usize> {
        let mut chunk = [0u8; 8192];
        let limit = limit.min(chunk.len());
        let n = self.pipe.read(&mut chunk[..limit])?;
        if let Some(captured) = &mut self.captured {
            captured.push(&chunk[..n], self.cap, self.keep);
        }
        Ok(n)
    }
}

/// A child output pipe, drained on its own thread until EOF so that neither the
/// child nor a background process it leaves behind ever blocks on it or finds
/// it closed.
pub(crate) struct ChildOutput {
    raw: sys::RawPipe,
    /// The thread waits for data without the lock but reads under it. Whoever
    /// holds the lock therefore knows each byte is either captured or still in
    /// the pipe.
    state: Arc<Mutex<State>>,
    finished: mpsc::Receiver<io::Result<()>>,
    eof: bool,
}

impl ChildOutput {
    pub(crate) fn spawn(
        pipe: impl Read + Send + sys::AsRawPipe + 'static,
        cap: usize,
        keep: Keep,
    ) -> Self {
        let raw = sys::raw_pipe(&pipe);
        let state = Arc::new(Mutex::new(State {
            pipe: Box::new(pipe),
            cap,
            keep,
            captured: Some(Captured::default()),
        }));
        let shared = Arc::clone(&state);
        let (finished_tx, finished) = mpsc::channel();
        thread::spawn(move || {
            let result = loop {
                sys::wait_readable(raw);
                // Can block only if `take` emptied the pipe in between, and
                // nothing needs the lock after that.
                match lock(&shared).read_chunk(usize::MAX) {
                    Ok(0) => break Ok(()),
                    Ok(_) => {}
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                    Err(err) => break Err(err),
                }
            };
            let _ = finished_tx.send(result);
        });
        Self {
            raw,
            state,
            finished,
            eof: false,
        }
    }

    pub(crate) fn at_eof(&self) -> bool {
        self.eof
    }

    /// Waits up to `timeout` for EOF, which [`at_eof`](Self::at_eof) then
    /// reports. Only a failed read is an error; running out of time is not.
    pub(crate) fn wait_eof(&mut self, timeout: Duration) -> io::Result<()> {
        if self.eof {
            return Ok(());
        }
        match self.finished.recv_timeout(timeout) {
            Ok(result) => {
                self.eof = result.is_ok();
                result
            }
            Err(RecvTimeoutError::Timeout) => Ok(()),
            Err(RecvTimeoutError::Disconnected) => {
                Err(io::Error::other("reader terminated unexpectedly"))
            }
        }
    }

    /// Ends the capture: returns everything written to the pipe up to now, with
    /// the read error that cut it short, if any. Never waits for more output.
    pub(crate) fn take(&mut self) -> (Captured, io::Result<()>) {
        let earlier = self.wait_eof(Duration::ZERO);
        let mut state = lock(&self.state);
        let rest = sys::pending(self.raw).and_then(|mut pending| {
            while pending > 0 {
                match state.read_chunk(pending) {
                    Ok(0) => break,
                    Ok(n) => pending -= n,
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                    Err(err) => return Err(err),
                }
            }
            Ok(())
        });
        let captured = state.captured.take().unwrap_or_default();
        (captured, earlier.and(rest))
    }
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Pipe queries. Every caller keeps the pipe open through [`State`].
#[cfg(unix)]
mod sys {
    use std::io;
    pub(super) use std::os::fd::{AsRawFd as AsRawPipe, RawFd as RawPipe};

    pub(super) fn raw_pipe(pipe: &impl AsRawPipe) -> RawPipe {
        pipe.as_raw_fd()
    }

    /// Blocks until a read would not: there is data, EOF, or an error.
    pub(super) fn wait_readable(fd: RawPipe) {
        let mut poll = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `poll` is one valid pollfd for the whole call.
        while unsafe { libc::poll(&mut poll, 1, -1) } < 0
            && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
        {}
    }

    /// Bytes in the pipe right now; 0 at EOF.
    pub(super) fn pending(fd: RawPipe) -> io::Result<usize> {
        let mut available: libc::c_int = 0;
        // SAFETY: FIONREAD writes one c_int to `available`.
        if unsafe { libc::ioctl(fd, libc::FIONREAD, &mut available) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(usize::try_from(available).unwrap_or(0))
    }
}

/// Pipe queries. Every caller keeps the pipe open through [`State`].
#[cfg(windows)]
mod sys {
    use std::io;
    pub(super) use std::os::windows::io::AsRawHandle as AsRawPipe;
    use std::thread;
    use std::time::Duration;

    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::Pipes::PeekNamedPipe;

    pub(super) type RawPipe = HANDLE;

    pub(super) fn raw_pipe(pipe: &impl AsRawPipe) -> RawPipe {
        pipe.as_raw_handle() as HANDLE
    }

    /// Blocks until a read would not: there is data, EOF, or an error. Pipes
    /// have no waitable readiness here, so this checks at short intervals.
    pub(super) fn wait_readable(handle: RawPipe) {
        let mut interval = Duration::from_millis(1);
        while matches!(peek(handle), Ok(0)) {
            thread::sleep(interval);
            interval = (interval * 2).min(Duration::from_millis(10));
        }
    }

    /// Bytes in the pipe right now; 0 at EOF.
    pub(super) fn pending(handle: RawPipe) -> io::Result<usize> {
        match peek(handle) {
            Err(err) if err.kind() == io::ErrorKind::BrokenPipe => Ok(0),
            result => result,
        }
    }

    /// Bytes in the pipe right now; a `BrokenPipe` error at EOF.
    fn peek(handle: RawPipe) -> io::Result<usize> {
        let mut available = 0u32;
        // SAFETY: the null buffers are allowed, so only `available` is written.
        let ok = unsafe {
            PeekNamedPipe(
                handle,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                &mut available,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(available as usize)
    }
}
