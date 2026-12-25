//! Terminal picker for service-managed sessions.
//!
//! The picker owns no service or mailbox handles. It takes point-in-time
//! snapshots of the durable service registry: one after every filesystem event
//! and one every `REFRESH_INTERVAL`, because a process death and the passing of
//! time raise no event. Session inspection does not mutate service state; an
//! explicit operator action can enqueue a message for the selected session
//! through its existing mailbox.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use crossterm::cursor::{Hide, MoveTo, Show};
use crossterm::event::{
    self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEventKind, KeyModifiers,
};
use crossterm::style::Print;
use crossterm::terminal::{
    Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode,
    enable_raw_mode, size,
};
use crossterm::{execute, queue};
use notify::{Config, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use serde_json::Value;
use unicode_width::UnicodeWidthChar;

use crate::cli::{SendSource, build_send_envelope};
use crate::error::{BatonError, Result};
use crate::log::{self, Outcome};
use crate::mailbox::{self, MailboxDaemon, MailboxState};
use crate::message::MessageKind;
use crate::participant::TRANSCRIPT_DIR;
use crate::roles::{self, RolesHome};
use crate::service::{self, SessionLiveness, SessionView};

const TITLE_START: &str = "baton pick  —  ";
const MAX_TAIL_BYTES: u64 = 256 * 1024;
const MAX_TAIL_LINES: usize = 28;
const MAX_TRANSCRIPT_NAME_BYTES: u64 = 32 * 1024;
const MAX_CELL_WIDTH: usize = 96;
const MIN_LABEL_WIDTH: usize = 20;
const MIN_ID_WIDTH: usize = 18;
const MAX_RUNTIME: Duration = Duration::from_secs(900);
const REFRESH_INTERVAL: Duration = Duration::from_secs(5);

pub fn run(control: Option<String>) -> Result<()> {
    let control = roles::resolve_control_dir(control)?;
    service::ensure_host_namespace(&control, "pick")?;
    let home = RolesHome::from_env()?;

    let (ui_tx, ui_rx) = mpsc::channel();
    let mut watcher = WatchState::new(ui_tx.clone())?;
    let mut model = PickerModel::new(control, home);
    model.refresh()?;
    watcher.refresh(model.watch_paths())?;

    let _terminal = TerminalGuard::enter()?;
    spawn_input_reader(ui_tx);
    model.render()?;

    let mut deferred_input = None;
    let mut next_refresh = Instant::now() + REFRESH_INTERVAL;
    loop {
        // A due refresh goes first, so no stream of events can postpone it.
        let wait = next_refresh.saturating_duration_since(Instant::now());
        if wait.is_zero() {
            next_refresh = Instant::now() + REFRESH_INTERVAL;
            model.refresh_screen(&mut watcher)?;
            continue;
        }
        let event = match deferred_input.take() {
            Some(event) => UiEvent::Input(event),
            None => match ui_rx.recv_timeout(wait) {
                Ok(event) => event,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => break,
            },
        };
        match event {
            UiEvent::Input(event) => {
                if model.handle_input(event) {
                    break;
                }
                // The key can have selected a session with another transcript.
                if let Err(err) = watcher.refresh(model.watch_paths()) {
                    model.refresh_problem = Some(format!("refresh failed: {err}"));
                }
                model.render()?;
            }
            UiEvent::Refresh => {
                while Instant::now() < next_refresh {
                    match ui_rx.try_recv() {
                        Ok(UiEvent::Refresh) => {}
                        Ok(UiEvent::Input(event)) => {
                            deferred_input = Some(event);
                            break;
                        }
                        Err(_) => break,
                    }
                }
                model.refresh_screen(&mut watcher)?;
            }
        }
    }
    Ok(())
}

#[derive(Debug)]
enum UiEvent {
    Input(Event),
    Refresh,
}

fn spawn_input_reader(tx: Sender<UiEvent>) {
    thread::spawn(move || {
        while let Ok(event) = event::read() {
            if tx.send(UiEvent::Input(event)).is_err() {
                break;
            }
        }
    });
}

struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> Result<Self> {
        enable_raw_mode().map_err(|err| terminal_error("enable raw mode", err))?;
        let mut out = io::stdout();
        if let Err(err) = execute!(out, EnterAlternateScreen, Hide, Clear(ClearType::All)) {
            let _ = disable_raw_mode();
            return Err(terminal_error("enter alternate screen", err));
        }
        // crossterm reports pastes only on Unix. The picker works without
        // them, so a failure here is no reason to stop.
        if cfg!(unix) {
            let _ = execute!(out, EnableBracketedPaste);
        }
        Ok(Self)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        if cfg!(unix) {
            let _ = execute!(io::stdout(), DisableBracketedPaste);
        }
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), Show, LeaveAlternateScreen);
    }
}

