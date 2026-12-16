//! Test runner view: AL test codeunits, their run state and the last result
//! for each, driven through the daemon's test methods.

use al_protocol::DaemonClient;
use crossterm::event::KeyCode;
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, List, ListItem, ListState, Paragraph},
};

use crate::cli::commands::{request_checked, set_command_timeout};
use crate::views::lookup::Lookup;
use crate::{App, ViewMode, advance_list_selection};

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum MethodStatus {
    NotRun,
    Pass { duration_ms: Option<u64> },
    Fail { error: Option<String> },
    Skip,
}

#[derive(Debug, Clone)]
pub(crate) enum TestRow {
    Codeunit {
        name: String,
        id: i32,
    },
    Method {
        codeunit_id: i32,
        name: String,
        status: MethodStatus,
    },
}

impl TestRow {
    /// The codeunit ID, and the method name on a method row.
    fn key(&self) -> (i32, Option<&str>) {
        match self {
            TestRow::Codeunit { id, .. } => (*id, None),
            TestRow::Method {
                codeunit_id, name, ..
            } => (*codeunit_id, Some(name)),
        }
    }
}

pub(crate) struct TestRunnerView {
    rows: Vec<TestRow>,
    list_state: ListState,
    status: String,
    /// Reads the test list and the last results.
    pub(crate) lookup: Lookup,
    project_root: std::path::PathBuf,
    /// Result of a run started on a background thread, if one is in flight.
    run_rx: Option<std::sync::mpsc::Receiver<Result<(), String>>>,
}

/// Deadline for a test run started from the TUI.
///
/// `DEFAULT_REQUEST_TIMEOUT` is 30 s, and its own doc comment names test runs
/// as a case that must override it. The CLI path already does; the TUI did
/// not, so `R` on any suite slower than 30 s froze the UI for 30 s, reported
/// a timeout, dropped the client, and left the daemon still running the
/// tests.
const TEST_RUN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1800);

impl TestRunnerView {
    pub(crate) fn new(project_root: std::path::PathBuf) -> Self {
        Self {
            rows: Vec::new(),
            list_state: ListState::default(),
            status: String::from(
                "Press 'r' to run the codeunit of the selected row, 'R' to run all",
            ),
            lookup: Lookup::new(project_root.clone()),
            project_root,
            run_rx: None,
        }
    }

    /// Pick up a finished background run. Called once per frame.
    pub(crate) fn poll_run(&mut self) {
        let Some(rx) = self.run_rx.as_ref() else {
            return;
        };
        match rx.try_recv() {
            Ok(outcome) => {
                self.run_rx = None;
                match outcome {
                    Ok(()) => {
                        self.status = "Run complete. Refreshing…".to_string();
                        self.refresh_discovery();
                    }
                    Err(error) => self.status = error,
                }
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.run_rx = None;
                self.status = "Test run thread stopped without a result".to_string();
            }
        }
    }

    /// Start a run on its own thread with its own daemon connection, so the
    /// event loop keeps redrawing and Ctrl+C keeps working while it runs.
    fn start_run(&mut self, label: &str, method: &'static str, params: Option<serde_json::Value>) {
        if self.run_rx.is_some() {
            self.status = "A test run is already in flight".to_string();
            return;
        }
        let root = self.project_root.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        self.run_rx = Some(rx);
        self.status = format!("{label}…");
        std::thread::spawn(move || {
            let outcome = match DaemonClient::connect(&root) {
                Ok(mut client) => {
                    set_command_timeout(&mut client, TEST_RUN_TIMEOUT);
                    request_checked(&mut client, method, params)
                        .map(|_| ())
                        .map_err(|error| format!("Daemon error ({method}): {error}"))
                }
                Err(error) => Err(format!("Cannot connect to al-lsp daemon: {error}")),
            };
            let _ = tx.send(outcome);
        });
    }

    /// Read the test list again. The rows on screen stay until the answer
    /// arrives in [`Self::poll_discovery`].
    pub(crate) fn refresh_discovery(&mut self) {
        if self.rows.is_empty() && self.run_rx.is_none() {
            self.status = "Looking for tests…".to_string();
        }
        self.lookup
            .ask(vec![("tests.discover", None), ("tests.last_results", None)]);
    }

