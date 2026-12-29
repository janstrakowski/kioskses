use std::io::{self, Stdout};
use std::time::{Duration, Instant};

use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEventKind, KeyModifiers,
    MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Terminal;

use crate::ansi::parse_ansi_line;
use crate::log_reader::{LogReader, StreamKind};
use crate::protocol::send_request;
use crate::session::{
    manager_socket_path, parse_session_state, SessionMode, SessionPaths, SessionState,
};

struct TerminalGuard {
    terminal: Terminal<CrosstermBackend<Stdout>>,
}

impl TerminalGuard {
    fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        if let Err(e) = execute!(stdout, EnterAlternateScreen, EnableMouseCapture) {
            let _ = disable_raw_mode();
            return Err(e);
        }
        let backend = CrosstermBackend::new(stdout);
        let mut terminal = match Terminal::new(backend) {
            Ok(t) => t,
            Err(e) => {
                let _ = disable_raw_mode();
                let _ = execute!(io::stdout(), LeaveAlternateScreen, DisableMouseCapture);
                return Err(e);
            }
        };
        let _ = terminal.clear();
        Ok(Self { terminal })
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen, DisableMouseCapture);
        let _ = self.terminal.show_cursor();
    }
}

struct App {
    name: String,
    sock: std::path::PathBuf,
    reader: LogReader,
    /// Number of lines scrolled up from the bottom (0 = pinned to live tail).
    scroll_from_bottom: usize,
    input: String,
    /// Cursor position in bytes (always on a UTF-8 char boundary).
    cursor: usize,
    history: Vec<String>,
    history_idx: Option<usize>,
    status_msg: Option<(String, Instant)>,
    daemon_running: bool,
    session_state: SessionState,
    last_status_check: Instant,
    viewport_height: usize,
    should_quit: bool,
}

impl App {
    fn new(name: String, paths: SessionPaths, viewport_height: usize) -> io::Result<Self> {
        let mut reader = LogReader::open(paths)?;
        let initial_lines = viewport_height.saturating_mul(2).max(100);
        reader.load_tail(initial_lines)?;
        let sock = manager_socket_path();
        let (daemon_running, session_state) = match send_request(&sock, "status", &[&name]) {
            Ok(Ok(body)) => (true, parse_session_state(&body)),
            _ => (false, SessionState::default()),
        };

        Ok(Self {
            name,
            sock,
            reader,
            scroll_from_bottom: 0,
            input: String::new(),
            cursor: 0,
            history: Vec::new(),
            history_idx: None,
            status_msg: None,
            daemon_running,
            session_state,
            last_status_check: Instant::now(),
            viewport_height,
            should_quit: false,
        })
    }

    fn set_status(&mut self, msg: String) {
        self.status_msg = Some((msg, Instant::now() + Duration::from_secs(4)));
    }

    fn max_scroll(&self) -> usize {
        self.reader.lines.len().saturating_sub(self.viewport_height)
    }

    fn scroll_up(&mut self, delta: usize) {
        let target = self.scroll_from_bottom.saturating_add(delta);
        if target > self.max_scroll() && self.reader.has_more_before() {
            let batch = self.viewport_height.saturating_mul(2).max(100);
            let _ = self.reader.load_more_before(batch);
        }
        self.scroll_from_bottom = target.min(self.max_scroll());
    }

    fn scroll_down(&mut self, delta: usize) {
        self.scroll_from_bottom = self.scroll_from_bottom.saturating_sub(delta);
    }

    fn submit_input(&mut self) {
        let line = std::mem::take(&mut self.input);
        self.cursor = 0;
        self.history_idx = None;

        if !line.is_empty() {
            if self.history.last().map(String::as_str) != Some(line.as_str()) {
                self.history.push(line.clone());
            }
        }

        match send_request(&self.sock, "send", &[&self.name, &line]) {
            Ok(Ok(_)) => {
                self.scroll_from_bottom = 0;
            }
            Ok(Err(msg)) => {
                self.set_status(format!("error: {msg}"));
            }
            Err(e) => {
                self.set_status(format!("send error: {e}"));
            }
        }
    }

