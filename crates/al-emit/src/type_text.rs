//! The AL type of a parameter, return value, variable or field.
//!
//! Extraction stores a type as text in one canonical spelling
//! (`array[2,3] of Record "Sales"."Tools"."Entry" temporary`), because
//! `al_symbols::model` keeps types as text. [`TypeShape`] is that text taken
//! apart, for the symbol reference, the method ids and the verifier.

use al_syntax::language_data::nav_type_kind_name;
use al_syntax::IdentifierText;

/// How deep type arguments nest. Deeper ones are dropped, because each level is
/// a native call and the source decides the depth.
const MAX_TYPE_DEPTH: usize = 32;

/// The object a type names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TypeSubject {
    /// The parts of a possibly namespace qualified name, unquoted.
    Name(Vec<String>),
    /// An object id (`Record 18`).
    Id(i32),
}

impl TypeSubject {
    /// The object's own name, without its namespace.
    pub fn object_name(&self) -> Option<&str> {
        match self {
            Self::Name(parts) => parts.last().map(String::as_str),
            Self::Id(_) => None,
        }
    }

    /// Compare two references to the same kind of object without a symbol
    /// index. A short name can refer to a qualified name. An id cannot
    /// disprove a name, and vice versa.
    pub fn same_object(&self, other: &Self) -> Option<bool> {
        match (self, other) {
            (Self::Id(left), Self::Id(right)) => Some(left == right),
            (Self::Name(left), Self::Name(right)) => {
                if left
                    .iter()
                    .rev()
                    .zip(right.iter().rev())
                    .any(|(a, b)| !a.is_identifier(b))
                {
                    return Some(false);
                }
                (left.len() == right.len()).then_some(true)
            }
            _ => None,
        }
    }
}

/// The AL conversion rules differ for assignments, value arguments and
/// arguments passed by reference.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConversionContext {
    Assignment,
    Argument,
    VarArgument,
}

/// One AL type, taken apart.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TypeShape {
    /// The type keyword with its length: `Integer`, `Text[50]`, `Record`.
    pub name: String,
    pub subject: Option<TypeSubject>,
    pub temporary: bool,
    /// The sizes of an `array[2, 3] of ...`, empty for any other type.
    pub dimensions: Vec<i32>,
    /// The element types of a `List` or `Dictionary`.
    pub arguments: Vec<TypeShape>,
    /// The members of an `Option`, unquoted.
    pub option_members: Vec<String>,
}

impl TypeShape {
    /// Read a type as the source or [`TypeShape::to_text`] spells it.
    pub fn parse(text: &str) -> Self {
        let tokens = tokenize(text);
        let mut position = 0;
        parse_type(&tokens, &mut position, 0)
    }

    /// The type keyword without a length.
    pub fn keyword(&self) -> &str {
        self.name.split('[').next().unwrap_or(&self.name)
    }

    /// The declared length of a `Text[50]` or `Code[20]`.
    pub fn length(&self) -> Option<i32> {
        let (_, length) = self.name.split_once('[')?;
        length.trim_end_matches(']').parse().ok()
    }

    /// The canonical spelling. `parse` reads it back to the same shape.
    pub fn to_text(&self) -> String {
        let mut out = String::new();
        if !self.dimensions.is_empty() {
            let sizes: Vec<String> = self.dimensions.iter().map(i32::to_string).collect();
            out.push_str(&format!("array[{}] of ", sizes.join(",")));
        }
        out.push_str(&self.name);
        match &self.subject {
            Some(TypeSubject::Name(parts)) => {
                let quoted: Vec<String> = parts.iter().map(|part| quoted(part)).collect();
                out.push(' ');
                out.push_str(&quoted.join("."));
            }
            Some(TypeSubject::Id(id)) => out.push_str(&format!(" {id}")),
            None => {}
        }
        if !self.arguments.is_empty() {
            let arguments: Vec<String> = self.arguments.iter().map(Self::to_text).collect();
            out.push_str(&format!(" of [{}]", arguments.join(", ")));
        }
        if !self.option_members.is_empty() {
            let members: Vec<String> = self
                .option_members
                .iter()
                .map(|member| option_member(member))
                .collect();
            out.push(' ');
            out.push_str(&members.join(","));
        }
        if self.temporary {
            out.push_str(" temporary");
        }
        out
    }