    /// Show a test list that has arrived. Called once per frame.
    pub(crate) fn poll_discovery(&mut self) {
        let Some(answer) = self.lookup.poll() else {
            return;
        };
        let parsed = answer.and_then(|results| {
            parse_test_rows(&results[0], &results[1])
                .map_err(|error| format!("Invalid daemon test response: {error}"))
        });
        let status = match parsed {
            Ok(rows) => {
                self.show_rows(rows);
                match self.rows.len() {
                    0 => "No test codeunits discovered".to_string(),
                    count => format!("{count} row(s) loaded"),
                }
            }
            Err(error) => {
                self.show_rows(Vec::new());
                error
            }
        };
        // The status of a run in flight stays until that run ends.
        if self.run_rx.is_none() {
            self.status = status;
        }
    }

    /// Replace the rows and keep the highlight on the same test. A test that
    /// is gone leaves it at the same height in the list.
    fn show_rows(&mut self, rows: Vec<TestRow>) {
        let before = self.list_state.selected();
        let kept = before
            .and_then(|row| self.rows.get(row))
            .and_then(|old| rows.iter().position(|new| new.key() == old.key()));
        self.list_state.select(
            rows.len()
                .checked_sub(1)
                .map(|last| kept.or(before).unwrap_or(0).min(last)),
        );
        self.rows = rows;
    }

    fn run_selected(&mut self) {
        let codeunit_id = match self.list_state.selected().and_then(|i| self.rows.get(i)) {
            Some(TestRow::Codeunit { id, .. }) => *id,
            Some(TestRow::Method { codeunit_id, .. }) => *codeunit_id,
            None => {
                self.status = "Nothing selected".to_string();
                return;
            }
        };
        self.start_run(
            &format!("Running codeunit {codeunit_id}"),
            "tests.run_batch",
            Some(serde_json::json!({ "codeunitIds": [codeunit_id] })),
        );
    }

    fn run_all(&mut self) {
        self.start_run("Running every test codeunit", "tests.run_auto", None);
    }

    fn next_row(&mut self) {
        advance_list_selection(&mut self.list_state, self.rows.len(), true);
    }

    fn prev_row(&mut self) {
        advance_list_selection(&mut self.list_state, self.rows.len(), false);
    }

    fn selected_error(&self) -> Option<&str> {
        match self.list_state.selected().and_then(|i| self.rows.get(i)) {
            Some(TestRow::Method {
                status: MethodStatus::Fail { error: Some(e) },
                ..
            }) => Some(e.as_str()),
            _ => None,
        }
    }
}

/// Look up the run status for `(codeunit_id, method_name)` in a JSON
/// last-results response.  Returns `NotRun` if not found.
fn find_method_status(
    last_results: &[serde_json::Value],
    codeunit_id: i32,
    method_name: &str,
) -> Result<MethodStatus, String> {
    let lower = method_name.to_lowercase();
    // History is append-only. Walk newest-to-oldest so the icon represents the
    // latest run, not the first run ever recorded for this method.
    let matching = last_results.iter().rev().find(|r| {
        r.get("codeunitId").and_then(|v| v.as_i64()) == Some(codeunit_id as i64)
            && r.get("methodName")
                .and_then(|v| v.as_str())
                .map(|s| s.to_lowercase())
                .as_deref()
                == Some(&lower)
    });
    let Some(r) = matching else {
        return Ok(MethodStatus::NotRun);
    };
    let status_str = r
        .get("status")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            format!("history for codeunit {codeunit_id} method {method_name:?} has no status")
        })?;
    match status_str {
        "pass" => Ok(MethodStatus::Pass {
            duration_ms: r.get("durationMs").and_then(|v| v.as_u64()),
        }),
        "fail" => Ok(MethodStatus::Fail {
            error: r
                .get("error")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
        }),
        "skip" => Ok(MethodStatus::Skip),
        other => Err(format!(
            "history for codeunit {codeunit_id} method {method_name:?} has unknown status {other:?}"
        )),
    }
}

