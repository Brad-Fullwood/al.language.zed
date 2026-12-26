use tower_lsp::lsp_types::*;

use super::AlServer;

/// Whether an insert text uses LSP snippet syntax (`$0`, `$1`, `${1:name}`).
///
/// Only snippet-kind items are treated as snippets: a plain identifier that
/// happens to contain a `$` must still be inserted verbatim.
fn contains_snippet_placeholder(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.iter().enumerate().any(|(index, byte)| {
        *byte == b'$'
            && bytes
                .get(index + 1)
                .is_some_and(|next| next.is_ascii_digit() || *next == b'{')
    })
}

/// AL quoted names can contain punctuation, spaces and doubled quotes.
/// A client's normal word range starts after the last such character.
#[derive(Debug, Clone, Copy, PartialEq)]
struct IdentifierEdit {
    range: Range,
    quoted: bool,
    close_quote: bool,
}

impl IdentifierEdit {
    fn at(text: &str, pos: Position) -> Option<Self> {
        let line = text.lines().nth(pos.line as usize)?;
        let cursor = al_syntax::utf16_col_to_byte_offset(line, pos.character as usize);
        let before = &line[..cursor];
        let to_pos =
            |offset| Position::new(pos.line, al_syntax::byte_col_to_utf16_col(line, offset));
        if let Some(start) = al_syntax::context::open_identifier_start(before) {
            let closing = al_syntax::context::identifier_closing_quote(&line[start..])
                .map(|offset| start + offset)
                .filter(|&end| end >= cursor);
            return Some(Self {
                range: Range::new(to_pos(start + 1), to_pos(closing.unwrap_or(cursor))),
                quoted: true,
                close_quote: closing.is_none(),
            });
        }

        // In the middle of an unquoted name a prefix-only replacement
        // leaves the rest of the old name attached to the selected one.
        let name_char = |c: char| c.is_alphanumeric() || c == '_';
        let start = before.trim_end_matches(name_char).len();
        let end = line.len() - line[cursor..].trim_start_matches(name_char).len();
        (start < cursor && cursor < end).then(|| Self {
            range: Range::new(to_pos(start), to_pos(end)),
            quoted: false,
            close_quote: false,
        })
    }

    fn for_item(self, label: &str, insert_text: Option<&str>) -> CompletionTextEdit {
        let new_text = if self.quoted {
            let mut name = label.replace('"', "\"\"");
            if self.close_quote {
                name.push('"');
            }
            name
        } else {
            insert_text.unwrap_or(label).to_owned()
        };
        CompletionTextEdit::Edit(TextEdit::new(self.range, new_text))
    }
}

pub(crate) async fn handle_completion(
    server: &AlServer,
    uri: &Url,
    position: Position,
) -> Result<Option<CompletionResponse>, String> {
    let core_pos = position.into();
    let text = server.workspace.documents.get_text_arc(uri);
    let entries =
        al_analysis::queries::completions::completions_full(&server.workspace, uri, core_pos)
            .await
            .map_err(|error| error.to_string())?;
    Ok(response(
        text.as_deref().map(String::as_str),
        position,
        entries,
    ))
}