fn terminal_error(action: &str, err: impl std::fmt::Display) -> BatonError {
    BatonError::Io(format!("could not {action}: {err}"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Screen {
    List,
    Tail,
    Compose,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowState {
    Busy,
    Idle,
    Failed,
}

impl RowState {
    fn label(self) -> &'static str {
        match self {
            Self::Busy => "busy",
            Self::Idle => "idle",
            Self::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone)]
struct SessionRow {
    view: SessionView,
    state: RowState,
    queue_depth: usize,
    last_activity: Option<SystemTime>,
    detail: Option<String>,
    /// The live transcript that the agent of the running turn has named.
    transcript: Option<PathBuf>,
}

/// What one draw puts on the terminal.
#[derive(PartialEq, Eq)]
struct Frame {
    size: (u16, u16),
    lines: Vec<String>,
}

struct PickerModel {
    control: PathBuf,
    home: RolesHome,
    rows: Vec<SessionRow>,
    selected: usize,
    screen: Screen,
    compose_body: String,
    /// The id of the session the message is for. The selection can move to
    /// another session when this one's record disappears.
    compose_target: Option<String>,
    notice: Option<String>,
    /// What the latest refresh could not read.
    refresh_problem: Option<String>,
    drawn: Option<Frame>,
}

fn row_state(
    liveness: SessionLiveness,
    mailbox_state: MailboxState,
    daemon: MailboxDaemon,
) -> RowState {
    match (liveness, mailbox_state, daemon) {
        (SessionLiveness::Live, MailboxState::Busy, MailboxDaemon::Live) => RowState::Busy,
        (SessionLiveness::Live, MailboxState::IdleDone, MailboxDaemon::Live) => RowState::Idle,
        _ => RowState::Failed,
    }
}

impl PickerModel {
    fn new(control: PathBuf, home: RolesHome) -> Self {
        Self {
            control,
            home,
            rows: Vec::new(),
            selected: 0,
            screen: Screen::List,
            compose_body: String::new(),
            compose_target: None,
            notice: None,
            refresh_problem: None,
            drawn: None,
        }
    }

    /// Takes a new snapshot and draws it if it looks different. A failed one is
    /// shown above the last good rows; the next refresh tries again.
    fn refresh_screen(&mut self, watcher: &mut WatchState) -> Result<()> {
        if let Err(err) = self
            .refresh()
            .and_then(|()| watcher.refresh(self.watch_paths()))
        {
            self.refresh_problem = Some(format!("refresh failed: {err}"));
        }
        let frame = self.frame();
        if self.drawn.as_ref() == Some(&frame) {
            return Ok(());
        }
        self.draw(frame)
    }

    fn refresh(&mut self) -> Result<()> {
        let selected_id = self.selected_row().map(|row| row.view.id.clone());
        let mut skipped = None;
        let views = service::list_session_views(&self.control, |message| {
            skipped = Some(format!("skipping {message}"));
        })?;
        self.refresh_problem = skipped;
        let mut rows = views
            .into_iter()
            .map(|view| self.build_row(view))
            .collect::<Vec<_>>();
        rows.sort_by_cached_key(|row| (label(&row.view), row.view.id.clone()));
        self.rows = rows;
        self.selected = selected_id
            .as_deref()
            .and_then(|id| self.rows.iter().position(|row| row.view.id == id))
            .unwrap_or_else(|| self.selected.min(self.rows.len().saturating_sub(1)));
        if self.rows.is_empty() {
            self.selected = 0;
            if self.screen != Screen::Compose {
                self.screen = Screen::List;
                self.compose_body.clear();
                self.compose_target = None;
            }
        }
        Ok(())
    }

    fn build_row(&self, view: SessionView) -> SessionRow {
        let mailbox_root = PathBuf::from(&view.spec.inbox);
        let mut transcript = None;
        let (mut state, queue_depth, mut detail) = match mailbox::status(&mailbox_root, MAX_RUNTIME)
        {
            Ok(status) => {
                // Not `RowState`: an error streak shows a busy session as failed.
                if status.state == MailboxState::Busy {
                    transcript = running_transcript(&mailbox_root);
                }
                let state = row_state(view.liveness, status.state, status.daemon);
                let detail = if status.state == MailboxState::CrashedStale {
                    Some("stale claimed work".to_string())
                } else if status.daemon == MailboxDaemon::Absent
                    && view.liveness == SessionLiveness::Live
                {
                    Some("mailbox daemon absent".to_string())
                } else {
                    None
                };
                (state, status.queue_depth, detail)
            }
            Err(err) => (RowState::Failed, 0, Some(short_error(&err))),
        };
        if let Ok(Some(summary)) = crate::outcome::read(&mailbox_root)
            && summary.error_streak > 0
        {
            state = RowState::Failed;
            detail = Some(format!("worker error streak {}", summary.error_streak));
        }

        SessionRow {
            last_activity: latest_activity(&view, &self.home),
            view,
            state,
            queue_depth,
            detail,
            transcript,
        }
    }

    fn selected_row(&self) -> Option<&SessionRow> {
        self.rows.get(self.selected)
    }

    /// The session the message is for, while its record exists.
    fn compose_row(&self) -> Option<&SessionRow> {
        let target = self.compose_target.as_deref()?;
        self.rows.iter().find(|row| row.view.id == target)
    }

    fn handle_input(&mut self, event: Event) -> bool {
        let key = match event {
            Event::Key(key) => key,
            Event::Paste(text) => {
                if self.screen == Screen::Compose {
                    // Terminals send a pasted line end as CR.
                    let text = text.replace("\r\n", "\n").replace('\r', "\n");
                    self.compose_body.push_str(&text);
                    self.notice = None;
                }
                return false;
            }
            _ => return false,
        };
        if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
            return false;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('q'))
        {
            return true;
        }
        match self.screen {
            Screen::List => match key.code {
                KeyCode::Char('q') => return true,
                KeyCode::Up | KeyCode::Char('k') => self.move_selection(-1),
                KeyCode::Down | KeyCode::Char('j') => self.move_selection(1),
                KeyCode::Enter if self.selected_row().is_some() => self.screen = Screen::Tail,
                _ => {}
            },
            Screen::Tail => match key.code {
                KeyCode::Esc => self.screen = Screen::List,
                KeyCode::Char('q') => return true,
                KeyCode::Char('m') if self.selected_row().is_some() => {
                    self.compose_body.clear();
                    self.compose_target = self.selected_row().map(|row| row.view.id.clone());
                    self.notice = None;
                    self.screen = Screen::Compose;
                }
                _ => {}
            },
            Screen::Compose => self.handle_compose_key(key.code, key.modifiers),
        }
        false
    }

    fn handle_compose_key(&mut self, code: KeyCode, modifiers: KeyModifiers) {
        match code {
            KeyCode::Esc => {
                self.compose_body.clear();
                self.compose_target = None;
                self.notice = None;
                self.screen = Screen::Tail;
            }
            KeyCode::Enter => self.send_composed(),
            KeyCode::Backspace => {
                self.compose_body.pop();
                self.notice = None;
            }
            KeyCode::Char(character)
                if !modifiers.contains(KeyModifiers::CONTROL)
                    && !modifiers.contains(KeyModifiers::ALT) =>
            {
                self.compose_body.push(character);
                self.notice = None;
            }
            _ => {}
        }
    }

    fn send_composed(&mut self) {
        if self.compose_body.trim().is_empty() {
            self.notice = Some("message must not be empty".to_string());
            return;
        }

        match self.send_message(self.compose_body.clone()) {
            Ok(message_id) => {
                let target = self
                    .compose_row()
                    .map(|row| short_label(&row.view, 2 * MIN_LABEL_WIDTH))
                    .unwrap_or_else(|| "selected session".to_string());
                self.notice = Some(format!("sent {message_id} to {target}"));
                self.compose_body.clear();
                self.compose_target = None;
                self.screen = Screen::Tail;
            }
            // The operator keeps the text and decides what to do with it.
            Err(err) => self.notice = Some(format!("send failed: {}", short_error(&err))),
        }
    }

    fn send_message(&self, body: String) -> Result<String> {
        let row = self.compose_row().ok_or_else(|| {
            let target = self.compose_target.as_deref().unwrap_or_default();
            BatonError::Config(format!("session {target} no longer exists"))
        })?;
        let inbox = PathBuf::from(&row.view.spec.inbox);
        let mut envelope = build_send_envelope(
            &SendSource::Body(body),
            role(&row.view).map(str::to_string),
            Some("operator".to_string()),
            None,
            None,
        )?;
        envelope.origin = Some("operator".to_string());
        mailbox::send_to(inbox, &envelope, true)
    }

    fn move_selection(&mut self, delta: isize) {
        if self.rows.is_empty() {
            return;
        }
        self.notice = None;
        let last = self.rows.len() - 1;
        self.selected = if delta.is_negative() {
            self.selected.saturating_sub(delta.unsigned_abs())
        } else {
            self.selected.saturating_add(delta as usize).min(last)
        };
    }

    fn watch_paths(&self) -> Vec<PathBuf> {
        let mut paths = vec![self.control.join("sessions"), self.home.roles_dir()];
        for row in &self.rows {
            let inbox = PathBuf::from(&row.view.spec.inbox);
            for child in ["pending", "claimed", "done", "agent-stderr", TRANSCRIPT_DIR] {
                paths.push(inbox.join(child));
            }
            if let Some(path) = &row.view.stderr_path {
                paths.push(path.clone());
            }
            if let Some(role) = role(&row.view)
                && let Ok(role_dir) = self.home.role_dir(role)
            {
                paths.push(role_dir.join("sessions"));
            }
        }
        paths.extend(self.selected_row().and_then(|row| row.transcript.clone()));
        paths
    }

    fn render(&mut self) -> Result<()> {
        let frame = self.frame();
        self.draw(frame)
    }

    fn frame(&self) -> Frame {
        let (width, height) = size().unwrap_or((120, 40));
        let (width, height) = if width == 0 || height == 0 {
            (120, 40)
        } else {
            (width, height)
        };
        let mut lines = match self.screen {
            Screen::List => self.render_list(width, height),
            Screen::Tail => self.render_tail(width, height),
            Screen::Compose => self.render_compose(width, height),
        };
        if let Some(problem) = &self.refresh_problem {
            // Every screen leaves its third line blank, so nothing moves.
            lines.resize(lines.len().max(3), String::new());
            lines[2] = problem.clone();
        }
        lines.truncate(height.saturating_sub(1) as usize);
        for line in &mut lines {
            *line = fit(line, width as usize);
        }
        Frame {
            size: (width, height),
            lines,
        }
    }

    fn draw(&mut self, frame: Frame) -> Result<()> {
        let mut out = io::stdout();
        queue!(out, Clear(ClearType::All)).map_err(|err| terminal_error("draw picker", err))?;
        for (row, line) in (0..frame.size.1).zip(&frame.lines) {
            // Raw mode turns off newline translation, so `\n` would not return
            // to column 0.
            queue!(out, MoveTo(0, row), Print(line))
                .map_err(|err| terminal_error("draw picker", err))?;
        }
        out.flush()
            .map_err(|err| terminal_error("flush picker", err))?;
        self.drawn = Some(frame);
        Ok(())
    }

    fn render_list(&self, width: u16, height: u16) -> Vec<String> {
        let mut lines = vec![
            "baton pick  —  managed sessions".to_string(),
            format!(
                "{}  ↑/↓ or j/k select  Enter tail  q quit",
                self.control.display()
            ),
            String::new(),
        ];
        if self.rows.is_empty() {
            lines.push("No managed service sessions.".to_string());
            return lines;
        }
        let label_width = self.label_width(width);
        let visible = (height as usize).saturating_sub(lines.len() + 1);
        let start = self
            .selected
            .saturating_sub(visible.saturating_sub(1))
            .min(self.rows.len().saturating_sub(visible));
        for (index, row) in self.rows.iter().enumerate().skip(start).take(visible) {
            let marker = if index == self.selected { '>' } else { ' ' };
            let label = short_label(&row.view, label_width);
            let padding = label_width.saturating_sub(cells(&label));
            let activity = row
                .last_activity
                .map(format_age)
                .unwrap_or_else(|| "never".to_string());
            let detail = row
                .detail
                .as_deref()
                .map(|text| format!("  {text}"))
                .unwrap_or_default();
            lines.push(format!(
                "{marker} [{:<6}] {label}{:padding$} {:<MIN_ID_WIDTH$} last {:<8} queue {:<3}{}",
                row.state.label(),
                "",
                row.view.id,
                activity,
                row.queue_depth,
                detail
            ));
        }
        lines.push(String::new());
        lines.push(
            "failed = dead/unresolved service, stale mailbox, absent daemon, or worker error"
                .to_string(),
        );
        lines
    }

    /// The width of the list's label column: enough for the longest label of a
    /// session without a role, if the other columns leave that much.
    fn label_width(&self, width: u16) -> usize {
        let id = self.rows.iter().map(|row| cells(&row.view.id)).max();
        // The rest of a row up to its detail, and the cell `fit` keeps free.
        let other = "> [failed]   last 12345678 queue 123".len() + 1;
        let room = (width as usize).saturating_sub(other + id.unwrap_or(0).max(MIN_ID_WIDTH));
        self.rows
            .iter()
            .filter(|row| role(&row.view).is_none())
            .map(|row| cells(&label(&row.view)))
            .max()
            .unwrap_or(0)
            .min(room)
            .max(MIN_LABEL_WIDTH)
    }

    fn render_tail(&self, width: u16, height: u16) -> Vec<String> {
        let Some(row) = self.selected_row() else {
            return vec!["No session selected.  Esc returns to the list.".to_string()];
        };
        let mut lines = vec![
            session_title(&row.view, width),
            "Esc list  m message  q quit  (live tail; files update on events)".to_string(),
            String::new(),
        ];
        if let Some(notice) = &self.notice {
            lines.push(format!("status: {notice}"));
            lines.push(String::new());
        }
        let height = (height as usize).saturating_sub(1);
        let room = height.saturating_sub(lines.len());
        lines.extend(build_tail(row, &self.home, room));
        lines.truncate(height);
        lines
    }

    fn render_compose(&self, width: u16, height: u16) -> Vec<String> {
        let title = match self.compose_row() {
            Some(row) => session_title(&row.view, width),
            None => format!(
                "{TITLE_START}{} (no longer exists)",
                self.compose_target.as_deref().unwrap_or_default()
            ),
        };
        let mut lines = vec![
            title,
            "Enter send  Esc cancel  Ctrl-C/Ctrl-Q quit".to_string(),
            String::new(),
        ];
        let error = self
            .notice
            .as_ref()
            .map(|notice| format!("error: {notice}"));
        // The operator types at the end of the message, so its last rows show.
        // `frame` keeps the last row of the terminal free.
        let room = (height as usize).saturating_sub(1 + lines.len() + error.iter().len());
        let message = wrap(&format!("message: {}", self.compose_body), width as usize);
        let start = message.len().saturating_sub(room.max(1));
        lines.extend_from_slice(&message[start..]);
        lines.extend(error);
        lines
    }
}

/// The session's role; a blank one counts as none.
fn role(view: &SessionView) -> Option<&str> {
    view.spec
        .role
        .as_deref()
        .map(str::trim)
        .filter(|role| !role.is_empty())
}

/// What the operator knows a session by: its role, or else its inbox path
/// without the trailing `inbox`, which every such path shares.
fn label(view: &SessionView) -> String {
    if let Some(role) = role(view) {
        return role.to_string();
    }
    let inbox = Path::new(&view.spec.inbox);
    let shown = inbox
        .parent()
        .filter(|parent| inbox.ends_with("inbox") && !parent.as_os_str().is_empty())
        .unwrap_or(inbox);
    single_line(&shown.to_string_lossy(), usize::MAX)
}

/// The label, with a path cut to `max` cells. The cut is on the left, because
/// paths differ at the end.
fn short_label(view: &SessionView, max: usize) -> String {
    let label = label(view);
    if role(view).is_some() {
        label
    } else {
        cut_left(&label, max)
    }
}

fn session_title(view: &SessionView, width: u16) -> String {
    let end = format!(" / {}", view.id);
    // `fit` keeps the last cell free.
    let room = (width as usize).saturating_sub(cells(TITLE_START) + cells(&end) + 1);
    let label = short_label(view, room.max(MIN_LABEL_WIDTH));
    format!("{TITLE_START}{label}{end}")
}

fn short_error(err: &BatonError) -> String {
    let text = err.to_string();
    single_line(&text, 72)
}

fn format_age(when: SystemTime) -> String {
    let age = SystemTime::now()
        .duration_since(when)
        .unwrap_or(Duration::ZERO);
    if age < Duration::from_secs(2) {
        "now".to_string()
    } else if age < Duration::from_secs(120) {
        format!("{}s ago", age.as_secs())
    } else if age < Duration::from_secs(7200) {
        format!("{}m ago", age.as_secs() / 60)
    } else {
        format!("{}h ago", age.as_secs() / 3600)
    }
}

fn latest_activity(view: &SessionView, home: &RolesHome) -> Option<SystemTime> {
    let inbox = PathBuf::from(&view.spec.inbox);
    let mut latest = [
        Some(inbox.join("pending")),
        Some(inbox.join("claimed")),
        Some(inbox.join("done")),
        Some(inbox.join("agent-stderr")),
        Some(inbox.join(crate::outcome::OUTCOME_FILE)),
        view.stderr_path.clone(),
    ]
    .into_iter()
    .flatten()
    .filter_map(|path| latest_mtime(&path))
    .max();
    if let Some(role) = role(view)
        && let Ok(role_dir) = home.role_dir(role)
        && let Some(role_time) = latest_mtime(&role_dir.join("sessions"))
    {
        latest = latest.max(Some(role_time));
    }
    latest
}

fn latest_mtime(path: &Path) -> Option<SystemTime> {
    // Mailbox activity is an atomic rename into or out of its watched
    // directories, so their mtime is a useful, O(1) signal. Role trails are
    // append-only files and may therefore have a coarser directory timestamp;
    // the displayed activity is explicitly best effort. Do not enumerate a
    // potentially large `done/` ledger once per session on every refresh.
    fs::metadata(path).ok()?.modified().ok()
}

/// The tail of `row`, which has `room` lines on the screen.
fn build_tail(row: &SessionRow, home: &RolesHome, room: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let inbox = PathBuf::from(&row.view.spec.inbox);
    if let Some(role) = role(&row.view) {
        if let Ok(role_dir) = home.role_dir(role)
            && let Some(path) = newest_file(&role_dir.join("sessions"), Some("jsonl"))
        {
            lines.push(format!("[role trail: {}]", path.display()));
            lines.extend(role_trail_lines(&path));
        }
    } else {
        // Two lines a turn in half of the room: every message that is read is
        // also visible, and so are the diagnostics below.
        let turns = (room / 4).clamp(1, MAX_TAIL_LINES / 2);
        let messages = mailbox_lines(&inbox, Path::new(&row.view.spec.outbox), turns);
        if !messages.is_empty() {
            lines.push(format!("[mailbox: {}]", inbox.display()));
            lines.extend(messages);
        }
    }

    if let Some(path) = &row.transcript
        && let Ok(bytes) = read_tail_bytes(path)
    {
        // The screen is cut at the bottom, so the lines above give way: the
        // newest line of the transcript is the one the operator looks for.
        let keep = (room / 2 + 1).min(room.saturating_sub(2));
        if keep < 2 {
            lines.clear();
        } else if lines.len() > keep {
            lines.drain(1..=lines.len() - keep);
        }
        lines.push(format!("[agent transcript: {}]", path.display()));
        let shown = transcript_lines(&bytes);
        let left = room.saturating_sub(lines.len()).max(1);
        lines.extend_from_slice(&shown[shown.len().saturating_sub(left)..]);
    }
    if let Some(path) = newest_file(&inbox.join("agent-stderr"), Some("stderr")) {
        lines.push(format!("[agent diagnostics: {}]", path.display()));
        lines.extend(raw_tail_lines(&path));
    }
    if let Some(path) = &row.view.stderr_path
        && path.is_file()
    {
        lines.push(format!("[service stderr: {}]", path.display()));
        lines.extend(raw_tail_lines(path));
    }
    if lines.is_empty() {
        lines.push("No durable log output is available yet.".to_string());
    }
    lines
}

/// The transcript that the agent of a claimed message has named, if it can be
/// tailed.
fn running_transcript(inbox: &Path) -> Option<PathBuf> {
    fs::read_dir(inbox.join("claimed"))
        .ok()?
        .filter_map(|entry| mailbox::json_key(&entry.ok()?.path()))
        .find_map(|key| named_transcript(&inbox.join(TRANSCRIPT_DIR).join(key)))
}

fn named_transcript(slot: &Path) -> Option<PathBuf> {
    let mut name = String::new();
    open_regular(slot)?
        .take(MAX_TRANSCRIPT_NAME_BYTES)
        .read_to_string(&mut name)
        .ok()?;
    let path = PathBuf::from(name.trim());
    // A relative path would be looked up from the picker's own directory.
    (path.is_absolute() && open_regular(&path).is_some()).then_some(path)
}

/// Opens a file, but not a FIFO, which would block the picker.
fn open_regular(path: &Path) -> Option<File> {
    path.is_file().then(|| File::open(path).ok())?
}

/// The newest lines of a transcript. A file with entries of the known shape
/// shows only those; any other file shows its raw lines.
fn transcript_lines(bytes: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(bytes);
    let mut entries = text.lines().filter_map(transcript_entry).peekable();
    if entries.peek().is_none() {
        return raw_tail_lines_from_bytes(bytes);
    }
    let mut lines = entries.flatten().collect::<Vec<_>>();
    lines.drain(..lines.len().saturating_sub(MAX_TAIL_LINES));
    lines
}

/// The readable lines of one JSONL entry whose `message.content` is a text or a
/// list with a `text`, `tool_use` or `tool_result` block; `None` for any other
/// line. The text of a `user` entry is the request, which the tail shows above.
fn transcript_entry(line: &str) -> Option<Vec<String>> {
    let entry: Value = serde_json::from_str(line).ok()?;
    let message = entry.get("message")?;
    let from_user = message.get("role").and_then(Value::as_str) == Some("user");
    let show = |mark: &str, text: &str| {
        let text = single_line(text.trim(), MAX_CELL_WIDTH);
        (!text.is_empty()).then(|| format!("  {mark}{text}"))
    };
    let blocks = match message.get("content")? {
        Value::String(_) if from_user => return Some(Vec::new()),
        Value::String(text) => return Some(show("", text).into_iter().collect()),
        Value::Array(blocks) => blocks,
        _ => return None,
    };
    let known = |block: &Value| {
        let kind = block.get("type").and_then(Value::as_str);
        matches!(kind, Some("text" | "tool_use" | "tool_result"))
    };
    if !blocks.iter().any(known) {
        return None;
    }
    let field = |block: &Value, key: &str| {
        let text = block.get(key).and_then(Value::as_str);
        text.unwrap_or_default().to_string()
    };
    Some(
        blocks
            .iter()
            .filter_map(|block| match block.get("type")?.as_str()? {
                "text" if !from_user => show("", &field(block, "text")),
                "tool_use" => show("tool: ", &field(block, "name")),
                "tool_result" => {
                    let text = match block.get("content")? {
                        Value::Array(parts) => parts
                            .iter()
                            .map(|part| field(part, "text"))
                            .collect::<Vec<_>>()
                            .join(" "),
                        _ => field(block, "content"),
                    };
                    show("result: ", &text)
                }
                _ => None,
            })
            .collect(),
    )
}

fn newest_file(dir: &Path, extension: Option<&str>) -> Option<PathBuf> {
    fs::read_dir(dir)
        .ok()?
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| {
            let path = entry.path();
            if !path.is_file()
                || extension.is_some_and(|wanted| {
                    path.extension().and_then(|ext| ext.to_str()) != Some(wanted)
                })
            {
                return None;
            }
            let modified = entry.metadata().ok()?.modified().ok()?;
            Some((modified, path))
        })
        .max_by_key(|(modified, _)| *modified)
        .map(|(_, path)| path)
}

/// The newest `turns` requests the session has claimed or done, oldest first,
/// each with its reply if that is still in `outbox`. Replies are only read, so
/// a sender waiting for one still gets it. A request file that cannot be read
/// or parsed is left out, without an older one in its place: at most `turns`
/// requests and as many replies are parsed, however large `done/` is.
fn mailbox_lines(inbox: &Path, outbox: &Path, turns: usize) -> Vec<String> {
    let mut requests = ["claimed", "done"]
        .into_iter()
        .filter_map(|child| fs::read_dir(inbox.join(child)).ok())
        .flatten()
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let key = mailbox::json_key(&entry.path())?;
            let metadata = entry.metadata().ok()?;
            let modified = metadata.modified().ok()?;
            metadata.is_file().then(|| (modified, key, entry.path()))
        })
        .collect::<Vec<_>>();
    requests.sort_unstable_by(|a, b| b.cmp(a));
    requests.truncate(turns);

    let mut lines = Vec::new();
    for (_, key, path) in requests.iter().rev() {
        let Ok(request) = mailbox::read_envelope(path) else {
            continue;
        };
        lines.push(format!(
            "  > {}",
            single_line(&request.body, MAX_CELL_WIDTH)
        ));
        if let Ok(reply) = mailbox::read_envelope(&outbox.join(mailbox::file_name(key))) {
            let mark = match reply.kind {
                MessageKind::Error => '!',
                _ => '<',
            };
            lines.push(format!(
                "  {mark} {}",
                single_line(&reply.body, MAX_CELL_WIDTH)
            ));
        }
    }
    lines
}

