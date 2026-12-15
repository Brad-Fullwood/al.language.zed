//! The new name of a rename: whether Microsoft's compiler accepts it for the
//! renamed symbol, and how AL source spells it.
//!
//! The rules come from `alc`. The grammar of this repository is wider: it
//! reads `a×b` and a name of any length as one identifier, so a name that
//! parses here can still be one the compiler refuses.

use std::sync::LazyLock;

use al_workspace::Workspace;
use regex::Regex;

use super::binding::BindKey;
use super::{capture, RenameError};

/// The longest name `alc` reads, in UTF-16 units as written in the source,
/// with the quotes and each `""` escape counted (AL0304).
const MAX_WRITTEN_UNITS: usize = 120;

/// The longest name of an object that is limited (AL0305), in UTF-16 units
/// without quotes and escapes.
const MAX_OBJECT_UNITS: usize = 30;

/// The object keywords whose names AL0305 limits. `alc` accepts a longer name
/// for an enum, an interface and a control add-in.
const LIMITED_OBJECTS: &[&str] = &[
    "table",
    "page",
    "report",
    "xmlport",
    "query",
    "codeunit",
    "tableextension",
    "pageextension",
    "reportextension",
    "permissionset",
    "permissionsetextension",
    "profile",
    "profileextension",
    "pagecustomization",
];

/// The words `alc` refuses as a bare variable, procedure, field, enum value,
/// action or object name, read from `alc` one by one. The keyword table, which
/// serves the highlighting, lacks some of them.
const RESERVED: &[&str] = &[
    "actions",
    "and",
    "area",
    "asserterror",
    "begin",
    "break",
    "case",
    "chartpart",
    "cuegroup",
    "div",
    "do",
    "downto",
    "else",
    "end",
    "event",
    "exit",
    "extends",
    "false",
    "fieldattribute",
    "fieldelement",
    "fieldgroups",
    "for",
    "foreach",
    "if",
    "in",
    "internal",
    "key",
    "local",
    "mod",
    "not",
    "of",
    "or",
    "pageextension",
    "procedure",
    "profileextension",
    "protected",
    "repeat",
    "tableelement",
    "tableextension",
    "textattribute",
    "textelement",
    "then",
    "this",
    "to",
    "trigger",
    "true",
    "until",
    "var",
    "while",
    "with",
    "xor",
];

/// A bare name: a letter or `_`, then letters, digits, combining marks,
/// connector and format characters. `×`, `²` and `€` are none of these.
static BARE_NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[\p{L}\p{Nl}_][\p{L}\p{Nl}\p{Mn}\p{Mc}\p{Nd}\p{Pc}\p{Cf}]*$")
        .expect("the bare name pattern is valid")
});

/// The identifier a rename request names, plus how AL has to spell it.
///
/// A client sends `newName` as free text and the two spellings of one AL name
/// both arrive: an editor that prefilled its box from [`super::prepare_rename`]
/// sends the placeholder back unquoted (`Posting Date`), while a client that
/// echoes the source sends `"Posting Date"`. Both name the same field, so the
/// request is reduced to the identifier and the spelling is derived from that
/// identifier rather than from whichever form arrived.
#[derive(Debug)]
pub(super) struct RenameName {
    /// The identifier, with the surrounding quotes and `""` escapes removed.
    pub(super) clean: String,
    /// Whether AL needs double quotes to write `clean`.
    needs_quoting: bool,
}

impl RenameName {
    /// Parses a client's `newName`, or refuses it with the rule it breaks.
    pub(super) fn parse(new_name: &str) -> Result<Self, RenameError> {
        let refused = |rule: String| RenameError::InvalidName {
            new_name: new_name.escape_debug().to_string(),
            rule,
        };
        let raw = new_name.trim();
        let clean = if is_quoted(raw) {
            let inner = &raw[1..raw.len() - 1];
            if inner.replace("\"\"", "").contains('"') {
                return Err(refused(
                    "a double quote inside a quoted name is written twice".to_string(),
                ));
            }
            inner.replace("\"\"", "\"")
        } else {
            raw.to_string()
        };
        if clean.is_empty() {
            return Err(refused("a name cannot be empty".to_string()));
        }
        if clean.trim() != clean {
            return Err(refused(
                "a name cannot start or end with a space".to_string(),
            ));
        }
        if clean.chars().any(char::is_control) {
            return Err(refused(
                "a name cannot hold a line break, a tab or another control character".to_string(),
            ));
        }
        let name = Self {
            needs_quoting: needs_quoting(&clean),
            clean,
        };
        let written = if name.needs_quoting {
            name.quoted()
        } else {
            name.clean.clone()
        };
        let units = utf16_len(&written);
        if units > MAX_WRITTEN_UNITS {
            let quotes = if name.needs_quoting {
                ", counting the double quotes it needs"
            } else {
                ""
            };
            return Err(refused(format!(
                "it is {units} characters long{quotes}, and the compiler allows {MAX_WRITTEN_UNITS}"
            )));
        }
        Ok(name)
    }

