//! Checks the screens `baton pick` draws in a real terminal.
#![cfg(unix)]

mod common {
    pub mod pty;
}

use std::cell::RefCell;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::Duration;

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

#[test]
fn last_activity_age_advances_without_any_event() {
    let fixture = Fixture::new("age");
    let mut picker = fixture.pick(110, 24);
    let shown = RefCell::new(String::new());
    let age = |screen: &vt100::Screen| {
        screen_rows(screen)
            .iter()
            .find(|row| row.contains("] reviewer "))
            .and_then(|row| row.split_once(" last ")?.1.split_once(" queue "))
            .map(|(age, _)| age.trim().to_string())
            .ok_or_else(|| "no age on the reviewer row".to_string())
    };
    picker.wait_for("first age", |screen| {
        *shown.borrow_mut() = age(screen)?;
        Ok(())
    });
    picker.wait_for_within(Duration::from_secs(7), "a newer age", |screen| {
        let now = age(screen)?;
        if now == *shown.borrow() {
            return Err(format!("the age is still {now:?}"));
        }
        Ok(())
    });
    picker.send("q");
    assert!(picker.wait_for_exit().success(), "picker failed");
}

#[test]
fn refreshes_keep_the_operator_state_and_show_their_errors() {
    let fixture = Fixture::new("refresh-state");
    let mut picker = fixture.pick(110, 24);
    let title = format!("{TITLE}reviewer / svc-b");
    let keys = "Enter send  Esc cancel";

    // Keys sent before raw mode is on would be translated by the terminal.
    picker.wait_for("list", |screen| {
        if screen_rows(screen)[3].starts_with("> [failed]") {
            Ok(())
        } else {
            Err("the list is not open".to_string())
        }
    });
    picker.send("j\rmhalf-typed");
    wait_for_layout(
        &mut picker,
        "half-typed message",
        &[&title, keys, "", "message: half-typed"],
    );
    // Long enough for a timed refresh. The next key then shows what it kept.
    thread::sleep(Duration::from_secs(6));
    picker.send("!");
    wait_for_layout(
        &mut picker,
        "message after a timed refresh",
        &[&title, keys, "", "message: half-typed!"],
    );

    let sessions = fixture.control().join("sessions");
    let malformed = sessions.join("malformed.json");
    fs::write(&malformed, "{ not json").expect("add a malformed record");
    let skipping = "skipping malformed session record";
    wait_for_layout(
        &mut picker,
        "skipped record",
        &[&title, keys, skipping, "message: half-typed!"],
    );
    fs::remove_file(&malformed).expect("remove the malformed record");

    let unreadable = sessions.join("unreadable.json");
    fs::create_dir(&unreadable).expect("add an unreadable record");
    wait_for_layout(
        &mut picker,
        "refresh error",
        &[&title, keys, "refresh failed: ", "message: half-typed!"],
    );
    picker.send("?");
    wait_for_layout(
        &mut picker,
        "typing under a refresh error",
        &[&title, keys, "refresh failed: ", "message: half-typed!?"],
    );

    fs::remove_dir(&unreadable).expect("remove the unreadable record");
    wait_for_layout(
        &mut picker,
        "recovered refresh",
        &[&title, keys, "", "message: half-typed!?"],
    );

    picker.send("\u{1b}");
    picker.wait_for("tail", |screen| {
        if screen_rows(screen)[1].starts_with("Esc list") {
            Ok(())
        } else {
            Err("the tail is not open".to_string())
        }
    });
    picker.send("\u{1b}");
    picker.wait_for("list with the same selection", |screen| {
        let rows = screen_rows(screen);
        if rows
            .iter()
            .any(|row| row.starts_with("> [failed] reviewer "))
        {
            Ok(())
        } else {
            Err("reviewer is not selected".to_string())
        }
    });
    picker.send("q");
    assert!(picker.wait_for_exit().success(), "picker failed");
}