fn role_trail_lines(path: &Path) -> Vec<String> {
    let bytes = match read_tail_bytes(path) {
        Ok(bytes) => bytes,
        Err(_) => return vec!["(role trail could not be read)".to_string()],
    };
    if let Ok(report) = log::parse_sessions(Cursor::new(bytes.clone())) {
        let mut lines = Vec::new();
        for session in report.sessions {
            for turn in session.turns {
                lines.push(format!(
                    "  > {}",
                    single_line(&turn.request.prompt, MAX_CELL_WIDTH)
                ));
                match turn.outcome {
                    Some(Outcome::Ok { reply, .. }) => {
                        lines.push(format!("  < {}", single_line(&reply, MAX_CELL_WIDTH)))
                    }
                    Some(Outcome::Error { kind, message, .. }) => lines.push(format!(
                        "  ! {}: {}",
                        kind,
                        single_line(&message, MAX_CELL_WIDTH)
                    )),
                    None => lines.push("  … turn has no outcome yet".to_string()),
                }
            }
        }
        if !lines.is_empty() {
            return lines
                .into_iter()
                .rev()
                .take(MAX_TAIL_LINES)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
        }
    }
    raw_tail_lines_from_bytes(&bytes)
}

fn raw_tail_lines(path: &Path) -> Vec<String> {
    read_tail_bytes(path)
        .map(|bytes| raw_tail_lines_from_bytes(&bytes))
        .unwrap_or_else(|_| vec!["(log could not be read)".to_string()])
}