    /// The part of the type that tells two overloads apart. Microsoft's compiler
    /// rejects overloads that differ only in a text length, an array size, an
    /// array's element type, `temporary` or option members (AL0440).
    pub fn overload_key(&self) -> String {
        if !self.dimensions.is_empty() {
            return "array".to_string();
        }
        let subject = match &self.subject {
            // AL permits both a qualified enum and an unrelated enum with
            // the same dot inside a quoted identifier in one overload set.
            Some(TypeSubject::Name(parts)) => parts
                .iter()
                .map(|part| quoted(part))
                .collect::<Vec<_>>()
                .join(".")
                .to_lowercase(),
            Some(TypeSubject::Id(id)) => id.to_string(),
            None => String::new(),
        };
        let arguments: Vec<String> = self.arguments.iter().map(Self::overload_key).collect();
        format!(
            "{}|{subject}|{}",
            self.keyword().to_ascii_lowercase(),
            arguments.join(",")
        )
    }
}

fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn option_member(member: &str) -> String {
    let bare = member.chars().all(|ch| ch.is_alphanumeric() || ch == '_');
    if bare {
        member.to_string()
    } else {
        quoted(member)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    /// A bare word or number.
    Word(String),
    /// A quoted identifier, unquoted.
    Quoted(String),
    /// One of `[`, `]`, `,`, `.`, or another single character.
    Punctuation(char),
}

impl Token {
    fn is_word(&self, expected: &str) -> bool {
        matches!(self, Self::Word(word) if word.eq_ignore_ascii_case(expected))
    }
}

fn tokenize(text: &str) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut rest = text;
    while let Some(first) = rest.chars().next() {
        let length = if first.is_whitespace() {
            first.len_utf8()
        } else if rest.starts_with("//") {
            rest.find('\n').unwrap_or(rest.len())
        } else if rest.starts_with("/*") {
            rest.find("*/").map_or(rest.len(), |end| end + 2)
        } else if first == '"' || first == '\'' {
            let length = quoted_length(rest, first);
            let inner = rest[1..length]
                .strip_suffix(first)
                .unwrap_or(&rest[1..length]);
            let doubled = [first, first].iter().collect::<String>();
            tokens.push(Token::Quoted(inner.replace(&doubled, &first.to_string())));
            length
        } else if first.is_alphanumeric() || first == '_' {
            let length = rest
                .find(|ch: char| !ch.is_alphanumeric() && ch != '_')
                .unwrap_or(rest.len());
            tokens.push(Token::Word(rest[..length].to_string()));
            length
        } else {
            tokens.push(Token::Punctuation(first));
            first.len_utf8()
        };
        rest = &rest[length..];
    }
    tokens
}

/// The length of the quoted text at the start of `text`, with its quotes. A
/// doubled quote is part of the text.
fn quoted_length(text: &str, quote: char) -> usize {
    let mut characters = text.char_indices().skip(1).peekable();
    while let Some((index, ch)) = characters.next() {
        if ch == quote {
            if characters.peek().is_some_and(|(_, next)| *next == quote) {
                characters.next();
            } else {
                return index + quote.len_utf8();
            }
        }
    }
    text.len()
}

