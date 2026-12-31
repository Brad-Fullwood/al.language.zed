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

#[derive(Default)]
struct CompletionSite {
    edit: Option<IdentifierEdit>,
    can_add_call: bool,
}

impl CompletionSite {
    fn at(text: &str, pos: Position) -> Option<Self> {
        let prefix = al_syntax::context::prefix_at(text, pos.line, pos.character)?;
        let before = prefix.rsplit('\n').next()?;
        let cursor = before.len();
        let rest = &text[prefix.len() - cursor..];
        let line = rest.split(['\r', '\n']).next()?;
        let to_pos =
            |offset| Position::new(pos.line, al_syntax::byte_col_to_utf16_col(line, offset));
        let name = al_syntax::context::completion_identifier(line, cursor)?;
        let quoted = name.inside_quotes;
        let close_quote = name.needs_closing_quote;
        let start = name.range.start + usize::from(quoted);
        let end = name.range.end - usize::from(quoted && !close_quote);
        // The editor's default word range would leave part of a label
        // such as % or $123 in front of the inserted expression.
        let explicit = quoted || cursor < end || line[start..end].contains(['%', '$']);
        Some(Self {
            edit: explicit.then(|| IdentifierEdit {
                range: Range::new(to_pos(start), to_pos(end)),
                quoted,
                close_quote,
            }),
            can_add_call: !al_syntax::context::after_trivia(&rest[name.range.end..])
                .starts_with('('),
        })
    }
}

impl IdentifierEdit {
    fn for_item(
        mut self,
        label: &str,
        insert_text: Option<&str>,
        literal: bool,
        call: bool,
    ) -> CompletionTextEdit {
        // The text of a value completion can be a whole expression. Keeping
        // the user's quotes would turn it into a reference to a single name.
        let qualified = insert_text.is_some_and(|s| {
            // "A::B" is one name, but "Sales Entry".Mode::"A::B" is not.
            s.starts_with("Rec.")
                || (s.contains("::")
                    && al_syntax::context::identifier_closing_quote(s) != Some(s.len() - 1))
        });
        let mut new_text = if self.quoted && (qualified || literal) {
            self.range.start.character -= 1;
            if !self.close_quote {
                self.range.end.character += 1;
            }
            insert_text.unwrap_or(label).to_owned()
        } else if self.quoted {
            let mut name = label.replace('"', "\"\"");
            // Include the auto-closing quote when appending () outside it.
            if call && !self.close_quote {
                self.range.end.character += 1;
            }
            if self.close_quote || call {
                name.push('"');
            }
            name
        } else {
            insert_text.unwrap_or(label).to_owned()
        };
        if call {
            new_text.push_str("()");
        }
        CompletionTextEdit::Edit(TextEdit::new(self.range, new_text))
    }
}

