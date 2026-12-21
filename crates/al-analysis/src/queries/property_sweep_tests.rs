//! Sweep over every `Name = value;` property line of an AL project.
//!
//! Each line is cut back to `Name = ` with no value and no semicolon, the
//! state a user is in while typing, and completion runs at the end of it.
//! No answer may hold a built-in function, and a Boolean or enum property
//! must offer the value the project wrote.
//!
//! The fixture project runs in the normal test suite. Set
//! `AL_PROPERTY_SWEEP_DIR` to an app's source folder and run the ignored
//! `property_sweep_corpus` test to sweep a larger app.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use al_syntax::property_catalog::property_catalog;
use al_syntax::property_position::{property_position_at, PropertyPosition};
use al_workspace::Workspace;
use url::Url;

use super::completions::completions_native;
use super::Position;

/// Built-in functions that a property value never takes.
const GLOBALS: [&str; 5] = [
    "ClearAll",
    "Commit",
    "ApplicationPath",
    "Abs",
    "CompanyName",
];

#[derive(Default)]
struct Sweep {
    positions: usize,
    /// Lines that continue the statement above, such as the rest of a
    /// `where` clause.
    continuation_lines: usize,
    /// Property name positions (the line cut back to its indentation).
    name_positions: usize,
    /// Lines shaped like a property that the position detector refused.
    not_detected: Vec<String>,
    by_property: BTreeMap<String, usize>,
    empty_by_parser: BTreeMap<String, usize>,
    globals: Vec<String>,
    missing_written_value: Vec<String>,
    missing_written_name: Vec<String>,
}

/// The line starts a statement: the code line above ends with `;`, `{`
/// or `}`. Comment and directive lines are passed over.
fn starts_statement(lines: &[&str], index: usize) -> bool {
    lines[..index]
        .iter()
        .rev()
        .map(|line| line.trim())
        .find(|line| !line.is_empty() && !line.starts_with("//") && !line.starts_with('#'))
        .is_none_or(|line| {
            let code = line.split("//").next().unwrap_or(line).trim_end();
            code.ends_with(';') || code.ends_with('{') || code.ends_with('}')
        })
}

/// Every table that declares the property marks it deprecated.
fn deprecated_everywhere(name: &str) -> bool {
    property_catalog()
        .contexts
        .values()
        .flatten()
        .filter(|info| info.name.eq_ignore_ascii_case(name))
        .all(|info| info.deprecated.is_some())
}

fn al_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).expect("readable folder") {
            let path = entry.expect("folder entry").path();
            if path.is_dir() {
                stack.push(path);
            } else if path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("al"))
            {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}

/// Splits `  Name = value;` into the name, the byte offset just after
/// `= ` and the written value. Returns None for any other line.
fn property_line(line: &str) -> Option<(&str, usize, &str)> {
    let trimmed = line.trim_start();
    let name_len = trimmed
        .find(|c: char| !c.is_ascii_alphanumeric())
        .unwrap_or(trimmed.len());
    if name_len == 0 || !trimmed.as_bytes()[0].is_ascii_alphabetic() {
        return None;
    }
    let name = &trimmed[..name_len];
    let rest = trimmed[name_len..].trim_start();
    let value = rest.strip_prefix('=')?.trim();
    let value = value.strip_suffix(';')?.trim_end();
    if value.is_empty() {
        return None;
    }
    let indent = line.len() - trimmed.len();
    Some((name, indent + name_len + " = ".len(), value))
}

/// The parsers of every context that declares the property.
fn parsers_of(name: &str) -> Vec<String> {
    property_catalog()
        .contexts
        .values()
        .flatten()
        .filter(|info| info.name.eq_ignore_ascii_case(name))
        .map(|info| info.parser.clone())
        .collect()
}