    fn handle_key(&mut self, code: KeyCode, modifiers: KeyModifiers) {
        if modifiers.contains(KeyModifiers::CONTROL) {
            match code {
                KeyCode::Char('c') => {
                    self.should_quit = true;
                    return;
                }
                KeyCode::Char('d') => {
                    if self.session_state.mode == SessionMode::Countdown {
                        match send_request(&self.sock, "cancel", &[&self.name]) {
                            Ok(Ok(_)) => {}
                            Ok(Err(msg)) => self.set_status(format!("cancel error: {msg}")),
                            Err(e) => self.set_status(format!("cancel error: {e}")),
                        }
                    } else {
                        self.should_quit = true;
                    }
                    return;
                }
                KeyCode::Char('u') => {
                    self.input.clear();
                    self.cursor = 0;
                    return;
                }
                KeyCode::Char('a') => {
                    self.cursor = 0;
                    return;
                }
                KeyCode::Char('e') => {
                    self.cursor = self.input.len();
                    return;
                }
                KeyCode::Char('w') => {
                    let trimmed = self.input[..self.cursor].trim_end();
                    let new_pos = trimmed
                        .rfind(char::is_whitespace)
                        .map(|i| i + 1)
                        .unwrap_or(0);
                    self.input.drain(new_pos..self.cursor);
                    self.cursor = new_pos;
                    return;
                }
                _ => {}
            }
        }

        match code {
            KeyCode::Esc => self.should_quit = true,
            KeyCode::Enter => self.submit_input(),
            KeyCode::PageUp => self.scroll_up(self.viewport_height.saturating_sub(2).max(1)),
            KeyCode::PageDown => self.scroll_down(self.viewport_height.saturating_sub(2).max(1)),
            KeyCode::End if modifiers.contains(KeyModifiers::CONTROL) => {
                self.scroll_from_bottom = 0;
            }
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.input.len(),
            KeyCode::Left => {
                if self.cursor > 0 {
                    let mut i = self.cursor - 1;
                    while !self.input.is_char_boundary(i) {
                        i -= 1;
                    }
                    self.cursor = i;
                }
            }
            KeyCode::Right => {
                if self.cursor < self.input.len() {
                    let mut i = self.cursor + 1;
                    while !self.input.is_char_boundary(i) {
                        i += 1;
                    }
                    self.cursor = i;
                }
            }
            KeyCode::Backspace => {
                if self.cursor > 0 {
                    let mut start = self.cursor - 1;
                    while !self.input.is_char_boundary(start) {
                        start -= 1;
                    }
                    self.input.drain(start..self.cursor);
                    self.cursor = start;
                }
            }
            KeyCode::Delete => {
                if self.cursor < self.input.len() {
                    let mut end = self.cursor + 1;
                    while !self.input.is_char_boundary(end) {
                        end += 1;
                    }
                    self.input.drain(self.cursor..end);
                }
            }
            KeyCode::Up => {
                if !self.history.is_empty() {
                    let next_idx = match self.history_idx {
                        None => self.history.len() - 1,
                        Some(0) => 0,
                        Some(i) => i - 1,
                    };
                    self.history_idx = Some(next_idx);
                    self.input = self.history[next_idx].clone();
                    self.cursor = self.input.len();
                }
            }
            KeyCode::Down => {
                if let Some(i) = self.history_idx {
                    if i + 1 < self.history.len() {
                        let next_idx = i + 1;
                        self.history_idx = Some(next_idx);
                        self.input = self.history[next_idx].clone();
                        self.cursor = self.input.len();
                    } else {
                        self.history_idx = None;
                        self.input.clear();
                        self.cursor = 0;
                    }
                }
            }
            KeyCode::Char(c) => {
                self.input.insert(self.cursor, c);
                self.cursor += c.len_utf8();
            }
            _ => {}
        }
    }

    fn tick(&mut self) {
        let prev_len = self.reader.lines.len();
        if let Ok(true) = self.reader.poll_new() {
            let new_len = self.reader.lines.len();
            if self.scroll_from_bottom > 0 && new_len > prev_len {
                // Keep the user's current view steady when scrolled up.
                self.scroll_from_bottom = self
                    .scroll_from_bottom
                    .saturating_add(new_len - prev_len);
            }
        }

        if self.last_status_check.elapsed() >= Duration::from_millis(100) {
            match send_request(&self.sock, "status", &[&self.name]) {
                Ok(Ok(body)) => {
                    self.daemon_running = true;
                    self.session_state = parse_session_state(&body);
                }
                _ => {
                    self.daemon_running = false;
                }
            }
            self.last_status_check = Instant::now();
        }

        if let Some((_, expires)) = &self.status_msg {
            if Instant::now() >= *expires {
                self.status_msg = None;
            }
        }
    }

    fn render_lines(&self, height: usize) -> Vec<Line<'static>> {
        let total = self.reader.lines.len();
        let end = total.saturating_sub(self.scroll_from_bottom);
        let start = end.saturating_sub(height);

        let mut out = Vec::with_capacity(height);
        for log_line in &self.reader.lines[start..end] {
            let (gutter, default_style) = match log_line.stream {
                StreamKind::Stdout => (
                    Span::raw(" "),
                    Style::default(),
                ),
                StreamKind::Stderr => (
                    Span::styled("▏", Style::default().fg(Color::Red)),
                    Style::default().fg(Color::LightRed),
                ),
            };
            let mut parsed = parse_ansi_line(&log_line.text, default_style);
            parsed.spans.insert(0, gutter);
            out.push(parsed);
        }

        out
    }
}

