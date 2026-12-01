mod output;
mod render;
mod summary;

use crate::auth::{AuthRequest, Password, PasswordReply, PlainPrompt};
use crate::config::Job;
use crate::runner::{Cancellation, RunEvent};
use crossterm::event::{self, Event, KeyCode, KeyModifiers, MouseEventKind};
use crossterm::execute;
use output::OutputParser;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use std::collections::{HashMap, VecDeque};
use std::io::{self, IsTerminal, Write};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};
use zeroize::Zeroize;

pub use render::render;
use render::render_password;
pub use summary::{SummaryOptions, print_summary};

const HISTORY_EVENTS: usize = 10_000;
const HISTORY_BYTES: usize = 8 * 1024 * 1024;
const EVENT_BYTES: usize = 16 * 1024;
// A full pipe read can complete up to three UTF-8 bytes retained from the previous read.
const PIPE_EVENT_BYTES: usize = EVENT_BYTES + 3;
const TRUNCATION_MARKER: &str = " … [event truncated]";
const COMPLETION_HOLD: Duration = Duration::from_millis(500);

#[derive(Clone, Debug, Eq, PartialEq)]
struct OutputStyle {
    start: usize,
    style: Style,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct OutputRecord {
    pub text: String,
    styles: Vec<OutputStyle>,
    age: u64,
    truncated: bool,
}

impl OutputRecord {
    /// Storage charged to pane history, including text, styles and the record.
    pub fn storage_bytes(&self) -> usize {
        size_of::<Self>() + self.text.capacity() + self.styles.capacity() * size_of::<OutputStyle>()
    }

    fn push(&mut self, character: char, style: Style) {
        if self.styles.last().map(|run| run.style) != Some(style) {
            self.styles.push(OutputStyle {
                start: self.text.len(),
                style,
            });
        }

        self.text.push(character);
    }

    fn truncate(&mut self) {
        if self.truncated {
            return;
        }

        let mut end = self.text.len().min(EVENT_BYTES - TRUNCATION_MARKER.len());
        while !self.text.is_char_boundary(end) {
            end -= 1;
        }

        self.text.truncate(end);
        self.styles.retain(|run| run.start < end);
        for character in TRUNCATION_MARKER.chars() {
            self.push(character, Style::default());
        }

        self.truncated = true;
    }

    fn line(&self) -> Line<'_> {
        Line::from(
            self.styles
                .iter()
                .enumerate()
                .map(|(index, run)| {
                    let end = self
                        .styles
                        .get(index + 1)
                        .map_or(self.text.len(), |next| next.start);
                    Span::styled(&self.text[run.start..end], run.style)
                })
                .collect::<Vec<_>>(),
        )
    }
}

struct PaneCompletion {
    status: String,
    expires_at: Instant,
}

pub struct JobPane {
    records: VecDeque<OutputRecord>,
    bytes: usize,
    pending: Option<usize>,
    filter: OutputParser,
    anchor: Option<usize>,
    following: bool,
    height: usize,
    completion: Option<PaneCompletion>,
}

impl Default for JobPane {
    fn default() -> Self {
        Self {
            records: VecDeque::new(),
            bytes: 0,
            pending: None,
            filter: OutputParser::default(),
            anchor: None,
            following: true,
            height: 1,
            completion: None,
        }
    }
}

