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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TypeSlot {
    Field,
    Variable,
    Signature,
    Element,
    DictionaryKey,
}

/// Completions that can be decided before asking the expression resolver.
/// In an incomplete declaration tree-sitter may place the cursor under an
/// ERROR node. Use the same prefix scan as properties so a missing semicolon,
/// quote or closing parenthesis does not turn it into a statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompletionSite {
    Property(PropertyPosition),
    /// Inside a comment, literal or new declaration name.
    Silent,
    Type {
        slot: TypeSlot,
        prefix: String,
    },
    Modifier {
        keyword: &'static str,
        prefix: String,
    },
    /// The subtype of a variable, an extension target or an object ID.
    Object {
        keyword: String,
        prefix: String,
        open_quote: bool,
    },
    Trigger {
        frames: Vec<Frame>,
        subtype: Option<String>,
    },
    Attribute {
        owner: String,
        subtype: Option<String>,
        variable: bool,
    },
    Expression,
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
    match completion_site(text, line, character) {
        CompletionSite::Property(at) => Some(at),
        _ => None,
    }
}

/// [`property_position`] at a byte offset.
pub fn property_position_at(text: &str, offset: usize) -> Option<PropertyPosition> {
    match completion_site_at(text, offset) {
        CompletionSite::Property(at) => Some(at),
        _ => None,
    }
}

/// The cursor is in UTF-16 units, like the rest of the editor queries.
pub fn completion_site(text: &str, line: u32, character: u32) -> CompletionSite {
    completion_site_with_tree(text, line, character, None)
}

/// The cached tree only supplies a starting point. Keep using the token
/// scanner to recognise comments, incomplete names and object references.
pub fn completion_site_with_tree(
    text: &str,
    line: u32,
    character: u32,
    tree: Option<&tree_sitter::Tree>,
) -> CompletionSite {
    let Some(prefix) = crate::context::prefix_at(text, line, character) else {
        return CompletionSite::Expression;
    };
    let prefix = &prefix[crate::context::code_block_start(prefix, tree)..];
    completion_site_at(prefix, prefix.len())
}

fn completion_site_at(text: &str, offset: usize) -> CompletionSite {
    let mut end = offset.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let scan = scan(&text[..end]);
    if scan.in_comment
        || scan
            .statement
            .last()
            .is_some_and(|t| t.kind == TokenKind::String && t.open)
    {
        return CompletionSite::Silent;
    }
    if let Some(site) = declaration_site(&scan, end) {
        return site;
    }
    if scan.frames.is_empty() || scan.code_depth > 0 || scan.in_var {
        return CompletionSite::Expression;
    }
    let statement = scan.statement;
    let touches = |token: &Token| token.end == end;
    match statement.as_slice() {
        [] => CompletionSite::Property(PropertyPosition::Name {
            frames: scan.frames,
            prefix: String::new(),
        }),
        [word] if word.kind == TokenKind::Word => {
            CompletionSite::Property(PropertyPosition::Name {
                frames: scan.frames,
                prefix: if touches(word) {
                    word.text.clone()
                } else {
                    String::new()
                },
            })
        }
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
            CompletionSite::Property(PropertyPosition::Value {
                frames: scan.frames,
                property: name.text.clone(),
                value,
                prefix,
                open_quote,
            })
        }
        _ => CompletionSite::Expression,
    }
}