    /// Refuses a name that is too long for the object declared at `target`.
    /// A target that is not the name of an object has no limit of its own.
    pub(super) fn check_object_name(
        &self,
        workspace: &Workspace,
        target: &BindKey,
    ) -> Result<(), RenameError> {
        let units = utf16_len(&self.clean);
        if units <= MAX_OBJECT_UNITS {
            return Ok(());
        }
        match declared_object_keyword(workspace, target) {
            Some(keyword) if LIMITED_OBJECTS.contains(&keyword.as_str()) => {
                Err(RenameError::InvalidName {
                    new_name: self.clean.clone(),
                    rule: format!(
                        "it is {units} characters long, and the compiler allows \
                         {MAX_OBJECT_UNITS} for the name of a {keyword}"
                    ),
                })
            }
            _ => Ok(()),
        }
    }

    /// `clean` as a quoted AL identifier, re-doubling any embedded `"`.
    fn quoted(&self) -> String {
        format!("\"{}\"", self.clean.replace('"', "\"\""))
    }

    /// The text to splice over an occurrence currently spelled
    /// `original_text`. An occurrence already written with quotes keeps them,
    /// so a rename does not reflow the file's existing style, unless the
    /// quotes would make the name too long.
    pub(super) fn spelled_over(&self, original_text: &str) -> String {
        let quoted = self.quoted();
        if self.needs_quoting
            || (is_quoted(original_text) && utf16_len(&quoted) <= MAX_WRITTEN_UNITS)
        {
            quoted
        } else {
            self.clean.clone()
        }
    }

    /// `clean` inside an AL string literal, for the `[EventSubscriber]`
    /// arguments that name an event or element by string.
    pub(super) fn as_string_literal(&self) -> String {
        format!("'{}'", self.clean.replace('\'', "''"))
    }
}

