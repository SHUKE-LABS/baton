//! Checks the screens `baton pick` draws in a real terminal.
#![cfg(unix)]

mod common {
    pub mod pty;
}

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use common::pty::{PtySession, screen_rows};
use serde_json::json;

const TITLE: &str = "baton pick  —  ";

struct Fixture {
    root: PathBuf,
}

impl Fixture {
    /// Three dead sessions, listed in this order: one without a role,
    /// `reviewer`, whose trail holds a 300-character Chinese prompt and a
    /// short reply, and `writer`.
    fn new(tag: &str) -> Self {
        let root = std::env::temp_dir().join(format!("baton-screen-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let fixture = Self { root };
        fixture.add_session("svc-a", None);
        fixture.add_session("svc-b", Some("reviewer"));
        fixture.add_session("svc-c", Some("writer"));

        let trail = fixture.home().join("roles/reviewer/sessions");
        fs::create_dir_all(&trail).expect("create role trail");
        let request = json!({
            "event": "request", "session_id": "sess-1", "turn_index": 0, "ts_ms": 1,
            "model": "m", "base_url": "u", "prompt": "中".repeat(300),
        });
        let reply = json!({
            "event": "response_ok", "session_id": "sess-1", "turn_index": 0, "ts_ms": 2,
            "duration_ms": 1, "reply": "short reply",
        });
        fs::write(trail.join("turn.jsonl"), format!("{request}\n{reply}\n"))
            .expect("write role trail");
        fixture
    }

    fn home(&self) -> PathBuf {
        self.root.join("home")
    }

    fn control(&self) -> PathBuf {
        self.root.join("control")
    }

    fn add_session(&self, id: &str, role: Option<&str>) {
        let inbox = self.root.join(id).join("inbox");
        for child in ["pending", "claimed", "done"] {
            fs::create_dir_all(inbox.join(child)).expect("create mailbox");
        }
        let sessions = self.control().join("sessions");
        fs::create_dir_all(&sessions).expect("create session records");
        let record = json!({
            "id": id,
            "pid": i32::MAX, // above every platform's pid limit, so never live
            "started_at": null,
            "stderr_path": self.root.join(id).join("stderr"),
            "spec": {
                "schema": "baton.session-spec/v1",
                "inbox": inbox,
                "outbox": self.root.join(id).join("outbox"),
                "agent_cmd": "agent",
                "role": role,
            },
        });
        fs::write(sessions.join(format!("{id}.json")), record.to_string())
            .expect("write session record");
    }

    fn pick(&self, cols: u16, rows: u16) -> PtySession {
        let mut command = Command::new(env!("CARGO_BIN_EXE_baton"));
        command
            .args(["pick", "--control"])
            .arg(self.control())
            .env_clear()
            .env("BATON_HOME", self.home())
            .env("TERM", "xterm-256color");
        PtySession::spawn(command, cols, rows)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// The part of `path` that is visible at every tested width.
fn visible(path: &Path) -> String {
    path.display().to_string().chars().take(30).collect()
}

/// Waits until the screen holds exactly `expected`, one entry per row from the
/// top: each entry starts its row at column 0, an entry ending in `…` is cut
/// there, an empty entry is a blank row, every later row is blank, and no row
/// wrapped into the next.
fn wait_for_layout(picker: &mut PtySession, what: &str, expected: &[&str]) {
    picker.wait_for(what, |screen| {
        for (index, row) in screen_rows(screen).iter().enumerate() {
            if screen.row_wrapped(index as u16) {
                return Err(format!("row {index} is wider than the terminal"));
            }
            let wanted = expected.get(index).copied().unwrap_or_default();
            let matches = if wanted.is_empty() {
                row.trim().is_empty()
            } else if let Some(start) = wanted.strip_suffix('…') {
                row.starts_with(start) && row.trim_end().ends_with('…')
            } else {
                row.starts_with(wanted)
            };
            if !matches {
                return Err(format!("row {index} should show {wanted:?}: {row:?}"));
            }
        }
        Ok(())
    });
}

fn check_every_screen(cols: u16, rows: u16) {
    let fixture = Fixture::new(&format!("{cols}x{rows}"));
    let mut picker = fixture.pick(cols, rows);

    let control = visible(&fixture.control());
    let list = |marks: [&str; 3]| {
        [
            format!("{TITLE}managed sessions"),
            control.clone(),
            String::new(),
            format!("{} [failed] (role-less) ", marks[0]),
            format!("{} [failed] reviewer ", marks[1]),
            format!("{} [failed] writer ", marks[2]),
            String::new(),
            "failed = dead/unresolved service".to_string(),
        ]
    };
    let expected = list([">", " ", " "]);
    wait_for_layout(
        &mut picker,
        "list",
        &expected.each_ref().map(String::as_str),
    );
    picker.send("j");
    let expected = list([" ", ">", " "]);
    wait_for_layout(
        &mut picker,
        "list after j",
        &expected.each_ref().map(String::as_str),
    );

    let title = format!("{TITLE}reviewer / svc-b");
    picker.send("\r");
    wait_for_layout(
        &mut picker,
        "tail",
        &[
            &title,
            "Esc list  m message  q quit",
            "",
            "[role trail: ",
            "  > 中中…",
            "  < short reply",
        ],
    );

    let keys = "Enter send  Esc cancel";
    picker.send("m");
    wait_for_layout(&mut picker, "compose", &[&title, keys, "", "message:"]);
    picker.send("\r");
    wait_for_layout(
        &mut picker,
        "compose with an error",
        &[
            &title,
            keys,
            "",
            "message:",
            "error: message must not be empty",
        ],
    );
    picker.send(&"中".repeat(300));
    wait_for_layout(
        &mut picker,
        "compose with a long message",
        &[&title, keys, "", "message: 中中…"],
    );

    picker.send("\u{11}"); // Ctrl-Q
    assert!(picker.wait_for_exit().success(), "picker failed");
}

#[test]
fn every_screen_keeps_one_line_per_row_at_110_columns() {
    check_every_screen(110, 24);
}

#[test]
fn every_screen_keeps_one_line_per_row_at_40_columns() {
    check_every_screen(40, 24);
}
