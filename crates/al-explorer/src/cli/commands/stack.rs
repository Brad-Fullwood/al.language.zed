//! Offline navigation from Business Central's Copy details text.
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use al_project::project::load_app_manifest;
use al_syntax::{AlParser, SyntaxDocumentSymbol, SyntaxSymbolKind, same_identifier};
use al_types::regular_file::{read_regular_text_file, read_text_up_to};
use serde::Serialize;

use super::{
    collect_al_files, path_text, print_json, report_error, task_project_root, terminal_text,
};

const MAX_BYTES: u64 = 100_000;
const INPUT_ERROR: &str = "Supply a UTF-8 stack on stdin or in a regular file up to 100000 bytes.";

#[derive(Serialize)]
struct Frame {
    object: String,
    kind: String,
    id: i64,
    member: String,
    offset: u32,
    #[serde(skip)]
    trigger: bool,
    #[serde(skip)]
    owner: Option<String>,
    #[serde(flatten)]
    resolution: Resolution,
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Resolution {
    Declaration { file: PathBuf, line: u32 },
    Missing,
    Ambiguous,
    OtherApp,
}

// DAP and snapshot readers take structured frames. Copy details has no such
// structure, so accept only complete frame records, never arbitrary prefixes.
fn identifier(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.len() > 512 || raw.chars().any(char::is_control) {
        return None;
    }
    if let Some(inner) = raw.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        if inner.replace("\"\"", "").contains('"') {
            return None;
        }
    } else if !raw.starts_with(|c: char| c.is_alphabetic() || c == '_')
        || !raw
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '$'))
    {
        return None;
    }
    al_syntax::clean_identifier_text(raw)
}

// Frame separators can also occur inside a quoted AL name. Use the AL
// scanner so doubled quotes do not end the name early.
fn after_quoted_name(text: &str) -> Option<usize> {
    if text.starts_with('"') {
        Some(al_syntax::context::identifier_closing_quote(text)? + 1)
    } else {
        Some(0)
    }
}

fn parse_frame(record: &str) -> Option<Frame> {
    let record = record.trim();
    let record = record
        .strip_prefix("AL call stack:")
        .unwrap_or(record)
        .trim();
    let start = after_quoted_name(record)?;
    let end = start + record[start..].find(").")?;
    let head = &record[..end];
    let rest = record[end + 2..].trim_start();
    let (object, info) = head.rsplit_once('(')?;
    let mut words = info.split_whitespace();
    let kind = al_syntax::language_data::object_type_by_keyword(words.next()?)?;
    let id = words.next()?.parse::<u32>().ok()?;
    if id == 0 || words.next().is_some() {
        return None;
    }
    let start = after_quoted_name(rest)?;
    let lower = rest[start..].to_ascii_lowercase();
    let at = lower.match_indices(" line ").find_map(|(i, _)| {
        let i = start + i;
        rest[i + 6..]
            .trim_start()
            .starts_with(|c: char| c.is_ascii_digit())
            .then_some(i)
    })?;
    let mut member = rest[..at].trim_end();
    let trigger = member.to_ascii_lowercase().ends_with("(trigger)");
    if trigger {
        member = member[..member.len() - "(trigger)".len()].trim_end();
    }
    let member = identifier(member.strip_suffix("()").unwrap_or(member))?;
    let tail = rest[at + 6..].trim_start();
    let end = tail
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(tail.len());
    let offset = tail[..end].parse().ok()?;
    let suffix = tail[end..].trim();
    let owner = if suffix.is_empty() {
        None
    } else {
        let value = suffix.strip_prefix(['-', '–', '—'])?.trim();
        let version = value.to_ascii_lowercase().rfind(" version ")?;
        let owner = value[..version].trim();
        if !owner.to_ascii_lowercase().contains(" by ")
            || !value[version + 9..]
                .split('.')
                .all(|part| part.parse::<u32>().is_ok())
        {
            return None;
        }
        Some(owner.to_owned())
    };
    Some(Frame {
        object: identifier(object)?,
        kind: kind.keyword.clone(),
        id: id.into(),
        member,
        offset,
        trigger,
        owner,
        resolution: Resolution::Missing,
    })
}

fn parse(text: &str) -> Result<Vec<Frame>, &'static str> {
    let text = text
        .replace('\u{a0}', " ")
        .replace("\\r\\n", "\n")
        .replace("\\n\"", "\n\"");
    let mut frames = Vec::new();
    for record in text.split(['\r', '\n', '\\']) {
        if let Some(frame) = parse_frame(record) {
            if frames.len() == 100 {
                return Err("Supply at most 100 AL frames.");
            }
            frames.push(frame);
        }
    }
    if frames.is_empty() {
        return Err("No AL frames found. Include object IDs and relative line numbers.");
    }
    Ok(frames)
}

