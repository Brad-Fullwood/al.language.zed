//! Profiler view: the loaded profile's hot procedures and their call sites.

use crossterm::event::KeyCode;
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    widgets::{Block, Borders, Cell, Paragraph, Row, Table, TableState},
};

use crate::{
    App, MAX_INPUT_LEN, input_focused_style, truncate_with_ellipsis, wrap_next, wrap_prev,
};

#[derive(Debug, Clone)]
struct HotspotRow {
    procedure: String,
    object: String,
    self_time_ms: f64,
    total_time_ms: f64,
    hit_count: u64,
}

pub(crate) struct ProfilerView {
    pub(crate) file_path: String,
    pub(crate) input_focused: bool,
    hotspots: Vec<HotspotRow>,
    table_state: TableState,
    status: String,
    /// Total session duration (ms).
    duration_ms: f64,
}

impl ProfilerView {
    pub(crate) fn new() -> Self {
        Self {
            file_path: String::new(),
            input_focused: true,
            hotspots: Vec::new(),
            table_state: TableState::default(),
            status: String::from("Enter path to .alcpuprofile and press Enter to load"),
            duration_ms: 0.0,
        }
    }

    /// Parse a Chrome-style `.alcpuprofile` JSON file and populate `hotspots`.
    fn load_profile(&mut self) {
        let path = self.file_path.trim().to_string();
        if path.is_empty() {
            self.status = "No file path entered".to_string();
            return;
        }
        // The same bound `al_bc::profiling::analyze_profile_file` enforces.
        // Without it, typing the path of a multi-gigabyte file froze the TUI
        // on its single thread with no redraw and no way to cancel, then
        // OOMed — the one safeguard this port did not carry over.
        match std::fs::metadata(&path) {
            Ok(metadata) if metadata.len() > al_types::MAX_PROFILE_FILE_BYTES => {
                self.status = format!(
                    "Profile is {} bytes, over the {} byte limit",
                    metadata.len(),
                    al_types::MAX_PROFILE_FILE_BYTES
                );
                return;
            }
            Ok(_) => {}
            Err(e) => {
                self.status = format!("Cannot read file: {e}");
                return;
            }
        }
        let data = match std::fs::read(&path) {
            Ok(d) => d,
            Err(e) => {
                self.status = format!("Cannot read file: {e}");
                return;
            }
        };
        // Strip UTF-8 BOM if present
        let data = if data.starts_with(&[0xEF, 0xBB, 0xBF]) {
            &data[3..]
        } else {
            &data[..]
        };

        let json: serde_json::Value = match serde_json::from_slice(data) {
            Ok(v) => v,
            Err(e) => {
                self.status = format!("JSON parse error: {e}");
                return;
            }
        };

        let reading = match al_types::profile_timing::read_profile(&json) {
            Ok(reading) => reading,
            Err(reason) => {
                self.status = format!("This is not a readable CPU profile: {reason}");
                return;
            }
        };

        let start = json
            .get("startTime")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        let end = json.get("endTime").and_then(|v| v.as_f64()).unwrap_or(0.0);
        // Chrome profiles use microseconds
        self.duration_ms = (end - start) / 1000.0;

        let nodes = match json.get("nodes").and_then(|v| v.as_array()) {
            Some(nodes) if reading.timing.is_some() => nodes,
            _ => {
                self.status = reading.message().to_string();
                return;
            }
        };

        // Cap the number of nodes we iterate. A malformed or untrusted
        // profile could declare millions of nodes; iterating all of them in the
        // synchronous TUI would freeze the UI. Real BC CPU profiles are far
        // smaller than this bound.
        const MAX_PROFILE_NODES: usize = 500_000;
        let truncated = nodes.len() > MAX_PROFILE_NODES;
        let nodes = if truncated {
            &nodes[..MAX_PROFILE_NODES]
        } else {
            &nodes[..]
        };

        // Self and total times for every node, including the root and idle nodes
        // the display skips, so each total rolls up its whole call tree. The CLI
        // analyser calls the same function.
        let times = al_types::profile_timing::node_times(&json, nodes);

        let mut rows: Vec<HotspotRow> = Vec::new();
        for node in nodes {
            let hit_count = node.get("hitCount").and_then(|v| v.as_u64()).unwrap_or(0);
            if hit_count == 0 {
                continue;
            }
            let node_id = node.get("id").and_then(|v| v.as_u64());
            let call_frame = node.get("callFrame").unwrap_or(&serde_json::Value::Null);
            let function_name = call_frame
                .get("functionName")
                .and_then(|v| v.as_str())
                .unwrap_or("(unknown)")
                .to_string();
            let url = call_frame
                .get("url")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();

            if function_name == "(root)"
                || function_name == "(idle)"
                || function_name == "(garbage collector)"
            {
                continue;
            }

            let node_time = node_id.and_then(|id| times.get(&id).copied());
            rows.push(HotspotRow {
                procedure: function_name,
                object: url,
                self_time_ms: node_time.map_or(0.0, |t| t.self_ms),
                total_time_ms: node_time.map_or(0.0, |t| t.total_ms),
                hit_count,
            });
        }

        rows.sort_by(|a, b| {
            b.self_time_ms
                .partial_cmp(&a.self_time_ms)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        let count = rows.len();
        self.hotspots = rows;
        self.status = if count == 0 {
            "No hotspots found in profile (all hitCount=0?)".to_string()
        } else if truncated {
            format!(
                "{count} hotspots loaded (profile truncated to first {MAX_PROFILE_NODES} nodes), duration {:.1}ms",
                self.duration_ms
            )
        } else {
            format!(
                "{count} hotspots loaded, duration {:.1}ms",
                self.duration_ms
            )
        };
        self.status = format!("{}. {}", self.status, reading.message());
        if !self.hotspots.is_empty() {
            self.table_state.select(Some(0));
            self.input_focused = false;
        }
    }

    fn next_row(&mut self) {
        self.select(wrap_next);
    }

    fn prev_row(&mut self) {
        self.select(wrap_prev);
    }

    fn select(&mut self, step: fn(Option<usize>, usize) -> usize) {
        if !self.hotspots.is_empty() {
            let row = step(self.table_state.selected(), self.hotspots.len());
            self.table_state.select(Some(row));
        }
    }
}

pub(crate) fn handle_profiler_key(app: &mut App, key: crossterm::event::KeyEvent) {
    let view = &mut app.profiler;
    if view.input_focused {
        match key.code {
            KeyCode::Char(c) => {
                if view.file_path.len() < MAX_INPUT_LEN {
                    view.file_path.push(c);
                }
            }
            KeyCode::Backspace => {
                view.file_path.pop();
            }
            KeyCode::Esc => {
                view.file_path.clear();
                view.hotspots.clear();
                view.table_state.select(None);
                view.status = "Cleared".to_string();
            }
            KeyCode::Enter => {
                view.load_profile();
            }
            KeyCode::Down | KeyCode::Tab => {
                if !view.hotspots.is_empty() {
                    view.input_focused = false;
                    view.table_state.select(Some(0));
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
            _ => {}
        }
    }
}

const HIGHLIGHT: &str = ">> ";

#[derive(Clone, Copy, PartialEq)]
enum Field {
    Procedure,
    Object,
    SelfTime,
    TotalTime,
    Hits,
}

struct Column {
    field: Field,
    width: u16,
}

/// The columns that fit in `width`. The procedure and its self time are in
/// every set. The object and the total time need 60 columns, the hits 70.
fn profiler_columns(width: u16) -> Vec<Column> {
    let figures: &[(Field, u16)] = match width {
        0..60 => &[(Field::SelfTime, 10)],
        60..70 => &[(Field::SelfTime, 10), (Field::TotalTime, 10)],
        _ => &[
            (Field::SelfTime, 10),
            (Field::TotalTime, 10),
            (Field::Hits, 8),
        ],
    };
    // One blank column goes before each figure, the default spacing of a table.
    let taken: u16 = figures.iter().map(|(_, width)| width + 1).sum();
    let names = width.saturating_sub(HIGHLIGHT.len() as u16 + taken);
    let names = if width < 60 {
        vec![(Field::Procedure, names)]
    } else {
        let object = names.saturating_sub(1) * 2 / 5;
        vec![
            (Field::Procedure, names.saturating_sub(1 + object)),
            (Field::Object, object),
        ]
    };
    names
        .iter()
        .chain(figures)
        .map(|&(field, width)| Column { field, width })
        .collect()
}

impl Column {
    fn heading(&self) -> Cell<'static> {
        self.aligned(match self.field {
            Field::Procedure => "Procedure".to_string(),
            Field::Object => "Object/File".to_string(),
            Field::SelfTime => "Self(ms)".to_string(),
            Field::TotalTime => "Total(ms)".to_string(),
            Field::Hits => "Hits".to_string(),
        })
    }

    fn cell(&self, row: &HotspotRow) -> Cell<'static> {
        let (text, color) = match self.field {
            Field::Procedure => (row.procedure.clone(), Color::Green),
            Field::Object => (row.object.clone(), Color::DarkGray),
            Field::SelfTime => (format!("{:.1}", row.self_time_ms), Color::Yellow),
            Field::TotalTime => (format!("{:.1}", row.total_time_ms), Color::White),
            Field::Hits => (row.hit_count.to_string(), Color::Magenta),
        };
        self.aligned(text).style(Style::default().fg(color))
    }

    fn aligned(&self, text: String) -> Cell<'static> {
        let width = usize::from(self.width);
        match self.field {
            Field::Procedure | Field::Object => Cell::from(truncate_with_ellipsis(&text, width)),
            _ => Cell::from(format!("{text:>width$}")),
        }
    }
}

pub(crate) fn render_profiler(f: &mut Frame, area: Rect, view: &mut ProfilerView) {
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
        .title(" Profile Path (.alcpuprofile, Enter to load, Tab to navigate) ")
        .border_style(input_style);
    let input_inner = input_block.inner(chunks[0]);
    f.render_widget(input_block, chunks[0]);
    f.render_widget(
        Paragraph::new(format!("{}{}", view.file_path, cursor))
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

    let title = if view.hotspots.is_empty() {
        " Hotspots "
    } else {
        " Hotspots (j/k navigate, Esc back to input) "
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .title(title)
        .border_style(list_style);

    if view.hotspots.is_empty() {
        f.render_widget(
            Paragraph::new("No profile loaded. Enter a path above and press Enter")
                .style(Style::default().fg(Color::DarkGray))
                .block(block),
            chunks[1],
        );
    } else {
        let columns = profiler_columns(block.inner(chunks[1]).width);
        let table = Table::new(
            view.hotspots
                .iter()
                .map(|hotspot| Row::new(columns.iter().map(|column| column.cell(hotspot)))),
            columns
                .iter()
                .map(|column| Constraint::Length(column.width)),
        )
        .header(
            Row::new(columns.iter().map(Column::heading)).style(
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
        )
        .block(block)
        .row_highlight_style(
            Style::default()
                .bg(Color::Blue)
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol(HIGHLIGHT);
        f.render_stateful_widget(table, chunks[1], &mut view.table_state);
    }

    f.render_widget(
        Paragraph::new(view.status.clone()).style(Style::default().fg(Color::DarkGray)),
        chunks[2],
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_profile_handles_large_node_arrays() {
        // One real hotspot followed by many empty nodes; exercises the bounded
        // iteration path introduced by the node-count cap.
        let mut nodes = vec![serde_json::json!({
            "id": 1,
            "hitCount": 5u64,
            "callFrame": { "functionName": "DoWork", "url": "Cod50000.al" }
        })];
        for _ in 0..1000 {
            nodes.push(serde_json::json!({ "hitCount": 0u64 }));
        }
        let profile = serde_json::json!({
            "startTime": 0.0,
            "endTime": 1_000_000.0,
            "nodes": nodes,
        });

        let path = std::env::temp_dir().join(format!(
            "al-explorer-test-profile-{}-{}.alcpuprofile",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&path, serde_json::to_vec(&profile).unwrap()).unwrap();

        let mut view = ProfilerView::new();
        view.file_path = path.to_string_lossy().into_owned();
        view.load_profile();
        std::fs::remove_file(&path).ok();

        assert_eq!(view.hotspots.len(), 1);
        assert_eq!(view.hotspots[0].procedure, "DoWork");
        assert!(!view.status.contains("truncated"));
    }

    /// Write `profile` to a unique temp `.alcpuprofile`, load it through the
    /// real `load_profile` parse path, then clean up.
    fn load_view(profile: &serde_json::Value) -> ProfilerView {
        let path = std::env::temp_dir().join(format!(
            "al-explorer-test-profile-{}-{}.alcpuprofile",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&path, serde_json::to_vec(profile).unwrap()).unwrap();
        let mut view = ProfilerView::new();
        view.file_path = path.to_string_lossy().into_owned();
        view.load_profile();
        std::fs::remove_file(&path).ok();
        view
    }

    #[test]
    fn time_based_self_time_outranks_hit_count() {
        // "Fast" is sampled often (10 hits) but each sample is cheap (1000 µs
        // inclusive => 1 ms total). "Slow" is sampled rarely (3 hits) but each
        // sample is expensive (15000 µs => 15 ms total). A hit-count ranking
        // would put Fast first; the sampleExecutionTimes ranking must put Slow first.
        let mut samples: Vec<u64> = Vec::new();
        let mut time_deltas: Vec<u64> = Vec::new();
        let mut execution_times: Vec<u64> = Vec::new();
        for _ in 0..10 {
            samples.push(2);
            time_deltas.push(100);
            execution_times.push(1000);
        }
        for _ in 0..3 {
            samples.push(3);
            time_deltas.push(5000);
            execution_times.push(15000);
        }

        let profile = serde_json::json!({
            "startTime": 0.0,
            "endTime": 1_000_000.0,
            "nodes": [
                { "id": 1, "hitCount": 0u64, "callFrame": { "functionName": "(root)", "url": "" } },
                { "id": 2, "hitCount": 10u64, "callFrame": { "functionName": "Fast", "url": "Cod1.al" } },
                { "id": 3, "hitCount": 3u64, "callFrame": { "functionName": "Slow", "url": "Cod2.al" } },
            ],
            "samples": samples,
            "timeDeltas": time_deltas,
            "sampleExecutionTimes": execution_times,
        });

        let view = load_view(&profile);

        assert_eq!(view.hotspots.len(), 2);
        // Time-based ranking: Slow (15 ms) beats Fast (1 ms) despite fewer hits.
        assert_eq!(view.hotspots[0].procedure, "Slow");
        assert!((view.hotspots[0].self_time_ms - 15.0).abs() < 1e-9);
        assert_eq!(view.hotspots[0].hit_count, 3);
        assert_eq!(view.hotspots[1].procedure, "Fast");
        assert!((view.hotspots[1].self_time_ms - 1.0).abs() < 1e-9);
        assert_eq!(view.hotspots[1].hit_count, 10);
    }

    #[test]
    fn mismatched_samples_and_time_deltas_lengths_handled() {
        // samples has 4 entries, sampleExecutionTimes only 2: a malformed profile.
        // node_times must use the common prefix (length 2) without panicking, and
        // node 2 takes its last inclusive time, 6000 µs => 6 ms.
        let profile = serde_json::json!({
            "startTime": 0.0,
            "endTime": 1_000_000.0,
            "nodes": [
                { "id": 2, "hitCount": 4u64, "callFrame": { "functionName": "Maybe", "url": "Cod3.al" } },
            ],
            "samples": [2u64, 2u64, 2u64, 2u64],
            "timeDeltas": [3000u64, 3000u64],
            "sampleExecutionTimes": [6000u64, 6000u64],
        });

        let view = load_view(&profile);

        assert_eq!(view.hotspots.len(), 1);
        assert_eq!(view.hotspots[0].procedure, "Maybe");
        assert!((view.hotspots[0].self_time_ms - 6.0).abs() < 1e-9);
        assert_eq!(view.hotspots[0].hit_count, 4);
    }

    #[test]
    fn the_status_says_what_the_profile_holds() {
        let status = |profile| load_view(&profile).status;
        assert!(status(serde_json::json!({ "kind": 1 })).contains("empty"));
        assert!(status(serde_json::json!({ "any": "value" })).contains("not a readable"));
        let hits = serde_json::json!({
            "nodes": [{ "id": 1, "hitCount": 2, "callFrame": { "functionName": "A" } }],
        });
        assert!(status(hits).contains("estimates"));
    }

    #[test]
    fn falls_back_to_hit_count_without_samples() {
        // No samples/timeDeltas at all: self time falls back to 1 ms per hit.
        let profile = serde_json::json!({
            "startTime": 0.0,
            "endTime": 1_000_000.0,
            "nodes": [
                { "id": 2, "hitCount": 7u64, "callFrame": { "functionName": "Legacy", "url": "Cod4.al" } },
            ],
        });

        let view = load_view(&profile);

        assert_eq!(view.hotspots.len(), 1);
        assert_eq!(view.hotspots[0].procedure, "Legacy");
        assert!((view.hotspots[0].self_time_ms - 7.0).abs() < 1e-9);
    }

    #[test]
    fn total_time_rolls_up_the_call_tree() {
        // root(1) -> A(2) -> B(3). A self=1ms, B self=4ms.
        // A.total = 1 + 4 = 5ms; B.total = 4ms (leaf). B outranks A by self-time.
        let profile = serde_json::json!({
            "startTime": 0.0,
            "endTime": 1_000_000.0,
            "nodes": [
                { "id": 1, "hitCount": 0u64, "children": [2u64], "callFrame": { "functionName": "(root)", "url": "" } },
                { "id": 2, "hitCount": 1u64, "children": [3u64], "callFrame": { "functionName": "A", "url": "Cod1.al" } },
                { "id": 3, "hitCount": 1u64, "callFrame": { "functionName": "B", "url": "Cod2.al" } },
            ],
            "samples": [2u64, 3u64],
            "timeDeltas": [1000u64, 4000u64],
            "sampleExecutionTimes": [5000u64, 4000u64],
        });

        let view = load_view(&profile);
        let a = view
            .hotspots
            .iter()
            .find(|h| h.procedure == "A")
            .expect("A");
        let b = view
            .hotspots
            .iter()
            .find(|h| h.procedure == "B")
            .expect("B");
        assert!((a.self_time_ms - 1.0).abs() < 1e-9);
        assert!(
            (a.total_time_ms - 5.0).abs() < 1e-9,
            "A.total should roll up B: {}",
            a.total_time_ms
        );
        assert!((b.self_time_ms - 4.0).abs() < 1e-9);
        assert!(
            (b.total_time_ms - 4.0).abs() < 1e-9,
            "B is a leaf: {}",
            b.total_time_ms
        );
    }

    #[test]
    fn tui_matches_cli_on_generator_profile() {
        // The profile from al-bc's `generator_profile` fixture. A's inclusive time
        // is 8 ms and its child B is 3 ms, so A self is 5 ms. B is a leaf, 3 ms.
        let profile = serde_json::json!({
            "startTime": 0,
            "endTime": 10000,
            "nodes": [
                { "id": 1, "callFrame": { "functionName": "(root)", "url": "" }, "hitCount": 0, "children": [2] },
                { "id": 2, "callFrame": { "functionName": "A", "url": "a.al" }, "hitCount": 2, "children": [3] },
                { "id": 3, "callFrame": { "functionName": "B", "url": "b.al" }, "hitCount": 3, "children": [] }
            ],
            "samples": [1, 2, 3],
            "timeDeltas": [10000, 2000, 5000],
            "sampleExecutionTimes": [10000, 8000, 3000]
        });

        let view = load_view(&profile);
        let a = view
            .hotspots
            .iter()
            .find(|h| h.procedure == "A")
            .expect("A");
        let b = view
            .hotspots
            .iter()
            .find(|h| h.procedure == "B")
            .expect("B");
        assert_eq!(a.self_time_ms, 5.0);
        assert_eq!(b.self_time_ms, 3.0);
    }
}