/// The lowercase keyword of the object that `target` declares. An object is
/// keyed by its first character, a member of an object by its own name.
fn declared_object_keyword(workspace: &Workspace, target: &BindKey) -> Option<String> {
    let uri = url::Url::parse(&target.0).ok()?;
    let (text, tree) = capture::parsed(workspace, &uri)?;
    let start = al_syntax::types::SyntaxPosition {
        line: target.1,
        character: target.2,
    };
    al_syntax::find_object_declarations(&tree, &text)
        .into_iter()
        .find(|object| al_syntax::ts_range_to_syntax(&object.range, text.as_bytes()).start == start)
        .map(|object| object.kind)
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

fn is_quoted(text: &str) -> bool {
    text.len() >= 2 && text.starts_with('"') && text.ends_with('"')
}

/// Whether AL requires double quotes around `name`.
///
/// A word of the keyword table that `alc` would accept bare is quoted too:
/// the quoted name is the same identifier.
fn needs_quoting(name: &str) -> bool {
    !BARE_NAME.is_match(name)
        // `alc` classifies UTF-16 units, so a character outside the Basic
        // Multilingual Plane is no letter to it.
        || name.chars().any(|c| c.len_utf16() > 1)
        || al_syntax::language_data::is_keyword(name)
        || RESERVED
            .iter()
            .any(|word| word.eq_ignore_ascii_case(name))
}

#[cfg(test)]
mod tests {
    use super::super::test_support::Project;
    use super::*;

    fn parse(name: &str) -> RenameName {
        RenameName::parse(name).unwrap_or_else(|error| panic!("{error}"))
    }

    fn rule(name: &str) -> String {
        match RenameName::parse(name) {
            Err(RenameError::InvalidName { rule, .. }) => rule,
            other => panic!("{name:?} gives {other:?}"),
        }
    }

    #[test]
    fn a_name_that_al_cannot_spell_is_refused_with_the_rule() {
        for (name, says) in [
            ("", "empty"),
            ("   ", "empty"),
            ("\"\"", "empty"),
            ("\"bad\"quote\"", "written twice"),
            ("\"My\nField\"", "line break"),
            ("My\tField", "tab"),
            ("\" Padded \"", "start or end with a space"),
        ] {
            assert!(rule(name).contains(says), "{name:?}: {}", rule(name));
        }
    }

    #[test]
    fn the_length_limit_is_that_of_the_compiler() {
        // Each pair is the longest name `alc` compiles and the same name with
        // one more character, which is AL0304.
        for (longest, count) in [("a", 120), ("é", 120), ("a b", 118), ("a\"b", 117)] {
            let fits = format!("{}{longest}", "x".repeat(count - utf16_len(longest)));
            let name = parse(&fits);
            let written = name.spelled_over("\"Old Name\"");
            assert_eq!(utf16_len(&written), 120, "{fits}");
            let refused = rule(&format!("x{fits}"));
            assert!(refused.contains("121 characters"), "{refused}");
            assert!(refused.contains("allows 120"), "{refused}");
        }
        // A supplementary character is two units and always needs quotes.
        parse(&format!("{}😀", "x".repeat(116)));
        assert!(rule(&format!("{}😀", "x".repeat(117))).contains("121 characters"));
    }

    #[test]
    fn an_occurrence_loses_its_quotes_when_they_make_the_name_too_long() {
        let name = parse(&"x".repeat(119));
        assert_eq!(name.spelled_over("\"Old Name\""), "x".repeat(119));
        let name = parse(&"x".repeat(118));
        assert_eq!(
            name.spelled_over("\"Old Name\""),
            format!("\"{}\"", "x".repeat(118))
        );
    }

    #[test]
    fn a_bare_name_holds_the_characters_the_compiler_reads_bare() {
        for name in [
            "Ørnamental",
            "_leading",
            "Var123",
            "名前",
            "e\u{301}",
            "Ⅷ",
            "a‿b",
            "a٣",
        ] {
            assert_eq!(parse(name).spelled_over("Old"), name);
        }
        for name in [
            "my var", "2Start", "٣a", "has-dash", "a×b", "a÷b", "a²", "a€", "a·b", "①", "a😀", "𝒳",
            "\u{301}a",
        ] {
            assert_eq!(parse(name).spelled_over("Old"), format!("\"{name}\""));
        }
    }

    #[test]
    fn a_reserved_word_gets_quotes() {
        for word in ["begin", "BEGIN", "Key", "area", "break", "this", "codeunit"] {
            assert_eq!(parse(word).spelled_over("Old"), format!("\"{word}\""));
        }
        assert_eq!(parse("beginning").spelled_over("Old"), "beginning");
    }

    #[test]
    fn an_embedded_quote_is_doubled() {
        for name in ["Cust \"Main\" Rec", "\"Cust \"\"Main\"\" Rec\""] {
            assert_eq!(parse(name).clean, "Cust \"Main\" Rec");
            assert_eq!(parse(name).spelled_over("Old"), "\"Cust \"\"Main\"\" Rec\"");
        }
    }

    #[test]
    fn a_plain_name_stays_unquoted_unless_the_occurrence_is_quoted() {
        for name in ["NewVar", "\"NewVar\""] {
            assert_eq!(parse(name).clean, "NewVar");
            assert_eq!(parse(name).spelled_over("MyVar"), "NewVar");
            assert_eq!(parse(name).spelled_over("\"My Var\""), "\"NewVar\"");
        }
    }

    const OBJECTS: &str = r#"codeunit 50100 Worker
{
    procedure Calculate()
    var
        Level: Enum Tier;
        Helper: Codeunit Worker;
    begin
        Helper.Calculate();
    end;
}

enum 50101 Tier
{
    value(0; Basic) { }
}
"#;

    #[test]
    fn an_object_name_has_its_own_limit() {
        let project = Project::new(&[OBJECTS]);
        let longest = "x".repeat(30);
        let texts = project.rename("Worker", &longest).unwrap().unwrap();
        assert_eq!(texts[0], OBJECTS.replace("Worker", &longest));
        // The declaration and a use of the object name.
        for needle in ["Worker", "Worker;"] {
            let refused = project.rename(needle, &"x".repeat(31)).unwrap_err();
            assert_eq!(
                refused.to_string(),
                format!(
                    "cannot rename to '{}': it is 31 characters long, and the compiler \
                     allows 30 for the name of a codeunit",
                    "x".repeat(31)
                )
            );
        }
        // An enum, an enum value, a procedure and a variable have none.
        for needle in ["Tier\n", "Basic", "Calculate", "Level"] {
            let texts = project.rename(needle, &"x".repeat(31)).unwrap().unwrap();
            assert!(texts[0].contains(&"x".repeat(31)), "{needle}");
        }
    }
}
