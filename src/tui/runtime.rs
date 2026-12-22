//! The real terminal: setup, teardown, panic hook and the event loop.

use std::io::{self, Stdout};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::event::{self, Event, KeyEventKind};
use ratatui::crossterm::event::{
    DisableMouseCapture, EnableMouseCapture, MouseButton, MouseEventKind,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};

use crate::activity::Session;
use crate::error::{Error, Result};
use crate::store::Repo;

use super::{Action, App};

struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> io::Result<TerminalGuard> {
        enable_raw_mode()?;
        if let Err(e) = execute!(io::stdout(), EnterAlternateScreen, EnableMouseCapture) {
            restore_terminal();
            return Err(e);
        }
        Ok(TerminalGuard)
    }
}

fn restore_terminal() {
    let _ = disable_raw_mode();
    let _ = execute!(io::stdout(), DisableMouseCapture, LeaveAlternateScreen);
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal();
    }
}

fn event_loop(
    app: &mut App,
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    reload: impl Fn() -> Result<Vec<Session>>,
) -> io::Result<()> {
    let mut tick = Instant::now();
    let interval = Duration::from_secs(2);
    loop {
        if tick.elapsed() >= interval {
            app.refresh(reload());
            tick = Instant::now();
        }
        terminal.draw(|f| app.draw(f))?;
        while event::poll(interval.saturating_sub(tick.elapsed()))? {
            match event::read()? {
                Event::Key(k) if k.kind == KeyEventKind::Press => {
                    if app.handle_key(k) == Action::Quit {
                        return Ok(());
                    }
                }
                Event::Mouse(m)
                    if matches!(
                        m.kind,
                        MouseEventKind::Down(MouseButton::Left)
                            | MouseEventKind::ScrollDown
                            | MouseEventKind::ScrollUp
                    ) =>
                {
                    app.mouse(m)
                }
                Event::Resize(columns, _) => app.resize(columns),
                _ if tick.elapsed() < interval => continue,
                _ => {}
            }
            break;
        }
    }
}

pub fn run(
    sessions: Vec<Session>,
    repo: &Repo,
    reload: impl Fn() -> Result<Vec<Session>>,
) -> Result<()> {
    let mut app = App::new(sessions);
    app.root = repo.root().to_owned();
    app.repo = Some(repo.clone());
    with_terminal_hook(restore_terminal, || {
        let _guard =
            TerminalGuard::enter().map_err(|e| Error::io("starting the terminal UI", e))?;
        let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))
            .map_err(|e| Error::io("starting the terminal UI", e))?;
        event_loop(&mut app, &mut terminal, reload).map_err(|e| Error::io("terminal UI", e))
    })
}

pub(super) fn with_terminal_hook(cleanup: fn(), run: impl FnOnce() -> Result<()>) -> Result<()> {
    use std::panic;

    let prev = Arc::new(panic::take_hook());
    let for_hook = Arc::clone(&prev);
    panic::set_hook(Box::new(move |info| {
        cleanup();
        for_hook(info);
    }));
    // set_hook cannot run during unwinding. Restore before propagating the panic.
    let result = panic::catch_unwind(panic::AssertUnwindSafe(run));
    drop(panic::take_hook());
    panic::set_hook(Arc::into_inner(prev).expect("temporary hook was dropped"));
    result.unwrap_or_else(|payload| panic::resume_unwind(payload))
}