// Zed accepts a plain identifier verbatim. Only a complete, parameterless
// signature proves that adding () will fix AA0008 without inventing arguments.
fn takes_no_arguments(label: &str, detail: &str) -> bool {
    // Source declarations start at '(', package signatures include the name.
    let signature = detail.strip_prefix(label).unwrap_or(detail).trim_start();
    let mut empty = true;
    signature.starts_with('(')
        && al_syntax::context::scan_signature(signature, |_, _, _| empty = false).is_some()
        && empty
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
    let site = text
        .and_then(|text| CompletionSite::at(text, position))
        .unwrap_or_default();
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
            let call = site.can_add_call
                && matches!(
                    kind,
                    CompletionItemKind::METHOD | CompletionItemKind::FUNCTION
                )
                && e.insert_text.as_deref().is_none_or(|text| {
                    text == e.label || (text.starts_with('"') && text.ends_with('"'))
                })
                && e.detail
                    .as_deref()
                    .is_some_and(|d| takes_no_arguments(&e.label, d));
            let text_edit = site
                .edit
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
                .map(|edit| {
                    let literal = (kind == CompletionItemKind::VALUE
                        && e.detail.as_deref() == Some("Boolean"))
                        || (kind == CompletionItemKind::ENUM_MEMBER
                            && e.insert_text
                                .as_deref()
                                .is_some_and(|s| s.parse::<u32>().is_ok()));
                    edit.for_item(&e.label, e.insert_text.as_deref(), literal, call)
                });
            let mut insert_text = e.insert_text;
            if call && text_edit.is_none() {
                insert_text
                    .get_or_insert_with(|| e.label.clone())
                    .push_str("()");
            }
            CompletionItem {
                label: e.label,
                kind: Some(kind),
                detail: e.detail,
                documentation,
                insert_text,
                text_edit,
                insert_text_format,
                sort_text: e.sort_text,
                tags: e.deprecated.then(|| vec![CompletionItemTag::DEPRECATED]),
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
        let edit = CompletionSite::at(&line, pos).unwrap().edit.unwrap();
        let CompletionTextEdit::Edit(edit) = edit.for_item(label, insert, false, false) else {
            panic!("expected one edit");
        };
        assert!(edit.range.start <= pos && edit.range.end >= pos);
        let at = |p: Position| al_syntax::utf16_col_to_byte_offset(&line, p.character as usize);
        line.replace_range(at(edit.range.start)..at(edit.range.end), &edit.new_text);
        line
    }

    #[test]
    fn accepts_a_qualified_value_without_losing_the_scope_or_duplicating_quotes() {
        let insert = r#"Enum::"Payment State"::"Shipped Today""#;
        for source in [
            r#"State("Sh|");"#,
            r#"State("Sh|);"#,
            r#"State("Sh|ipped Yesterday");"#,
            r#"State(|"Old Value");"#,
            r#"State(|Waiting);"#,
            r#"State(Wai|ting);"#,
        ] {
            assert_eq!(
                apply_identifier(source, "Shipped Today", Some(insert)),
                format!("State({insert});"),
                "{source}"
            );
        }
        assert_eq!(
            apply_identifier(
                r#"State(Enum::"Payment State"::"Sh|");"#,
                "Shipped Today",
                None
            ),
            format!("State({insert});")
        );
        assert_eq!(
            apply_identifier(r#"Cust."A|""#, "A::B", Some(r#""A::B""#)),
            r#"Cust."A::B""#
        );
        assert_eq!(
            apply_identifier("CheckFlag(|Invalid);", "Enabled", None),
            "CheckFlag(Enabled);"
        );
    }

    #[test]
    fn value_edits_include_quoted_owners_and_symbol_prefixes() {
        for (input, label, insert, expected) in [
            (
                r#"SetRange("Ra|");"#,
                "Rate Format",
                r#"Rec."Rate Format""#,
                r#"SetRange(Rec."Rate Format");"#,
            ),
            (
                r#"SetRange("Re|");"#,
                "Rec.Mode",
                r#""Rec.Mode""#,
                r#"SetRange("Rec.Mode");"#,
            ),
            (
                r#"Validate(Mode, "be|");"#,
                "begin",
                r#""My ""Sales"" Entry".Mode::"begin""#,
                r#"Validate(Mode, "My ""Sales"" Entry".Mode::"begin");"#,
            ),
            (
                "/* 📦 */ Sales.Validate(Discount, %|);",
                "%",
                r#"Sales.Discount::"%""#,
                r#"/* 📦 */ Sales.Validate(Discount, Sales.Discount::"%");"#,
            ),
            (
                "Symbol := Symbol::$12|;",
                "$123",
                r#""$123""#,
                r#"Symbol := Symbol::"$123";"#,
            ),
        ] {
            assert_eq!(apply_identifier(input, label, Some(insert)), expected);
        }
    }

    #[test]
    fn accepts_one_escaped_identifier_even_with_auto_close_and_non_bmp_text() {
        for source in [
            r#"Rec."A ""b"" c.|"#,
            r#"Rec."A ""b"" c.|""#,
            r#"Rec."A |suffix""#,
            r#"Rec."A "|"b"" c.""#,
            r#"Rec."A ""b"|" c.""#,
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
                CompletionSite::at(line, Position::new(0, line.len() as u32))
                    .unwrap()
                    .edit,
                None,
                "{line}"
            );
        }
    }

    #[test]
    fn accepts_only_proven_zero_argument_calls_and_keeps_existing_arguments() {
        use al_analysis::queries::completions::{CompletionEntry, CompletionKind};

        let accept = |source: &str, label: &str, detail: &str, kind| {
            let (before, after) = source.split_once('|').unwrap();
            let mut text = format!("{before}{after}");
            let pos = Position::new(0, before.encode_utf16().count() as u32);
            let entry = CompletionEntry {
                label: label.into(),
                kind,
                detail: Some(detail.into()),
                documentation: None,
                insert_text: None,
                sort_text: None,
                deprecated: false,
            };
            let Some(CompletionResponse::Array(items)) = response(Some(&text), pos, vec![entry])
            else {
                panic!("missing completion");
            };
            let item = &items[0];
            assert_ne!(item.insert_text_format, Some(InsertTextFormat::SNIPPET));
            match &item.text_edit {
                Some(CompletionTextEdit::Edit(edit)) => {
                    let byte = |p: Position| {
                        al_syntax::utf16_col_to_byte_offset(&text, p.character as usize)
                    };
                    text.replace_range(
                        byte(edit.range.start)..byte(edit.range.end),
                        &edit.new_text,
                    );
                }
                None => {
                    // A plain completion replaces the prefix in Zed.
                    let start = before.trim_end_matches(char::is_alphanumeric).len();
                    text.replace_range(
                        start..before.len(),
                        item.insert_text.as_deref().unwrap_or(label),
                    );
                }
                _ => panic!("expected a single edit"),
            }
            text
        };
        use CompletionKind::{Field, Function, Method};
        for source in [
            "Send(Rec.Ge|);",
            "Send(Rec.|Old);",
            "Send(Rec.Ge|tOld);",
            "Send(Rec.Ge|());",
            "Send(Rec.|Old());",
        ] {
            assert_eq!(
                accept(source, "Get", "Get(): Boolean", Method),
                "Send(Rec.Get());",
                "{source}"
            );
        }
        for source in [
            r#"/* 🚚 */ Send(Rec."Ge|");"#,
            r#"/* 🚚 */ Send(Rec."Ge|);"#,
            r#"/* 🚚 */ Send(Rec."Ge|t old"());"#,
        ] {
            assert_eq!(
                accept(source, "Get \"it\"", "(): Boolean", Method),
                r#"/* 🚚 */ Send(Rec."Get ""it"""());"#,
                "{source}"
            );
        }
        for rest in [
            " (1)",
            " /* intervening */ ()",
            "\r\n// comment\r\n()",
            "/* ( */\n()",
        ] {
            let source = format!("Rec.Ge|{rest};");
            assert_eq!(
                accept(&source, "Get", "Get()", Method),
                format!("Rec.Get{rest};")
            );
        }
        assert_eq!(accept("To|;", "Today", "(): Date", Function), "Today();");
        for (detail, kind) in [
            ("Get(Key: Text): Boolean", Method),
            ("Get(", Method),
            ("Record method", Method),
            ("AL trigger", Method),
            ("(): Boolean", Field),
        ] {
            assert_eq!(accept("Rec.Ge|;", "Get", detail, kind), "Rec.Get;");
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
