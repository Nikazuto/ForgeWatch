//! Terminal UI: run history on the left, output of the selected run on the right.
//!
//! Keys: ↑/↓ (j/k) select run · PgUp/PgDn scroll · f/End follow output ·
//! g/Home newest run · r rerun · R rerun all · c clear finished · q quit.

use crate::event::{fmt_dur, status_label, LineKind, RunStatus, UiEvent};
use crate::runner::Trigger;
use anyhow::Result;
use crossterm::{
    event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, List, ListItem, ListState, Paragraph},
    Frame, Terminal,
};
use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use tokio_util::sync::CancellationToken;

/// Output lines kept per run; older lines are trimmed.
const MAX_LINES: usize = 5000;
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

struct Run {
    id: u64,
    task: String,
    lines: VecDeque<(LineKind, String)>,
    trimmed: usize,
    status: RunStatus,
    started: Instant,
    elapsed: Option<Duration>,
}

struct App {
    /// Newest first.
    runs: VecDeque<Run>,
    history: usize,
    /// Index into `runs`.
    selected: usize,
    /// Lines scrolled up from the bottom; 0 means follow the tail.
    scroll_up: usize,
    tick: usize,
    triggers: BTreeMap<String, UnboundedSender<Trigger>>,
}

impl App {
    fn new(triggers: BTreeMap<String, UnboundedSender<Trigger>>, history: usize) -> Self {
        App {
            runs: VecDeque::new(),
            history: history.max(1),
            selected: 0,
            scroll_up: 0,
            tick: 0,
            triggers,
        }
    }

    fn apply(&mut self, ev: UiEvent) {
        match ev {
            UiEvent::RunStarted { id, task, .. } => {
                self.runs.push_front(Run {
                    id,
                    task,
                    lines: VecDeque::new(),
                    trimmed: 0,
                    status: RunStatus::Running,
                    started: Instant::now(),
                    elapsed: None,
                });
                if self.selected == 0 {
                    // Following the newest run.
                    self.scroll_up = 0;
                } else {
                    // Keep the run the user is looking at selected.
                    self.selected += 1;
                }
                while self.runs.len() > self.history {
                    self.runs.pop_back();
                }
                self.selected = self.selected.min(self.runs.len() - 1);
            }
            UiEvent::Line { id, kind, text } => {
                let Some(idx) = self.runs.iter().position(|r| r.id == id) else {
                    return;
                };
                let run = &mut self.runs[idx];
                if run.lines.len() >= MAX_LINES {
                    run.lines.pop_front();
                    run.trimmed += 1;
                }
                run.lines.push_back((kind, text));
                // Anchor the viewport when the user has scrolled up.
                if idx == self.selected && self.scroll_up > 0 {
                    self.scroll_up += 1;
                }
            }
            UiEvent::RunFinished {
                id,
                status,
                elapsed,
            } => {
                if let Some(run) = self.runs.iter_mut().find(|r| r.id == id) {
                    run.status = status;
                    run.elapsed = Some(elapsed);
                }
            }
        }
    }

    fn select(&mut self, idx: usize) {
        if self.runs.is_empty() {
            return;
        }
        let idx = idx.min(self.runs.len() - 1);
        if idx != self.selected {
            self.selected = idx;
        }
        self.scroll_up = 0;
    }

    fn rerun_selected(&self) {
        match self.runs.get(self.selected) {
            Some(run) => {
                if let Some(tx) = self.triggers.get(&run.task) {
                    let _ = tx.send(Trigger::Manual);
                }
            }
            None => self.rerun_all(),
        }
    }

    fn rerun_all(&self) {
        for tx in self.triggers.values() {
            let _ = tx.send(Trigger::Manual);
        }
    }

    fn clear_finished(&mut self) {
        self.runs.retain(|r| r.status == RunStatus::Running);
        self.selected = 0;
        self.scroll_up = 0;
    }

    /// Returns true when the user asked to quit.
    fn on_key(&mut self, k: KeyEvent) -> bool {
        if k.kind != KeyEventKind::Press {
            return false;
        }
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        match k.code {
            KeyCode::Char('q') | KeyCode::Esc => return true,
            KeyCode::Char('c') if ctrl => return true,
            KeyCode::Down | KeyCode::Char('j') => self.select(self.selected + 1),
            KeyCode::Up | KeyCode::Char('k') => self.select(self.selected.saturating_sub(1)),
            KeyCode::Home | KeyCode::Char('g') => self.select(0),
            KeyCode::PageUp => self.scroll_up = self.scroll_up.saturating_add(10),
            KeyCode::PageDown => self.scroll_up = self.scroll_up.saturating_sub(10),
            KeyCode::End | KeyCode::Char('f') => self.scroll_up = 0,
            KeyCode::Char('r') => self.rerun_selected(),
            KeyCode::Char('R') => self.rerun_all(),
            KeyCode::Char('c') => self.clear_finished(),
            _ => {}
        }
        false
    }
}

// ---- drawing ---------------------------------------------------------------

fn status_style(status: &RunStatus) -> Color {
    match status {
        RunStatus::Running => Color::Yellow,
        RunStatus::Passed => Color::Green,
        RunStatus::Failed(_) => Color::Red,
        RunStatus::Cancelled => Color::DarkGray,
    }
}

