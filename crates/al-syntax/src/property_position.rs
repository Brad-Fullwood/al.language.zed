//! Whether a cursor is at a property name or a property value.
//!
//! The grammar's `property_assignment` needs its closing semicolon, so the
//! text a user is typing (`DataClassification = ` with the next section
//! below) parses as an ERROR node whose shape depends on what follows. This
//! module reads the text up to the cursor instead: it tracks the braces that
//! enclose the cursor and the statement since the last `;`, `{` or `}`. Code
//! (`begin ... end`, `case ... end`) and `var` sections are not property
//! positions, so `if Count = ` in a trigger stays code.

/// One `{ ... }` block that encloses the cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    /// First word of the header in lower case: `table`, `field`, `modify`,
    /// `area`, `fields`.
    pub keyword: String,
    /// The header's words, numbers and names, quoted names without quotes.
    pub words: Vec<String>,
    /// The arguments inside the header's parentheses, split at `;`:
    /// `dataitem(Cust; Customer)` gives `Cust` and `Customer`.
    pub args: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    Word,
    Quoted,
    String,
    Number,
    Punct(char),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    pub kind: TokenKind,
    /// The text, without the quotes of a quoted name or string.
    pub text: String,
    /// The closing quote is missing: the cursor is inside the name or string.
    pub open: bool,
    end: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PropertyPosition {
    /// The start of a statement inside a block: a property name, a section
    /// keyword or a trigger goes here.
    Name { frames: Vec<Frame>, prefix: String },
    /// After `Name =`.
    Value {
        frames: Vec<Frame>,
        property: String,
        /// The complete value tokens before the word being typed.
        value: Vec<Token>,
        /// The word or quoted name the cursor is in, empty after a space.
        prefix: String,
        /// The prefix follows an open double quote.
        open_quote: bool,
    },
}

impl PropertyPosition {
    pub fn frames(&self) -> &[Frame] {
        match self {
            Self::Name { frames, .. } | Self::Value { frames, .. } => frames,
        }
    }
}

/// The property position at zero based `line` and UTF-16 `character`, or
/// `None` when the cursor is in code, a `var` section, a header, outside
/// every object, or in any other statement.
pub fn property_position(text: &str, line: u32, character: u32) -> Option<PropertyPosition> {
    let lines = crate::source_lines::SourceLines::new(text.as_bytes());
    let start = lines.line_start(line as usize)?;
    let line_text = text[start..].split('\n').next().unwrap_or_default();
    let offset = start + crate::utf16_col_to_byte_offset(line_text, character as usize);
    property_position_at(text, offset)
}

/// [`property_position`] at a byte offset.
pub fn property_position_at(text: &str, offset: usize) -> Option<PropertyPosition> {
    let mut end = offset.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let scan = scan(&text[..end]);
    if scan.frames.is_empty() || scan.code_depth > 0 || scan.in_var {
        return None;
    }
    let statement = scan.statement;
    let touches = |token: &Token| token.end == end;
    match statement.as_slice() {
        [] => Some(PropertyPosition::Name {
            frames: scan.frames,
            prefix: String::new(),
        }),
        [word] if word.kind == TokenKind::Word => Some(PropertyPosition::Name {
            frames: scan.frames,
            prefix: if touches(word) {
                word.text.clone()
            } else {
                String::new()
            },
        }),
        [name, equals, rest @ ..]
            if name.kind == TokenKind::Word && equals.kind == TokenKind::Punct('=') =>
        {
            let mut value = rest.to_vec();
            let (prefix, open_quote) = match value.last() {
                Some(last)
                    if touches(last)
                        && (last.kind == TokenKind::Word
                            || (last.kind == TokenKind::Quoted && last.open)) =>
                {
                    let last = value.pop().expect("checked above");
                    (last.text, last.kind == TokenKind::Quoted)
                }
                _ => (String::new(), false),
            };
            Some(PropertyPosition::Value {
                frames: scan.frames,
                property: name.text.clone(),
                value,
                prefix,
                open_quote,
            })
        }
        _ => None,
    }
}

