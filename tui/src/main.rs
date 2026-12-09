//! A terminal view of FreeOrbit sessions.
//!
//! It is a *reader* with two write actions, and nothing else: it never starts a session
//! itself except by running `orbitd run --session <id>`, never touches a transcript, and
//! opens no ports. The runtime stays a single binary with no listener; this is a separate
//! program that reads the sessions directory (a mounted volume works fine).
//!
//! Why not just read the transcript: a person needs to *speak*. The transcript is the
//! model's write surface (the guest reads it at the top of a turn and writes it back), so
//! the human writes `inbox.jsonl` instead, and `<session>/stop` to interrupt a command.

use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen};
use crossterm::execute;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph, Wrap};
use ratatui::{Frame, Terminal};

/// How often the view refreshes. Sessions are files, so this is a stat + read.
const TICK: Duration = Duration::from_millis(250);

#[derive(Clone)]
struct Session {
    id: String,
    status: String,
    turns: u64,
    cost: f64,
    task: String,
    started: String,
    dir: PathBuf,
    running: bool,
}

impl Session {
    fn inbox(&self) -> PathBuf {
        self.dir.join("inbox.jsonl")
    }
    fn stop(&self) -> PathBuf {
        self.dir.join("stop")
    }
}

fn home() -> PathBuf {
    // --home wins, then the environment, then the working directory's default.
    let args: Vec<String> = std::env::args().collect();
    if let Some(i) = args.iter().position(|a| a == "--home") {
        if let Some(path) = args.get(i + 1) {
            return PathBuf::from(path);
        }
    }
    std::env::var_os("ORBIT_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(".orbit"))
}

fn sessions_root() -> PathBuf {
    home().join("sessions")
}

/// A lock file is held for the length of a run, so its presence means "live".
fn is_running(dir: &Path) -> bool {
    let lock = dir.join(".lock");
    if !lock.exists() {
        return false;
    }
    // The file survives the run; the kernel lock does not. Ask the kernel with LOCK_NB:
    // success means nobody is holding it (so the session is idle), failure means it is live.
    // Closing the file releases whatever we took.
    const LOCK_EX: i32 = 2;
    const LOCK_NB: i32 = 4;
    match std::fs::File::open(&lock) {
        Ok(file) => {
            use std::os::unix::io::AsRawFd;
            let rc = unsafe { libc_flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) };
            rc != 0
        }
        Err(_) => false,
    }
}

extern "C" {
    #[link_name = "flock"]
    fn libc_flock(fd: i32, operation: i32) -> i32;
}

fn read_sessions() -> Vec<Session> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(sessions_root()) else {
        return out;
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(dir.join("meta.json")) else {
            continue;
        };
        let v: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
        let id = v["session"].as_str().unwrap_or("").to_string();
        if id.is_empty() {
            continue;
        }
        out.push(Session {
            running: is_running(&dir),
            status: v["status"].as_str().unwrap_or("unknown").to_string(),
            turns: v["turns"].as_u64().unwrap_or(0),
            cost: v["cost_usd"].as_f64().unwrap_or(0.0),
            task: v["task"].as_str().unwrap_or("").to_string(),
            started: v["started"].as_str().unwrap_or("").to_string(),
            id,
            dir,
        });
    }
    out.sort_by(|a, b| b.started.cmp(&a.started));
    out
}

/// The transcript as lines to show. Cached by (len, mtime) so a big transcript is not
/// re-parsed on every tick.
#[derive(Default)]
struct TranscriptCache {
    key: (u64, u64),
    lines: Vec<Line<'static>>,
}