fn declaration_site(scan: &Scan, end: usize) -> Option<CompletionSite> {
    use TokenKind::{Punct, Quoted, Word};
    let tokens = scan.statement.as_slice();
    let (before, prefix, open_quote) = match tokens.split_last() {
        Some((last, before))
            if last.end == end && (last.kind == Word || last.kind == Quoted && last.open) =>
        {
            (before, last.text.as_str(), last.kind == Quoted)
        }
        _ => (tokens, "", false),
    };
    let object = |keyword: &str| CompletionSite::Object {
        keyword: keyword.to_ascii_lowercase(),
        prefix: prefix.to_string(),
        open_quote,
    };
    // Object ID expressions share the scope operator with enum values.
    // An unrecognised receiver stays with enum resolution.
    if let [.., receiver, first, second] = before {
        if first.kind == Punct(':') && second.kind == Punct(':') && receiver.kind == Word {
            let keyword = receiver.text.to_ascii_lowercase();
            if matches!(
                keyword.as_str(),
                "database"
                    | "table"
                    | "page"
                    | "report"
                    | "codeunit"
                    | "enum"
                    | "query"
                    | "xmlport"
                    | "interface"
                    | "permissionset"
            ) {
                return Some(object(&keyword));
            }
        }
    }
    if scan.code_depth > 0 {
        return None;
    }
    let word = |t: &Token, s: &str| t.kind == Word && t.text.eq_ignore_ascii_case(s);
    if let Some(head) = before.first() {
        if scan.frames.is_empty()
            && head.kind == Word
            && crate::language_data::object_type_by_keyword(&head.text).is_some()
        {
            if before.iter().any(|t| word(t, "implements")) {
                return Some(object("interface"));
            }
            if before
                .iter()
                .any(|t| word(t, "extends") || word(t, "customizes"))
            {
                return Some(object(&head.text));
            }
            return Some(CompletionSite::Silent);
        }
        if word(head, "field") && scan.frames.last().is_some_and(|f| f.keyword == "fields") {
            let separators = before.iter().filter(|t| t.kind == Punct(';')).count();
            if separators == 2 && before.last().is_some_and(|t| t.kind == Punct(';')) {
                return Some(CompletionSite::Type {
                    slot: TypeSlot::Field,
                    prefix: prefix.into(),
                });
            }
            if separators < 2 {
                return Some(CompletionSite::Silent);
            }
        }
    }
    if let Some(last) = before.last() {
        if word(last, "trigger") {
            return Some(CompletionSite::Trigger {
                frames: scan.frames.clone(),
                subtype: scan.subtype.clone(),
            });
        }
        if last.kind == Punct('[')
            && (before.len() == 1
                || matches!(before, [.., prev, _] if prev.kind == Punct(']') || word(prev, "var")))
        {
            return Some(CompletionSite::Attribute {
                owner: scan.frames.first()?.keyword.clone(),
                subtype: scan.subtype.clone(),
                variable: scan.in_var,
            });
        }
        // A procedure's local var section follows its parameter list
        // without a statement separator. Its first variable is still a
        // declaration, just like the variables after the first semicolon.
        if word(last, "procedure") || word(last, "var") {
            return Some(CompletionSite::Silent);
        }
    }
    if let [head, .., sep, ty] = before {
        if word(head, "field") && sep.kind == Punct(';') && ty.kind == Word {
            return subtype_site(ty, prefix, open_quote);
        }
    }
    if scan.in_var && before.is_empty() {
        return Some(CompletionSite::Silent);
    }
    type_reference_site(scan, before, prefix, open_quote)
}

