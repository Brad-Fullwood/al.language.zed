//! Call graph view: callers and callees of the selected procedure, fetched
//! from the daemon and navigated as a stack of visited nodes.

use crossterm::event::KeyCode;
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, List, ListItem, ListState, Paragraph},
};

use crate::views::lookup::Lookup;
use crate::{App, MAX_INPUT_LEN, advance_list_selection, input_focused_style};

#[derive(Debug, Clone)]
struct CallRow {
    label: String,
    kind: CallRowKind,
}

#[derive(Debug, Clone, PartialEq)]
enum CallRowKind {
    Header,
    Entry,
}

pub(crate) struct CallGraphView {
    pub(crate) query: String,
    pub(crate) input_focused: bool,
    rows: Vec<CallRow>,
    list_state: ListState,
    status: String,
    pub(crate) lookup: Lookup,
}

impl CallGraphView {
    pub(crate) fn new(project_root: std::path::PathBuf) -> Self {
        Self {
            query: String::new(),
            input_focused: true,
            rows: Vec::new(),
            list_state: ListState::default(),
            status: String::from("Type a symbol name and press Enter to query"),
            lookup: Lookup::new(project_root),
        }
    }

    fn run_query(&mut self) {
        let symbol = self.query.trim().to_string();
        if symbol.is_empty() {
            self.status = "Enter a symbol name to search".to_string();
            return;
        }
        self.rows.clear();
        self.list_state.select(None);
        self.status = format!("Looking up '{symbol}'…");
        let params = serde_json::json!({ "symbol": symbol });
        self.lookup.ask(vec![("impact", Some(params))]);
    }

    /// An edited query no longer wants the answer of the one before it.
    fn query_edited(&mut self) {
        if self.lookup.is_waiting() {
            self.lookup.cancel();
            self.status = "Press Enter to query".to_string();
        }
    }

    /// Show the answer to the newest query. Called once per frame.
    pub(crate) fn poll(&mut self) {
        let Some(answer) = self.lookup.poll() else {
            return;
        };
        let parsed = answer.and_then(|results| {
            parse_impact_rows(&results[0])
                .map_err(|error| format!("Invalid daemon impact response: {error}"))
        });
        self.status = match parsed {
            Ok((symbol, rows)) => {
                self.rows = rows;
                self.list_state.select(Some(0));
                self.input_focused = false;
                format!(
                    "Impact query complete for '{symbol}'. Use Object.Member \
                     (e.g. Customer.OnBeforePost) to narrow",
                )
            }
            Err(error) => error,
        };
    }

    fn next_row(&mut self) {
        advance_list_selection(&mut self.list_state, self.rows.len(), true);
    }

    fn prev_row(&mut self) {
        advance_list_selection(&mut self.list_state, self.rows.len(), false);
    }
}

fn parse_impact_rows(value: &serde_json::Value) -> Result<(String, Vec<CallRow>), String> {
    let symbol = value
        .get("symbol")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "impact.symbol is not a string".to_string())?
        .to_string();
    let impacted = value
        .get("impacted")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| "impact.impacted is not an array".to_string())?;
    let mut rows = vec![CallRow {
        label: format!("Impact analysis for: {symbol}"),
        kind: CallRowKind::Header,
    }];
    if impacted.is_empty() {
        rows.push(CallRow {
            label: "  (no impacted symbols found)".to_string(),
            kind: CallRowKind::Entry,
        });
        return Ok((symbol, rows));
    }

    let mut by_type: std::collections::BTreeMap<String, Vec<String>> =
        std::collections::BTreeMap::new();
    for (index, entry) in impacted.iter().enumerate() {
        let required_string = |field: &str| {
            entry
                .get(field)
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| format!("impact.impacted[{index}].{field} is not a string"))
        };
        let kind = required_string("k")?;
        let name = required_string("n")?;
        let id = entry
            .get("id")
            .and_then(serde_json::Value::as_i64)
            .ok_or_else(|| format!("impact.impacted[{index}].id is not an integer"))?;
        let reference_type = required_string("type")?.to_string();
        let optional_string = |field: &str| -> Result<Option<&str>, String> {
            match entry.get(field) {
                None => Ok(None),
                Some(value) => value
                    .as_str()
                    .map(Some)
                    .ok_or_else(|| format!("impact.impacted[{index}].{field} is not a string")),
            }
        };
        let mut label = if id > 0 {
            format!("{kind} {id} \"{name}\"")
        } else {
            format!("{kind} \"{name}\"")
        };
        if let Some(field) = optional_string("field")? {
            label.push_str(&format!(" — field \"{field}\""));
        }
        if let Some(procedure) = optional_string("proc")? {
            label.push_str(&format!(" — {procedure}"));
        }
        if let Some(package) = optional_string("package")?
            && !package.is_empty()
        {
            label.push_str(&format!("  [{package}]"));
        }
        by_type.entry(reference_type).or_default().push(label);
    }

    let total: usize = by_type.values().map(Vec::len).sum();
    rows.push(CallRow {
        label: format!("  {total} impacted symbols:"),
        kind: CallRowKind::Header,
    });
    for (reference_type, labels) in by_type {
        rows.push(CallRow {
            label: format!("  {} ({}):", reference_type, labels.len()),
            kind: CallRowKind::Header,
        });
        for label in labels {
            rows.push(CallRow {
                label: format!("    {label}"),
                kind: CallRowKind::Entry,
            });
        }
    }
    Ok((symbol, rows))
}