fn transcript_lines(session: &Session, cache: &mut TranscriptCache) -> Vec<Line<'static>> {
    let path = session.dir.join("transcript.json");
    let Ok(meta) = std::fs::metadata(&path) else {
        return vec![Line::from("(no transcript yet)")];
    };
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let key = (meta.len(), mtime);
    if cache.key == key {
        return cache.lines.clone();
    }
    let Ok(text) = std::fs::read_to_string(&path) else {
        return vec![Line::from("(transcript unreadable)")];
    };
    let parsed: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
    let mut lines: Vec<Line<'static>> = Vec::new();
    for msg in parsed.as_array().cloned().unwrap_or_default() {
        let role = msg["role"].as_str().unwrap_or("?").to_string();
        let content = msg["content"].as_str().unwrap_or("").to_string();
        let (label, colour) = match role.as_str() {
            "system" => ("system", Color::DarkGray),
            "assistant" => ("model", Color::Cyan),
            "user" if content.starts_with("[human]") => ("human", Color::Yellow),
            "user" if content.starts_with("[turn ") => ("status", Color::DarkGray),
            "user" => ("tool", Color::Green),
            _ => ("?", Color::White),
        };
        lines.push(Line::from(vec![Span::styled(
            format!("{label:>7} "),
            Style::default().fg(colour).add_modifier(Modifier::BOLD),
        )]));
        for row in content.lines() {
            let text: String = row.chars().take(2000).collect();
            lines.push(Line::from(format!("        {text}")));
        }
        lines.push(Line::from(""));
    }
    if lines.is_empty() {
        lines.push(Line::from("(empty transcript)"));
    }
    cache.key = key;
    cache.lines = lines.clone();
    lines
}

fn orbitd_binary() -> PathBuf {
    std::env::var_os("ORBITD")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("orbitd"))
}

struct App {
    sessions: Vec<Session>,
    selected: usize,
    list_state: ListState,
    input: String,
    status: String,
    cache: TranscriptCache,
    child: Option<Child>,
    scroll: u16,
    last_scan: Instant,
}

impl App {
    fn new() -> Self {
        let mut list_state = ListState::default();
        list_state.select(Some(0));
        Self {
            sessions: Vec::new(),
            selected: 0,
            list_state,
            input: String::new(),
            status: "↑↓ select · Enter send · Esc stop command · Tab scroll · q quit".to_string(),
            cache: TranscriptCache::default(),
            child: None,
            scroll: 0,
            last_scan: Instant::now() - TICK,
        }
    }

    fn refresh(&mut self) {
        if self.last_scan.elapsed() < TICK {
            return;
        }
        self.last_scan = Instant::now();
        let before = self.sessions.get(self.selected).map(|s| s.id.clone());
        self.sessions = read_sessions();
        self.selected = self
            .sessions
            .iter()
            .position(|s| Some(s.id.clone()) == before)
            .unwrap_or(0);
        self.list_state.select(if self.sessions.is_empty() {
            None
        } else {
            Some(self.selected)
        });
    }

    fn current(&self) -> Option<&Session> {
        self.sessions.get(self.selected)
    }

    /// Send what is typed: to the inbox if the session is live, otherwise start a run that
    /// continues it. The TUI never writes the transcript.
    fn send(&mut self) {
        let text = self.input.trim().to_string();
        if text.is_empty() {
            return;
        }
        let Some(session) = self.current().cloned() else {
            self.status = "no session selected".into();
            return;
        };
        if session.running {
            use std::io::Write;
            let line = format!("{text}\n");
            match std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(session.inbox())
            {
                Ok(mut f) => match f.write_all(line.as_bytes()) {
                    Ok(()) => {
                        self.status = format!("sent to {} (it will read it next turn)", session.id);
                        self.input.clear();
                    }
                    Err(e) => self.status = format!("could not write the inbox: {e}"),
                },
                Err(e) => self.status = format!("could not open the inbox: {e}"),
            }
            return;
        }
        // Idle: continue the session the same way the CLI would.
        match Command::new(orbitd_binary())
            .arg("run")
            .arg("--session")
            .arg(&session.id)
            .arg(&text)
            .env("ORBIT_HOME", home())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => {
                self.child = Some(child);
                self.status = format!("started a run for {}", session.id);
                self.input.clear();
            }
            Err(e) => self.status = format!("could not start orbitd: {e}"),
        }
    }

    fn stop(&mut self) {
        let Some(session) = self.current().cloned() else {
            return;
        };
        if std::fs::write(session.stop(), b"stop\n").is_ok() {
            self.status = format!("asked {} to stop its command", session.id);
        } else {
            self.status = "could not write the stop file".into();
        }
    }

    fn next(&mut self) {
        if self.sessions.is_empty() {
            return;
        }
        self.selected = (self.selected + 1) % self.sessions.len();
        self.list_state.select(Some(self.selected));
        self.scroll = 0;
    }

    fn previous(&mut self) {
        if self.sessions.is_empty() {
            return;
        }
        self.selected = if self.selected == 0 {
            self.sessions.len() - 1
        } else {
            self.selected - 1
        };
        self.list_state.select(Some(self.selected));
        self.scroll = 0;
    }
}