pub fn run_tui(name: &str) -> io::Result<()> {
    let sock = manager_socket_path();
    let dir_str = match send_request(&sock, "paths", &[name])? {
        Ok(s) => s,
        Err(msg) => return Err(io::Error::new(io::ErrorKind::PermissionDenied, msg)),
    };
    let paths = SessionPaths::new(dir_str);

    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen, DisableMouseCapture);
        prev_hook(info);
    }));

    let mut guard = TerminalGuard::enter()?;
    let terminal = &mut guard.terminal;
    let size = terminal.size()?;
    let initial_height = size.height.saturating_sub(2).max(1) as usize;

    let mut app = App::new(name.to_string(), paths, initial_height)?;

    loop {
        app.tick();

        terminal.draw(|frame| {
            let chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Min(1),
                    Constraint::Length(1),
                    Constraint::Length(1),
                ])
                .split(frame.area());

            app.viewport_height = chunks[0].height as usize;

            let visible = app.render_lines(app.viewport_height);
            let output_widget = Paragraph::new(visible);
            frame.render_widget(output_widget, chunks[0]);

            // Status bar
            let state_badge = if !app.daemon_running {
                Span::styled(
                    " EXITED ",
                    Style::default()
                        .fg(Color::White)
                        .bg(Color::Red)
                        .add_modifier(Modifier::BOLD),
                )
            } else {
                match app.session_state.mode {
                    SessionMode::Idle => Span::styled(
                        " BIOS ",
                        Style::default()
                            .fg(Color::White)
                            .bg(Color::Blue)
                            .add_modifier(Modifier::BOLD),
                    ),
                    SessionMode::Running => Span::styled(
                        " RUNNING ",
                        Style::default()
                            .fg(Color::Black)
                            .bg(Color::Green)
                            .add_modifier(Modifier::BOLD),
                    ),
                    SessionMode::Countdown => {
                        let rem_ms = app.session_state.countdown_remaining_ms;
                        let attempt = app.session_state.retries_used + 1;
                        let total = app.session_state.retry_times;
                        Span::styled(
                            format!(" RETRY {:.1}s ({attempt}/{total}) ", rem_ms as f64 / 1000.0),
                            Style::default()
                                .fg(Color::Black)
                                .bg(Color::Yellow)
                                .add_modifier(Modifier::BOLD),
                        )
                    }
                }
            };

            let scroll_label = if app.scroll_from_bottom == 0 {
                "LIVE".to_string()
            } else {
                format!("SCROLL -{}", app.scroll_from_bottom)
            };

            let hint = if app.daemon_running && app.session_state.mode == SessionMode::Countdown {
                "Ctrl-D: cancel retry  Wheel/PgUp/PgDn: scroll  Esc/Ctrl-C: detach"
            } else {
                "Wheel/PgUp/PgDn: scroll  Enter: send  Esc/Ctrl-C: detach"
            };

            let status_text = if let Some((msg, _)) = &app.status_msg {
                Line::from(vec![
                    state_badge,
                    Span::raw(" "),
                    Span::styled(msg.clone(), Style::default().fg(Color::Yellow)),
                ])
            } else {
                Line::from(vec![
                    state_badge,
                    Span::raw(format!(" {}  [{}]  ", app.name, scroll_label)),
                    Span::styled(hint, Style::default().fg(Color::DarkGray)),
                ])
            };

            let status_bar = Paragraph::new(status_text)
                .style(Style::default().bg(Color::Rgb(30, 30, 36)).fg(Color::Gray));
            frame.render_widget(status_bar, chunks[1]);

            // Input line
            let (prompt_str, prompt_color) = if app.daemon_running
                && app.session_state.mode == SessionMode::Running
            {
                ("> ", Color::Cyan)
            } else {
                ("bios> ", Color::Blue)
            };
            let prompt = Span::styled(
                prompt_str,
                Style::default()
                    .fg(prompt_color)
                    .add_modifier(Modifier::BOLD),
            );
            let input_line = Line::from(vec![prompt, Span::raw(app.input.clone())]);
            let input_widget = Paragraph::new(input_line);
            frame.render_widget(input_widget, chunks[2]);

            // Place cursor inside the input line.
            let cursor_cols = app.input[..app.cursor].chars().count() as u16;
            let cursor_x = chunks[2].x + prompt_str.len() as u16 + cursor_cols;
            if cursor_x < chunks[2].x + chunks[2].width {
                frame.set_cursor_position((cursor_x, chunks[2].y));
            }
        })?;

        if app.should_quit {
            break;
        }

        if event::poll(Duration::from_millis(50))? {
            match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    app.handle_key(key.code, key.modifiers);
                }
                Event::Mouse(mouse) => match mouse.kind {
                    MouseEventKind::ScrollUp => app.scroll_up(3),
                    MouseEventKind::ScrollDown => app.scroll_down(3),
                    _ => {}
                },
                _ => {}
            }
        }
    }

    Ok(())
}
