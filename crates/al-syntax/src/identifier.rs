//! When two AL identifiers are the same name.
//!
//! Microsoft's compiler compares identifiers one character at a time by their
//! simple uppercase mapping, with no locale and no normalization. `Über` and
//! `über` are one name, as are `ς` and `σ`. `İ` and `i`, `ß` and `SS`, and
//! `é` written as one or as two characters are different names. A character
//! outside ASCII is never equal to an ASCII one, so `ı` is not `I` and the
//! Kelvin sign is not `K`.

/// The simple uppercase mapping of a character outside ASCII.
fn fold(c: char) -> char {
    // These have a one-character mapping in UnicodeData.txt, while
    // `char::to_uppercase` applies the longer one from SpecialCasing.txt.
    let code = c as u32;
    let simple = match code {
        0x1F80..=0x1F87 | 0x1F90..=0x1F97 | 0x1FA0..=0x1FA7 => char::from_u32(code + 8),
        0x1FB3 | 0x1FC3 | 0x1FF3 => char::from_u32(code + 9),
        _ => None,
    };
    if let Some(upper) = simple {
        return upper;
    }
    let mut upper = c.to_uppercase();
    match (upper.next(), upper.next()) {
        (Some(upper), None) if !upper.is_ascii() => upper,
        _ => c,
    }
}

/// A character's entry in an identifier key: lowercase where that still tells
/// the folded characters apart, which makes the key of an ASCII name its
/// lowercase form and keeps `ü` readable in a key.
fn key_char(c: char) -> char {
    if c.is_ascii() {
        return c.to_ascii_lowercase();
    }
    let folded = fold(c);
    let mut lower = folded.to_lowercase();
    match (lower.next(), lower.next()) {
        (Some(lower), None) if !lower.is_ascii() && fold(lower) == folded => lower,
        _ => folded,
    }
}

/// Whether two unquoted identifiers are the same name to the compiler.
pub fn same_identifier(a: &str, b: &str) -> bool {
    if a.eq_ignore_ascii_case(b) {
        return true;
    }
    if a.is_ascii() || b.is_ascii() {
        return false;
    }
    a.chars().map(key_char).eq(b.chars().map(key_char))
}

/// A map key for an unquoted identifier: two names have equal keys exactly
/// when [`same_identifier`] holds. The key of an ASCII name is its lowercase
/// form.
pub fn identifier_key(name: &str) -> String {
    if name.is_ascii() {
        name.to_ascii_lowercase()
    } else {
        name.chars().map(key_char).collect()
    }
}

/// Whether source `text` holds the identifier `name` in any spelling the
/// compiler reads as the same name, to skip a file before parsing it. It also
/// answers yes where `name` is part of a longer word.
pub fn contains_identifier(text: &str, name: &str) -> bool {
    if name.is_empty() {
        return true;
    }
    let name: std::borrow::Cow<str> = if name.contains('"') {
        name.replace('"', "\"\"").into()
    } else {
        name.into()
    };
    if name.is_ascii() {
        return text
            .as_bytes()
            .windows(name.len())
            .any(|window| window.eq_ignore_ascii_case(name.as_bytes()));
    }
    let key = identifier_key(&name);
    text.lines().any(|line| identifier_key(line).contains(&key))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every pair was compiled with `alc`: a declaration with the first
    /// spelling and a use with the second.
    const SAME: &[(&str, &str)] = &[
        ("Post Order", "POST ORDER"),
        ("Über", "über"),
        ("Σ", "ς"),
        ("σ", "ς"),
        ("ǅ", "ǆ"),
        ("ǅ", "Ǆ"),
        ("ǈ", "ǉ"),
        ("\u{b5}", "\u{39c}"),
        ("Æ", "æ"),
        ("Å", "å"),
        ("Ⓐ", "ⓐ"),
        ("\u{10400}", "\u{10428}"),
        ("\u{1e900}", "\u{1e922}"),
        ("ÿ", "Ÿ"),
        ("\u{1f80}", "\u{1f88}"),
        ("\u{1fb3}", "\u{1fbc}"),
        ("\u{1ff3}", "\u{1ffc}"),
        ("Ⱥ", "ⱥ"),
        ("\u{ab70}", "\u{13a0}"),
        ("ა", "Ა"),
        ("ɪ", "Ɪ"),
        ("θ", "ϑ"),
        ("\u{1c80}", "В"),
        ("ι", "\u{345}"),
    ];

    const DIFFERENT: &[(&str, &str)] = &[
        ("İ", "i"),
        ("İ", "I"),
        ("ı", "I"),
        ("ı", "i"),
        ("ß", "SS"),
        ("ẞ", "ß"),
        ("\u{212a}", "K"),
        ("\u{212a}", "k"),
        ("\u{e9}", "e\u{301}"),
        ("ſ", "S"),
        ("\u{fb00}", "FF"),
        ("Ω", "\u{2126}"),
        ("ϴ", "θ"),
        ("ϴ", "Θ"),
        ("ŉ", "ʼN"),
        ("\u{1f0}", "J\u{30c}"),
        ("\u{390}", "\u{1fd3}"),
        ("\u{3b0}", "\u{1fe3}"),
        ("\u{fb05}", "\u{fb06}"),
        ("\u{1fb3}", "α"),
        ("Über", "Uber"),
    ];

    #[test]
    fn names_are_equal_exactly_where_the_compiler_binds_them() {
        for (a, b) in SAME {
            assert!(same_identifier(a, b) && same_identifier(b, a), "{a} = {b}");
            assert_eq!(identifier_key(a), identifier_key(b), "{a} = {b}");
        }
        for (a, b) in DIFFERENT {
            assert!(!same_identifier(a, b) && !same_identifier(b, a), "{a} {b}");
            assert_ne!(identifier_key(a), identifier_key(b), "{a} {b}");
        }
    }

    #[test]
    fn the_key_tells_every_folded_character_apart() {
        let mut folded_by_key = std::collections::HashMap::new();
        for c in (0x80..=0x10ffff).filter_map(char::from_u32) {
            let key = key_char(c);
            assert!(!key.is_ascii(), "{c:?}");
            assert_eq!(key_char(key), key, "{c:?}");
            let folded = fold(c);
            assert_eq!(*folded_by_key.entry(key).or_insert(folded), folded, "{c:?}");
        }
    }

    #[test]
    fn a_file_holding_another_spelling_of_the_name_is_found() {
        // The two letters of the first pair differ in UTF-8 length.
        for (text, name) in [
            ("x := \"ⱥ\";", "Ⱥ"),
            ("ÜBER();", "Über"),
            ("sALES();", "Sales"),
            ("\"a \"\"b\"\"\"();", "A \"B\""),
        ] {
            assert!(contains_identifier(text, name), "{text}");
        }
        assert!(!contains_identifier("Uber();", "Über"));
    }

    #[test]
    fn an_ascii_key_is_the_lowercase_name() {
        assert_eq!(identifier_key("Sales-Post (Yes/No)"), "sales-post (yes/no)");
        assert_eq!(identifier_key("Über"), "über");
    }
}
