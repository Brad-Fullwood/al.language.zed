use super::{manifest_diagnostics, ProblemKind, VerificationDiagnostic, VerificationSeverity};

/// The compiled package path still requires strict JSON. Classify a comment
/// only at serde's first syntax error.
pub(crate) fn manifest_source_problem(
    text: &str,
    syntax_error: Option<&serde_json::Error>,
) -> Option<VerificationDiagnostic> {
    if let Some(error) = syntax_error {
        let line = text.split('\n').nth(error.line().checked_sub(1)?)?;
        let tail = line.get(error.column().checked_sub(1)?..)?;
        if tail.starts_with("//") || tail.starts_with("/*") {
            return Some(comment_warning());
        }
        return None;
    }
    duplicate_properties(text).next()
}

fn comment_warning() -> VerificationDiagnostic {
    let mut warning = VerificationDiagnostic::error(
        "app.json", "AL1156",
        "Comments are not recommended inside the manifest file as they can cause interoperability issues with CI/CD pipelines or other integrations.".into(),
    );
    warning.severity = VerificationSeverity::Warning;
    warning
}

/// Value collapses repeated keys. Revisit only object boundaries and quoted
/// tokens in validated JSON, letting serde_json decode escapes. Keep a running
/// position so a long sequence of repeated keys costs one pass.
fn duplicate_properties(text: &str) -> impl Iterator<Item = VerificationDiagnostic> + '_ {
    let mut objects = Vec::new();
    let mut rest = text;
    let mut position = 0;
    let (mut line, mut column) = (1u32, 1u32);
    std::iter::from_fn(move || {
        while let Some(at) = rest.find(['{', '}', '"']) {
            let token = &rest[at..];
            rest = &token[1..];
            match token.as_bytes()[0] {
                b'{' => objects.push(std::collections::HashSet::new()),
                b'}' => {
                    objects.pop();
                }
                _ => {
                    let mut strings =
                        serde_json::Deserializer::from_str(token).into_iter::<String>();
                    let name = strings.next()?.ok()?;
                    rest = &token[strings.byte_offset()..];
                    let colon = rest.trim_start();
                    if !colon.starts_with(':') {
                        continue;
                    }
                    let Some(name) = objects.last_mut()?.replace(name) else {
                        continue;
                    };
                    // alc measures backwards from the colon by the decoded
                    // quoted key length, including when the spelling uses \\u.
                    let end = text.len() - colon.len();
                    for c in text[position..end].chars() {
                        if c == '\n' {
                            line += 1;
                            column = 1;
                        } else {
                            column += c.len_utf16() as u32;
                        }
                    }
                    position = end;
                    let mut error = VerificationDiagnostic::error(
                        "app.json",
                        "AL0317",
                        "A property with the same name has already been declared.".into(),
                    );
                    error.line = line;
                    error.end_line = line;
                    error.column = column
                        .saturating_sub(name.encode_utf16().count() as u32 + 2)
                        .max(1);
                    error.end_column = column;
                    return Some(error);
                }
            }
        }
        None
    })
}

pub(super) fn diagnostics(
    text: &str,
    comments: bool,
    problems: Vec<al_types::app_json::Problem>,
) -> Vec<VerificationDiagnostic> {
    let mut diagnostics = Vec::new();
    if comments {
        diagnostics.push(comment_warning());
    }
    // Let AppJson decide which fields are supported before checking for repeats.
    let check_duplicates = !problems.iter().any(|p| p.kind == ProblemKind::Error);
    diagnostics.extend(manifest_diagnostics(problems));
    if check_duplicates {
        diagnostics.extend(duplicate_properties(text));
    }
    diagnostics
}

#[cfg(test)]
mod tests {
    use super::*;
    use al_types::app_json::AppJson;
    use VerificationSeverity::{Error, Warning};

    // Offline alc 18.1.43.24897, /project and /errorlog. The console supplies
    // one-based starts (the error log has no locations for manifest issues).
    fn check(fields: &str, expected: &[(&str, VerificationSeverity, u32, u32)]) {
        let text = format!(
            r#"{{
  "id":"aaaaaaaa-1111-2222-3333-444444444444","publisher":"P",
  "version":"1.0.0.0","runtime":"14.0",
  {fields}
}}"#
        );
        let (text, comments) = al_types::jsonc::normalize_manifest(&text);
        let (_, problems) = AppJson::read(&serde_json::from_str(&text).unwrap());
        let actual = diagnostics(&text, comments, problems);
        let results: Vec<_> = actual
            .iter()
            .map(|d| {
                assert_eq!(d.file, "app.json");
                (d.code, d.severity, d.line, d.column)
            })
            .collect();
        assert_eq!(results, expected, "{fields}: {actual:?}");
    }

    #[test]
    fn alc_comments_and_trailing_commas() {
        for fields in [
            "\"name\":\"A\", // note\n \"brief\":\"hi\"",
            r#""name":"A",/*foo*/"brief":"bar" //note"#,
            r#""name":"A","features":["NoImplicitWith", /*hi*/]"#,
            r#""name":"A","features":[/*hello*/"NoImplicitWith"]"#,
        ] {
            check(fields, &[("AL1156", Warning, 1, 1)]);
        }
        for fields in [
            r#""name":"A","#,
            r#""name":"A","features":["NoImplicitWith",]"#,
            r#""name":"A","url":"https://example.org/a/*b*/""#,
            r#""name":"A","brief":"\"// /* } { \"name\":""#,
            r#""name":"A","idRanges":[{"from":50100,"to":50101},{"from":50102,"to":50104}]"#,
        ] {
            check(fields, &[]);
        }
    }

    #[test]
    fn alc_duplicate_keys_are_per_object_and_case_sensitive() {
        // alc reports an unknown field (AL0124), never a duplicate.
        let case = r#"{"name":"A","Name":"B"}"#;
        assert!(duplicate_properties(case).next().is_none());
        check(
            r#""name":"A","name":"B","name":"C""#,
            &[("AL0317", Error, 4, 14), ("AL0317", Error, 4, 25)],
        );
        check(
            r#""name":"A", "brief":"A" /* 😀 */,"name":"B""#,
            &[("AL1156", Warning, 1, 1), ("AL0317", Error, 4, 36)],
        );
        for (fields, column) in [
            (r#""name":"é😀", "na\u006de":"B""#, 22),
            (r#""name":"A","name"  : "B""#, 16),
            (r#""name":"A","build":{"by":"a","by":"b"}"#, 32),
            (
                r#""name":"A","idRanges":[{"from":50100,"to":50101},{"from":50102,"from":50103,"to":50104}]"#,
                66,
            ),
        ] {
            check(fields, &[("AL0317", Error, 4, column)]);
        }
    }

    #[test]
    fn alc_only_warns_before_or_inside_the_root() {
        for (text, expected) in [
            ("/*hi*/{}", true),
            ("//hi\n{}", true),
            ("{}//hi", false),
            ("{} /*hi*/", false),
        ] {
            let (json, comments) = al_types::jsonc::normalize_manifest(text);
            assert_eq!(comments, expected, "{text}");
            assert!(serde_json::from_str::<serde_json::Value>(&json).is_ok());
        }
    }

    #[test]
    fn malformed_json_still_fails() {
        for text in [
            r#"{"name":"A"} /*"#,
            "[,]",
            "[1,,]",
            "[1/**/2]",
            r#"{"name":"bad\q//"}"#,
        ] {
            let (json, _) = al_types::jsonc::normalize_manifest(text);
            assert!(
                serde_json::from_str::<serde_json::Value>(&json).is_err(),
                "{text}"
            );
        }
    }
}