fn raw_tail_lines_from_bytes(bytes: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(bytes);
    text.lines()
        .rev()
        .take(MAX_TAIL_LINES)
        .map(|line| format!("  {}", single_line(line, MAX_CELL_WIDTH)))
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect()
}

fn read_tail_bytes(path: &Path) -> io::Result<Vec<u8>> {
    let mut file = File::open(path)?;
    // The file can grow before it is read, so the read has its own limit.
    let len = file.metadata()?.len();
    let start = len.saturating_sub(MAX_TAIL_BYTES);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::with_capacity((len - start) as usize);
    file.take(MAX_TAIL_BYTES).read_to_end(&mut bytes)?;
    if start > 0
        && let Some(newline) = bytes.iter().position(|byte| *byte == b'\n')
    {
        bytes.drain(..=newline);
    }
    Ok(bytes)
}

/// Flattens `text` to one line of at most `max` terminal cells. Control
/// characters are dropped: they have no width, and one from a log could move
/// the cursor.
fn single_line(text: &str, max: usize) -> String {
    let budget = max.saturating_sub(1); // the last cell is kept for `…`
    let mut output = String::new();
    let mut used = 0;
    for character in text.chars() {
        let character = match character {
            '\n' | '\r' | '\t' => ' ',
            other => other,
        };
        let Some(width) = char_cells(character) else {
            continue;
        };
        if used + width > budget {
            output.push('…');
            break;
        }
        used += width;
        output.push(character);
    }
    output
}

/// The terminal cells `character` takes, or `None` for a control character.
fn char_cells(character: char) -> Option<usize> {
    match character {
        // Emoji presentation: many terminals widen the character before it.
        '\u{fe0f}' => Some(1),
        other => other.width(),
    }
}

fn cells(text: &str) -> usize {
    text.chars().filter_map(char_cells).sum()
}

/// Keeps the end of a single-line `text` that is wider than `max` cells.
fn cut_left(text: &str, max: usize) -> String {
    if cells(text) <= max {
        return text.to_string();
    }
    let mut start = text.len();
    let mut used = 1; // the first cell is for `…`
    for (index, character) in text.char_indices().rev() {
        used += char_cells(character).unwrap_or(0);
        if used > max {
            break;
        }
        start = index;
    }
    format!("…{}", &text[start..])
}

fn fit(text: &str, width: usize) -> String {
    single_line(text, width.max(1))
}