impl JobPane {
    fn push(&mut self, text: &str, age: &mut u64) {
        let first = self.pending.unwrap_or(self.records.len());
        let mut current = self.pending.take();
        if let Some(index) = current {
            self.bytes = self
                .bytes
                .saturating_sub(self.records[index].storage_bytes());
        }

        // Ordinary pipe chunks fit completely; oversized events reserve diagnostic space.
        let limit = if text.len() > PIPE_EVENT_BYTES {
            EVENT_BYTES - TRUNCATION_MARKER.len()
        } else {
            PIPE_EVENT_BYTES
        };
        let mut used = 0;
        let mut truncated = false;
        let mut ended_line = false;
        self.filter.parse(text, |character, style| {
            ended_line = character == '\n';
            if truncated {
                return;
            }

            if character == '\r' {
                if let Some(index) = current {
                    let record = &mut self.records[index];
                    record.text.clear();
                    record.styles.clear();
                    record.truncated = false;
                }

                return;
            }

            if used + character.len_utf8() > limit {
                truncated = true;
                return;
            }

            used += character.len_utf8();
            let index = *current.get_or_insert_with(|| {
                self.records.push_back(OutputRecord {
                    age: *age,
                    ..OutputRecord::default()
                });
                *age = age.saturating_add(1);
                self.records.len() - 1
            });
            if character == '\n' {
                current = None;
                return;
            }

            let record = &mut self.records[index];
            if record.truncated {
                return;
            }

            if record.text.len() + character.len_utf8() > EVENT_BYTES {
                record.truncate();
            } else {
                record.push(character, style);
            }
        });
        if truncated
            && let Some(index) = current
                .or_else(|| self.records.len().checked_sub(1))
                .filter(|index| *index >= first)
        {
            self.records[index].truncate();
            current = (!ended_line).then_some(index);
        }

        self.pending = current;
        for record in self.records.iter_mut().skip(first) {
            record.text.shrink_to_fit();
            record.styles.shrink_to_fit();
            self.bytes += record.storage_bytes();
        }
    }

    fn evict_oldest(&mut self) {
        if let Some(record) = self.records.pop_front() {
            self.bytes = self.bytes.saturating_sub(record.storage_bytes());
            self.pending = self.pending.and_then(|index| index.checked_sub(1));
            self.anchor = self.anchor.map(|index| index.saturating_sub(1));
        }
    }

    pub fn records(&self) -> &VecDeque<OutputRecord> {
        &self.records
    }

    pub fn is_following(&self) -> bool {
        self.following
    }
}

pub struct Dashboard {
    panes: HashMap<String, JobPane>,
    statuses: HashMap<String, String>,
    order: Vec<String>,
    focus: Option<String>,
    visible: Vec<String>,
    page: usize,
    capacity: usize,
    bytes: usize,
    records: usize,
    next_age: u64,
}

impl Dashboard {
    pub fn new(jobs: &[Job]) -> Self {
        Self {
            panes: HashMap::new(),
            statuses: HashMap::new(),
            order: jobs.iter().map(|job| job.name.clone()).collect(),
            focus: None,
            visible: Vec::new(),
            page: 0,
            capacity: 0,
            bytes: 0,
            records: 0,
            next_age: 0,
        }
    }

    pub fn apply_event(&mut self, event: RunEvent) {
        match event {
            RunEvent::Started(name) => {
                self.panes.entry(name.clone()).or_default();
                self.statuses.insert(name.clone(), "running".to_owned());
                if self.focus.is_none() {
                    self.focus = Some(name);
                }
            }
            RunEvent::Output { job, text } => {
                if let Some(pane) = self.panes.get_mut(&job) {
                    self.bytes = self.bytes.saturating_sub(pane.bytes);
                    self.records = self.records.saturating_sub(pane.records.len());
                    pane.push(&text, &mut self.next_age);
                    self.bytes += pane.bytes;
                    self.records += pane.records.len();
                    self.trim_history();
                }
            }
            RunEvent::Finished(result) => {
                let name = &result.job.name;
                let status = format!("{:?}", result.status).to_lowercase();
                if let Some(pane) = self.panes.get_mut(name) {
                    pane.completion = Some(PaneCompletion {
                        status: status.clone(),
                        expires_at: Instant::now() + COMPLETION_HOLD,
                    });
                }

                self.statuses.insert(name.clone(), status);
            }
            RunEvent::RunDirectory(_) => {}
        }
    }

    /// Close completed panes whose brief status overlay has expired.
    pub fn expire_completed(&mut self, now: Instant) {
        self.panes.retain(|_, pane| {
            if pane
                .completion
                .as_ref()
                .is_none_or(|completion| now < completion.expires_at)
            {
                return true;
            }

            self.bytes = self.bytes.saturating_sub(pane.bytes);
            self.records = self.records.saturating_sub(pane.records.len());
            false
        });
        self.visible.retain(|job| self.panes.contains_key(job));
        if let Some(name) = self.focus.as_ref()
            && !self.panes.contains_key(name)
        {
            let index = self.order.iter().position(|job| job == name).unwrap_or(0);
            self.focus = self.order[index..]
                .iter()
                .find(|job| self.panes.contains_key(*job))
                .or_else(|| {
                    self.order[..index]
                        .iter()
                        .rev()
                        .find(|job| self.panes.contains_key(*job))
                })
                .cloned();
        }
    }