fn parse_type(tokens: &[Token], position: &mut usize, depth: usize) -> TypeShape {
    let mut shape = TypeShape::default();
    let next_is_bracket = tokens.get(*position + 1) == Some(&Token::Punctuation('['));
    if next_is_bracket && tokens[*position].is_word("array") {
        *position += 2;
        while let Some(token) = tokens.get(*position) {
            *position += 1;
            match token {
                Token::Word(word) => shape.dimensions.extend(word.parse::<i32>().ok()),
                Token::Punctuation(']') => break,
                _ => {}
            }
        }
        if tokens
            .get(*position)
            .is_some_and(|token| token.is_word("of"))
        {
            *position += 1;
        }
    }
    match tokens.get(*position) {
        Some(Token::Word(word)) => {
            shape.name = nav_type_kind_name(word).unwrap_or(word).to_string();
        }
        Some(Token::Quoted(word)) => shape.name = word.clone(),
        _ => return shape,
    }
    *position += 1;

    if shape.name == "TextConst" || shape.name == "Label" {
        return shape;
    }
    if shape.name == "Option" {
        parse_option_members(tokens, position, &mut shape.option_members);
        return shape;
    }
    if tokens.get(*position) == Some(&Token::Punctuation('[')) {
        *position += 1;
        if let Some(Token::Word(length)) = tokens.get(*position) {
            shape.name = format!("{}[{length}]", shape.name);
            *position += 1;
        }
        if tokens.get(*position) == Some(&Token::Punctuation(']')) {
            *position += 1;
        }
    }
    shape.subject = parse_subject(tokens, position);
    if tokens
        .get(*position)
        .is_some_and(|token| token.is_word("of"))
        && tokens.get(*position + 1) == Some(&Token::Punctuation('['))
        && depth < MAX_TYPE_DEPTH
    {
        *position += 1;
        while matches!(
            tokens.get(*position),
            Some(Token::Punctuation('[') | Token::Punctuation(','))
        ) {
            *position += 1;
            shape
                .arguments
                .push(parse_type(tokens, position, depth + 1));
        }
        if tokens.get(*position) == Some(&Token::Punctuation(']')) {
            *position += 1;
        }
    }
    if tokens
        .get(*position)
        .is_some_and(|token| token.is_word("temporary"))
    {
        shape.temporary = true;
        *position += 1;
    }
    shape
}

fn parse_subject(tokens: &[Token], position: &mut usize) -> Option<TypeSubject> {
    let mut parts = Vec::new();
    loop {
        match tokens.get(*position) {
            Some(Token::Quoted(name)) => parts.push(name.clone()),
            Some(Token::Word(word)) if parts.is_empty() => {
                if word.eq_ignore_ascii_case("temporary") || word.eq_ignore_ascii_case("of") {
                    return None;
                }
                if let Ok(id) = word.parse() {
                    *position += 1;
                    return Some(TypeSubject::Id(id));
                }
                parts.push(word.clone());
            }
            Some(Token::Word(word)) => parts.push(word.clone()),
            _ => break,
        }
        *position += 1;
        if tokens.get(*position) != Some(&Token::Punctuation('.')) {
            break;
        }
        *position += 1;
    }
    (!parts.is_empty()).then_some(TypeSubject::Name(parts))
}