pub(crate) fn handle_call_graph_key(app: &mut App, key: crossterm::event::KeyEvent) {
    let view = &mut app.call_graph;
    if view.input_focused {
        match key.code {
            KeyCode::Char(c) => {
                if view.query.len() < MAX_INPUT_LEN {
                    view.query.push(c);
                    view.query_edited();
                }
            }
            KeyCode::Backspace => {
                view.query.pop();
                view.query_edited();
            }
            KeyCode::Esc => {
                view.lookup.cancel();
                view.query.clear();
                view.rows.clear();
                view.status = "Cleared".to_string();
            }
            KeyCode::Enter => view.run_query(),
            KeyCode::Down | KeyCode::Tab => {
                if !view.rows.is_empty() {
                    view.input_focused = false;
                    view.list_state.select(Some(0));
                }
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

pub(crate) fn render_call_graph(f: &mut Frame, area: Rect, view: &mut CallGraphView) {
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
        .title(" Symbol Name (Enter to query impact, Tab to navigate results) ")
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

    let items: Vec<ListItem> = view
        .rows
        .iter()
        .map(|row| {
            let style = match row.kind {
                CallRowKind::Header => Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
                CallRowKind::Entry => Style::default().fg(Color::White),
            };
            ListItem::new(Line::from(Span::styled(row.label.clone(), style)))
        })
        .collect();

    let title = if view.rows.is_empty() {
        " Call Graph / Impact (no results) "
    } else {
        " Call Graph / Impact (j/k navigate, Esc back to search) "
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
    use crossterm::event::{KeyCode, KeyEvent};

    fn press(app: &mut App, code: KeyCode) {
        handle_call_graph_key(app, KeyEvent::from(code));
    }

    /// Typing into the query box and clearing it needs no daemon: `Esc` drops
    /// the query, the rows and the status together, so a stale result cannot
    /// outlive the query that produced it.
    #[test]
    fn escape_clears_the_query_and_its_rows() {
        let mut app = App::for_test();
        app.call_graph.input_focused = true;
        for c in "Post".chars() {
            press(&mut app, KeyCode::Char(c));
        }
        assert_eq!(app.call_graph.query, "Post");

        press(&mut app, KeyCode::Backspace);
        assert_eq!(app.call_graph.query, "Pos");

        press(&mut app, KeyCode::Esc);
        assert!(app.call_graph.query.is_empty());
        assert!(app.call_graph.rows.is_empty());
        assert_eq!(app.call_graph.status, "Cleared");
    }

    /// The query box is capped so a paste or a held key cannot grow it without
    /// bound.
    #[test]
    fn the_query_stops_at_the_input_cap() {
        let mut app = App::for_test();
        app.call_graph.input_focused = true;
        for _ in 0..(MAX_INPUT_LEN + 25) {
            press(&mut app, KeyCode::Char('x'));
        }
        assert_eq!(app.call_graph.query.len(), MAX_INPUT_LEN);
    }

    /// With no rows, `Down` and `Tab` keep focus in the query box rather than
    /// moving into an empty list.
    #[test]
    fn focus_stays_in_the_query_box_while_there_are_no_rows() {
        let mut app = App::for_test();
        app.call_graph.input_focused = true;
        press(&mut app, KeyCode::Down);
        assert!(app.call_graph.input_focused);
        press(&mut app, KeyCode::Tab);
        assert!(app.call_graph.input_focused);
    }

    /// In the list, `j` and `k` walk the rows and `Esc` hands focus back to the
    /// query box.
    #[test]
    fn the_row_list_walks_and_returns_focus() {
        let mut app = App::for_test();
        app.call_graph.input_focused = false;
        app.call_graph.rows = vec![
            CallRow {
                label: "Callers".to_string(),
                kind: CallRowKind::Header,
            },
            CallRow {
                label: "Obj.A".to_string(),
                kind: CallRowKind::Entry,
            },
        ];
        app.call_graph.list_state.select(Some(0));

        press(&mut app, KeyCode::Char('j'));
        assert_eq!(app.call_graph.list_state.selected(), Some(1));
        press(&mut app, KeyCode::Char('k'));
        assert_eq!(app.call_graph.list_state.selected(), Some(0));

        press(&mut app, KeyCode::Esc);
        assert!(app.call_graph.input_focused);
    }

    #[test]
    fn an_edited_query_drops_the_answer_of_the_one_before() {
        use crate::views::lookup::tests::{SlowDaemon, until};
        use crossterm::event::KeyEvent;

        let (daemon, lookup) = SlowDaemon::new(|_, params| {
            Ok(serde_json::json!({ "symbol": params["symbol"], "impacted": [] }))
        });
        let mut app = App::for_test();
        app.call_graph.lookup = lookup;
        let press = |app: &mut App, key| handle_call_graph_key(app, KeyEvent::from(key));
        press(&mut app, KeyCode::Char('a'));
        press(&mut app, KeyCode::Enter);
        daemon.wait_for(1);
        press(&mut app, KeyCode::Char('b'));
        assert!(!app.lookup_in_flight());
        daemon.answer_one();
        press(&mut app, KeyCode::Enter);
        daemon.wait_for(2);
        app.call_graph.poll();
        assert!(app.call_graph.rows.is_empty() && app.call_graph.input_focused);
        daemon.answer_one();
        until(|| {
            app.call_graph.poll();
            !app.call_graph.rows.is_empty()
        });
        assert_eq!(app.call_graph.rows[0].label, "Impact analysis for: ab");
        assert!(!app.call_graph.input_focused);
    }
}