pub(super) fn response(
    text: Option<&str>,
    position: Position,
    entries: Vec<al_analysis::queries::completions::CompletionEntry>,
) -> Option<CompletionResponse> {
    if entries.is_empty() {
        return None;
    }
    let edit = text.and_then(|text| IdentifierEdit::at(text, position));
    let items: Vec<CompletionItem> = entries
        .into_iter()
        .map(|e| {
            let kind = match e.kind {
                al_analysis::queries::completions::CompletionKind::Keyword => {
                    CompletionItemKind::KEYWORD
                }
                al_analysis::queries::completions::CompletionKind::Snippet => {
                    CompletionItemKind::SNIPPET
                }
                al_analysis::queries::completions::CompletionKind::Field => {
                    CompletionItemKind::FIELD
                }
                al_analysis::queries::completions::CompletionKind::Property => {
                    CompletionItemKind::PROPERTY
                }
                al_analysis::queries::completions::CompletionKind::Method => {
                    CompletionItemKind::METHOD
                }
                al_analysis::queries::completions::CompletionKind::Function => {
                    CompletionItemKind::FUNCTION
                }
                al_analysis::queries::completions::CompletionKind::Variable => {
                    CompletionItemKind::VARIABLE
                }
                al_analysis::queries::completions::CompletionKind::Class => {
                    CompletionItemKind::CLASS
                }
                al_analysis::queries::completions::CompletionKind::Module => {
                    CompletionItemKind::MODULE
                }
                al_analysis::queries::completions::CompletionKind::Enum => CompletionItemKind::ENUM,
                al_analysis::queries::completions::CompletionKind::EnumMember => {
                    CompletionItemKind::ENUM_MEMBER
                }
                al_analysis::queries::completions::CompletionKind::Value => {
                    CompletionItemKind::VALUE
                }
                al_analysis::queries::completions::CompletionKind::Struct => {
                    CompletionItemKind::STRUCT
                }
                al_analysis::queries::completions::CompletionKind::Reference => {
                    CompletionItemKind::REFERENCE
                }
                al_analysis::queries::completions::CompletionKind::Text => CompletionItemKind::TEXT,
            };
            let documentation = e.documentation.map(Documentation::String);
            // Snippet-kind items (and any insert text carrying `$1`/`${…}`
            // placeholders) must declare the snippet format, or the client
            // inserts the placeholder syntax literally.
            let insert_text_format = e
                .insert_text
                .as_deref()
                .filter(|text| {
                    kind == CompletionItemKind::SNIPPET && contains_snippet_placeholder(text)
                })
                .map(|_| InsertTextFormat::SNIPPET);
            let text_edit = edit
                .filter(|_| {
                    matches!(
                        kind,
                        CompletionItemKind::FIELD
                            | CompletionItemKind::METHOD
                            | CompletionItemKind::FUNCTION
                            | CompletionItemKind::VARIABLE
                            | CompletionItemKind::CLASS
                            | CompletionItemKind::ENUM
                            | CompletionItemKind::ENUM_MEMBER
                            | CompletionItemKind::REFERENCE
                            | CompletionItemKind::VALUE
                            | CompletionItemKind::MODULE
                    )
                })
                .map(|edit| edit.for_item(&e.label, e.insert_text.as_deref()));
            CompletionItem {
                label: e.label,
                kind: Some(kind),
                detail: e.detail,
                documentation,
                insert_text: e.insert_text,
                text_edit,
                insert_text_format,
                sort_text: e.sort_text,
                ..Default::default()
            }
        })
        .collect();
    Some(CompletionResponse::Array(items))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apply_identifier(source: &str, label: &str, insert: Option<&str>) -> String {
        let (before, after) = source.split_once('|').unwrap();
        let mut line = format!("{before}{after}");
        let pos = Position::new(0, before.encode_utf16().count() as u32);
        let edit = IdentifierEdit::at(&line, pos).unwrap();
        let CompletionTextEdit::Edit(edit) = edit.for_item(label, insert) else {
            panic!("expected one edit");
        };
        assert!(edit.range.start <= pos && edit.range.end >= pos);
        let at = |p: Position| al_syntax::utf16_col_to_byte_offset(&line, p.character as usize);
        line.replace_range(at(edit.range.start)..at(edit.range.end), &edit.new_text);
        line
    }

    #[test]
    fn accepts_one_escaped_identifier_even_with_auto_close_and_non_bmp_text() {
        for source in [
            r#"Rec."A ""b"" c.|"#,
            r#"Rec."A ""b"" c.|""#,
            r#"Rec."A |suffix""#,
        ] {
            assert_eq!(
                apply_identifier(source, "A \"b\" c.", None),
                r#"Rec."A ""b"" c.""#
            );
        }
        assert_eq!(
            apply_identifier(
                r#"Message('😺 "'); X: Record "Sales |He";"#,
                "Sales Header",
                None
            ),
            r#"Message('😺 "'); X: Record "Sales Header";"#
        );
        assert_eq!(
            apply_identifier(
                "R: Record Cust|omer;",
                "Customer Ledger",
                Some("\"Customer Ledger\"")
            ),
            r#"R: Record "Customer Ledger";"#
        );
    }

    #[test]
    fn leaves_the_clients_word_range_alone_for_ordinary_prefixes() {
        for line in [
            "Cust.Na",
            "R: Record ",
            "Rec.",
            "Rec.\"No.\"",
            "// \"Hello",
            "'\"",
        ] {
            assert_eq!(
                IdentifierEdit::at(line, Position::new(0, line.len() as u32)),
                None,
                "{line}"
            );
        }
    }

    #[test]
    fn snippet_placeholders_are_detected() {
        assert!(contains_snippet_placeholder("begin\n\t$0\nend"));
        assert!(contains_snippet_placeholder("Message(${1:text})"));
        assert!(contains_snippet_placeholder("$1"));
    }

    #[test]
    fn plain_text_is_not_a_snippet() {
        assert!(!contains_snippet_placeholder("MyProcedure()"));
        assert!(!contains_snippet_placeholder("cost$"));
        assert!(!contains_snippet_placeholder("a $ b"));
    }
}
