//! Terminal picker for service-managed sessions.
//!
//! The picker owns no service or mailbox handles. It takes point-in-time
//! snapshots of the durable service registry: one after every filesystem event
//! and one every `REFRESH_INTERVAL`, because a process death and the passing of
//! time raise no event. Session inspection does not mutate service state; an
//! explicit operator action can enqueue a message for the selected role through
//! its existing mailbox.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use crossterm::cursor::{Hide, MoveTo, Show};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::style::Print;
use crossterm::terminal::{
    Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode,
    enable_raw_mode, size,
};
use crossterm::{execute, queue};
use notify::{Config, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use unicode_width::UnicodeWidthChar;

use crate::cli::{SendSource, build_send_envelope};
use crate::error::{BatonError, Result};
use crate::log::{self, Outcome};
use crate::mailbox::{self, MailboxDaemon, MailboxState};
use crate::roles::{self, RolesHome};
use crate::service::{self, SessionLiveness, SessionView};

const MAX_TAIL_BYTES: u64 = 256 * 1024;
const MAX_TAIL_LINES: usize = 28;
const MAX_CELL_WIDTH: usize = 96;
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
        Ok(Self)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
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
        rows.sort_by(|a, b| {
            role_name(&a.view)
                .cmp(role_name(&b.view))
                .then_with(|| a.view.id.cmp(&b.view.id))
        });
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
        let (mut state, queue_depth, mut detail) = match mailbox::status(&mailbox_root, MAX_RUNTIME)
        {
            Ok(status) => {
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
        }
    }

    fn selected_row(&self) -> Option<&SessionRow> {
        self.rows.get(self.selected)
    }

    fn handle_input(&mut self, event: Event) -> bool {
        let Event::Key(key) = event else { return false };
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
                KeyCode::Char('m') => {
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

        let body = std::mem::take(&mut self.compose_body);
        match self.send_message(body) {
            Ok(message_id) => {
                let role = self
                    .compose_target
                    .as_deref()
                    .and_then(|id| self.rows.iter().find(|row| row.view.id == id))
                    .map(|row| role_name(&row.view).to_string())
                    .unwrap_or_else(|| "selected role".to_string());
                self.notice = Some(format!("sent {message_id} to {role}"));
            }
            Err(err) => self.notice = Some(format!("send failed: {}", short_error(&err))),
        }
        self.compose_target = None;
        self.screen = Screen::Tail;
    }

    fn send_message(&self, body: String) -> Result<String> {
        let target = self
            .compose_target
            .as_deref()
            .ok_or_else(|| BatonError::Config("no session is selected".to_string()))?;
        let row = self
            .rows
            .iter()
            .find(|row| row.view.id == target)
            .ok_or_else(|| BatonError::Config(format!("session {target} no longer exists")))?;
        let role = row
            .view
            .spec
            .role
            .as_deref()
            .map(str::trim)
            .filter(|role| !role.is_empty())
            .ok_or_else(|| BatonError::Config("selected session has no role".to_string()))?
            .to_string();
        let inbox = PathBuf::from(&row.view.spec.inbox);
        let mut envelope = build_send_envelope(
            &SendSource::Body(body),
            Some(role),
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
            for child in ["pending", "claimed", "done", "agent-stderr"] {
                paths.push(inbox.join(child));
            }
            if let Some(path) = &row.view.stderr_path {
                paths.push(path.clone());
            }
            if let Some(role) = &row.view.spec.role
                && let Ok(role_dir) = self.home.role_dir(role)
            {
                paths.push(role_dir.join("sessions"));
            }
        }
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
            Screen::List => self.render_list(height),
            Screen::Tail => self.render_tail(height),
            Screen::Compose => self.render_compose(height),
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

    fn render_list(&self, height: u16) -> Vec<String> {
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
        let visible = (height as usize).saturating_sub(lines.len() + 1);
        let start = self
            .selected
            .saturating_sub(visible.saturating_sub(1))
            .min(self.rows.len().saturating_sub(visible));
        for (index, row) in self.rows.iter().enumerate().skip(start).take(visible) {
            let marker = if index == self.selected { '>' } else { ' ' };
            let role = role_name(&row.view);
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
                "{marker} [{:<6}] {:<20} {:<18} last {:<8} queue {:<3}{}",
                row.state.label(),
                role,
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

    fn render_tail(&self, height: u16) -> Vec<String> {
        let Some(row) = self.selected_row() else {
            return vec!["No session selected.  Esc returns to the list.".to_string()];
        };
        let role = role_name(&row.view);
        let mut lines = vec![
            format!("baton pick  —  {role} / {}", row.view.id),
            "Esc list  m message  q quit  (live tail; files update on events)".to_string(),
            String::new(),
        ];
        if let Some(notice) = &self.notice {
            lines.push(format!("status: {notice}"));
            lines.push(String::new());
        }
        lines.extend(build_tail(row, &self.home));
        lines.truncate((height as usize).saturating_sub(1));
        lines
    }

    fn render_compose(&self, height: u16) -> Vec<String> {
        let Some(row) = self.selected_row() else {
            return vec!["No session selected.  Esc cancels the message.".to_string()];
        };
        let role = role_name(&row.view);
        let mut lines = vec![
            format!("baton pick  —  {role} / {}", row.view.id),
            "Enter send  Esc cancel  Ctrl-C/Ctrl-Q quit".to_string(),
            String::new(),
            format!("message: {}", self.compose_body),
        ];
        if let Some(notice) = &self.notice {
            lines.push(format!("error: {notice}"));
        }
        lines.truncate((height as usize).saturating_sub(1));
        lines
    }
}

fn role_name(view: &SessionView) -> &str {
    view.spec.role.as_deref().unwrap_or("(role-less)")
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
    if let Some(role) = &view.spec.role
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

fn build_tail(row: &SessionRow, home: &RolesHome) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(role) = &row.view.spec.role
        && let Ok(role_dir) = home.role_dir(role)
        && let Some(path) = newest_file(&role_dir.join("sessions"), Some("jsonl"))
    {
        lines.push(format!("[role trail: {}]", path.display()));
        lines.extend(role_trail_lines(&path));
    }

    let inbox = PathBuf::from(&row.view.spec.inbox);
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
    let len = file.metadata()?.len();
    let start = len.saturating_sub(MAX_TAIL_BYTES);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::with_capacity((len - start) as usize);
    file.read_to_end(&mut bytes)?;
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
        let width = match character {
            // Emoji presentation: many terminals widen the character before it.
            '\u{fe0f}' => 1,
            other => match other.width() {
                Some(width) => width,
                None => continue,
            },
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

fn fit(text: &str, width: usize) -> String {
    single_line(text, width.max(1))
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

    fn refresh(&mut self, paths: Vec<PathBuf>) -> Result<()> {
        for path in paths {
            let Some(candidate) = existing_watch_path(&path) else {
                continue;
            };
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
    use crate::message::MessageKind;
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

    #[cfg(target_os = "linux")]
    fn drain_events_for(rx: &mpsc::Receiver<UiEvent>, duration: Duration) {
        let deadline = std::time::Instant::now() + duration;
        while let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) {
            if rx.recv_timeout(remaining).is_err() {
                break;
            }
        }
    }

    #[test]
    fn role_name_has_a_role_less_fallback() {
        let view = SessionView {
            id: "svc".to_string(),
            pid: 1,
            spec: spec(None, "/tmp/inbox"),
            liveness: SessionLiveness::Dead,
            stderr_path: Some(PathBuf::from("/tmp/stderr")),
        };
        assert_eq!(role_name(&view), "(role-less)");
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
    fn dead_and_roleless_messages_show_inline_errors_without_enqueue() {
        let root = temp_root("compose-errors");
        let dead_inbox = root.join("dead-inbox");
        let mut dead = model_with_row(&root, Some("dead"), &dead_inbox);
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
        assert_eq!(dead.screen, Screen::Tail);
        assert!(
            dead.notice
                .as_deref()
                .is_some_and(|notice| notice.contains("send failed"))
        );
        assert!(!dead_inbox.join("pending").exists());

        let roleless_inbox = root.join("roleless-inbox");
        let mut roleless = model_with_row(&root, None, &roleless_inbox);
        open_tail(&mut roleless);
        roleless.handle_input(Event::Key(KeyEvent::new(
            KeyCode::Char('m'),
            KeyModifiers::NONE,
        )));
        roleless.handle_input(Event::Key(KeyEvent::new(
            KeyCode::Char('x'),
            KeyModifiers::NONE,
        )));
        roleless.handle_input(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        assert_eq!(roleless.screen, Screen::Tail);
        assert!(
            roleless
                .notice
                .as_deref()
                .is_some_and(|notice| notice.contains("has no role"))
        );
        assert!(!roleless_inbox.join("pending").exists());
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
        };
        model.handle_input(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));

        assert_eq!(model.screen, Screen::Tail);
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
    fn compose_delivers_operator_envelope_to_live_role() {
        let root = temp_root("compose-send");
        let inbox = root.join("inbox");
        let live = mailbox::Mailbox::open(&inbox).expect("stub participant holds mailbox");
        let mut model = model_with_row(&root, Some("reviewer"), &inbox);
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
        assert!(notice.contains("reviewer"), "receipt: {notice}");
        let claimed = live
            .claim_next()
            .expect("claim composed message")
            .expect("one composed message");
        assert_eq!(claimed.request.kind, MessageKind::Request);
        assert_eq!(claimed.request.body, "hello qjk");
        assert_eq!(claimed.request.from, "operator");
        assert_eq!(claimed.request.to, "reviewer");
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
            })
            .collect();

        let lines = model.render_list(40);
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
        };

        assert_eq!(
            build_tail(&row, &home),
            vec!["No durable log output is available yet.".to_string()]
        );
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