fn draw(f: &mut Frame, app: &mut App) {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(3), Constraint::Length(1)])
        .split(f.size());
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(34), Constraint::Percentage(66)])
        .split(rows[0]);

    draw_history(f, app, cols[0]);
    draw_output(f, app, cols[1]);
    draw_footer(f, rows[1]);
}

fn draw_history(f: &mut Frame, app: &App, area: Rect) {
    let dim = Style::default().fg(Color::DarkGray);
    let items: Vec<ListItem> = app
        .runs
        .iter()
        .map(|r| {
            let icon = match r.status {
                RunStatus::Running => SPINNER[app.tick % SPINNER.len()],
                RunStatus::Passed => "✔",
                RunStatus::Failed(_) => "✘",
                RunStatus::Cancelled => "⊘",
            };
            let dur = r.elapsed.unwrap_or_else(|| r.started.elapsed());
            ListItem::new(Line::from(vec![
                Span::styled(format!("{icon} "), Style::default().fg(status_style(&r.status))),
                Span::styled(format!("#{} ", r.id), dim),
                Span::raw(r.task.clone()),
                Span::styled(format!("  {}", fmt_dur(dur)), dim),
            ]))
        })
        .collect();

    let list = List::new(items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(format!(" runs ({}) ", app.runs.len())),
        )
        .highlight_style(Style::default().add_modifier(Modifier::REVERSED))
        .highlight_symbol("▶ ");

    let mut state = ListState::default();
    if !app.runs.is_empty() {
        state.select(Some(app.selected));
    }
    f.render_stateful_widget(list, area, &mut state);
}

fn draw_output(f: &mut Frame, app: &mut App, area: Rect) {
    let Some(run) = app.runs.get(app.selected) else {
        let hint = Paragraph::new("Waiting for changes… edit a watched file, or press r to run.")
            .style(Style::default().fg(Color::DarkGray))
            .block(Block::default().borders(Borders::ALL).title(" output "));
        f.render_widget(hint, area);
        return;
    };

    let inner_h = area.height.saturating_sub(2) as usize;
    let total = run.lines.len();
    let scroll = app.scroll_up.min(total.saturating_sub(inner_h));
    app.scroll_up = scroll;
    let end = total - scroll;
    let start = end.saturating_sub(inner_h);

    let lines: Vec<Line> = run
        .lines
        .iter()
        .skip(start)
        .take(end - start)
        .map(|(kind, text)| {
            let style = match kind {
                LineKind::Header => Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
                LineKind::Note => Style::default().fg(Color::Yellow),
                LineKind::Output => Style::default(),
            };
            Line::from(Span::styled(text.as_str(), style))
        })
        .collect();

    let mut title = format!(" #{} {} · {}", run.id, run.task, status_label(&run.status));
    if run.trimmed > 0 {
        title.push_str(&format!(" · {} old lines trimmed", run.trimmed));
    }
    if scroll > 0 {
        title.push_str(" · scrolled, f to follow");
    }
    title.push(' ');

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(status_style(&run.status)))
        .title(title);
    f.render_widget(Paragraph::new(lines).block(block), area);
}

fn draw_footer(f: &mut Frame, area: Rect) {
    let help = " ↑/↓ select · PgUp/PgDn scroll · f follow · r rerun · R rerun all · c clear · q quit";
    f.render_widget(
        Paragraph::new(help).style(Style::default().fg(Color::DarkGray)),
        area,
    );
}

// ---- terminal plumbing -----------------------------------------------------

fn restore_terminal() {
    let _ = disable_raw_mode();
    let _ = execute!(io::stdout(), LeaveAlternateScreen);
}

/// Restores the terminal on drop, including during a panic unwind.
struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> Result<Self> {
        let default_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore_terminal();
            default_hook(info);
        }));
        enable_raw_mode()?;
        execute!(io::stdout(), EnterAlternateScreen)?;
        Ok(TerminalGuard)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal();
    }
}

/// Runs until the user quits, `shutdown` fires, or the event channel closes.
pub async fn run(
    mut ui_rx: UnboundedReceiver<UiEvent>,
    triggers: BTreeMap<String, UnboundedSender<Trigger>>,
    history: usize,
    shutdown: CancellationToken,
) -> Result<()> {
    let _guard = TerminalGuard::enter()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    terminal.clear()?;

    // crossterm's reader blocks, so it gets its own thread.
    let (key_tx, mut key_rx) = unbounded_channel::<Event>();
    std::thread::spawn(move || {
        while let Ok(ev) = event::read() {
            if key_tx.send(ev).is_err() {
                break;
            }
        }
    });

    let mut app = App::new(triggers, history);
    let mut tick = tokio::time::interval(Duration::from_millis(100));

    loop {
        terminal.draw(|f| draw(f, &mut app))?;
        tokio::select! {
            _ = shutdown.cancelled() => break,
            ev = ui_rx.recv() => match ev {
                Some(ev) => {
                    app.apply(ev);
                    // Batch whatever else is queued so a chatty build redraws once.
                    for _ in 0..1000 {
                        match ui_rx.try_recv() {
                            Ok(ev) => app.apply(ev),
                            Err(_) => break,
                        }
                    }
                }
                None => break,
            },
            ev = key_rx.recv() => match ev {
                Some(Event::Key(k)) => {
                    if app.on_key(k) {
                        break;
                    }
                }
                Some(_) => {} // resize etc.: the next loop iteration redraws
                None => break,
            },
            _ = tick.tick() => app.tick = app.tick.wrapping_add(1),
        }
    }
    Ok(())
}
