//! Event chain view: the publisher/subscriber chain for a selected event,
//! fetched from the daemon and rendered as a depth-indented tree.

use crossterm::event::KeyCode;
use ratatui::layout::Rect;
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, List, ListItem, ListState, Paragraph},
};

use crate::views::lookup::Lookup;
use crate::{App, MAX_INPUT_LEN, advance_list_selection, input_focused_style};

#[derive(Debug, Clone)]
struct TraceRow {
    depth: usize,
    edge_type: String,
    node_type: String,
    name: String,
    object: String,
}

/// What the question in flight is for.
#[derive(Clone, Copy, PartialEq)]
enum Asked {
    Suggestions,
    Trace,
}

const START_STATUS: &str = "Type an event name, matches appear as you type";

pub(crate) struct EventChainView {
    pub(crate) query: String,
    pub(crate) input_focused: bool,
    rows: Vec<TraceRow>,
    list_state: ListState,
    /// Live event-name suggestions for search-as-you-type, shown in the results
    /// area until a trace is run. The list stays until the answer for the
    /// edited query replaces it.
    suggestions: Vec<String>,
    suggestion_state: ListState,
    status: String,
    pub(crate) lookup: Lookup,
    asked: Asked,
}

impl EventChainView {
    pub(crate) fn new(project_root: std::path::PathBuf) -> Self {
        Self {
            query: String::new(),
            input_focused: true,
            rows: Vec::new(),
            list_state: ListState::default(),
            suggestions: Vec::new(),
            suggestion_state: ListState::default(),
            status: START_STATUS.to_string(),
            lookup: Lookup::new(project_root),
            asked: Asked::Suggestions,
        }
    }

    /// Ask the daemon's `events` substring search for the edited query. The
    /// answer arrives in [`Self::poll`].
    fn refresh_suggestions(&mut self) {
        let q = self.query.trim().to_string();
        if q.len() < 2 {
            self.lookup.cancel();
            self.suggestions.clear();
            self.suggestion_state.select(None);
            self.status = START_STATUS.to_string();
            return;
        }
        self.status = format!("Searching for '{q}'…");
        self.asked = Asked::Suggestions;
        self.lookup
            .ask(vec![("events", Some(serde_json::json!({ "name": q })))]);
    }

    fn run_trace(&mut self) {
        let event = self.query.trim().to_string();
        if event.is_empty() {
            self.status = "Enter an event name to search".to_string();
            return;
        }
        self.rows.clear();
        self.list_state.select(None);
        self.status = format!("Tracing '{event}'…");
        self.asked = Asked::Trace;
        let params = serde_json::json!({ "event": event, "depth": 10 });
        self.lookup.ask(vec![("trace", Some(params))]);
    }

    /// Show the answer to the newest question. Called once per frame.
    pub(crate) fn poll(&mut self) {
        let Some(answer) = self.lookup.poll() else {
            return;
        };
        let shown = answer.and_then(|results| match self.asked {
            Asked::Suggestions => self.show_suggestions(&results[0]),
            Asked::Trace => self.show_trace(&results[0]),
        });
        self.status = shown.unwrap_or_else(|error| {
            if self.asked == Asked::Suggestions {
                self.suggestions.clear();
                self.suggestion_state.select(None);
            }
            error
        });
    }

    /// The status to show, or why the answer cannot be used.
    fn show_suggestions(&mut self, value: &serde_json::Value) -> Result<String, String> {
        let suggestions = parse_event_suggestions(value)
            .map_err(|error| format!("Invalid daemon event response: {error}"))?;
        // Down may have moved into the list before this answer came.
        let selected = self.suggestion_state.selected().map(|row| {
            let name = self.suggestions.get(row);
            suggestions
                .iter()
                .position(|suggestion| Some(suggestion) == name)
                .unwrap_or(0)
        });
        self.suggestions = suggestions;
        if self.suggestions.is_empty() {
            self.suggestion_state.select(None);
            if self.rows.is_empty() {
                self.input_focused = true;
            }
        } else {
            self.suggestion_state.select(selected);
        }
        Ok(format!(
            "{} matching events, ↓ to select, Enter to trace",
            self.suggestions.len()
        ))
    }