fn sweep(dir: &Path) -> Sweep {
    let workspace = Workspace::new();
    workspace
        .file_index
        .scan(dir)
        .expect("scan the project folder");
    let files: Vec<(Url, String)> = al_files(dir)
        .into_iter()
        .map(|path| {
            let text = std::fs::read_to_string(&path).expect("readable AL file");
            (Url::from_file_path(&path).expect("absolute path"), text)
        })
        .collect();
    for (uri, text) in &files {
        workspace.documents.open(uri.clone(), text.clone()).unwrap();
    }

    let mut result = Sweep::default();
    for (uri, text) in &files {
        let lines: Vec<&str> = text.split('\n').collect();
        for (index, line) in lines.iter().enumerate() {
            let line = line.trim_end_matches('\r');
            let Some((name, cut, written)) = property_line(line) else {
                continue;
            };
            let parsers = parsers_of(name);
            if parsers.is_empty() {
                continue;
            }
            let mut edited: Vec<String> = lines.iter().map(|line| line.to_string()).collect();
            edited[index] = format!("{} = ", &line[..cut - " = ".len()]);
            let edited = edited.join("\n");
            let where_ = format!("{}:{}", uri.path(), index + 1);

            let line_start: usize = lines[..index].iter().map(|line| line.len() + 1).sum();
            let offset = line_start + cut;
            // `Type = const(Item)` on a continuation line of a `where` clause
            // is a field filter.
            if !starts_statement(&lines, index) {
                result.continuation_lines += 1;
                continue;
            }
            match property_position_at(&edited, offset) {
                Some(PropertyPosition::Value { property, .. })
                    if property.eq_ignore_ascii_case(name) => {}
                _ => {
                    result
                        .not_detected
                        .push(format!("{where_} {}", line.trim()));
                    continue;
                }
            }

            workspace.documents.open(uri.clone(), edited).unwrap();
            let position = Position {
                line: index as u32,
                character: cut as u32,
            };
            let items = completions_native(&workspace, uri, position).unwrap();
            workspace.documents.open(uri.clone(), text.clone()).unwrap();

            result.positions += 1;
            *result.by_property.entry(name.to_string()).or_default() += 1;
            if items.is_empty() {
                *result
                    .empty_by_parser
                    .entry(parsers[0].clone())
                    .or_default() += 1;
            }
            let offered = |label: &str| {
                items
                    .iter()
                    .any(|item| item.label.eq_ignore_ascii_case(label))
            };
            for global in GLOBALS {
                if offered(global) {
                    result
                        .globals
                        .push(format!("{where_} {name} offered {global}"));
                }
            }
            let every_context_is = |parser: &str| parsers.iter().all(|p| p == parser);
            let bare = written.trim_matches('"');
            if (every_context_is("Boolean") || every_context_is("EnumLiteral"))
                && !written.contains(',')
                && !offered(bare)
            {
                result
                    .missing_written_value
                    .push(format!("{where_} {name} = {written}"));
            }

            // The same line cut back to its indentation is a name position.
            let indent = line.len() - line.trim_start().len();
            let mut edited: Vec<String> = lines.iter().map(|line| line.to_string()).collect();
            edited[index] = line[..indent].to_string();
            let edited = edited.join("\n");
            if !matches!(
                property_position_at(&edited, line_start + indent),
                Some(PropertyPosition::Name { .. })
            ) {
                result
                    .not_detected
                    .push(format!("{where_} name position of {name}"));
                continue;
            }
            workspace.documents.open(uri.clone(), edited).unwrap();
            let position = Position {
                line: index as u32,
                character: indent as u32,
            };
            let items = completions_native(&workspace, uri, position).unwrap();
            workspace.documents.open(uri.clone(), text.clone()).unwrap();
            result.name_positions += 1;
            let offered = |label: &str| {
                items
                    .iter()
                    .any(|item| item.label.eq_ignore_ascii_case(label))
            };
            for global in GLOBALS {
                if offered(global) {
                    result
                        .globals
                        .push(format!("{where_} name position offered {global}"));
                }
            }
            if !offered(name) && !deprecated_everywhere(name) {
                result.missing_written_name.push(format!("{where_} {name}"));
            }
        }
    }
    result
}

fn print(sweep: &Sweep) {
    eprintln!("positions: {}", sweep.positions);
    eprintln!("continuation lines skipped: {}", sweep.continuation_lines);
    eprintln!("name positions: {}", sweep.name_positions);
    eprintln!("by property: {:?}", sweep.by_property);
    eprintln!("empty answers by parser: {:?}", sweep.empty_by_parser);
    eprintln!(
        "not detected: {} {:#?}",
        sweep.not_detected.len(),
        sweep.not_detected
    );
    eprintln!("globals: {} {:#?}", sweep.globals.len(), sweep.globals);
    eprintln!(
        "written value missing: {} {:#?}",
        sweep.missing_written_value.len(),
        sweep.missing_written_value
    );
    eprintln!(
        "written name missing: {} {:#?}",
        sweep.missing_written_name.len(),
        sweep.missing_written_name
    );
}

fn assert_clean(sweep: &Sweep) {
    print(sweep);
    assert!(sweep.positions > 0, "the sweep found no property lines");
    assert!(
        sweep.globals.is_empty(),
        "globals offered: {:#?}",
        sweep.globals
    );
    assert!(
        sweep.missing_written_value.is_empty(),
        "written values missing: {:#?}",
        sweep.missing_written_value
    );
    assert!(
        sweep.missing_written_name.is_empty(),
        "written names missing: {:#?}",
        sweep.missing_written_name
    );
    assert!(
        sweep.not_detected.is_empty(),
        "property lines not detected: {:#?}",
        sweep.not_detected
    );
}

#[test]
fn property_sweep_fixture_project() {
    let dir =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../al-test-harness/data/test_al_project/src");
    let sweep = sweep(&dir);
    assert!(sweep.positions >= 50, "only {} positions", sweep.positions);
    assert!(
        sweep.name_positions >= 50,
        "only {} name positions",
        sweep.name_positions
    );
    assert_eq!(
        sweep.continuation_lines, 0,
        "the fixture has no where clauses"
    );
    assert_clean(&sweep);
}

#[test]
#[ignore = "set AL_PROPERTY_SWEEP_DIR to an app source folder"]
fn property_sweep_corpus() {
    let dir = std::env::var("AL_PROPERTY_SWEEP_DIR").expect("AL_PROPERTY_SWEEP_DIR is set");
    assert_clean(&sweep(Path::new(&dir)));
}