    fn trim_history(&mut self) {
        while self.records > HISTORY_EVENTS || self.bytes > HISTORY_BYTES {
            let oldest = self
                .panes
                .iter()
                .filter_map(|(name, pane)| {
                    pane.records
                        .front()
                        .map(|record| (name.clone(), record.age))
                })
                .min_by_key(|(_, age)| *age);
            let Some((name, _)) = oldest else { break };
            if let Some(pane) = self.panes.get_mut(&name) {
                self.bytes = self.bytes.saturating_sub(pane.bytes);
                pane.evict_oldest();
                self.bytes += pane.bytes;
                self.records -= 1;
            }
        }
    }

    pub fn pane(&self, name: &str) -> Option<&JobPane> {
        self.panes.get(name)
    }

    pub fn focused_job(&self) -> Option<&str> {
        self.focus.as_deref()
    }

    pub fn scroll(&mut self, delta: isize) {
        if let Some(pane) = self
            .focus
            .as_ref()
            .and_then(|name| self.panes.get_mut(name))
        {
            if pane.records.is_empty() {
                return;
            }

            let current = pane.anchor.unwrap_or(pane.records.len() - 1) as isize;
            pane.anchor =
                Some((current + delta).clamp(0, pane.records.len() as isize - 1) as usize);
            pane.following = false;
        }
    }

    pub fn resume(&mut self) {
        if let Some(pane) = self
            .focus
            .as_ref()
            .and_then(|name| self.panes.get_mut(name))
        {
            pane.following = true;
            pane.anchor = None;
        }
    }

    pub fn change_page(&mut self, delta: isize) {
        let active: Vec<&String> = self
            .order
            .iter()
            .filter(|name| self.panes.contains_key(*name))
            .collect();
        let capacity = self.capacity.max(1);
        let last = active.len().saturating_sub(1) / capacity;
        let page = (self.page as isize + delta).clamp(0, last as isize) as usize;
        if page == self.page {
            return;
        }

        self.page = page;
        self.focus = active.get(self.page * capacity).map(|name| (*name).clone());
        self.visible = active
            .into_iter()
            .skip(self.page * capacity)
            .take(capacity)
            .cloned()
            .collect();
    }

    pub fn cycle_focus(&mut self, backwards: bool) {
        if self.visible.is_empty() {
            return;
        }

        let index = self
            .visible
            .iter()
            .position(|name| Some(name) == self.focus.as_ref())
            .unwrap_or(0);
        let step = if backwards { self.visible.len() - 1 } else { 1 };
        self.focus = Some(self.visible[(index + step) % self.visible.len()].clone());
    }

    fn page_height(&self) -> isize {
        self.focus
            .as_ref()
            .and_then(|name| self.panes.get(name))
            .map_or(1, |pane| pane.height.max(1)) as isize
    }
}

/// Run the interactive dashboard or its plain terminal fallback until the runner finishes.
///
/// # Errors
///
/// Returns an error when terminal setup, rendering, or input fails.
pub fn run(
    jobs: &[Job],
    event_rx: &Receiver<RunEvent>,
    auth_rx: &Receiver<AuthRequest>,
    cancellation: &Cancellation,
    force_plain: bool,
) -> Result<Option<std::path::PathBuf>, String> {
    if force_plain || !io::stdout().is_terminal() || !io::stdin().is_terminal() {
        return plain_run(event_rx, auth_rx, cancellation);
    }
    let mut terminal = TerminalGuard::enter()?;
    let mut dashboard = Dashboard::new(jobs);
    let mut log_dir = None;
    let mut password: Option<(AuthRequest, Password)> = None;
    let mut disconnected = false;
    let mut last_draw = Instant::now();
    loop {
        disconnected |= collect_run_events(event_rx, &mut dashboard, &mut log_dir);
        if password.is_none()
            && let Ok(request) = auth_rx.try_recv()
            && request.is_active()
        {
            password = Some((request, Password::new()));
        }
        if password
            .as_ref()
            .is_some_and(|(request, _)| !request.is_active() || cancellation.is_cancelled())
            && let Some((request, _)) = password.take()
        {
            request.one_use_reply.respond(PasswordReply::Cancel);
        }
        if last_draw.elapsed() >= Duration::from_millis(33) {
            let prompt = password.as_ref().map(|(request, secret)| {
                (
                    request.registered_job.clone(),
                    request.sanitized_prompt.clone(),
                    secret.len(),
                )
            });
            terminal
                .terminal
                .draw(|frame| {
                    render(frame, &mut dashboard, jobs);
                    if let Some((job, text, length)) = &prompt {
                        render_password(frame, job, text, *length);
                    }
                })
                .map_err(|error| error.to_string())?;
            last_draw = Instant::now();
        }
        if disconnected
            && dashboard
                .panes
                .values()
                .all(|pane| pane.completion.is_none())
        {
            break;
        }
        if event::poll(Duration::from_millis(15)).map_err(|error| error.to_string())? {
            handle_terminal_event(
                &event::read().map_err(|error| error.to_string())?,
                &mut password,
                &mut dashboard,
                cancellation,
            )?;
        }
        if password.is_none()
            && let Ok(request) = auth_rx.try_recv()
            && request.is_active()
        {
            password = Some((request, Password::new()));
        }
    }
    terminal
        .terminal
        .draw(|frame| render(frame, &mut dashboard, jobs))
        .map_err(|error| error.to_string())?;
    drop(terminal);
    if let Some(request) = password.take() {
        request.0.one_use_reply.respond(PasswordReply::Cancel);
    }
    Ok(log_dir)
}