fn draw(f: &mut Frame, app: &mut App) {
    let outer = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(6),
            Constraint::Length(3),
            Constraint::Length(1),
        ])
        .split(f.area());
    let body = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Length(32), Constraint::Min(20)])
        .split(outer[0]);

    let items: Vec<ListItem> = app
        .sessions
        .iter()
        .map(|s| {
            let mark = if s.running { "▶" } else { " " };
            let line = format!(
                "{mark} {:<16} {:<8} {:>3}t ${:.4}",
                truncate(&s.id, 16),
                truncate(&s.status, 8),
                s.turns,
                s.cost
            );
            let style = if s.running {
                Style::default().fg(Color::Yellow)
            } else {
                Style::default()
            };
            ListItem::new(line).style(style)
        })
        .collect();
    let list = List::new(items)
        .block(Block::default().borders(Borders::ALL).title(" sessions "))
        .highlight_style(Style::default().add_modifier(Modifier::REVERSED));
    f.render_stateful_widget(list, body[0], &mut app.list_state);

    let (title, text) = match app.current().cloned() {
        Some(session) => {
            let header = format!(
                "{} · {} · {} turns · ${:.4}\n{}",
                session.id, session.status, session.turns, session.cost, session.task
            );
            let mut lines = vec![
                Line::from(Span::styled(header, Style::default().fg(Color::Gray))),
                Line::from(""),
            ];
            lines.extend(transcript_lines(&session, &mut app.cache));
            (" transcript ", Text::from(lines))
        }
        None => (
            " transcript ",
            Text::from("no sessions under the sessions root"),
        ),
    };
    let pane = Paragraph::new(text)
        .block(Block::default().borders(Borders::ALL).title(title))
        .wrap(Wrap { trim: false })
        .scroll((app.scroll, 0));
    f.render_widget(pane, body[1]);

    let input = Paragraph::new(app.input.as_str())
        .block(Block::default().borders(Borders::ALL).title(" say something "));
    f.render_widget(input, outer[1]);
    if let Some(pos) = f.area().width.checked_sub(0) {
        let _ = pos;
    }
    let hint = Paragraph::new(app.status.as_str()).style(Style::default().fg(Color::DarkGray));
    f.render_widget(hint, outer[2]);
}

fn truncate(s: &str, width: usize) -> String {
    if s.chars().count() <= width {
        s.to_string()
    } else {
        s.chars().take(width.saturating_sub(1)).collect::<String>() + "…"
    }
}

/// Own the terminal for the duration of the UI, and give it back on every exit path.
struct Tui;

impl Tui {
    fn enter() -> Result<Self> {
        enable_raw_mode()?;
        let mut out = io::stdout();
        execute!(out, EnterAlternateScreen)?;
        Ok(Self)
    }
}

impl Drop for Tui {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
    }
}

fn run_ui() -> Result<()> {
    let _guard = Tui::enter()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    let mut app = App::new();
    loop {
        app.refresh();
        if let Some(child) = app.child.as_mut() {
            if let Ok(Some(_)) = child.try_wait() {
                app.child = None;
                app.status = "the run finished".into();
            }
        }
        terminal.draw(|f| draw(f, &mut app))?;
        if event::poll(TICK)? {
            if let Event::Key(key) = event::read()? {
                if key.kind != KeyEventKind::Press {
                    continue;
                }
                match key.code {
                    KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => break,
                    KeyCode::Char('q') => break,
                    KeyCode::Enter => app.send(),
                    KeyCode::Esc => app.stop(),
                    KeyCode::Up => app.previous(),
                    KeyCode::Down => app.next(),
                    KeyCode::Tab => app.scroll = app.scroll.saturating_add(5),
                    KeyCode::BackTab => app.scroll = app.scroll.saturating_sub(5),
                    KeyCode::Backspace => {
                        app.input.pop();
                    }
                    KeyCode::Char(c) => app.input.push(c),
                    _ => {}
                }
            }
        }
    }
    Ok(())
}

