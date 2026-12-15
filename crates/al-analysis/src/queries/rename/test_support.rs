//! A rename over a few files, applied to their text.

use url::Url;

use super::{rename, RenameError};
use crate::queries::{references::references, Position, Range};
use al_workspace::Workspace;

pub(super) struct Project {
    workspace: Workspace,
    files: Vec<(Url, String)>,
}

impl Project {
    pub(super) fn new(files: &[&str]) -> Self {
        let workspace = Workspace::new();
        let files = files
            .iter()
            .enumerate()
            .map(|(index, text)| {
                let path = if cfg!(windows) {
                    format!("C:\\test\\File{index}.al")
                } else {
                    format!("/test/File{index}.al")
                };
                let uri = Url::from_file_path(path).unwrap();
                workspace
                    .documents
                    .open(uri.clone(), (*text).to_string())
                    .unwrap();
                workspace
                    .file_index
                    .add_file(uri.to_file_path().unwrap(), (*text).to_string());
                (uri, (*text).to_string())
            })
            .collect();
        Self { workspace, files }
    }

    /// The position of the first `needle` in the first file.
    fn at(&self, needle: &str) -> Position {
        let text = &self.files[0].1;
        let before = &text[..text.find(needle).expect("needle is in the source")];
        Position {
            line: before.matches('\n').count() as u32,
            character: before.rsplit('\n').next().unwrap().encode_utf16().count() as u32,
        }
    }

    /// The text of every file after the name at `needle` in the first file is
    /// renamed, `None` when the rename has no edit.
    pub(super) fn rename(
        &self,
        needle: &str,
        new_name: &str,
    ) -> Result<Option<Vec<String>>, RenameError> {
        let Some(edit) = rename(&self.workspace, &self.files[0].0, self.at(needle), new_name)?
        else {
            return Ok(None);
        };
        let mut texts = Vec::new();
        for (uri, text) in &self.files {
            let mut edits: Vec<_> = edit
                .changes
                .iter()
                .filter(|(changed, _)| changed == uri)
                .flat_map(|(_, edits)| edits)
                .collect();
            edits.sort_by_key(|edit| (edit.range.start.line, edit.range.start.character));
            let mut text = text.clone();
            for edit in edits.into_iter().rev() {
                let start = byte_at(&text, edit.range.start);
                let end = byte_at(&text, edit.range.end);
                text.replace_range(start..end, &edit.new_text);
            }
            texts.push(text);
        }
        Ok(Some(texts))
    }

    /// The source text at each reference of the name at `needle`.
    pub(super) fn references(&self, needle: &str) -> Vec<String> {
        let at = self.at(needle);
        references(&self.workspace, &self.files[0].0, at, true)
            .unwrap()
            .into_iter()
            .map(|location| {
                let (_, text) = self
                    .files
                    .iter()
                    .find(|(uri, _)| *uri == location.uri)
                    .unwrap();
                let Range { start, end } = location.range;
                text[byte_at(text, start)..byte_at(text, end)].to_string()
            })
            .collect()
    }
}

fn byte_at(text: &str, position: Position) -> usize {
    let line_start = text
        .split_inclusive('\n')
        .take(position.line as usize)
        .map(str::len)
        .sum::<usize>();
    let mut units = 0;
    for (index, c) in text[line_start..].char_indices() {
        if units >= position.character {
            return line_start + index;
        }
        units += c.len_utf16() as u32;
    }
    text.len()
}
