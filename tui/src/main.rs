//! A terminal view of FreeOrbit sessions.
//!
//! It is a *reader* with two write actions, and nothing else: it never starts a session
//! itself except by running `orbitd run --session <id>`, never touches a transcript, and
//! opens no ports. The runtime stays a single binary with no listener; this is a separate
//! program that reads the sessions directory (a mounted volume works fine).
//!
//! Reading lives in the `orbit-session` crate, which the console API uses too: meta.json,
//! the transcript and the task ledger have exactly one parser. The two writes are the same
//! two the crate exposes — append one line to the human's inbox, or touch `stop` — because
//! the transcript is the model's write surface (the guest reads it at the top of a turn and
//! writes it back), so a person speaks through `human/inbox.jsonl` instead.

use std::io;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use orbit_session::{EventKind, Session, SessionInfo, TimelineCache};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph, Wrap};
use ratatui::{Frame, Terminal};

/// How often the view refreshes. Sessions are files, so this is a stat + read.
const TICK: Duration = Duration::from_millis(250);

fn home() -> PathBuf {
    // --home wins, then the environment, then the working directory's default.
    let args: Vec<String> = std::env::args().collect();
    if let Some(i) = args.iter().position(|a| a == "--home") {
        if let Some(path) = args.get(i + 1) {
            return PathBuf::from(path);
        }
    }
    orbit_session::default_home()
}

fn sessions_root() -> PathBuf {
    home().join("sessions")
}

fn orbitd_binary() -> PathBuf {
    std::env::var_os("ORBITD")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("orbitd"))
}

/// The timeline as lines to show. The shared crate caches by the sources' (len, mtime), so
/// a big transcript is not re-parsed on every tick.
fn timeline_lines(session: &Session, cache: &mut TimelineCache) -> Vec<Line<'static>> {
    let events = cache.events(session);
    if events.is_empty() {
        return vec![Line::from("(no transcript yet)")];
    }
    let mut lines: Vec<Line<'static>> = Vec::new();
    for event in events {
        let (label, colour) = match event.kind {
            EventKind::System => ("system", Color::DarkGray),
            EventKind::Model => ("model", Color::Cyan),
            EventKind::Human => ("human", Color::Yellow),
            EventKind::Status => ("status", Color::DarkGray),
            EventKind::Tool => ("tool", Color::Green),
            EventKind::Task => ("task", Color::Magenta),
            EventKind::Done => ("done", Color::LightGreen),
            EventKind::Unknown => ("?", Color::White),
        };
        lines.push(Line::from(vec![Span::styled(
            format!("{label:>7} "),
            Style::default().fg(colour).add_modifier(Modifier::BOLD),
        )]));
        for row in event.detail.lines() {
            let text: String = row.chars().take(2000).collect();
            lines.push(Line::from(format!("        {text}")));
        }
        lines.push(Line::from(""));
    }
    lines
}

