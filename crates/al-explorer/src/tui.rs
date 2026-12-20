//! Terminal setup/teardown and the TUI event loop that drives [`App`] and
//! renders the active view.

use std::error::Error;
use std::io;

use crossterm::{
    event::{self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyModifiers},
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use ratatui::{
    Frame, Terminal,
    backend::{Backend, CrosstermBackend},
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::Paragraph,
};

use crate::views::call_graph::{handle_call_graph_key, render_call_graph};
use crate::views::event_chain::{handle_event_chain_key, render_event_chain};
use crate::views::object_browser::{
    handle_object_browser_key, handle_object_browser_mouse, render_object_browser,
};
use crate::views::profiler::{handle_profiler_key, render_profiler};
use crate::views::test_runner::{handle_test_runner_key, render_test_runner};
use crate::{App, ViewMode};

/// Notices al-protocol raised while the TUI owns the terminal. `App::poll_init`
/// moves the latest one into `App::daemon_notice` on each tick.
static DAEMON_NOTICES: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

fn queue_daemon_notice(message: &str) {
    let mut notices = DAEMON_NOTICES.lock().unwrap_or_else(|e| e.into_inner());
    notices.push(format!("al-lsp: {message}"));
}

/// The most recent queued notice, dropping older ones.
pub(crate) fn take_daemon_notice() -> Option<String> {
    let mut notices = DAEMON_NOTICES.lock().unwrap_or_else(|e| e.into_inner());
    let last = notices.pop();
    notices.clear();
    last
}

/// Route al-protocol notices away from stderr, which would print across the
/// alternate screen. Called before the terminal is switched.
fn install_tui_notice_sink() {
    al_protocol::set_notice_sink(Some(std::sync::Arc::new(queue_daemon_notice)));
}

pub(crate) fn run_tui() -> Result<(), Box<dyn Error>> {
    // Pre-flight: refuse with a human-readable message instead of letting
    // crossterm propagate ENXIO (code 6) when stdin/stdout aren't a TTY.
    // Without this, `al-explorer | tee log` or running
    // in a CI step prints `Error: Os { code: 6 }` and exits non-zero with
    // no hint that the TUI cannot run headless.
    use std::io::IsTerminal;
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return Err("al-explorer TUI requires an interactive terminal — \
             stdin or stdout is not a TTY. Use `al-explorer <subcommand>` \
             for scripted output (run `al-explorer --help` for the CLI list)."
            .into());
    }

    let mut app = App::new(crate::cli::commands::task_project_root()?);
    let original_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_terminal();
        original_hook(info);
    }));

    install_tui_notice_sink();
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    // From here every exit path runs `TerminalGuard::drop`. Leaving mouse
    // capture on sends the shell an escape sequence for every mouse move until
    // the user runs `reset`, and the `?` operators below used to return with
    // raw mode and mouse capture still set.
    let _guard = TerminalGuard;
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    // Non-blocking: the first frame renders immediately with a
    // "Loading workspace…" status while the daemon starts and indexes
    // in the background.
    app.start_init_workspace();

    let res = run_app(&mut terminal, app);
    al_protocol::set_notice_sink(None);

    let _ = terminal.show_cursor();

    // Returning the error drops the guard first, so the caller prints it
    // after the alternate screen is left.
    res?;
    Ok(())
}

/// Undo every terminal mode `run_tui` sets, in reverse order. Safe to call when
/// a mode was never set: each command is a no-op the terminal ignores.
fn restore_terminal() {
    let _ = execute!(io::stdout(), DisableMouseCapture, LeaveAlternateScreen);
    let _ = disable_raw_mode();
}

/// Restores the terminal on every way out of `run_tui`: normal return, `?`, and
/// unwinding.
struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal();
    }
}