    fn show_trace(&mut self, value: &serde_json::Value) -> Result<String, String> {
        self.rows = parse_trace_rows(value)
            .map_err(|error| format!("Invalid daemon trace response: {error}"))?;
        let event = self.query.trim();
        if self.rows.is_empty() {
            return Ok(format!("No event chain found for '{event}'"));
        }
        self.list_state.select(Some(0));
        self.input_focused = false;
        Ok(format!(
            "{} steps in event chain for '{event}'",
            self.rows.len()
        ))
    }

    fn next_row(&mut self) {
        advance_list_selection(&mut self.list_state, self.rows.len(), true);
    }

    fn prev_row(&mut self) {
        advance_list_selection(&mut self.list_state, self.rows.len(), false);
    }
}

fn parse_event_suggestions(value: &serde_json::Value) -> Result<Vec<String>, String> {
    let events = value
        .as_array()
        .ok_or_else(|| "expected an array".to_string())?;
    let mut suggestions = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (index, item) in events.iter().enumerate() {
        let object = item
            .get("objectName")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| format!("events[{index}].objectName is not a string"))?;
        let method = item
            .get("methodName")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| format!("events[{index}].methodName is not a string"))?;
        if seen.insert((object.to_string(), method.to_string())) {
            suggestions.push(format!("{object}::{method}"));
        }
        if suggestions.len() >= 100 {
            break;
        }
    }
    Ok(suggestions)
}

fn parse_trace_rows(value: &serde_json::Value) -> Result<Vec<TraceRow>, String> {
    let trace = value
        .as_array()
        .ok_or_else(|| "expected an array".to_string())?;
    let mut rows = Vec::with_capacity(trace.len());
    for (index, item) in trace.iter().enumerate() {
        let required_string = |field: &str| {
            item.get(field)
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| format!("trace[{index}].{field} is not a string"))
        };
        let depth = item
            .get("depth")
            .and_then(serde_json::Value::as_u64)
            .ok_or_else(|| format!("trace[{index}].depth is not a non-negative integer"))
            .and_then(|depth| {
                usize::try_from(depth)
                    .map_err(|_| format!("trace[{index}].depth exceeds this platform's limits"))
            })?;
        rows.push(TraceRow {
            depth,
            edge_type: required_string("edgeType")?,
            node_type: required_string("nodeType")?,
            name: required_string("name")?,
            object: required_string("object")?,
        });
    }
    Ok(rows)
}

pub(crate) fn handle_event_chain_key(app: &mut App, key: crossterm::event::KeyEvent) {
    let view = &mut app.event_chain;
    if view.input_focused {
        match key.code {
            KeyCode::Char(c) => {
                if view.query.len() < MAX_INPUT_LEN {
                    view.query.push(c);
                    view.refresh_suggestions();
                }
            }
            KeyCode::Backspace => {
                view.query.pop();
                view.refresh_suggestions();
            }
            KeyCode::Esc => {
                view.lookup.cancel();
                view.query.clear();
                view.rows.clear();
                view.suggestions.clear();
                view.suggestion_state.select(None);
                view.status = "Cleared".to_string();
            }
            KeyCode::Enter => view.run_trace(),
            KeyCode::Down | KeyCode::Tab => {
                // Prefer the live suggestion list when present,
                // otherwise fall back to the trace rows.
                if view.rows.is_empty() && !view.suggestions.is_empty() {
                    view.input_focused = false;
                    view.suggestion_state.select(Some(0));
                } else if !view.rows.is_empty() {
                    view.input_focused = false;
                    view.list_state.select(Some(0));
                }
            }
            _ => {}
        }
    } else if view.rows.is_empty() && !view.suggestions.is_empty() {
        match key.code {
            KeyCode::Char('j') | KeyCode::Down => {
                advance_list_selection(&mut view.suggestion_state, view.suggestions.len(), true);
            }
            KeyCode::Char('k') | KeyCode::Up => {
                advance_list_selection(&mut view.suggestion_state, view.suggestions.len(), false);
            }
            KeyCode::Enter => {
                if let Some(s) = view
                    .suggestion_state
                    .selected()
                    .and_then(|sel| view.suggestions.get(sel))
                {
                    // Suggestion format is "Object::Event" — trace by
                    // the event name.
                    let event = s.rsplit("::").next().unwrap_or(s).to_string();
                    view.query = event;
                    view.run_trace();
                }
            }
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::BackTab => {
                view.input_focused = true;
            }
            _ => {}
        }
    } else {
        match key.code {
            KeyCode::Char('j') | KeyCode::Down => view.next_row(),
            KeyCode::Char('k') | KeyCode::Up => view.prev_row(),
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::BackTab => {
                view.input_focused = true;
            }
            KeyCode::Enter => {
                view.input_focused = true;
            }
            _ => {}
        }
    }
}