/// Splits `text` at its line ends and into rows that `fit` leaves whole at
/// `width` cells.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let budget = width.saturating_sub(1); // `fit` keeps the last cell free
    let mut rows = Vec::new();
    for line in text.split('\n') {
        let mut row = String::new();
        let mut used = 0;
        for character in line.chars() {
            let character = if character == '\t' { ' ' } else { character };
            let Some(width) = char_cells(character) else {
                continue;
            };
            if used + width > budget && !row.is_empty() {
                rows.push(std::mem::take(&mut row));
                used = 0;
            }
            used += width;
            row.push(character);
        }
        rows.push(row);
    }
    rows
}

struct WatchState {
    watcher: RecommendedWatcher,
    watched: HashSet<PathBuf>,
}

fn event_needs_refresh(kind: &EventKind) -> bool {
    matches!(
        kind,
        EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
    )
}

impl WatchState {
    fn new(tx: Sender<UiEvent>) -> Result<Self> {
        let watcher = RecommendedWatcher::new(
            move |event: notify::Result<notify::Event>| match event {
                Ok(event) if event_needs_refresh(&event.kind) => {
                    let _ = tx.send(UiEvent::Refresh);
                }
                Ok(_) => {}
                Err(_) => {
                    let _ = tx.send(UiEvent::Refresh);
                }
            },
            Config::default(),
        )
        .map_err(|err| BatonError::Io(format!("could not start file watcher: {err}")))?;
        Ok(Self {
            watcher,
            watched: HashSet::new(),
        })
    }

    /// Watches exactly `paths`, each one through its nearest parent while it
    /// does not exist.
    fn refresh(&mut self, paths: Vec<PathBuf>) -> Result<()> {
        let wanted = paths
            .iter()
            .filter_map(|path| existing_watch_path(path))
            .collect::<HashSet<_>>();
        for path in self.watched.extract_if(|path| !wanted.contains(path)) {
            // This fails for a deleted path, whose watch is already gone.
            let _ = self.watcher.unwatch(&path);
        }
        for candidate in wanted {
            if self.watched.contains(&candidate) {
                continue;
            }
            self.watcher
                .watch(&candidate, RecursiveMode::NonRecursive)
                .map_err(|err| {
                    BatonError::Io(format!("could not watch {}: {err}", candidate.display()))
                })?;
            self.watched.insert(candidate);
        }
        Ok(())
    }
}