fn parse_test_rows(
    discovered: &serde_json::Value,
    last_results: &serde_json::Value,
) -> Result<Vec<TestRow>, String> {
    let codeunits = discovered
        .as_array()
        .ok_or_else(|| "tests.discover is not an array".to_string())?;
    let history = last_results
        .get("results")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| "tests.last_results.results is not an array".to_string())?;
    let mut rows = Vec::new();
    for (codeunit_index, codeunit) in codeunits.iter().enumerate() {
        let name = codeunit
            .get("name")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| format!("tests.discover[{codeunit_index}].name is not a string"))?
            .to_string();
        let id = codeunit
            .get("id")
            .and_then(serde_json::Value::as_i64)
            .ok_or_else(|| format!("tests.discover[{codeunit_index}].id is not an integer"))
            .and_then(|id| {
                i32::try_from(id)
                    .map_err(|_| format!("tests.discover[{codeunit_index}].id is outside i32"))
            })?;
        rows.push(TestRow::Codeunit { name, id });
        let tests = codeunit
            .get("tests")
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| format!("tests.discover[{codeunit_index}].tests is not an array"))?;
        for (test_index, test) in tests.iter().enumerate() {
            let method_name = test
                .get("name")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| {
                    format!(
                        "tests.discover[{codeunit_index}].tests[{test_index}].name is not a string"
                    )
                })?
                .to_string();
            let status = find_method_status(history, id, &method_name)?;
            rows.push(TestRow::Method {
                codeunit_id: id,
                name: method_name,
                status,
            });
        }
    }
    Ok(rows)
}

pub(crate) fn handle_test_runner_key(app: &mut App, key: crossterm::event::KeyEvent) {
    let view = &mut app.test_runner;
    match key.code {
        KeyCode::Char('j') | KeyCode::Down => view.next_row(),
        KeyCode::Char('k') | KeyCode::Up => view.prev_row(),
        KeyCode::Char('r') => view.run_selected(),
        KeyCode::Char('R') => view.run_all(),
        KeyCode::Esc | KeyCode::Char('q') => {
            app.view_mode = ViewMode::ObjectBrowser;
        }
        _ => {}
    }
}

pub(crate) fn render_test_runner(f: &mut Frame, area: Rect, view: &mut TestRunnerView) {
    let columns = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(60), Constraint::Percentage(40)])
        .split(area);

    let left_rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(0), Constraint::Length(1)])
        .split(columns[0]);

    let items: Vec<ListItem> = view
        .rows
        .iter()
        .map(|row| match row {
            TestRow::Codeunit { name, id } => ListItem::new(Line::from(vec![Span::styled(
                format!(" {name} ({id})"),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )])),
            TestRow::Method { name, status, .. } => {
                let (icon, color) = match status {
                    MethodStatus::NotRun => ("○", Color::DarkGray),
                    MethodStatus::Pass { .. } => ("✓", Color::Green),
                    MethodStatus::Fail { .. } => ("✗", Color::Red),
                    MethodStatus::Skip => ("⊘", Color::Yellow),
                };
                let duration = match status {
                    MethodStatus::Pass {
                        duration_ms: Some(duration_ms),
                    } => format!(" ({duration_ms}ms)"),
                    _ => String::new(),
                };
                ListItem::new(Line::from(vec![
                    Span::raw("   "),
                    Span::styled(icon, Style::default().fg(color)),
                    Span::raw(format!(" {name}{duration}")),
                ]))
            }
        })
        .collect();

    let list = List::new(items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(" Tests [r: run codeunit | R: run all | j/k: navigate | q: back] "),
        )
        .highlight_style(
            Style::default()
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("> ");
    f.render_stateful_widget(list, left_rows[0], &mut view.list_state);

    let status_p = Paragraph::new(view.status.as_str()).style(Style::default().fg(Color::DarkGray));
    f.render_widget(status_p, left_rows[1]);

    let error_text = view
        .selected_error()
        .unwrap_or("(select a failed test to see error)");
    let detail = Paragraph::new(error_text)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(" Error Detail "),
        )
        .wrap(ratatui::widgets::Wrap { trim: false });
    f.render_widget(detail, columns[1]);
}

#[cfg(test)]
mod tests {
    use super::{MethodStatus, TestRow, handle_test_runner_key, parse_test_rows};