fn collect_run_events(
    event_rx: &Receiver<RunEvent>,
    dashboard: &mut Dashboard,
    log_dir: &mut Option<std::path::PathBuf>,
) -> bool {
    for _ in 0..256 {
        let event = match event_rx.try_recv() {
            Ok(event) => event,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => return true,
            Err(std::sync::mpsc::TryRecvError::Empty) => return false,
        };
        if let RunEvent::RunDirectory(path) = event {
            *log_dir = Some(path);
        } else {
            dashboard.apply_event(event);
        }
    }
    false
}

fn handle_terminal_event(
    input: &Event,
    password: &mut Option<(AuthRequest, Password)>,
    dashboard: &mut Dashboard,
    cancellation: &Cancellation,
) -> Result<(), String> {
    match input {
        Event::Key(key) => match password.take() {
            Some((request, secret)) => {
                handle_password_key(*key, request, secret, password, cancellation)?
            }
            None => handle_dashboard_key(*key, dashboard, cancellation),
        },
        Event::Mouse(mouse) if password.is_none() => match mouse.kind {
            MouseEventKind::ScrollUp => dashboard.scroll(-3),
            MouseEventKind::ScrollDown => dashboard.scroll(3),
            _ => {}
        },
        Event::Mouse(_)
        | Event::Resize(_, _)
        | Event::FocusGained
        | Event::FocusLost
        | Event::Paste(_) => {}
    }
    Ok(())
}

fn handle_password_key(
    key: crossterm::event::KeyEvent,
    request: AuthRequest,
    mut secret: Password,
    password: &mut Option<(AuthRequest, Password)>,
    cancellation: &Cancellation,
) -> Result<(), String> {
    match key.code {
        KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            request.one_use_reply.respond(PasswordReply::Cancel);
            cancellation.cancel();
        }
        KeyCode::Esc => request.one_use_reply.respond(PasswordReply::Cancel),
        KeyCode::Enter => request.one_use_reply.respond(PasswordReply::Submit(secret)),
        KeyCode::Backspace => {
            secret.backspace();
            *password = Some((request, secret));
        }
        KeyCode::Char(ch)
            if !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
        {
            let mut buffer = [0; 4];
            let encoded = ch.encode_utf8(&mut buffer);
            let append_failed = encoded
                .as_bytes()
                .iter()
                .any(|byte| secret.push(*byte).is_err());
            buffer.zeroize();
            if append_failed {
                request.one_use_reply.respond(PasswordReply::Cancel);
                cancellation.cancel();
                return Err("password exceeded the supported length".to_owned());
            }
            *password = Some((request, secret));
        }
        _ => *password = Some((request, secret)),
    }
    Ok(())
}

