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
        self.add_session_at(id, role, &self.root.join(id));
    }

    fn add_session_at(&self, id: &str, role: Option<&str>, mailbox: &Path) {
        let inbox = mailbox.join("inbox");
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
                "outbox": mailbox.join("outbox"),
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

fn wait_for_tail(picker: &mut PtySession, what: &str) {
    picker.wait_for(what, |screen| {
        if screen_rows(screen)[1].starts_with("Esc list") {
            Ok(())
        } else {
            Err("the tail is not open".to_string())
        }
    });
}

/// Waits for the list with a session called `name` selected.
fn wait_for_selected(picker: &mut PtySession, name: &str) {
    let start = format!("> [failed] {name} ");
    picker.wait_for(&start, |screen| {
        if screen_rows(screen)
            .iter()
            .any(|row| row.starts_with(&start))
        {
            Ok(())
        } else {
            Err("not selected in the list".to_string())
        }
    });
}

/// What a terminal in bracketed paste mode sends for a paste of `text`.
fn paste(text: &str) -> String {
    format!("\u{1b}[200~{}\u{1b}[201~", text.replace('\n', "\r"))
}

/// `path` as a label of at most `max` cells.
fn cut_label(path: &Path, max: usize) -> String {
    let path = path.display().to_string();
    match path.len().checked_sub(max) {
        None | Some(0) => path,
        Some(over) => format!("…{}", &path[over + 1..]),
    }
}

/// `label_width` is what the list leaves for a label at `cols` columns.
fn check_every_screen(cols: u16, rows: u16, label_width: usize) {
    let fixture = Fixture::new(&format!("{cols}x{rows}"));
    let role_less = cut_label(&fixture.root.join("svc-a"), label_width);
    let mut picker = fixture.pick(cols, rows);

    let control = visible(&fixture.control());
    let list = |marks: [&str; 3]| {
        [
            format!("{TITLE}managed sessions"),
            control.clone(),
            String::new(),
            format!("{} [failed] {role_less} ", marks[0]),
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
    // The last cell stays free, and a wide character needs two.
    let first = (usize::from(cols) - 1 - "message: ".len()) / 2;
    let per_row = (usize::from(cols) - 1) / 2;
    picker.send(&"中".repeat(first + per_row + 1));
    let (first, full) = ("中".repeat(first), "中".repeat(per_row));
    wait_for_layout(
        &mut picker,
        "compose with a long message",
        &[&title, keys, "", &format!("message: {first}"), &full, "中"],
    );

    picker.send("\u{11}"); // Ctrl-Q
    assert!(picker.wait_for_exit().success(), "picker failed");
}

#[test]
fn every_screen_keeps_one_line_per_row_at_110_columns() {
    check_every_screen(110, 24, 55);
}

#[test]
fn every_screen_keeps_one_line_per_row_at_40_columns() {
    check_every_screen(40, 24, 20);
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
    wait_for_tail(&mut picker, "tail");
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

#[test]
fn role_less_sessions_are_told_apart_by_their_inbox_path() {
    let fixture = Fixture::new("teams");
    // Too long for the row, and with an id as long as the service makes them.
    let base = fixture.root.join("a-long-directory-name".repeat(4));
    for team in ["team_a", "team_b"] {
        let id = format!("svc-1439257-1788573404-{team}");
        fixture.add_session_at(&id, None, &base.join(team).join("baton-mbox/dev"));
    }
    let mut picker = fixture.pick(110, 24);
    picker.wait_for("labelled list", |screen| {
        let rows = screen_rows(screen);
        for end in ["/team_a/baton-mbox/dev ", "/team_b/baton-mbox/dev "] {
            if !rows.iter().any(|row| row.contains(end)) {
                return Err(format!("no label ends in {end:?}"));
            }
        }
        if !rows.iter().any(|row| row.contains("[failed] reviewer ")) {
            return Err("the role is not shown".to_string());
        }
        Ok(())
    });
    picker.send("q");
    assert!(picker.wait_for_exit().success(), "picker failed");
}

#[test]
fn message_to_a_dead_role_less_session_shows_an_error() {
    let fixture = Fixture::new("dead-send");
    let mut picker = fixture.pick(110, 24);
    let wait_for_list = |picker: &mut PtySession, what: &str| {
        picker.wait_for(what, |screen| {
            let row = screen_rows(screen).swap_remove(3);
            if row.starts_with("> [failed] ") && row.contains("/svc-a ") {
                Ok(())
            } else {
                Err(format!("svc-a is not selected in the list: {row:?}"))
            }
        });
    };
    wait_for_list(&mut picker, "list");
    picker.send("\rmhello\r");
    picker.wait_for("send error", |screen| {
        let rows = screen_rows(screen);
        if rows[3].trim_end() == "message: hello" && rows[4].starts_with("error: send failed: ") {
            Ok(())
        } else {
            Err("no text with a send error".to_string())
        }
    });
    let pending = fixture.root.join("svc-a/inbox/pending");
    let queued = fs::read_dir(pending).expect("list pending").count();
    assert_eq!(queued, 0, "the message was queued");
    picker.send("\u{1b}");
    wait_for_tail(&mut picker, "tail after the error");
    picker.send("\u{1b}");
    wait_for_list(&mut picker, "list after the tail");
    picker.send("q");
    assert!(picker.wait_for_exit().success(), "picker failed");
}

#[test]
fn paste_changes_nothing_outside_the_prompt_and_the_mode_ends_with_the_picker() {
    let fixture = Fixture::new("paste-ignored");
    let mut picker = fixture.pick(110, 24);
    let paste_mode = |wanted: bool| {
        move |screen: &vt100::Screen| {
            if screen.bracketed_paste() == wanted {
                Ok(())
            } else {
                Err(format!("bracketed paste should be {wanted}"))
            }
        }
    };
    picker.wait_for("paste mode while running", paste_mode(true));
    // The key after each paste shows what the paste left behind: had it acted
    // on the list, the selection would not be one below the first row.
    let keys = "j\nmq";
    picker.send(&paste(keys));
    picker.send("j");
    wait_for_selected(&mut picker, "reviewer");
    picker.send("\r");
    wait_for_tail(&mut picker, "tail");
    picker.send(&paste(keys));
    picker.send("m");
    let title = format!("{TITLE}reviewer / svc-b");
    picker.send("!");
    wait_for_layout(
        &mut picker,
        "prompt without the pasted text",
        &[&title, "Enter send", "", "message: !"],
    );
    picker.send("\u{11}"); // Ctrl-Q
    assert!(picker.wait_for_exit().success(), "picker failed");
    picker.wait_for("paste mode after the exit", paste_mode(false));
}

#[test]
fn end_of_a_long_message_and_its_error_stay_visible_at_60x16() {
    let fixture = Fixture::new("long-message");
    let lines = |last: usize| {
        let lines = (1..=last).map(|line| format!("line {line}"));
        lines.collect::<Vec<_>>().join("\n")
    };
    let long = format!("{}END", "a".repeat(1997));
    for (text, end) in [(long, "END"), (lines(40), "line 40")] {
        let mut picker = fixture.pick(60, 16);
        wait_for_first_row(&mut picker);
        picker.send("\rm");
        // crossterm can leave the rest of a long paste unread when its start
        // arrives together with a key.
        picker.wait_for("empty prompt", |screen| {
            if screen_rows(screen)[3].starts_with("message:") {
                Ok(())
            } else {
                Err("the prompt is not open".to_string())
            }
        });
        picker.send(&paste(&text));
        let ends_at = |index: usize, error: &'static str| {
            move |screen: &vt100::Screen| {
                let rows = screen_rows(screen);
                if let Some(row) = (0..16).find(|row| screen.row_wrapped(*row)) {
                    return Err(format!("row {row} is wider than the terminal"));
                }
                if !rows[index].trim_end().ends_with(end) || !rows[14].starts_with(error) {
                    return Err(format!("no {end:?} in row {index} above {error:?}"));
                }
                Ok(())
            }
        };
        picker.wait_for("end of the message", ends_at(14, ""));
        picker.send("\r");
        picker.wait_for("end and error", ends_at(13, "error: send failed: "));
        picker.send("\u{11}"); // Ctrl-Q
        assert!(picker.wait_for_exit().success(), "picker failed");
    }
}

fn wait_for_first_row(picker: &mut PtySession) {
    picker.wait_for("list", |screen| {
        if screen_rows(screen)[3].starts_with("> [failed] ") {
            Ok(())
        } else {
            Err("the list is not open".to_string())
        }
    });
}

#[test]
fn message_outlives_the_record_of_its_session() {
    let fixture = Fixture::new("vanished-record");
    let record = |id: &str| fixture.control().join(format!("sessions/{id}.json"));
    let mut picker = fixture.pick(110, 24);
    wait_for_first_row(&mut picker);
    picker.send("j\rmkept");
    let title = format!("{TITLE}reviewer / svc-b");
    let gone = format!("{TITLE}svc-b (no longer exists)");
    let (keys, error) = (
        "Enter send",
        "error: send failed: configuration error: session svc-b no longer exists",
    );
    wait_for_layout(
        &mut picker,
        "typed text",
        &[&title, keys, "", "message: kept"],
    );

    // First two other sessions are left, then none.
    fs::remove_file(record("svc-b")).expect("remove the target record");
    wait_for_layout(
        &mut picker,
        "text without its session",
        &[&gone, keys, "", "message: kept"],
    );
    picker.send("\r");
    let failed = [gone.as_str(), keys, "", "message: kept", error];
    wait_for_layout(&mut picker, "refused send", &failed);
    for id in ["svc-a", "svc-c"] {
        fs::remove_file(record(id)).expect("remove another record");
    }
    // Long enough for a timed refresh.
    thread::sleep(Duration::from_secs(6));
    picker.send("!");
    wait_for_layout(
        &mut picker,
        "text without any session",
        &[&gone, keys, "", "message: kept!"],
    );
    picker.send("\r");
    let failed = [gone.as_str(), keys, "", "message: kept!", error];
    wait_for_layout(&mut picker, "refused send without any session", &failed);

    for id in ["svc-a", "svc-b", "svc-c"] {
        let pending = fixture.root.join(id).join("inbox/pending");
        let queued = fs::read_dir(pending).expect("list pending").count();
        assert_eq!(queued, 0, "a message was queued for {id}");
    }
    picker.send("\u{11}"); // Ctrl-Q
    assert!(picker.wait_for_exit().success(), "picker failed");
}