fn run_app<B: Backend<Error = io::Error>>(
    terminal: &mut Terminal<B>,
    mut app: App,
) -> io::Result<()> {
    loop {
        app.poll_init();
        app.poll_lookups();
        terminal.draw(|f| ui(f, &mut app))?;

        // An answer does not wake `event::poll`, so wait less while one is due.
        let tick = if app.lookup_in_flight() { 20 } else { 250 };
        if event::poll(std::time::Duration::from_millis(tick))? {
            let evt = event::read()?;
            match evt {
                Event::Key(key) => {
                    if key.code == KeyCode::Char('c')
                        && key.modifiers.contains(KeyModifiers::CONTROL)
                    {
                        return Ok(());
                    }

                    // Global view switching — F1..F5, with Alt+1..Alt+5 as
                    // equivalents for terminals where the host editor
                    // swallows the function keys (Zed binds F4/F5 to
                    // its own debugger commands and they never reach the
                    // embedded terminal).
                    let alt_digit = if key.modifiers.contains(KeyModifiers::ALT) {
                        match key.code {
                            KeyCode::Char(c @ '1'..='5') => Some(c as u8 - b'0'),
                            _ => None,
                        }
                    } else {
                        None
                    };
                    let fkey = match key.code {
                        KeyCode::F(n @ 1..=5) => Some(n),
                        _ => alt_digit,
                    };
                    match fkey {
                        Some(1) => {
                            app.view_mode = ViewMode::ObjectBrowser;
                            continue;
                        }
                        Some(2) => {
                            app.view_mode = ViewMode::EventChain;
                            continue;
                        }
                        Some(3) => {
                            app.view_mode = ViewMode::CallGraph;
                            continue;
                        }
                        Some(4) => {
                            app.view_mode = ViewMode::Profiler;
                            continue;
                        }
                        Some(5) => {
                            app.view_mode = ViewMode::TestRunner;
                            app.test_runner.refresh_discovery();
                            continue;
                        }
                        _ => {}
                    }

                    match app.view_mode {
                        ViewMode::ObjectBrowser => handle_object_browser_key(&mut app, key),
                        ViewMode::EventChain => handle_event_chain_key(&mut app, key),
                        ViewMode::CallGraph => handle_call_graph_key(&mut app, key),
                        ViewMode::Profiler => handle_profiler_key(&mut app, key),
                        ViewMode::TestRunner => handle_test_runner_key(&mut app, key),
                    }
                }
                Event::Mouse(mouse_event) => {
                    if app.view_mode == ViewMode::ObjectBrowser {
                        handle_object_browser_mouse(&mut app, mouse_event);
                    }
                }
                _ => {}
            }
        }
        if app.should_quit {
            return Ok(());
        }
    }
}

fn ui(f: &mut Frame, app: &mut App) {
    let size = f.area();

    let top_split = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(0)])
        .split(size);

    render_mode_bar(f, top_split[0], app.view_mode);

    match app.view_mode {
        ViewMode::ObjectBrowser => render_object_browser(f, top_split[1], app),
        ViewMode::EventChain => render_event_chain(f, top_split[1], &mut app.event_chain),
        ViewMode::CallGraph => render_call_graph(f, top_split[1], &mut app.call_graph),
        ViewMode::Profiler => render_profiler(f, top_split[1], &mut app.profiler),
        ViewMode::TestRunner => render_test_runner(f, top_split[1], &mut app.test_runner),
    }
}