fn handle_dashboard_key(
    key: crossterm::event::KeyEvent,
    dashboard: &mut Dashboard,
    cancellation: &Cancellation,
) {
    match key.code {
        KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            cancellation.cancel()
        }
        KeyCode::Up => dashboard.scroll(-1),
        KeyCode::Down => dashboard.scroll(1),
        KeyCode::PageUp => dashboard.scroll(-dashboard.page_height()),
        KeyCode::PageDown => dashboard.scroll(dashboard.page_height()),
        KeyCode::End => dashboard.resume(),
        KeyCode::Tab => dashboard.cycle_focus(false),
        KeyCode::BackTab => dashboard.cycle_focus(true),
        KeyCode::Char('[') => dashboard.change_page(-1),
        KeyCode::Char(']') => dashboard.change_page(1),
        _ => {}
    }
}

fn plain_run(
    event_rx: &Receiver<RunEvent>,
    auth_rx: &Receiver<AuthRequest>,
    cancellation: &Cancellation,
) -> Result<Option<std::path::PathBuf>, String> {
    let mut prompt = PlainPrompt::new();
    let mut log_dir = None;
    let mut filters: HashMap<String, OutputParser> = HashMap::new();
    loop {
        while let Ok(request) = auth_rx.try_recv() {
            if io::stdin().is_terminal() {
                prompt.respond(request, cancellation);
            } else {
                request.one_use_reply.respond(PasswordReply::Cancel);
                eprintln!("sup: interactive password dialog unavailable without a terminal");
            }
        }
        match event_rx.recv_timeout(Duration::from_millis(20)) {
            Ok(RunEvent::RunDirectory(path)) => log_dir = Some(path),
            Ok(RunEvent::Started(name)) => println!("Running {name}"),
            Ok(RunEvent::Output { job, text }) => {
                let text = filters.entry(job.clone()).or_default().clean(&text);
                print!("[{job}] {}", text);
            }
            Ok(RunEvent::Finished(result)) => {
                filters.remove(&result.job.name);
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
    Ok(log_dir)
}

struct TerminalGuard {
    terminal: Terminal<CrosstermBackend<std::io::Stdout>>,
}

impl TerminalGuard {
    fn enter() -> Result<Self, String> {
        crossterm::terminal::enable_raw_mode().map_err(|error| error.to_string())?;
        let mut stdout = std::io::stdout();
        if let Err(error) = execute!(
            stdout,
            crossterm::terminal::EnterAlternateScreen,
            crossterm::event::EnableMouseCapture,
            crossterm::cursor::Hide
        ) {
            if let Err(cleanup_error) = restore_screen(&mut stdout) {
                eprintln!("sup: terminal cleanup failed: {cleanup_error}");
            }
            if let Err(cleanup_error) = crossterm::terminal::disable_raw_mode() {
                eprintln!("sup: raw mode cleanup failed: {cleanup_error}");
            }
            return Err(error.to_string());
        }
        let backend = CrosstermBackend::new(stdout);
        match Terminal::new(backend) {
            Ok(terminal) => Ok(Self { terminal }),
            Err(error) => {
                let mut stdout = std::io::stdout();
                if let Err(cleanup_error) = restore_screen(&mut stdout) {
                    eprintln!("sup: terminal cleanup failed: {cleanup_error}");
                }
                if let Err(cleanup_error) = crossterm::terminal::disable_raw_mode() {
                    eprintln!("sup: raw mode cleanup failed: {cleanup_error}");
                }
                Err(error.to_string())
            }
        }
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        if let Err(error) = restore_screen(self.terminal.backend_mut()) {
            eprintln!("sup: terminal cleanup failed: {error}");
        }
        if let Err(error) = crossterm::terminal::disable_raw_mode() {
            eprintln!("sup: raw mode cleanup failed: {error}");
        }
        if let Err(error) = self.terminal.show_cursor() {
            eprintln!("sup: cursor cleanup failed: {error}");
        }
    }
}

fn restore_screen(output: &mut impl Write) -> io::Result<()> {
    let mut first_error = None;
    if let Err(error) = execute!(output, crossterm::event::DisableMouseCapture) {
        first_error = Some(error);
    }
    if let Err(error) = execute!(output, crossterm::cursor::Show)
        && first_error.is_none()
    {
        first_error = Some(error);
    }
    if let Err(error) = execute!(output, crossterm::terminal::LeaveAlternateScreen)
        && first_error.is_none()
    {
        first_error = Some(error);
    }
    first_error.map_or(Ok(()), Err)
}

#[cfg(test)]
mod tests;