fn main() -> Result<()> {
    let root = sessions_root();
    if !root.is_dir() {
        eprintln!(
            "no sessions at {} (set ORBIT_HOME, or run orbitd first)",
            root.display()
        );
        std::process::exit(1);
    }
    let mut terminal_guard = None;
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        terminal_guard = Some(());
        run_ui()
    }));
    match result {
        Ok(r) => r,
        Err(_) => {
            // The Tui guard's Drop already restored the terminal.
            let _ = &terminal_guard;
            Err(anyhow::anyhow!("the UI panicked"))
        }
    }
    .context("orbitd-tui")
}

#[allow(dead_code)]
fn unused(_: &Rect) {}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;

    /// `ORBIT_HOME` is process-global, so these tests take turns and each gets its own tree;
    /// otherwise one test's cleanup removes the directory another is still reading.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn fixture(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("orbitd-tui-test-{}-{}", std::process::id(), tag));
        let _ = std::fs::remove_dir_all(&root);
        let s = root.join("sessions/demo");
        std::fs::create_dir_all(&s).unwrap();
        std::fs::write(
            s.join("meta.json"),
            r#"{"session":"demo","status":"running","turns":3,"cost_usd":0.0021,
                "task":"tidy the build","started":"2026-12-10T00:00:00Z"}"#,
        )
        .unwrap();
        std::fs::write(
            s.join("transcript.json"),
            r#"[{"role":"system","content":"you are an agent"},
                {"role":"assistant","content":"{\"action\":\"exec\"}"},
                {"role":"user","content":"[human] use make -j4"},
                {"role":"user","content":"[turn 1 | 3 msgs | ctx 120/128.0k]"}]"#,
        )
        .unwrap();
        root
    }

    fn rendered(app: &mut App) -> String {
        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
        terminal.draw(|f| draw(f, app)).unwrap();
        terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect()
    }

    #[test]
    fn it_lists_sessions_and_shows_the_transcript() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = fixture("list");
        std::env::set_var("ORBIT_HOME", &root);
        let mut app = App::new();
        app.refresh();
        assert_eq!(app.sessions.len(), 1, "the fixture session should be listed");

        let screen = rendered(&mut app);
        assert!(screen.contains("demo"), "the session id is not on screen");
        assert!(screen.contains("tidy the build"), "the task is not on screen");
        assert!(screen.contains("use make -j4"), "the human turn is not shown");
        assert!(screen.contains("say something"), "there is no input line");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn typing_shows_in_the_input_line() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = fixture("typing");
        std::env::set_var("ORBIT_HOME", &root);
        let mut app = App::new();
        app.refresh();
        app.input.push_str("switch to ninja");
        let screen = rendered(&mut app);
        assert!(screen.contains("switch to ninja"), "typed text is not visible");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn sending_to_an_idle_session_starts_a_run_not_a_transcript_write() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = fixture("idle");
        std::env::set_var("ORBIT_HOME", &root);
        std::env::set_var("ORBITD", "/nonexistent/orbitd");
        let mut app = App::new();
        app.refresh();
        // Mark it idle and send: the TUI must not touch the transcript, and a missing
        // binary must be reported rather than silently dropped.
        app.sessions[0].running = false;
        app.input.push_str("hello");
        app.send();
        assert!(
            app.status.contains("could not start"),
            "a missing orbitd should be reported, got: {}",
            app.status
        );
        let transcript = root.join("sessions/demo/transcript.json");
        let after = std::fs::read_to_string(&transcript).unwrap();
        assert!(after.contains("use make -j4"), "the transcript was rewritten");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn sending_to_a_live_session_goes_to_the_inbox() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = fixture("live");
        std::env::set_var("ORBIT_HOME", &root);
        let mut app = App::new();
        app.refresh();
        app.sessions[0].running = true;
        app.input.push_str("stop using jq");
        app.send();
        let inbox = std::fs::read_to_string(root.join("sessions/demo/inbox.jsonl")).unwrap();
        assert_eq!(inbox.trim(), "stop using jq", "the message did not reach the inbox");
        let _ = std::fs::remove_dir_all(&root);
    }
}