/// Alt+1..5 are equivalents for terminals where the host editor (e.g. Zed's
/// debugger keymap) swallows the function keys, so every width names them.
fn render_mode_bar(f: &mut Frame, area: Rect, mode: ViewMode) {
    const TABS: [(&str, ViewMode); 5] = [
        ("Objects", ViewMode::ObjectBrowser),
        ("Events", ViewMode::EventChain),
        ("CallGraph", ViewMode::CallGraph),
        ("Profiler", ViewMode::Profiler),
        ("Tests", ViewMode::TestRunner),
    ];
    let bar = |label: fn(usize, &str, bool) -> String, hint: &'static str| {
        let spans = TABS.iter().enumerate().map(|(i, (name, tab_mode))| {
            let active = *tab_mode == mode;
            let style = if active {
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::DarkGray)
            };
            Span::styled(label(i + 1, name, active), style)
        });
        let hint = Span::styled(hint, Style::default().fg(Color::DarkGray));
        Line::from(spans.chain([hint]).collect::<Vec<_>>())
    };

    let fits = |line: &Line| line.width() <= usize::from(area.width);
    let full = bar(
        |n, name, _| format!(" F{n}|M-{n}: {name} "),
        "  Ctrl+C: Quit",
    );
    let short = bar(
        |n, name, _| format!(" {n} {name} "),
        " F/Alt+1-5 Ctrl+C: Quit",
    );
    let line = if fits(&full) {
        full
    } else if fits(&short) {
        short
    } else {
        bar(
            |n, name, active| {
                if active {
                    format!(" {n} {name} ")
                } else {
                    format!(" {n} ")
                }
            },
            " Alt+n ^C Quit",
        )
    };
    f.render_widget(Paragraph::new(line), area);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tui_setup_replaces_stderr_with_a_queue_the_app_reads() {
        al_protocol::set_notice_sink(None);
        assert!(!al_protocol::notice_sink_is_set());
        install_tui_notice_sink();
        assert!(al_protocol::notice_sink_is_set());
        al_protocol::set_notice_sink(None);

        let _ = take_daemon_notice();
        queue_daemon_notice("daemon was built from other code");
        queue_daemon_notice("second");
        assert_eq!(take_daemon_notice().as_deref(), Some("al-lsp: second"));
        assert_eq!(take_daemon_notice(), None);
    }

    /// The screen of the profiler with `names` loaded, as one string per line.
    /// The self time of the first name is the highest.
    fn profiler_with(names: &[&str]) -> App {
        let nodes: Vec<_> = names
            .iter()
            .enumerate()
            .map(|(i, name)| {
                serde_json::json!({
                    "id": i + 1,
                    "hitCount": (names.len() - i) * 1111,
                    "callFrame": { "functionName": name, "url": format!("Codeunit {i}") },
                })
            })
            .collect();
        let file = tempfile::NamedTempFile::new().expect("profile file");
        std::fs::write(
            file.path(),
            serde_json::json!({ "startTime": 0, "endTime": 1000, "nodes": nodes }).to_string(),
        )
        .expect("write the profile");
        let mut app = App::for_test();
        app.view_mode = ViewMode::Profiler;
        app.profiler.file_path = file.path().to_string_lossy().into_owned();
        press(&mut app, KeyCode::Enter);
        app
    }

    fn press(app: &mut App, code: KeyCode) {
        handle_profiler_key(app, crossterm::event::KeyEvent::from(code));
    }

    fn screen(app: &mut App, (width, height): (u16, u16)) -> Vec<String> {
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(width, height))
            .expect("test terminal");
        terminal.draw(|f| ui(f, app)).expect("draw");
        let buffer = terminal.backend().buffer();
        (0..height)
            .map(|y| (0..width).map(|x| buffer[(x, y)].symbol()).collect())
            .collect()
    }

    const SIZES: [(u16, u16); 3] = [(120, 38), (80, 24), (40, 12)];

    #[test]
    fn the_profiler_selects_rows_and_not_its_header() {
        let selected = |app: &mut App, size| -> String {
            let lines = screen(app, size);
            let marked: Vec<_> = lines.iter().filter(|line| line.contains(">>")).collect();
            assert_eq!(
                marked.len(),
                1,
                "one highlighted row at {size:?}: {lines:#?}"
            );
            marked[0].clone()
        };
        for size in SIZES {
            let mut app = profiler_with(&["PostBatch", "PostLine", "SQL"]);
            let header = screen(&mut app, size)
                .into_iter()
                .find(|line| line.contains("Procedure"))
                .expect("a header");
            assert!(!header.contains(">>"), "{header}");
            assert!(header.contains("Self(ms)"), "{size:?}: {header}");
            let first = selected(&mut app, size);
            assert!(
                first.contains("PostBatch") && first.contains("3333.0"),
                "{first}"
            );
            press(&mut app, KeyCode::Char('k'));
            let last = selected(&mut app, size);
            assert!(last.contains("SQL") && last.contains("1111.0"), "{last}");
            press(&mut app, KeyCode::Char('j'));
            assert!(selected(&mut app, size).contains("PostBatch"));
            press(&mut app, KeyCode::Char('j'));
            assert!(selected(&mut app, size).contains("PostLine"));

            let mut app = profiler_with(&["OnlyOne"]);
            for key in [KeyCode::Down, KeyCode::Down, KeyCode::Up] {
                press(&mut app, key);
                let row = selected(&mut app, size);
                assert!(row.contains("OnlyOne") && row.contains("1111.0"), "{row}");
            }
        }
    }

    #[test]
    fn the_profiler_drops_the_least_needed_columns_first() {
        let long = "PostTheWholeSalesOrderIncludingEveryReservationAndItsTracking";
        let mut app = profiler_with(&[long]);
        for (size, shown) in SIZES.into_iter().zip([
            &["Object", "Self(ms)", "Total(ms)", "Hits"][..],
            &["Object", "Self(ms)", "Total(ms)", "Hits"],
            &["Self(ms)"],
        ]) {
            let lines = screen(&mut app, size);
            let header = lines.iter().find(|l| l.contains("Procedure")).unwrap();
            let row = lines.iter().find(|l| l.contains(">>")).unwrap();
            for column in ["Object", "Self(ms)", "Total(ms)", "Hits"] {
                assert_eq!(
                    header.contains(column),
                    shown.contains(&column),
                    "{column} at {size:?}: {header}"
                );
            }
            assert!(row.contains("1111.0"), "{size:?}: {row}");
            assert!(
                row.contains(".."),
                "a cut name is marked at {size:?}: {row}"
            );
        }
    }

    #[test]
    fn the_mode_bar_shows_every_view_and_how_to_quit() {
        for mode in [
            ViewMode::ObjectBrowser,
            ViewMode::EventChain,
            ViewMode::CallGraph,
            ViewMode::Profiler,
            ViewMode::TestRunner,
        ] {
            let mut app = App::for_test();
            app.view_mode = mode;
            for size in SIZES {
                let bar = screen(&mut app, size).remove(0);
                for digit in '1'..='5' {
                    assert!(bar.contains(digit), "view {digit} at {size:?}: {bar}");
                }
                assert!(bar.trim_end().ends_with("Quit"), "{size:?}: {bar}");
                assert!(
                    bar.contains("Alt+") || bar.contains("M-1"),
                    "{size:?}: {bar}"
                );
                if size.0 >= 80 {
                    assert!(bar.contains("Profiler") && bar.contains("Tests"), "{bar}");
                }
            }
        }
    }
}