fn type_reference_site(
    scan: &Scan,
    before: &[Token],
    prefix: &str,
    open_quote: bool,
) -> Option<CompletionSite> {
    use TokenKind::{Punct, Quoted, Word};
    let word = |t: &Token, s: &str| t.kind == Word && t.text.eq_ignore_ascii_case(s);
    let modifier = |keyword| {
        Some(CompletionSite::Modifier {
            keyword,
            prefix: prefix.into(),
        })
    };
    // A colon elsewhere on this line can belong to an earlier parameter,
    // assignment or scope operator. Only consume the current type reference.
    let i = before.iter().rposition(|t| t.kind == Punct(':'))?;
    let (head, tail) = before.split_at(i);
    let signature = head
        .iter()
        .any(|t| word(t, "procedure") || word(t, "trigger"));
    if !(scan.in_var || signature || scan.frames.is_empty())
        || !head
            .last()
            .is_some_and(|t| matches!(t.kind, Word | Quoted | Punct(')')))
        || tail
            .iter()
            .any(|t| matches!(t.kind, Punct('=' | ';' | ')')))
    {
        return None;
    }
    let mut slot = if scan.in_var {
        TypeSlot::Variable
    } else {
        TypeSlot::Signature
    };
    let mut rest = &tail[1..];
    // Peel complete outer constructors, keeping the innermost slot.
    loop {
        match rest {
            [ty, of, bracket, more @ ..]
                if (word(ty, "list") || word(ty, "dictionary"))
                    && word(of, "of")
                    && bracket.kind == Punct('[') =>
            {
                slot = TypeSlot::Element;
                rest = more;
                if word(ty, "dictionary") {
                    // Keys may have a length, e.g. Code[20].
                    if let Some(comma) = more.iter().position(|t| t.kind == Punct(',')) {
                        rest = &more[comma + 1..];
                    } else {
                        slot = TypeSlot::DictionaryKey;
                    }
                }
            }
            [ty, bracket, more @ ..] if word(ty, "array") && bracket.kind == Punct('[') => {
                let close = more.iter().position(|t| t.kind == Punct(']'))?;
                let Some((of, element)) = more[close + 1..].split_first() else {
                    return modifier("of");
                };
                if !word(of, "of") {
                    return None;
                }
                rest = element;
                slot = TypeSlot::Element;
            }
            _ => break,
        }
    }
    match rest {
        [] if !open_quote => Some(CompletionSite::Type {
            slot,
            prefix: prefix.into(),
        }),
        [ty] if word(ty, "list") || word(ty, "dictionary") => modifier("of"),
        [ty, name] if word(ty, "record") && matches!(name.kind, Word | Quoted) => {
            modifier("temporary")
        }
        [ty] if ty.kind == Word => subtype_site(ty, prefix, open_quote),
        _ => None,
    }
}

fn subtype_site(ty: &Token, prefix: &str, open_quote: bool) -> Option<CompletionSite> {
    let keyword = ty.text.to_ascii_lowercase();
    if matches!(
        keyword.as_str(),
        "record"
            | "page"
            | "report"
            | "codeunit"
            | "enum"
            | "query"
            | "xmlport"
            | "interface"
            | "testpage"
            | "testrequestpage"
    ) {
        return Some(CompletionSite::Object {
            keyword,
            prefix: prefix.into(),
            open_quote,
        });
    }
    None
}

struct Scan {
    frames: Vec<Frame>,
    statement: Vec<Token>,
    code_depth: usize,
    in_var: bool,
    in_comment: bool,
    subtype: Option<String>,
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
    let mut in_comment = false;
    let mut subtype = None;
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
                in_comment = chars.peek().is_none();
            }
            '/' if bytes.get(index + 1) == Some(&b'*') => {
                chars.next();
                in_comment = true;
                let mut previous = ' ';
                for (_, next) in chars.by_ref() {
                    if previous == '*' && next == '/' {
                        in_comment = false;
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
                        // AL escapes a quote by doubling it in both forms.
                        if chars.peek().is_some_and(|&(_, after)| after == quote) {
                            chars.next();
                            last += 1;
                            text.push(quote);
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
                if frames.is_empty() {
                    subtype = None;
                }
                statement.clear();
                paren_depth = 0;
                code_depth = 0;
                in_var = false;
            }
            ';' if paren_depth == 0 => {
                if let [name, equals, value] = statement.as_slice() {
                    if frames.len() == 1
                        && name.text.eq_ignore_ascii_case("SubType")
                        && equals.kind == TokenKind::Punct('=')
                    {
                        subtype = Some(value.text.to_ascii_lowercase());
                    }
                }
                statement.clear();
            }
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
                        "begin" | "case" => {
                            in_var = false;
                            code_depth += 1;
                        }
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
        in_comment,
        subtype,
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