struct Scan {
    frames: Vec<Frame>,
    statement: Vec<Token>,
    code_depth: usize,
    in_var: bool,
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn scan(source: &str) -> Scan {
    let mut frames = Vec::new();
    let mut statement: Vec<Token> = Vec::new();
    let mut paren_depth = 0usize;
    let mut code_depth = 0usize;
    let mut in_var = false;
    let mut line_has_code = false;
    let bytes = source.as_bytes();
    let mut chars = source.char_indices().peekable();

    let push = |statement: &mut Vec<Token>, kind, text: &str, open, end| {
        statement.push(Token {
            kind,
            text: text.to_string(),
            open,
            end,
        });
    };

    while let Some((index, c)) = chars.next() {
        if c == '\n' {
            line_has_code = false;
            continue;
        }
        if c.is_whitespace() {
            continue;
        }
        let at_line_start = !line_has_code;
        line_has_code = true;
        match c {
            '/' if bytes.get(index + 1) == Some(&b'/') => {
                while chars.peek().is_some_and(|&(_, next)| next != '\n') {
                    chars.next();
                }
            }
            '/' if bytes.get(index + 1) == Some(&b'*') => {
                chars.next();
                let mut previous = ' ';
                for (_, next) in chars.by_ref() {
                    if previous == '*' && next == '/' {
                        break;
                    }
                    previous = next;
                }
            }
            // Preprocessor directives (`#if`, `#endif`) take the whole line.
            '#' if at_line_start => {
                while chars.peek().is_some_and(|&(_, next)| next != '\n') {
                    chars.next();
                }
            }
            '\'' | '"' => {
                let quote = c;
                let mut text = String::new();
                let mut open = true;
                let mut last = index + 1;
                while let Some((at, next)) = chars.next() {
                    last = at + next.len_utf8();
                    if next == quote {
                        // `''` inside a string is one quote.
                        if quote == '\'' && chars.peek().is_some_and(|&(_, after)| after == '\'') {
                            chars.next();
                            last += 1;
                            text.push('\'');
                            continue;
                        }
                        open = false;
                        break;
                    }
                    if next == '\n' && quote == '"' {
                        // A quoted name does not span lines.
                        line_has_code = false;
                        break;
                    }
                    text.push(next);
                }
                let kind = if quote == '"' {
                    TokenKind::Quoted
                } else {
                    TokenKind::String
                };
                push(&mut statement, kind, &text, open, last);
            }
            '{' => {
                if paren_depth == 0 {
                    frames.push(frame_from(&statement));
                    statement.clear();
                } else {
                    push(&mut statement, TokenKind::Punct(c), "{", false, index + 1);
                }
                // Code does not contain braces, so a brace ends any code or
                // var section a user left unfinished.
                code_depth = 0;
                in_var = false;
            }
            '}' => {
                frames.pop();
                statement.clear();
                paren_depth = 0;
                code_depth = 0;
                in_var = false;
            }
            ';' if paren_depth == 0 => statement.clear(),
            _ if is_word_char(c) => {
                let mut last = index + c.len_utf8();
                while let Some(&(at, next)) = chars.peek() {
                    let number_dot = c.is_ascii_digit() && next == '.';
                    if !is_word_char(next) && !number_dot {
                        break;
                    }
                    last = at + next.len_utf8();
                    chars.next();
                }
                let text = &source[index..last];
                if c.is_ascii_digit() {
                    push(&mut statement, TokenKind::Number, text, false, last);
                    continue;
                }
                if paren_depth == 0 {
                    match text.to_ascii_lowercase().as_str() {
                        "begin" | "case" => code_depth += 1,
                        "end" => code_depth = code_depth.saturating_sub(1),
                        "var" if code_depth == 0 => in_var = true,
                        "trigger" | "procedure" | "local" | "internal" | "protected"
                            if code_depth == 0 =>
                        {
                            in_var = false;
                        }
                        _ => {}
                    }
                }
                push(&mut statement, TokenKind::Word, text, false, last);
            }
            _ => {
                match c {
                    '(' | '[' => paren_depth += 1,
                    ')' | ']' => paren_depth = paren_depth.saturating_sub(1),
                    _ => {}
                }
                push(
                    &mut statement,
                    TokenKind::Punct(c),
                    &c.to_string(),
                    false,
                    index + c.len_utf8(),
                );
            }
        }
    }

    Scan {
        frames,
        statement,
        code_depth,
        in_var,
    }
}

fn frame_from(header: &[Token]) -> Frame {
    let keyword = header
        .iter()
        .find(|token| token.kind == TokenKind::Word)
        .map(|token| token.text.to_ascii_lowercase())
        .unwrap_or_default();
    let words = header
        .iter()
        .filter(|token| !matches!(token.kind, TokenKind::Punct(_) | TokenKind::String))
        .map(|token| token.text.clone())
        .collect();
    let mut args = Vec::new();
    if let Some(open) = header
        .iter()
        .position(|token| token.kind == TokenKind::Punct('('))
    {
        let mut depth = 0usize;
        let mut current: Vec<&str> = Vec::new();
        for token in &header[open + 1..] {
            match token.kind {
                TokenKind::Punct('(') => depth += 1,
                TokenKind::Punct(')') if depth == 0 => break,
                TokenKind::Punct(')') => depth -= 1,
                TokenKind::Punct(';') if depth == 0 => {
                    args.push(current.join(" "));
                    current.clear();
                    continue;
                }
                _ => {}
            }
            current.push(&token.text);
        }
        args.push(current.join(" "));
    }
    Frame {
        keyword,
        words,
        args,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(fixture: &str) -> Option<PropertyPosition> {
        let offset = fixture.find("<|>").expect("cursor marker");
        property_position_at(&fixture.replacen("<|>", "", 1), offset)
    }

    fn keywords(position: &PropertyPosition) -> Vec<&str> {
        position
            .frames()
            .iter()
            .map(|frame| frame.keyword.as_str())
            .collect()
    }

    #[test]
    fn a_value_without_semicolon_before_a_section() {
        let position = at(
            "table 50101 \"Change Log\"\n{\n    Caption = 'Change Log';\n    dataclassification = <|>\n\n    fields\n    {\n",
        )
        .unwrap();
        let PropertyPosition::Value {
            ref property,
            ref prefix,
            ..
        } = position
        else {
            panic!("{position:?}")
        };
        assert_eq!(property, "dataclassification");
        assert_eq!(prefix, "");
        assert_eq!(keywords(&position), vec!["table"]);
        assert_eq!(
            position.frames()[0].words,
            vec!["table", "50101", "Change Log"]
        );
    }

    #[test]
    fn a_partial_value_and_an_open_quote() {
        let Some(PropertyPosition::Value { prefix, .. }) =
            at("table 1 T\n{\n    DataClassification = Cus<|>;\n}")
        else {
            panic!()
        };
        assert_eq!(prefix, "Cus");
        let Some(PropertyPosition::Value {
            prefix, open_quote, ..
        }) = at("table 1 T\n{\n    LookupPageId = \"Customer Li<|>\n}")
        else {
            panic!()
        };
        assert_eq!(prefix, "Customer Li");
        assert!(open_quote);
    }

    #[test]
    fn nested_headers_keep_their_arguments() {
        let position = at(
            "report 1 R\n{\n    dataset\n    {\n        dataitem(SH; \"Sales Header\")\n        {\n            <|>\n",
        )
        .unwrap();
        assert!(matches!(position, PropertyPosition::Name { .. }));
        assert_eq!(keywords(&position), vec!["report", "dataset", "dataitem"]);
        assert_eq!(position.frames()[2].args, vec!["SH", "Sales Header"]);
    }

    #[test]
    fn code_var_sections_headers_and_comments() {
        let trigger =
            "table 1 T\n{\n    trigger OnInsert()\n    begin\n        if X = <|>\n    end;\n}";
        assert_eq!(at(trigger), None);
        let assignment =
            "codeunit 1 C\n{\n    trigger OnRun()\n    begin\n        Total := <|>\n    end;\n}";
        assert_eq!(at(assignment), None);
        let var = "codeunit 1 C\n{\n    var\n        Cu<|>\n}";
        assert_eq!(at(var), None);
        let header = "table 1 T\n{\n    fields\n    {\n        field(1; \"No.\"; Co<|>\n";
        assert_eq!(at(header), None);
        assert_eq!(at("Data<|>"), None);
        let after_code = "table 1 T\n{\n    trigger OnInsert()\n    begin\n    end;\n\n    // a { comment\n    Caption = <|>\n}";
        assert!(matches!(
            at(after_code),
            Some(PropertyPosition::Value { ref property, .. }) if property == "Caption"
        ));
        let case = "codeunit 1 C\n{\n    procedure P()\n    begin\n        case X of\n            1:\n                Y := 2;\n        end;\n    end;\n\n    var\n        Z: Integer;\n}\n\ntable 2 U\n{\n    Caption = <|>";
        assert!(matches!(at(case), Some(PropertyPosition::Value { .. })));
    }

    #[test]
    fn utf16_positions_map_to_bytes() {
        let text = "table 1 \"Tëst\"\n{\n    Caption = 'ä'; Editable = \n}";
        let position = property_position(text, 2, 29).unwrap();
        assert!(matches!(
            position,
            PropertyPosition::Value { ref property, .. } if property == "Editable"
        ));
    }
}