    fn discovered() -> serde_json::Value {
        serde_json::json!([{
            "name": "Example Tests",
            "id": 50100,
            "file": "ExampleTests.Codeunit.al",
            "tests": [{
                "name": "DoesWork",
                "line": 7,
                "handlerFunctions": []
            }],
            "testInitializers": [],
            "testCleanups": []
        }])
    }

    #[test]
    fn persisted_history_envelope_uses_the_latest_matching_result() {
        let history = serde_json::json!({
            "results": [
                {
                    "timestamp": 1,
                    "codeunitId": 50100,
                    "codeunitName": "Example Tests",
                    "methodName": "DoesWork",
                    "status": "fail",
                    "error": "old failure"
                },
                {
                    "timestamp": 2,
                    "codeunitId": 50100,
                    "codeunitName": "Example Tests",
                    "methodName": "DoesWork",
                    "status": "pass",
                    "durationMs": 14
                }
            ]
        });
        let rows = parse_test_rows(&discovered(), &history).expect("valid test responses");
        assert!(matches!(
            &rows[1],
            TestRow::Method {
                status: MethodStatus::Pass {
                    duration_ms: Some(14)
                },
                ..
            }
        ));
    }

    #[test]
    fn malformed_history_envelope_is_not_treated_as_not_run() {
        let error = parse_test_rows(&discovered(), &serde_json::json!([]))
            .expect_err("malformed history must be visible");
        assert!(error.contains("tests.last_results.results"), "{error}");
    }

    #[test]
    fn a_refresh_keeps_the_highlighted_test() {
        use crate::views::lookup::tests::{SlowDaemon, until};
        use crossterm::event::{KeyCode, KeyEvent};

        let codeunit = |id: i32, tests: &[&str]| {
            serde_json::json!({
                "name": format!("Tests {id}"),
                "id": id,
                "tests": tests.iter().map(|name| serde_json::json!({ "name": name })).collect::<Vec<_>>(),
            })
        };
        // The second list has a new codeunit before the highlighted test. The
        // third has lost that test.
        let lists = [
            serde_json::json!([codeunit(2, &["Good", "Bad"])]),
            serde_json::json!([codeunit(1, &["New"]), codeunit(2, &["Good", "Bad"])]),
            serde_json::json!([codeunit(2, &["Good"])]),
        ];
        let lists = std::sync::Mutex::new(lists.into_iter());
        let (daemon, lookup) = SlowDaemon::new(move |method, _| match method {
            "tests.discover" => lists.lock().unwrap().next().ok_or("no more lists".into()),
            _ => Ok(serde_json::json!({ "results": [] })),
        });
        let mut app = crate::App::for_test();
        app.test_runner.lookup = lookup;
        let refresh = |app: &mut crate::App| {
            app.test_runner.refresh_discovery();
            daemon.answer_one();
            daemon.answer_one();
            until(|| {
                app.test_runner.poll_discovery();
                !app.lookup_in_flight()
            });
        };
        let selected = |app: &crate::App| {
            let view = &app.test_runner;
            view.rows[view.list_state.selected().unwrap()]
                .key()
                .1
                .map(str::to_string)
        };

        refresh(&mut app);
        assert_eq!(selected(&app), None, "the codeunit row comes first");
        for _ in 0..2 {
            handle_test_runner_key(&mut app, KeyEvent::from(KeyCode::Down));
        }
        assert_eq!(selected(&app).as_deref(), Some("Bad"));
        refresh(&mut app);
        assert_eq!(selected(&app).as_deref(), Some("Bad"));
        refresh(&mut app);
        assert_eq!(selected(&app).as_deref(), Some("Good"), "the last row left");
    }

    #[test]
    fn the_footer_says_that_r_runs_the_codeunit() {
        let mut view = super::TestRunnerView::new(std::path::PathBuf::from("."));
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 10)).unwrap();
        terminal
            .draw(|f| super::render_test_runner(f, f.area(), &mut view))
            .unwrap();
        let screen = terminal.backend().to_string();
        assert!(screen.contains("r: run codeunit"), "{screen}");
        assert!(!screen.contains("run selected"), "{screen}");
    }
}