pub(crate) fn render_event_chain(f: &mut Frame, area: Rect, view: &mut EventChainView) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(0),
            Constraint::Length(1),
        ])
        .split(area);

    let input_style = input_focused_style(view.input_focused);
    let cursor = if view.input_focused { "█" } else { "" };
    let input_block = Block::default()
        .borders(Borders::ALL)
        .title(" Event Name (Enter to trace, Tab to navigate results) ")
        .border_style(input_style);
    let input_inner = input_block.inner(chunks[0]);
    f.render_widget(input_block, chunks[0]);
    f.render_widget(
        Paragraph::new(format!("{}{}", view.query, cursor))
            .style(Style::default().fg(Color::White)),
        input_inner,
    );

    let list_style = if !view.input_focused {
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::DarkGray)
    };

    // before a trace has run, the results area shows live
    // search-as-you-type matches for the current query.
    if view.rows.is_empty() && !view.suggestions.is_empty() {
        let items: Vec<ListItem> = view
            .suggestions
            .iter()
            .map(|s| {
                let (obj, evt) = s.rsplit_once("::").unwrap_or(("", s.as_str()));
                ListItem::new(Line::from(vec![
                    Span::styled(obj.to_string(), Style::default().fg(Color::DarkGray)),
                    Span::raw("::"),
                    Span::styled(
                        evt.to_string(),
                        Style::default()
                            .fg(Color::Yellow)
                            .add_modifier(Modifier::BOLD),
                    ),
                ]))
            })
            .collect();
        let list = List::new(items)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(" Matching events (↓ then Enter to trace) ")
                    .border_style(list_style),
            )
            .highlight_style(
                Style::default()
                    .bg(Color::Blue)
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            )
            .highlight_symbol(">> ");
        f.render_stateful_widget(list, chunks[1], &mut view.suggestion_state);

        f.render_widget(
            Paragraph::new(view.status.clone()).style(Style::default().fg(Color::DarkGray)),
            chunks[2],
        );
        return;
    }

    let items: Vec<ListItem> = view
        .rows
        .iter()
        .map(|row| {
            let indent = "  ".repeat(row.depth);
            let (prefix_style, name_style) = match row.node_type.as_str() {
                "event" => (
                    Style::default().fg(Color::Magenta),
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ),
                "subscriber" => (
                    Style::default().fg(Color::Cyan),
                    Style::default().fg(Color::Green),
                ),
                _ => (
                    Style::default().fg(Color::DarkGray),
                    Style::default().fg(Color::White),
                ),
            };
            let edge_label = match row.edge_type.as_str() {
                "origin" => "EVENT",
                "subscribes_to" => "SUBS",
                "publishes" => "PUB",
                "truncated" => "STOP",
                other => other,
            };
            let line = Line::from(vec![
                Span::raw(indent),
                Span::styled(format!("[{edge_label:<6}] "), prefix_style),
                Span::styled(row.object.clone(), Style::default().fg(Color::DarkGray)),
                Span::raw("."),
                Span::styled(row.name.clone(), name_style),
            ]);
            ListItem::new(line)
        })
        .collect();

    let title = if view.rows.is_empty() {
        " Event Chain (no results) "
    } else {
        " Event Chain (j/k navigate, Esc back to search) "
    };

    let list = List::new(items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(title)
                .border_style(list_style),
        )
        .highlight_style(
            Style::default()
                .bg(Color::Blue)
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol(">> ");
    f.render_stateful_widget(list, chunks[1], &mut view.list_state);

    f.render_widget(
        Paragraph::new(view.status.clone()).style(Style::default().fg(Color::DarkGray)),
        chunks[2],
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::views::lookup::tests::{SlowDaemon, until};
    use crossterm::event::KeyEvent;

    /// A daemon with the publisher `Publisher::OnFoo<name>` for each search.
    fn app_with_slow_daemon() -> (SlowDaemon, App) {
        let (daemon, lookup) = SlowDaemon::new(|method, params| match method {
            "events" => Ok(serde_json::json!([{
                "objectName": "Publisher",
                "methodName": format!("OnFoo{}", params["name"].as_str().unwrap()),
            }])),
            _ => Ok(serde_json::json!([{
                "depth": 0, "edgeType": "root", "nodeType": "Publisher",
                "name": params["event"], "object": "Publisher",
            }])),
        });
        let mut app = App::for_test();
        app.event_chain.lookup = lookup;
        (daemon, app)
    }

    fn press(app: &mut App, keys: &[KeyCode]) {
        for key in keys {
            handle_event_chain_key(app, KeyEvent::from(*key));
        }
    }

    #[test]
    fn typing_goes_on_while_the_daemon_is_slow_and_the_last_query_wins() {
        let (daemon, mut app) = app_with_slow_daemon();
        press(&mut app, &[KeyCode::Char('a'), KeyCode::Char('b')]);
        daemon.wait_for(1);
        press(&mut app, &['c', 'd', 'e'].map(KeyCode::Char));
        assert_eq!(app.event_chain.query, "abcde");
        daemon.answer_one();
        daemon.wait_for(2);
        app.event_chain.poll();
        assert!(
            app.event_chain.suggestions.is_empty(),
            "a late answer shows"
        );
        daemon.answer_one();
        until(|| {
            app.event_chain.poll();
            !app.event_chain.suggestions.is_empty()
        });
        assert_eq!(app.event_chain.suggestions, ["Publisher::OnFooabcde"]);
        let seen = daemon.seen.lock().unwrap().clone();
        assert_eq!(seen[1]["name"], "abcde");
        assert_eq!(seen.len(), 2, "the queries in between are skipped");
    }

    #[test]
    fn backspace_to_empty_drops_the_query_in_flight() {
        let (daemon, mut app) = app_with_slow_daemon();
        press(&mut app, &[KeyCode::Char('a'), KeyCode::Char('b')]);
        daemon.wait_for(1);
        press(&mut app, &[KeyCode::Backspace, KeyCode::Backspace]);
        assert!(!app.lookup_in_flight());
        daemon.answer_one();
        // A second question shows that the first answer has gone through.
        press(&mut app, &[KeyCode::Char('x'), KeyCode::Char('y')]);
        daemon.wait_for(2);
        app.event_chain.poll();
        assert!(app.event_chain.suggestions.is_empty());
        press(&mut app, &[KeyCode::Esc]);
        assert_eq!(app.event_chain.query, "");
        assert!(!app.lookup_in_flight());
    }

    #[test]
    fn a_suggestion_is_traced_and_the_trace_takes_the_focus() {
        let (daemon, mut app) = app_with_slow_daemon();
        press(&mut app, &[KeyCode::Char('a'), KeyCode::Char('b')]);
        daemon.answer_one();
        until(|| {
            app.event_chain.poll();
            !app.event_chain.suggestions.is_empty()
        });
        press(&mut app, &[KeyCode::Down, KeyCode::Enter]);
        daemon.answer_one();
        until(|| {
            app.event_chain.poll();
            !app.event_chain.rows.is_empty()
        });
        assert_eq!(app.event_chain.rows[0].name, "OnFooab");
        assert!(!app.event_chain.input_focused);
        assert_eq!(app.event_chain.list_state.selected(), Some(0));
    }
}