impl Frame {
    fn visit(&mut self, symbol: &SyntaxDocumentSymbol, parent: Option<&str>, file: &Path) {
        let trigger =
            symbol.kind == SyntaxSymbolKind::Event && symbol.detail.as_deref() == Some("trigger");
        if trigger || symbol.kind == SyntaxSymbolKind::Function {
            let matches = same_identifier(&self.member, &symbol.name)
                || (trigger
                    && [" - ", "."].iter().any(|sep| {
                        self.member.rsplit_once(sep).is_some_and(|(owner, name)| {
                            parent.is_some_and(|p| same_identifier(p, owner))
                                && same_identifier(name, &symbol.name)
                        })
                    }));
            if matches && (!self.trigger || trigger) {
                self.resolution = match self.resolution {
                    Resolution::Missing => Resolution::Declaration {
                        file: file.to_owned(),
                        line: symbol.selection_range.start.line + 1,
                    },
                    _ => Resolution::Ambiguous,
                };
            }
            return;
        }
        for child in symbol.children.iter().flatten() {
            self.visit(child, Some(&symbol.name), file);
        }
    }
}

fn resolve(root: &Path, frames: &mut [Frame]) -> Result<(), &'static str> {
    let app = load_app_manifest(root)
        .map_err(|_| "Select an AL app with a valid app.json using --project DIR.")?;
    let owner = format!("{} by {}", app.name, app.publisher);
    for frame in &mut *frames {
        if frame
            .owner
            .as_ref()
            .is_some_and(|o| !same_identifier(o, &owner))
        {
            frame.resolution = Resolution::OtherApp;
        }
    }
    if frames
        .iter()
        .all(|f| matches!(f.resolution, Resolution::OtherApp))
    {
        return Ok(());
    }
    let mut parser = AlParser::new();
    for file in collect_al_files(root).map_err(|_| "Cannot enumerate local AL files.")? {
        // A nested app has its own identity, even if its object IDs overlap.
        if file
            .ancestors()
            .skip(1)
            .take_while(|p| *p != root)
            .any(|p| p.join("app.json").exists())
        {
            continue;
        }
        if file.to_str().is_none() {
            return Err("Cannot represent an AL source path as UTF-8.");
        }
        let source = read_regular_text_file(&file, 16 * 1024 * 1024)
            .ok()
            .flatten()
            .ok_or("Cannot read a local AL source file as UTF-8 within 16 MiB.")?;
        let tree = parser.parse(&source).tree;
        for object in al_syntax::find_object_declarations(&tree, &source) {
            let mut symbols = None;
            for frame in &mut *frames {
                if matches!(
                    frame.resolution,
                    Resolution::OtherApp | Resolution::Ambiguous
                ) || object.id != Some(frame.id)
                    || !same_identifier(&object.kind, &frame.kind)
                    || !same_identifier(&object.name, &frame.object)
                {
                    continue;
                }
                let Some(node) = tree
                    .root_node()
                    .descendant_for_byte_range(object.range.start_byte, object.range.end_byte)
                else {
                    continue;
                };
                for symbol in symbols
                    .get_or_insert_with(|| al_syntax::extract_document_symbols_under(node, &source))
                    .iter()
                {
                    frame.visit(symbol, None, &file);
                }
            }
        }
    }
    Ok(())
}

fn read(file: Option<PathBuf>, project: Option<PathBuf>) -> Result<Vec<Frame>, &'static str> {
    let text = match file {
        Some(path) => read_regular_text_file(&path, MAX_BYTES).map_err(|_| INPUT_ERROR)?,
        None => read_text_up_to(std::io::stdin().lock(), MAX_BYTES).map_err(|_| INPUT_ERROR)?,
    }
    .ok_or(INPUT_ERROR)?;
    let mut frames = parse(&text)?;
    let root = match project {
        Some(path) => path,
        None => task_project_root().map_err(|_| "Select one AL app using --project DIR.")?,
    };
    resolve(&root, &mut frames)?;
    Ok(frames)
}

pub fn run(file: Option<PathBuf>, project: Option<PathBuf>, json: bool) -> ExitCode {
    let frames = match read(file, project) {
        Ok(frames) => frames,
        Err(message) => return report_error(message, json),
    };
    if json {
        print_json(&frames);
    } else {
        for frame in frames {
            let location = match frame.resolution {
                Resolution::Declaration { file, line } => {
                    format!("{}:{line} (declaration)", path_text(&file))
                }
                Resolution::Missing => "missing".into(),
                Resolution::Ambiguous => "ambiguous".into(),
                Resolution::OtherApp => "other app".into(),
            };
            let id: i64 = frame.id;
            let offset: u32 = frame.offset;
            println!(
                "{location}  {} ({} {id}).{}  [BC offset {offset}]",
                terminal_text(&frame.object),
                terminal_text(&frame.kind),
                terminal_text(&frame.member),
            );
        }
    }
    ExitCode::SUCCESS
}