/// Option members run to the end of the type. An empty one (`A,,B`, `A,`) counts.
fn parse_option_members(tokens: &[Token], position: &mut usize, members: &mut Vec<String>) {
    if matches!(
        tokens.get(*position),
        None | Some(Token::Punctuation(']' | '['))
    ) {
        return;
    }
    let mut member = String::new();
    while let Some(token) = tokens.get(*position) {
        match token {
            Token::Punctuation(']') => break,
            Token::Punctuation(',') => members.push(std::mem::take(&mut member)),
            Token::Punctuation(other) => member.push(*other),
            Token::Word(text) | Token::Quoted(text) => member.push_str(text),
        }
        *position += 1;
    }
    members.push(member);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn canonical(text: &str) -> String {
        let shape = TypeShape::parse(text);
        let written = shape.to_text();
        assert_eq!(TypeShape::parse(&written), shape, "{written}");
        written
    }

    #[test]
    fn completion_conversions_share_the_compiler_rules() {
        use ConversionContext::*;
        for (target, candidate, context, expected) in [
            ("Integer", "Decimal", Assignment, Some(true)),
            ("Integer", "Decimal", VarArgument, Some(false)),
            ("BigInteger", "Integer", VarArgument, Some(true)),
            ("Text", "Code[20]", Argument, Some(true)),
            ("Text", "Label", Argument, Some(true)),
            ("Text", "Code[20]", VarArgument, Some(false)),
            ("Code[10]", "Code[20]", VarArgument, Some(true)),
            ("Boolean", "Date", Assignment, Some(false)),
            ("Date", "DateTime", Argument, Some(false)),
            ("Date", "Date", VarArgument, Some(true)),
            (
                "Record Customer",
                r#"Record "CUSTOMER" temporary"#,
                VarArgument,
                Some(true),
            ),
            ("Record Customer", "Record Vendor", Assignment, None),
            ("Record Customer", "RecordRef", Assignment, Some(false)),
            ("JsonToken", "JsonObject", Assignment, Some(false)),
            ("JsonObject", "JsonObject", Assignment, Some(true)),
            ("JsonObject", "Variant", Assignment, None),
            ("Record Customer", "Record Vendor", Argument, Some(false)),
            ("Record Customer", "Record Vendor", VarArgument, Some(false)),
            ("Record Customer", "Record 18", Argument, None),
            ("Record Customer", "Record Sales.Customer", Argument, None),
            ("Record 18", "Record 27", Argument, Some(false)),
            ("Record Customer", "RecordRef", Argument, Some(true)),
            ("RecordRef", "Record Customer", Argument, Some(true)),
            ("Record Customer", "RecordRef", VarArgument, Some(false)),
            ("RecordRef", "Record Customer", VarArgument, Some(false)),
            ("ErrorInfo", "ErrorInfo", Argument, Some(true)),
            ("ErrorInfo", "Text", Argument, Some(false)),
            ("ErrorInfo", "Date", Argument, Some(false)),
            ("JsonToken", "JsonObject", Argument, Some(false)),
            ("JsonObject", "JsonToken", VarArgument, Some(false)),
            ("Boolean", "JsonObject", VarArgument, Some(false)),
            ("List of [Integer]", "List of [Date]", Argument, Some(false)),
            ("List of [Text]", "List of [Text[8]]", Argument, Some(false)),
            (
                "List of [Text]",
                "List of [Text[8]]",
                VarArgument,
                Some(false),
            ),
            (
                "List of [Text[8]]",
                "List of [Text[8]]",
                Argument,
                Some(true),
            ),
            ("Joker", "Text", Argument, None),
            ("Date", "array[2] of Date", Argument, None),
        ] {
            assert_eq!(
                TypeShape::parse(target).accepts_value(&TypeShape::parse(candidate), context),
                expected,
                "{context:?}: {target} <- {candidate}"
            );
        }
    }

    #[test]
    fn types_have_one_spelling() {
        for (source, expected) in [
            ("integer", "Integer"),
            ("Text[ 50 ]", "Text[50]"),
            ("record Customer", "Record \"Customer\""),
            ("Record Customer temporary", "Record \"Customer\" temporary"),
            ("Record 18 temporary", "Record 18 temporary"),
            (
                "Codeunit Sales.Tools.\"No. Finder\"",
                "Codeunit \"Sales\".\"Tools\".\"No. Finder\"",
            ),
            (
                "Record \"The \"\"Big\"\" One\"",
                "Record \"The \"\"Big\"\" One\"",
            ),
            (
                "array[2, 3] of Record Customer temporary",
                "array[2,3] of Record \"Customer\" temporary",
            ),
            ("list of [text[50]]", "List of [Text[50]]"),
            (
                "Dictionary of [Integer, List of [Code[20]]]",
                "Dictionary of [Integer, List of [Code[20]]]",
            ),
            ("option A,\"B C\",\" \",", "Option A,\"B C\",\" \","),
            ("Option", "Option"),
            ("Text /* the name */", "Text"),
            ("", ""),
        ] {
            assert_eq!(canonical(source), expected, "{source}");
        }
    }

    #[test]
    fn option_members_keep_empty_ones() {
        let shape = TypeShape::parse("Option A,,\"B C\",");
        assert_eq!(shape.option_members, ["A", "", "B C", ""]);
    }

    #[test]
    fn overloads_differ_only_where_the_compiler_tells_them_apart() {
        let key = |text: &str| TypeShape::parse(text).overload_key();
        for (left, right) in [
            ("Record Customer", "Record Customer temporary"),
            ("Enum Warehouse.StageKind", r#"Enum warehouse."StageKind""#),
            ("array[2] of Integer", "array[3] of Text"),
            ("Option A,B", "Option C"),
            ("Text[10]", "Text[20]"),
        ] {
            assert_eq!(key(left), key(right), "{left} / {right}");
        }
        for (left, right) in [
            ("List of [Text]", "List of [Integer]"),
            ("Record Customer", "Record Vendor"),
            ("Enum Warehouse.StageKind", r#"Enum "Warehouse.StageKind""#),
            ("Text", "Code[20]"),
        ] {
            assert_ne!(key(left), key(right), "{left} / {right}");
        }
    }

    #[test]
    fn deeply_nested_arguments_do_not_overflow() {
        let text = "List of [".repeat(50_000);
        TypeShape::parse(&text);
    }
}