struct App {
    sessions: Vec<SessionInfo>,
    selected: usize,
    list_state: ListState,
    input: String,
    status: String,
    cache: TimelineCache,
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
            cache: TimelineCache::new(),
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
        let before = self.sessions.get(self.selected).map(|s| s.id().to_string());
        self.sessions = Session::list(&home());
        self.selected = self
            .sessions
            .iter()
            .position(|s| Some(s.id().to_string()) == before)
            .unwrap_or(0);
        self.list_state.select(if self.sessions.is_empty() {
            None
        } else {
            Some(self.selected)
        });
    }

    fn current(&self) -> Option<&SessionInfo> {
        self.sessions.get(self.selected)
    }

    /// Send what is typed: to the inbox if the session is live, otherwise start a run that
    /// continues it. The TUI never writes the transcript.
    fn send(&mut self) {
        let text = self.input.trim().to_string();
        if text.is_empty() {
            return;
        }
        let Some(info) = self.current().cloned() else {
            self.status = "no session selected".into();
            return;
        };
        if info.running {
            // The same resolution the console API and `orbitd say` use: a launched session's
            // channel is `<home>/human/<id>/`, not the session's own inbox.
            let result = orbit_session::send_human(&home(), info.id(), &text).map_err(|e| e.to_string());
            match result {
                Ok(()) => {
                    self.status = format!("sent to {} (it will read it next turn)", info.id());
                    self.input.clear();
                }
                Err(e) => self.status = format!("could not write the inbox: {e}"),
            }
            return;
        }
        // Idle: continue the session the same way the CLI would.
        match Command::new(orbitd_binary())
            .arg("run")
            .arg("--session")
            .arg(info.id())
            .arg(&text)
            .env("ORBIT_HOME", home())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => {
                self.child = Some(child);
                self.status = format!("started a run for {}", info.id());
                self.input.clear();
            }
            Err(e) => self.status = format!("could not start orbitd: {e}"),
        }
    }

    fn stop(&mut self) {
        let Some(info) = self.current().cloned() else {
            return;
        };
        let result = info.session().and_then(|session| session.request_stop());
        match result {
            Ok(()) => self.status = format!("asked {} to stop its command", info.id()),
            Err(_) => self.status = "could not write the stop file".into(),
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
        .map(|info| {
            let mark = if info.running { "▶" } else { " " };
            let line = format!(
                "{mark} {:<16} {:<8} {:>3}t ${:.4}",
                truncate(info.id(), 16),
                truncate(&info.meta.status, 8),
                info.meta.turns,
                info.meta.cost_usd
            );
            let style = if info.running {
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
        Some(info) => {
            let header = format!(
                "{} · {} · {} turns · ${:.4}\n{}",
                info.id(),
                info.meta.status,
                info.meta.turns,
                info.meta.cost_usd,
                info.meta.task
            );
            let mut lines = vec![
                Line::from(Span::styled(header, Style::default().fg(Color::Gray))),
                Line::from(""),
            ];
            match info.session() {
                Ok(session) => lines.extend(timeline_lines(&session, &mut app.cache)),
                Err(e) => lines.push(Line::from(format!("(session unreadable: {e})"))),
            }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};
    use ratatui::backend::TestBackend;

    /// `ORBIT_HOME` is process-global, so these tests take turns and each gets its own tree;
    /// otherwise one test's cleanup removes the directory another is still reading.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn fixture(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "orbitd-tui-test-{}-{}",
            std::process::id(),
            tag
        ));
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
        // The inbox is chosen out of band; a test must not inherit a moved one.
        std::env::remove_var("ORBIT_HUMAN_DIR");
        root
    }

    fn session_dir(root: &Path) -> PathBuf {
        root.join("sessions/demo")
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
        let transcript = session_dir(&root).join("transcript.json");
        let after = std::fs::read_to_string(&transcript).unwrap();
        assert!(after.contains("use make -j4"), "the transcript was rewritten");
        assert!(
            !session_dir(&root).join("human").exists(),
            "an idle send must not create an inbox"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn sending_to_a_live_session_goes_to_the_human_inbox() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = fixture("live");
        std::env::set_var("ORBIT_HOME", &root);
        let mut app = App::new();
        app.refresh();
        app.sessions[0].running = true;
        app.input.push_str("stop using jq");
        app.send();
        let inbox = std::fs::read_to_string(session_dir(&root).join("human/inbox.jsonl")).unwrap();
        assert_eq!(inbox.trim(), "stop using jq", "the message did not reach the inbox");
        assert!(
            !session_dir(&root).join("inbox.jsonl").exists(),
            "the legacy inbox is not written"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn escape_touches_the_stop_file_and_leaves_the_transcript_alone() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = fixture("stop");
        std::env::set_var("ORBIT_HOME", &root);
        let mut app = App::new();
        app.refresh();
        app.stop();
        assert!(
            session_dir(&root).join("stop").exists(),
            "the host watches for the stop file"
        );
        assert!(app.status.contains("asked demo to stop"), "got: {}", app.status);
        let transcript = std::fs::read_to_string(session_dir(&root).join("transcript.json")).unwrap();
        assert!(transcript.contains("use make -j4"), "the transcript was rewritten");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_session_with_a_sparse_meta_json_still_renders() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = fixture("sparse");
        std::fs::write(session_dir(&root).join("meta.json"), r#"{"session":"demo"}"#).unwrap();
        std::env::set_var("ORBIT_HOME", &root);
        let mut app = App::new();
        app.refresh();
        assert_eq!(app.sessions.len(), 1);
        let screen = rendered(&mut app);
        assert!(screen.contains("demo"), "the session id is not on screen");
        assert!(screen.contains("unknown"), "a missing status should read as unknown");
        let _ = std::fs::remove_dir_all(&root);
    }
}
