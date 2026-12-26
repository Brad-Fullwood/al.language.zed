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

const KEYWORD_PARAMETERS: &str = r#"namespace Example.Output;
codeunit 50100 "Demo Export"
{
    procedure Save(Value: Integer; var OutStream: OutStream)
    var
        Copy: Integer;
    begin
        Copy := Value;
        OutStream.WriteText(Format(Value));
        Message('Value and OutStream');
    end;

    procedure Other(Value: Integer)
    begin
        Message('%1', Value);
    end;
}"#;

#[test]
fn keyword_parameter_rename_edits_its_own_uses_only() {
    let project = Project::new(&[KEYWORD_PARAMETERS]);
    let expected = KEYWORD_PARAMETERS
        .replacen("Save(Value:", "Save(Amount:", 1)
        .replace("Copy := Value", "Copy := Amount")
        .replace("Format(Value)", "Format(Amount)");
    for start in ["Value: Integer", "Value;", "Value))"] {
        let refs = project.references(start);
        assert_eq!(refs, ["Value", "Value", "Value"], "{start}");
        assert_eq!(
            project.rename(start, "Amount").unwrap().unwrap()[0],
            expected,
            "{start}"
        );
    }
}

#[test]
fn output_stream_parameter_is_distinct_from_its_identically_spelt_type() {
    let project = Project::new(&[KEYWORD_PARAMETERS]);
    let expected = KEYWORD_PARAMETERS
        .replace("var OutStream:", "var Output:")
        .replace("OutStream.WriteText", "Output.WriteText");
    for start in ["OutStream:", "OutStream.WriteText"] {
        let refs = project.references(start);
        assert_eq!(refs, ["OutStream", "OutStream"], "{start}");
        assert_eq!(
            project.rename(start, "Output").unwrap().unwrap()[0],
            expected
        );
        let (uri, _) = &project.files[0];
        let prepared =
            super::prepare_rename_checked(&project.workspace, uri, project.at(start)).unwrap();
        assert_eq!(prepared.unwrap().1, "OutStream");
    }
    let (uri, _) = &project.files[0];
    let type_at = project.at("OutStream)");
    assert!(
        super::prepare_rename_checked(&project.workspace, uri, type_at)
            .unwrap()
            .is_none()
    );
    assert!(project.rename("OutStream)", "Output").unwrap().is_none());
    assert!(project.references("OutStream)").is_empty());
}