fn existing_watch_path(path: &Path) -> Option<PathBuf> {
    if path.exists() {
        return Some(path.to_path_buf());
    }
    let mut parent = path.parent();
    while let Some(candidate) = parent {
        if candidate.exists() {
            return Some(candidate.to_path_buf());
        }
        parent = candidate.parent();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::MessageEnvelope;
    use crate::service::SessionSpec;
    use crossterm::event::KeyEvent;

    fn spec(role: Option<&str>, inbox: &str) -> SessionSpec {
        SessionSpec {
            schema: service::SESSION_SPEC_SCHEMA.to_string(),
            inbox: inbox.to_string(),
            outbox: "/tmp/outbox".to_string(),
            poll_ms: None,
            retention_ms: None,
            agent_cmd: Some("agent".to_string()),
            agent_args: Vec::new(),
            agent_cwd: None,
            agent_timeout_ms: None,
            agent_output: None,
            agent_result_key: None,
            role: role.map(str::to_string),
            registry: None,
            agent_batch_max: None,
            agent_input: None,
        }
    }

    #[test]
    fn single_line_is_bounded_and_flattens_text() {
        assert_eq!(single_line("a\nb\tc", 10), "a b c");
        assert_eq!(single_line("abcdefgh", 5), "abcd…");
    }

    #[test]
    fn single_line_counts_terminal_cells() {
        assert_eq!(single_line("中文字", 7), "中文字");
        assert_eq!(single_line("中文字", 6), "中文…");
        assert_eq!(single_line("中文字", 5), "中文…");
        // A wide character never straddles the edge.
        assert_eq!(single_line("中文字", 4), "中…");
        // Combining marks take no cell and stay with their base.
        assert_eq!(
            single_line("e\u{301}e\u{301}e\u{301}", 3),
            "e\u{301}e\u{301}…"
        );
        assert_eq!(single_line("❤\u{fe0f}❤\u{fe0f}", 3), "❤\u{fe0f}…");
    }

    #[test]
    fn wrap_makes_rows_that_fit_leaves_whole() {
        assert_eq!(wrap("abcd", 5), ["abcd"]);
        assert_eq!(wrap("abcdefghi", 5), ["abcd", "efgh", "i"]);
        assert_eq!(wrap("a\n\nb\n", 5), ["a", "", "b", ""]);
        assert_eq!(wrap("a\tb\u{1b}[c", 6), ["a b[c"]);
        // A wide character never straddles the edge.
        assert_eq!(wrap("a中文字", 5), ["a中", "文字"]);
        for row in wrap(&"a中e\u{301}❤\u{fe0f}".repeat(50), 9) {
            assert_eq!(fit(&row, 9), row);
        }
    }

    #[test]
    fn fit_drops_terminal_controls() {
        assert_eq!(
            fit("\u{1b}[2J\u{7}a\u{8}\u{7f}b\u{9b}1Hc\nd", 40),
            "[2Jab1Hc d"
        );
    }

    #[test]
    fn state_labels_are_stable() {
        assert_eq!(RowState::Busy.label(), "busy");
        assert_eq!(RowState::Idle.label(), "idle");
        assert_eq!(RowState::Failed.label(), "failed");
    }

    #[test]
    fn tail_reader_drops_a_partial_prefix() {
        let path = std::env::temp_dir().join(format!(
            "baton-pick-tail-{}-{}.log",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::write(&path, "first\nsecond\nthird\n").expect("write tail fixture");
        let bytes = read_tail_bytes(&path).expect("read tail fixture");
        assert_eq!(String::from_utf8(bytes).unwrap(), "first\nsecond\nthird\n");
        let _ = fs::remove_file(path);
    }

    #[test]
    fn watch_path_falls_back_to_an_existing_parent() {
        let root = std::env::temp_dir().join(format!("baton-pick-watch-{}", std::process::id()));
        fs::create_dir_all(&root).expect("create watcher fixture");
        let missing = root.join("missing").join("child");
        assert_eq!(existing_watch_path(&missing), Some(root.clone()));
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn watcher_ignores_directory_reads_but_reports_file_creation() {
        let root = temp_root("watcher-events");
        let (tx, rx) = mpsc::channel();
        let mut watcher = WatchState::new(tx).expect("create watcher");
        watcher.refresh(vec![root.clone()]).expect("watch root");

        // Watch registration and the fixture setup can produce an initial
        // backend event. Drain it before testing the quiet read path.
        drain_events_for(&rx, Duration::from_millis(100));
        fs::read_dir(&root).expect("read watched directory");
        assert!(
            rx.recv_timeout(Duration::from_millis(300)).is_err(),
            "directory access must not schedule a refresh"
        );

        fs::write(root.join("created"), "event").expect("create watched file");
        assert!(
            matches!(
                rx.recv_timeout(Duration::from_secs(1)),
                Ok(UiEvent::Refresh)
            ),
            "a file creation should schedule a refresh"
        );
        let _ = fs::remove_dir_all(root);
    }

    fn drain_events_for(rx: &mpsc::Receiver<UiEvent>, duration: Duration) {
        let deadline = std::time::Instant::now() + duration;
        while let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) {
            if rx.recv_timeout(remaining).is_err() {
                break;
            }
        }
    }

    #[test]
    fn cut_left_keeps_the_end_and_counts_terminal_cells() {
        assert_eq!(cut_left("abcdef", 6), "abcdef");
        assert_eq!(cut_left("abcdef", 5), "…cdef");
        assert_eq!(cut_left("中文字", 6), "中文字");
        assert_eq!(cut_left("中文字", 5), "…文字");
        // A wide character never straddles the edge.
        assert_eq!(cut_left("中文字", 4), "…字");
    }

    #[test]
    fn label_is_the_role_or_the_inbox_path() {
        let label_of = |role, inbox| label(&view("svc", role, inbox, SessionLiveness::Dead));
        assert_eq!(label_of(Some("dev"), "/tmp/team/inbox"), "dev");
        assert_eq!(label_of(None, "/tmp/team/inbox"), "/tmp/team");
        assert_eq!(label_of(Some(" "), "/tmp/team/inbox"), "/tmp/team");
        assert_eq!(label_of(None, "/tmp/team/queue"), "/tmp/team/queue");
        assert_eq!(label_of(None, "/tmp/team/my-inbox"), "/tmp/team/my-inbox");
        assert_eq!(label_of(None, "inbox"), "inbox");
    }

    fn envelope(kind: MessageKind, body: &str) -> String {
        let envelope = MessageEnvelope::new("id", "conv", "a", "b", kind, body, 1);
        serde_json::to_string(&envelope).expect("serialize envelope")
    }

    /// Writes a mailbox file that was last changed `age` seconds ago.
    fn write_aged(path: &Path, content: &str, age: u64) {
        fs::create_dir_all(path.parent().expect("parent")).expect("create mailbox directory");
        fs::write(path, content).expect("write mailbox file");
        File::options()
            .write(true)
            .open(path)
            .and_then(|file| file.set_modified(SystemTime::now() - Duration::from_secs(age)))
            .expect("age mailbox file");
    }

    #[test]
    fn mailbox_tail_pairs_requests_with_replies_and_skips_bad_files() {
        let root = temp_root("mailbox-tail");
        let (inbox, outbox) = (root.join("inbox"), root.join("outbox"));
        let request = |body| envelope(MessageKind::Request, body);
        write_aged(&inbox.join("done/a.json"), &request("too old"), 60);
        write_aged(&inbox.join("done/z.json"), &request("answered"), 50);
        write_aged(&inbox.join("done/y.json"), &request("failed"), 40);
        write_aged(&inbox.join("done/x.json"), "{ not json", 30);
        write_aged(&inbox.join("done/w.json"), &request("bad reply"), 20);
        write_aged(&inbox.join("claimed/v.json"), &request("in\nwork"), 10);
        write_aged(&inbox.join("pending/u.json"), &request("queued"), 0);
        write_aged(
            &outbox.join("z.json"),
            &envelope(MessageKind::Response, "reply"),
            0,
        );
        write_aged(
            &outbox.join("y.json"),
            &envelope(MessageKind::Error, "broken"),
            0,
        );
        write_aged(&outbox.join("w.json"), "{ not json", 0);

        assert_eq!(
            mailbox_lines(&inbox, &outbox, 5),
            [
                "  > answered",
                "  < reply",
                "  > failed",
                "  ! broken",
                "  > bad reply",
                "  > in work",
            ]
        );
        assert!(outbox.join("z.json").exists(), "the reply was consumed");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn mailbox_tail_parses_only_what_it_shows() {
        let root = temp_root("mailbox-large");
        let (inbox, outbox) = (root.join("inbox"), root.join("outbox"));
        let (done, request) = (inbox.join("done"), envelope(MessageKind::Request, "ask"));
        fs::create_dir_all(&done).expect("create done");
        fs::create_dir_all(&outbox).expect("create outbox");
        let reply = envelope(MessageKind::Response, "answer");
        for index in 0..10_000 {
            fs::write(done.join(format!("{index}.json")), &request).expect("write request");
        }
        // Only the newest requests have a reply, so finding them all shows that
        // the order is by time.
        for index in 5_000..5_020 {
            write_aged(&done.join(format!("{index}.json")), &request, 0);
            fs::write(outbox.join(format!("{index}.json")), &reply).expect("write reply");
        }
        let mut model = model_with_row(&root, None, &inbox);
        model.rows[0].view.spec.outbox = outbox.display().to_string();
        open_tail(&mut model);

        for height in [10, 24, 200] {
            mailbox::ENVELOPE_READS.set(0);
            model.rows[0] = model.build_row(model.rows[0].view.clone());
            let shown = model
                .render_tail(110, height)
                .iter()
                .filter(|line| *line == "  > ask" || *line == "  < answer")
                .count();
            assert!(shown >= 2, "no turn at height {height}");
            assert_eq!(shown, mailbox::ENVELOPE_READS.get(), "height {height}");
        }
        let _ = fs::remove_dir_all(root);
    }

    fn temp_root(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "baton-pick-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .expect("clock after epoch")
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("create picker fixture");
        root
    }

    fn home_at(root: &Path) -> RolesHome {
        RolesHome::resolve(|key| {
            (key == roles::HOME_ENV).then(|| root.to_string_lossy().into_owned())
        })
        .expect("resolve picker home")
    }

    fn view(id: &str, role: Option<&str>, inbox: &str, liveness: SessionLiveness) -> SessionView {
        SessionView {
            id: id.to_string(),
            pid: 1,
            spec: spec(role, inbox),
            liveness,
            stderr_path: None,
        }
    }

    fn model_with_row(root: &Path, role: Option<&str>, inbox: &Path) -> PickerModel {
        let mut model = PickerModel::new(root.join("control"), home_at(root));
        model.rows.push(SessionRow {
            view: view(
                "session",
                role,
                &inbox.display().to_string(),
                SessionLiveness::Live,
            ),
            state: RowState::Idle,
            queue_depth: 0,
            last_activity: None,
            detail: None,
            transcript: None,
        });
        model
    }

    fn open_tail(model: &mut PickerModel) {
        assert!(!model.handle_input(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        ))));
        assert_eq!(model.screen, Screen::Tail);
    }

    #[test]
    fn mailbox_and_service_state_map_to_busy_idle_or_failed() {
        assert_eq!(
            row_state(
                SessionLiveness::Live,
                MailboxState::Busy,
                MailboxDaemon::Live
            ),
            RowState::Busy
        );
        assert_eq!(
            row_state(
                SessionLiveness::Live,
                MailboxState::IdleDone,
                MailboxDaemon::Live
            ),
            RowState::Idle
        );
        assert_eq!(
            row_state(
                SessionLiveness::Live,
                MailboxState::CrashedStale,
                MailboxDaemon::Absent
            ),
            RowState::Failed
        );
        assert_eq!(
            row_state(
                SessionLiveness::Dead,
                MailboxState::IdleDone,
                MailboxDaemon::Live
            ),
            RowState::Failed
        );
        assert_eq!(
            row_state(
                SessionLiveness::Unresolved,
                MailboxState::Busy,
                MailboxDaemon::Live
            ),
            RowState::Failed
        );
    }

    #[test]
    fn key_transitions_open_close_and_quit_the_picker() {
        let root = temp_root("keys");
        let home = home_at(&root);
        let mut model = PickerModel::new(root.join("control"), home);
        model.rows.push(SessionRow {
            view: view("session", Some("role"), "/tmp/inbox", SessionLiveness::Live),
            state: RowState::Idle,
            queue_depth: 0,
            last_activity: None,
            detail: None,
            transcript: None,
        });

        assert!(!model.handle_input(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        ))));
        assert_eq!(model.screen, Screen::Tail);
        assert!(!model.handle_input(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE,))));
        assert_eq!(model.screen, Screen::List);
        assert!(model.handle_input(Event::Key(KeyEvent::new(
            KeyCode::Char('c'),
            KeyModifiers::CONTROL,
        ))));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn compose_treats_q_j_k_as_text_and_esc_returns_to_tail() {
        let root = temp_root("compose-keys");
        let inbox = root.join("inbox");
        let mut model = model_with_row(&root, Some("role"), &inbox);
        open_tail(&mut model);

        assert!(!model.handle_input(Event::Key(KeyEvent::new(
            KeyCode::Char('m'),
            KeyModifiers::NONE,
        ))));
        assert_eq!(model.screen, Screen::Compose);
        for character in ['q', 'j', 'k'] {
            assert!(!model.handle_input(Event::Key(KeyEvent::new(
                KeyCode::Char(character),
                KeyModifiers::NONE,
            ))));
        }
        assert_eq!(model.compose_body, "qjk");
        assert!(!model.handle_input(Event::Key(KeyEvent::new(
            KeyCode::Backspace,
            KeyModifiers::NONE,
        ))));
        assert_eq!(model.compose_body, "qj");

        assert!(!model.handle_input(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE,))));
        assert_eq!(model.screen, Screen::Tail);
        assert!(model.compose_body.is_empty());
        assert!(model.notice.is_none());

        assert!(model.handle_input(Event::Key(KeyEvent::new(
            KeyCode::Char('q'),
            KeyModifiers::CONTROL,
        ))));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn paste_is_text_in_compose_and_ignored_elsewhere() {
        let root = temp_root("paste");
        let mut model = model_with_row(&root, Some("role"), &root.join("inbox"));
        let paste = || Event::Paste("q1\r\nm2\r3\n4".to_string());

        assert!(!model.handle_input(paste()));
        assert_eq!(model.screen, Screen::List);
        open_tail(&mut model);
        assert!(!model.handle_input(paste()));
        assert_eq!(model.screen, Screen::Tail);
        assert!(model.compose_body.is_empty());

        for character in ['m', 'x'] {
            model.handle_input(Event::Key(KeyEvent::new(
                KeyCode::Char(character),
                KeyModifiers::NONE,
            )));
        }
        assert!(!model.handle_input(paste()));
        assert_eq!(model.screen, Screen::Compose);
        assert_eq!(model.compose_body, "xq1\nm2\n3\n4");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn empty_message_stays_in_compose_and_does_not_enqueue() {
        let root = temp_root("compose-empty");
        let inbox = root.join("inbox");
        let mut model = model_with_row(&root, Some("role"), &inbox);
        open_tail(&mut model);
        model.handle_input(Event::Key(KeyEvent::new(
            KeyCode::Char('m'),
            KeyModifiers::NONE,
        )));

        assert!(!model.handle_input(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        ))));
        assert_eq!(model.screen, Screen::Compose);
        assert_eq!(model.notice.as_deref(), Some("message must not be empty"));
        assert!(!inbox.join("pending").exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn dead_sessions_show_an_inline_error_without_enqueue() {
        let root = temp_root("compose-errors");
        for role in [Some("dead"), None] {
            let dead_inbox = root.join("dead-inbox");
            let mut dead = model_with_row(&root, role, &dead_inbox);
            open_tail(&mut dead);
            dead.handle_input(Event::Key(KeyEvent::new(
                KeyCode::Char('m'),
                KeyModifiers::NONE,
            )));
            dead.handle_input(Event::Key(KeyEvent::new(
                KeyCode::Char('x'),
                KeyModifiers::NONE,
            )));
            dead.handle_input(Event::Key(KeyEvent::new(
                KeyCode::Enter,
                KeyModifiers::NONE,
            )));
            assert_eq!(dead.screen, Screen::Compose);
            assert_eq!(dead.compose_body, "x");
            assert!(
                dead.notice
                    .as_deref()
                    .is_some_and(|notice| notice.contains("send failed"))
            );
            assert!(!dead_inbox.join("pending").exists());
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn vanished_compose_target_fails_without_enqueuing_to_a_neighbor() {
        let root = temp_root("compose-vanished-target");
        let target_inbox = root.join("target-inbox");
        let neighbor_inbox = root.join("neighbor-inbox");
        let mut model = model_with_row(&root, Some("target"), &target_inbox);
        open_tail(&mut model);
        model.handle_input(Event::Key(KeyEvent::new(
            KeyCode::Char('m'),
            KeyModifiers::NONE,
        )));
        model.handle_input(Event::Key(KeyEvent::new(
            KeyCode::Char('x'),
            KeyModifiers::NONE,
        )));

        model.rows[0] = SessionRow {
            view: view(
                "neighbor",
                Some("neighbor-role"),
                &neighbor_inbox.display().to_string(),
                SessionLiveness::Live,
            ),
            state: RowState::Idle,
            queue_depth: 0,
            last_activity: None,
            detail: None,
            transcript: None,
        };
        model.handle_input(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));

        assert_eq!(model.screen, Screen::Compose);
        assert_eq!(model.compose_body, "x");
        assert!(
            model
                .notice
                .as_deref()
                .is_some_and(|notice| notice.contains("session session no longer exists"))
        );
        assert!(!target_inbox.join("pending").exists());
        assert!(!neighbor_inbox.join("pending").exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn compose_delivers_operator_envelope_to_live_session() {
        check_compose_delivery("compose-send", Some("reviewer"), "reviewer");
        // The recipient `baton send` uses when none is given.
        check_compose_delivery("compose-send-role-less", None, "agent-b");
    }

    fn check_compose_delivery(tag: &str, role: Option<&str>, to: &str) {
        let root = temp_root(tag);
        let inbox = root.join("inbox");
        let live = mailbox::Mailbox::open(&inbox).expect("stub participant holds mailbox");
        let mut model = model_with_row(&root, role, &inbox);
        open_tail(&mut model);
        model.handle_input(Event::Key(KeyEvent::new(
            KeyCode::Char('m'),
            KeyModifiers::NONE,
        )));
        for character in "hello qjk".chars() {
            model.handle_input(Event::Key(KeyEvent::new(
                KeyCode::Char(character),
                KeyModifiers::NONE,
            )));
        }
        model.handle_input(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));

        assert_eq!(model.screen, Screen::Tail);
        let notice = model.notice.as_deref().expect("delivery receipt");
        assert!(notice.starts_with("sent "), "receipt: {notice}");
        let name = short_label(&model.rows[0].view, 40);
        assert!(
            notice.ends_with(&format!(" to {name}")),
            "receipt: {notice}"
        );
        let claimed = live
            .claim_next()
            .expect("claim composed message")
            .expect("one composed message");
        assert_eq!(claimed.request.kind, MessageKind::Request);
        assert_eq!(claimed.request.body, "hello qjk");
        assert_eq!(claimed.request.from, "operator");
        assert_eq!(claimed.request.to, to);
        assert_eq!(claimed.request.origin.as_deref(), Some("operator"));
        drop(live);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn list_render_contains_twenty_sessions_without_terminal_access() {
        let root = temp_root("twenty");
        let home = home_at(&root);
        let mut model = PickerModel::new(root.join("control"), home);
        model.rows = (0..20)
            .map(|index| SessionRow {
                view: view(
                    &format!("session-{index:02}"),
                    Some(&format!("role-{index:02}")),
                    "/tmp/unused-inbox",
                    SessionLiveness::Live,
                ),
                state: RowState::Idle,
                queue_depth: 0,
                last_activity: None,
                detail: None,
                transcript: None,
            })
            .collect();

        let lines = model.render_list(120, 40);
        let rendered = lines.join("\n");
        assert_eq!(
            rendered.matches("[idle  ]").count(),
            20,
            "all rows should be rendered in a 40-line terminal"
        );
        assert!(rendered.contains("session-00"));
        assert!(rendered.contains("session-19"));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn missing_logs_degrade_to_a_readable_empty_tail() {
        let root = temp_root("missing-logs");
        let home = home_at(&root);
        let row = SessionRow {
            view: view(
                "missing",
                None,
                &root.join("missing-inbox").display().to_string(),
                SessionLiveness::Live,
            ),
            state: RowState::Idle,
            queue_depth: 0,
            last_activity: None,
            detail: None,
            transcript: None,
        };

        assert_eq!(
            build_tail(&row, &home, 20),
            vec!["No durable log output is available yet.".to_string()]
        );
        let _ = fs::remove_dir_all(root);
    }

    /// An inbox with the claimed request `m-1`, whose agent wrote `name`, if
    /// any, into its transcript slot.
    fn claimed_inbox(root: &Path, name: Option<&str>) -> PathBuf {
        let inbox = root.join("inbox");
        fs::create_dir_all(inbox.join("claimed")).expect("create claimed");
        fs::create_dir_all(inbox.join(TRANSCRIPT_DIR)).expect("create slots");
        fs::write(
            inbox.join("claimed/m-1.json"),
            envelope(MessageKind::Request, "the request"),
        )
        .expect("claim a request");
        let slot = inbox.join(TRANSCRIPT_DIR).join("m-1");
        let _ = fs::remove_file(&slot);
        if let Some(name) = name {
            fs::write(slot, name).expect("name a transcript");
        }
        inbox
    }

    fn tail_of(root: &Path, role: Option<&str>, inbox: &Path, room: usize) -> Vec<String> {
        let mut model = model_with_row(root, role, inbox);
        model.rows[0].transcript = running_transcript(inbox);
        build_tail(&model.rows[0], &model.home, room)
    }

    #[test]
    fn named_transcript_follows_the_mailbox_lines() {
        let root = temp_root("transcript");
        let transcript = root.join("live.log");
        fs::write(&transcript, "step one\nstep \u{1b}[2Jtwo\u{7}\n").expect("write transcript");
        // `echo` ends the name with a line end.
        let name = format!("{}\n", transcript.display());
        let inbox = claimed_inbox(&root, Some(&name));

        assert_eq!(
            tail_of(&root, None, &inbox, 20),
            [
                format!("[mailbox: {}]", inbox.display()),
                "  > the request".to_string(),
                format!("[agent transcript: {}]", transcript.display()),
                "  step one".to_string(),
                "  step [2Jtwo".to_string(),
            ]
        );

        // The slot of a message that is no longer claimed does not count.
        fs::remove_file(inbox.join("claimed/m-1.json")).expect("end the turn");
        assert_eq!(running_transcript(&inbox), None);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn unusable_transcript_names_leave_the_tail_as_it_is() {
        let root = temp_root("no-transcript");
        let inbox = claimed_inbox(&root, None);
        let plain = tail_of(&root, None, &inbox, 20);
        assert_eq!(plain.len(), 2, "only the mailbox lines: {plain:?}");

        let missing = root.join("missing.jsonl").display().to_string();
        let directory = root.display().to_string();
        for name in ["", "\n", "Cargo.toml", &missing, &directory] {
            claimed_inbox(&root, Some(name));
            assert_eq!(tail_of(&root, None, &inbox, 20), plain, "name {name:?}");
        }

        // A file that disappears after the snapshot was taken.
        let mut model = model_with_row(&root, None, &inbox);
        model.rows[0].transcript = Some(PathBuf::from(&missing));
        assert_eq!(build_tail(&model.rows[0], &model.home, 20), plain);
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_transcripts_and_fifos_leave_the_tail_as_it_is() {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::PermissionsExt;
        let root = temp_root("unreadable-transcript");
        let inbox = claimed_inbox(&root, None);
        let plain = tail_of(&root, None, &inbox, 20);

        let fifo = root.join("fifo");
        let path = std::ffi::CString::new(fifo.as_os_str().as_bytes()).expect("fifo path");
        // SAFETY: plain syscall on a NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        claimed_inbox(&root, Some(&fifo.display().to_string()));
        assert_eq!(tail_of(&root, None, &inbox, 20), plain);

        let secret = root.join("secret");
        fs::write(&secret, "hidden\n").expect("write transcript");
        fs::set_permissions(&secret, fs::Permissions::from_mode(0o000)).expect("chmod transcript");
        // Root can read it anyway.
        if File::open(&secret).is_err() {
            claimed_inbox(&root, Some(&secret.display().to_string()));
            assert_eq!(tail_of(&root, None, &inbox, 20), plain);
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn known_transcript_entries_are_readable_lines() {
        let transcript = concat!(
            r#"{"type":"queue-operation","operation":"enqueue"}"#,
            "\n",
            r#"{"type":"user","message":{"role":"user","content":"the request"}}"#,
            "\n",
            r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"the request"}]}}"#,
            "\n",
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"thinking","thinking":"hm"},{"type":"text","text":"I look\nat it"},{"type":"tool_use","name":"Bash","input":{}}]}}"#,
            "\n",
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","content":"plain\u001b[2J"}]}}"#,
            "\n",
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","content":[{"type":"text","text":"a"},{"type":"text","text":"b"}]}]}}"#,
            "\n",
            r#"{"type":"assistant","message":{"role":"assistant","content":"done"}}"#,
            "\n",
            r#"{"type":"assistant","message":{"role":"assist"#,
        );
        assert_eq!(
            transcript_lines(transcript.as_bytes()),
            [
                "  I look at it",
                "  tool: Bash",
                "  result: plain[2J",
                "  result: a b",
                "  done",
            ]
        );
        // JSONL of another shape stays raw.
        for other in [
            r#"{"type":"response_item","message":"text"}"#,
            r#"{"message":{"role":"assistant","content":[{"type":"output"}]}}"#,
            r#"{"message":{"role":"user","content":[]}}"#,
        ] {
            assert_eq!(transcript_lines(other.as_bytes()), [format!("  {other}")]);
        }
        // A request alone is known, and shown above the transcript.
        let request = r#"{"message":{"role":"user","content":[{"type":"text","text":"go"}]}}"#;
        assert!(transcript_lines(request.as_bytes()).is_empty());
    }

    #[test]
    fn transcript_read_is_bounded_from_the_end() {
        let root = temp_root("transcript-bound");
        let transcript = root.join("long.log");
        let limit = MAX_TAIL_BYTES as usize;
        let mut content = "x".repeat(limit);
        content.push_str("\nlast line\n");
        fs::write(&transcript, &content).expect("write transcript");
        let bytes = read_tail_bytes(&transcript).expect("read transcript");
        assert_eq!(bytes, b"last line\n", "the cut line is dropped");

        fs::write(&transcript, "y".repeat(2 * limit)).expect("write one long line");
        let bytes = read_tail_bytes(&transcript).expect("read transcript");
        assert_eq!(bytes.len(), limit);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn newest_transcript_line_is_visible_below_a_long_role_trail() {
        let root = temp_root("transcript-room");
        let transcript = root.join("live.log");
        let steps = (0..40).map(|n| format!("step {n}\n")).collect::<String>();
        fs::write(&transcript, steps).expect("write transcript");
        let inbox = claimed_inbox(&root, Some(&transcript.display().to_string()));
        let trail = root.join("roles/reviewer/sessions");
        fs::create_dir_all(&trail).expect("create role trail");
        let turns = (0..20).map(|n| format!("turn {n}\n")).collect::<String>();
        fs::write(trail.join("trail.jsonl"), turns).expect("write role trail");

        for room in 3..40 {
            let lines = tail_of(&root, Some("reviewer"), &inbox, room);
            let shown = &lines[..room.min(lines.len())];
            assert!(
                shown.contains(&"  step 39".to_string()),
                "room {room}: {shown:?}"
            );
            if room >= 6 {
                assert!(shown[0].starts_with("[role trail: "), "room {room}");
                assert!(shown.contains(&"  turn 19".to_string()), "room {room}");
            }
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn watches_follow_the_transcript_of_the_selected_session() {
        let root = temp_root("transcript-watch");
        let inbox = claimed_inbox(&root, None);
        let (first, second) = (root.join("first.log"), root.join("second.log"));
        fs::write(&first, "").expect("write first transcript");
        fs::write(&second, "").expect("write second transcript");
        let mut model = model_with_row(&root, None, &inbox);
        let mut other = model.rows[0].clone();
        model.rows[0].transcript = Some(first.clone());
        other.transcript = Some(second.clone());
        model.rows.push(other);

        let (tx, rx) = mpsc::channel();
        let mut watcher = WatchState::new(tx).expect("create watcher");
        watcher.refresh(model.watch_paths()).expect("watch first");
        assert!(watcher.watched.contains(&first));
        assert!(!watcher.watched.contains(&second));

        model.move_selection(1);
        watcher.refresh(model.watch_paths()).expect("watch second");
        assert!(!watcher.watched.contains(&first));
        assert!(watcher.watched.contains(&second));

        drain_events_for(&rx, Duration::from_millis(200));
        let mut file = File::options()
            .append(true)
            .open(&second)
            .expect("open transcript");
        file.write_all(b"new line\n").expect("append");
        drop(file);
        rx.recv_timeout(Duration::from_secs(5))
            .expect("an append refreshes the picker");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn torn_jsonl_tail_still_shows_completed_and_in_flight_turns() {
        let root = temp_root("torn-tail");
        let trail = root.join("trail.jsonl");
        let content = concat!(
            r#"{"event":"session_start","session_id":"sess-1"}"#,
            "\n",
            r#"{"event":"request","ts_ms":1,"model":"m","base_url":"u","prompt":"hello","session_id":"sess-1","turn_index":0}"#,
            "\n",
            r#"{"event":"response_ok","ts_ms":2,"duration_ms":1,"reply":"world","session_id":"sess-1","turn_index":0}"#,
            "\n",
            r#"{"event":"request","ts_ms":3,"model":"m","base_url":"u","prompt":"unfinished","session_id":"sess-1","turn_index":1}"#,
            "\n",
            r#"{"event":"response_ok","ts_ms":4,"duration_ms":1,"reply":"torn""#
        );
        fs::write(&trail, content).expect("write torn trail");

        let lines = role_trail_lines(&trail);
        assert!(lines.iter().any(|line| line.contains("hello")));
        assert!(lines.iter().any(|line| line.contains("world")));
        assert!(lines.iter().any(|line| line.contains("unfinished")));
        assert!(lines.iter().any(|line| line.contains("no outcome yet")));
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn empty_and_malformed_session_registries_are_tolerated() {
        let root = temp_root("registry");
        let sessions = root.join("sessions");
        fs::create_dir_all(&sessions).expect("create session registry");
        assert!(
            service::list_session_views(&root, |message| panic!("{message}"))
                .expect("empty registry is readable")
                .is_empty()
        );
        fs::write(sessions.join("broken.json"), "{ not json").expect("write malformed record");
        let mut skipped = Vec::new();
        assert!(
            service::list_session_views(&root, |message| skipped.push(message.to_string()))
                .expect("malformed records are skipped")
                .is_empty()
        );
        assert_eq!(skipped.len(), 1, "skipped: {skipped:?}");
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn pick_refuses_a_foreign_pid_namespace() {
        let root = temp_root("namespace");
        let current = crate::identity::pid_namespace_id().expect("linux pid namespace");
        let foreign = current.checked_add(1).unwrap_or(current - 1);
        fs::write(
            root.join("service.info.json"),
            format!(r#"{{"exe":"baton","version":"test","pid_namespace":{foreign}}}"#),
        )
        .expect("write service identity");

        let error = service::ensure_host_namespace(&root, "pick").expect_err("must refuse");
        assert!(error.to_string().contains("outside the session"));
        let _ = fs::remove_dir_all(root);
    }
}
