//! Apply the wire response independently of the server's coordinate helpers.

use serde_json::Value;

/// Apply LSP text edits to their original snapshot. Invalid positions and
/// overlapping edits fail the test instead of being silently clipped by a
/// forgiving client. A UTF-16 copy lets us check the server's UTF-8 conversion.
pub fn apply_edits(original: &str, edits: &[Value]) -> String {
    if edits.is_empty() {
        return original.to_owned();
    }
    let units: Vec<u16> = original.encode_utf16().collect();
    let mut lines = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < units.len() {
        if matches!(units[i], 10 | 13) {
            lines.push(start..i);
            if units[i] == 13 && units.get(i + 1) == Some(&10) {
                i += 1;
            }
            start = i + 1;
        }
        i += 1;
    }
    lines.push(start..units.len());

    let offset = |position: &Value| {
        let line = position["line"].as_u64().expect("edit line") as usize;
        let character = position["character"].as_u64().expect("edit character") as usize;
        let bounds = lines
            .get(line)
            .unwrap_or_else(|| panic!("edit past last line: {position}"));
        assert!(character <= bounds.len(), "edit past line end: {position}");
        let offset = bounds.start + character;
        assert!(
            !matches!(units.get(offset), Some(0xdc00..=0xdfff)),
            "edit splits surrogate pair: {position}"
        );
        offset
    };
    let mut changes: Vec<_> = edits
        .iter()
        .map(|edit| {
            let range = &edit["range"];
            let start = offset(&range["start"]);
            let end = offset(&range["end"]);
            assert!(start <= end, "reversed edit: {edit}");
            (start, end, edit["newText"].as_str().expect("edit newText"))
        })
        .collect();
    // Stable sorting preserves the wire order of insertions at the same position.
    changes.sort_by_key(|change| change.0);
    let mut output = Vec::with_capacity(units.len());
    let mut cursor = 0;
    for (start, end, replacement) in changes {
        assert!(start >= cursor, "overlapping edits: {edits:?}");
        output.extend_from_slice(&units[cursor..start]);
        output.extend(replacement.encode_utf16());
        cursor = end;
    }
    output.extend_from_slice(&units[cursor..]);
    String::from_utf16(&output).expect("edits corrupted the document")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn edit(start: (u32, u32), end: (u32, u32), text: &str) -> Value {
        json!({
            "range": {
                "start": {"line": start.0, "character": start.1},
                "end": {"line": end.0, "character": end.1}
            },
            "newText": text
        })
    }

    #[test]
    fn applies_unordered_utf16_edits_against_one_snapshot() {
        let edits = [
            edit((3, 0), (3, 0), "tail"),
            edit((1, 1), (2, 1), "🍎"),
            edit((0, 3), (0, 3), "a"),
            edit((0, 3), (0, 3), "b"),
            edit((0, 3), (0, 4), "c"),
        ];
        assert_eq!(
            apply_edits("É🦀x\r\nab\rcd\n", &edits),
            "É🦀abc\r\na🍎d\ntail"
        );
    }

    #[test]
    #[should_panic(expected = "past last line")]
    fn rejects_a_phantom_final_line() {
        apply_edits("x", &[edit((1, 0), (1, 0), "a")]);
    }

    #[test]
    #[should_panic(expected = "past line end")]
    fn rejects_positions_in_a_line_break() {
        apply_edits("x\r\n", &[edit((0, 2), (0, 2), "a")]);
    }

    #[test]
    #[should_panic(expected = "splits surrogate pair")]
    fn rejects_a_partial_character() {
        apply_edits("É🦀x", &[edit((0, 2), (0, 3), "")]);
    }

    #[test]
    #[should_panic(expected = "overlapping edits")]
    fn rejects_overlap() {
        apply_edits(
            "xyz",
            &[edit((0, 1), (0, 2), "a"), edit((0, 0), (0, 2), "")],
        );
    }

    #[test]
    #[should_panic(expected = "reversed edit")]
    fn rejects_backwards_ranges() {
        apply_edits("a\nb", &[edit((1, 0), (0, 1), "c")]);
    }
}
