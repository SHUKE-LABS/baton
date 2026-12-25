//! Runs a command in a pseudo-terminal of a fixed size and replays its output
//! into a screen grid, so a test can check what the operator would see.

use std::fs::File;
use std::io::{Read, Write};
use std::num::NonZeroU16;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

const DEADLINE: Duration = Duration::from_secs(20);

pub struct PtySession {
    child: Child,
    input: File,
    output: Receiver<Vec<u8>>,
    parser: vt100::Parser,
}

impl PtySession {
    /// Spawns `command` with a `cols`x`rows` pty as its controlling terminal
    /// and its stdin, stdout and stderr.
    pub fn spawn(mut command: Command, cols: u16, rows: u16) -> Self {
        let (master, slave) = open_pty(cols, rows);
        command
            .stdin(Stdio::from(slave.try_clone().expect("clone pty slave")))
            .stdout(Stdio::from(slave.try_clone().expect("clone pty slave")))
            .stderr(Stdio::from(slave));
        // SAFETY: the hook only makes async-signal-safe calls. The child leads
        // a new session, so fd 0 can become its controlling terminal.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command.spawn().expect("spawn command in pty");
        // `command` still owns the parent's slave descriptors; closing them
        // lets the reader see the end of output when the child exits.
        drop(command);

        let input = File::from(master);
        let mut reader = input.try_clone().expect("clone pty master");
        let (tx, output) = mpsc::channel();
        thread::spawn(move || {
            let mut buffer = [0; 4096];
            while let Ok(read @ 1..) = reader.read(&mut buffer) {
                if tx.send(buffer[..read].to_vec()).is_err() {
                    break;
                }
            }
        });

        let size = |value| NonZeroU16::new(value).expect("non-zero pty size");
        Self {
            child,
            input,
            output,
            parser: vt100::Parser::new(size(rows), size(cols), 0),
        }
    }

    pub fn send(&mut self, input: &str) {
        self.input
            .write_all(input.as_bytes())
            .expect("write pty input");
    }

    /// `wait_for_within` with a limit that only catches a hang.
    pub fn wait_for(&mut self, what: &str, check: impl Fn(&vt100::Screen) -> Result<(), String>) {
        self.wait_for_within(DEADLINE, what, check);
    }

    /// Replays output until `check` accepts the screen. Panics with the last
    /// refusal and the screen if that does not happen within `limit`.
    pub fn wait_for_within(
        &mut self,
        limit: Duration,
        what: &str,
        check: impl Fn(&vt100::Screen) -> Result<(), String>,
    ) {
        let deadline = Instant::now() + limit;
        loop {
            let Err(refusal) = check(self.parser.screen()) else {
                return;
            };
            let left = deadline.saturating_duration_since(Instant::now());
            match self.output.recv_timeout(left) {
                Ok(bytes) => self.parser.process(&bytes),
                Err(end) => {
                    let end = match end {
                        RecvTimeoutError::Timeout => "deadline passed",
                        RecvTimeoutError::Disconnected => "output ended",
                    };
                    panic!(
                        "{what}: {end}: {refusal}\n--- screen ---\n{}",
                        screen_rows(self.parser.screen()).join("\n")
                    );
                }
            }
        }
    }

    pub fn wait_for_exit(&mut self) -> ExitStatus {
        let deadline = Instant::now() + DEADLINE;
        while Instant::now() < deadline {
            if let Some(status) = self.child.try_wait().expect("poll pty child") {
                return status;
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("pty child did not exit");
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Every row of the screen; blank cells before the text stay as spaces.
pub fn screen_rows(screen: &vt100::Screen) -> Vec<String> {
    screen.rows(0, screen.size().1.get()).collect()
}

fn open_pty(cols: u16, rows: u16) -> (OwnedFd, OwnedFd) {
    let (mut master, mut slave) = (-1, -1);
    let mut size = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: every pointer is valid for the call or null where allowed, and
    // both descriptors are owned by nothing else once it succeeds.
    let (master, slave) = unsafe {
        let opened = libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &raw mut size,
        );
        assert_eq!(opened, 0, "openpty: {}", std::io::Error::last_os_error());
        (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave))
    };
    for fd in [&master, &slave] {
        // SAFETY: `fd` is open. Close-on-exec keeps the child from inheriting
        // the pair beyond the stdio copies it is given.
        let set = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
        assert_eq!(set, 0, "fcntl: {}", std::io::Error::last_os_error());
    }
    (master, slave)
}
