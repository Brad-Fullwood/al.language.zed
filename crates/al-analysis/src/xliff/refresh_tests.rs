//! Refreshing a translator's file: what stays, what is refused, what changes.

use super::*;

const NAMESPACE: &str = "urn:oasis:names:tc:xliff:document:1.2";

/// A generated file with `units` as the content of its group.
fn generated(units: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<xliff version=\"1.2\" xmlns=\"{NAMESPACE}\">\n  <file datatype=\"xml\" source-language=\"en-US\" target-language=\"en-US\" original=\"Test App\">\n    <body>\n      <group id=\"body\">\n{units}      </group>\n    </body>\n  </file>\n</xliff>\n"
    )
}

/// A French language file laid out as `generated` is.
fn language(units: &str) -> String {
    generated(units).replace("target-language=\"en-US\"", "target-language=\"fr-FR\"")
}

/// A unit with the attributes and the two notes alc writes.
fn generated_unit(id: &str, source: &str) -> String {
    unit(
        id,
        source,
        "",
        &format!(
            "          <note from=\"Developer\" annotates=\"general\" priority=\"2\"></note>\n          <note from=\"Xliff Generator\" annotates=\"general\" priority=\"3\">Table {id} - Property Caption</note>\n"
        ),
    )
    .replacen(" translate=", " size-unit=\"char\" translate=", 1)
}

fn unit(id: &str, source: &str, target: &str, notes: &str) -> String {
    let target = if target.is_empty() {
        String::new()
    } else {
        format!("          {target}\n")
    };
    format!(
        "        <trans-unit id=\"{id}\" translate=\"yes\" xml:space=\"preserve\">\n          <source>{source}</source>\n{target}{notes}        </trans-unit>\n"
    )
}

fn refresh_named(
    generated: &str,
    language: &str,
    name: &str,
) -> Result<RefreshedFile, RefreshError> {
    refresh_language_file(
        generated,
        language,
        Path::new("/app/Translations/Test App.g.xlf"),
        &Path::new("/app/Translations").join(name),
    )
}

/// Refresh, and check that a second refresh gives the same bytes.
fn refresh(generated: &str, language: &str) -> RefreshedFile {
    let first = refresh_named(generated, language, "Test App.fr-FR.xlf").expect("refreshes");
    let second =
        refresh_named(generated, &first.content, "Test App.fr-FR.xlf").expect("refreshes again");
    assert_eq!(first.content, second.content);
    first
}

fn rejected(generated: &str, language: &str) -> RefreshError {
    refresh_named(generated, language, "Test App.fr-FR.xlf").expect_err("is refused")
}

fn language_code(generated: &str, language: &str) -> &'static str {
    match rejected(generated, language) {
        RefreshError::Language(rejection) => rejection.code,
        RefreshError::Generated(rejection) => panic!("the generated file is blamed: {rejection}"),
    }
}

#[test]
fn a_current_file_keeps_every_byte() {
    let notes = "          <note from=\"Developer\" annotates=\"general\" priority=\"2\"/>\n          <note from=\"Xliff Generator\" annotates=\"general\" priority=\"3\">Table T1 - Property Caption</note>\n          <note from=\"Reviewer\">Formal  &#x27;vous&#x27;</note>\n          <note>No author</note>\n";
    let target = "<target state='signed-off' state-qualifier=\"exact-match\" tool:score=\"97\">Bonjour <x id=\"1\" equiv-text=\"%1\"/>, <g id='2' ctype=\"bold\">cher</g>&#160;<![CDATA[<client>]]><!-- checked --></target>";
    let language = language(&unit("T1", "Hello %1", target, notes))
        .replace(
            "<xliff version=\"1.2\"",
            "<xliff version=\"1.2\" xmlns:tool='urn:example:tool'",
        )
        .replace(
            "<trans-unit id=\"T1\"",
            "<trans-unit id=\"T1\" approved=\"yes\" tool:job=\"42\" resname='caption'",
        )
        .replace(
            "    <body>",
            "    <header><tool:project key=\"7\"/></header>\n    <body>",
        );
    let refreshed = refresh(&generated(&generated_unit("T1", "Hello %1")), &language);
    assert_eq!(refreshed.content, language);
    assert_eq!(refreshed.result.preserved, 1);
    assert!(refreshed.result.changed.is_empty());
}

#[test]
fn the_check_of_the_new_text_finds_each_loss() {
    use super::document::Document;
    let notes = "          <note from=\"Reviewer\">Formal</note>\n";
    let target = "<target state=\"final\">Bonjour <x id=\"1\"/></target>";
    let before = language(&unit("T1", "Hello", target, notes))
        .replace("<trans-unit", "<trans-unit approved=\"yes\"");
    let generated = generated(&unit("T1", "Hello", "", ""));
    let count = |after: &str| {
        super::refresh::verify(
            &Document::read(&generated).unwrap(),
            &Document::read(&before).unwrap(),
            &Document::read(after).unwrap(),
        )
    };
    assert_eq!(count(&before).unwrap(), 1);
    for (from, to, what) in [
        (" <x id=\"1\"/>", " ", "target"),
        ("\"final\"", "\"translated\"", "target"),
        ("Bonjour", "Salut", "target"),
        (" approved=\"yes\"", "", "attributes"),
        ("Formal", "Informal", "notes"),
        ("Hello", "Hi", "source"),
        ("\"T1\"", "\"T2\"", "presence"),
        ("\"fr-FR\"", "\"fr-CA\"", "header"),
    ] {
        let after = before.replace(from, to);
        assert_ne!(after, before);
        let rejection = count(&after).expect_err(what);
        assert_eq!(rejection.code, "not-preserved");
        assert!(rejection.detail.contains(what), "{rejection}");
    }
}

#[test]
fn generated_notes_are_updated_and_translator_notes_stay() {
    let notes = "          <note from=\"Developer\" annotates=\"general\" priority=\"2\">Old</note>\n          <note from=\"Reviewer\" priority=\"1\">Keep short</note>\n";
    let language = language(&unit("T1", "Hello", "<target>Bonjour</target>", notes));
    let generated = generated(&generated_unit("T1", "Hello").replace(
        "priority=\"2\"></note>",
        "priority=\"2\">%1 &lt;name&gt;</note>",
    ));
    let refreshed = refresh(&generated, &language).content;
    let expected = language.replace(
        "priority=\"2\">Old</note>\n",
        "priority=\"2\">%1 &lt;name&gt;</note>\n          <note from=\"Xliff Generator\" annotates=\"general\" priority=\"3\">Table T1 - Property Caption</note>\n",
    );
    assert_eq!(refreshed, expected);
}

#[test]
fn a_generated_note_the_source_lost_is_removed() {
    let stale = "          <note from=\"Xliff Generator\" annotates=\"general\" priority=\"3\">Old path</note>\n";
    let current = unit("T1", "Hello", "<target>Bonjour</target>", "");
    let language_file = language(&unit("T1", "Hello", "<target>Bonjour</target>", stale));
    let refreshed = refresh(&generated(&unit("T1", "Hello", "", "")), &language_file);
    assert_eq!(refreshed.content, language(&current));
}

#[test]
fn generated_unit_attributes_reach_an_existing_unit() {
    let generated = generated(&generated_unit("T1", "Hello").replace(
        " size-unit=",
        " al-object-target=\"Table 1234\" maxwidth=\"30\" size-unit=",
    ));
    let language = language(&unit("T1", "Hello", "<target>Bonjour</target>", ""));
    let refreshed = refresh(&generated, &language).content;
    assert!(
        refreshed.contains(" al-object-target=\"Table 1234\" maxwidth=\"30\" size-unit=\"char\">"),
        "{refreshed}"
    );
    let units = parse_xliff(&refreshed).expect("valid xliff");
    assert_eq!(units["T1"].object_target.as_deref(), Some("Table 1234"));
    assert_eq!(units["T1"].target.as_deref(), Some("Bonjour"));
}

#[test]
fn a_changed_source_keeps_the_target_and_asks_for_review() {
    let target =
        "<target state=\"final\" state-qualifier=\"exact-match\">Bonjour <x id=\"1\"/></target>";
    let language = language(&unit("T1", "Hello", target, ""))
        .replace("<trans-unit", "<trans-unit approved=\"yes\"");
    let refreshed = refresh(
        &generated(&unit("T1", "Good <b> & day", "", "")).replace("<b> &", "&lt;b&gt; &amp;"),
        &language,
    );
    assert_eq!(refreshed.result.changed, ["T1"]);
    assert_eq!(refreshed.result.preserved, 0);
    let expected = language
        .replace("approved=\"yes\"", "approved=\"no\"")
        .replace("state=\"final\"", "state=\"needs-review-translation\"")
        .replace(">Hello<", ">Good &lt;b&gt; &amp; day<");
    assert_eq!(refreshed.content, expected);
}

#[test]
fn a_changed_source_leaves_an_empty_target_new() {
    for target in ["<target/>", "<target state=\"new\"></target>", ""] {
        let language = language(&unit("T1", "Hello", target, ""));
        let refreshed = refresh(&generated(&unit("T1", "Goodbye", "", "")), &language);
        assert_eq!(refreshed.content, language.replace("Hello", "Goodbye"));
        assert_eq!(refreshed.result.changed, ["T1"]);
    }
}

#[test]
fn a_source_placeholder_made_by_a_tool_is_the_same_source() {
    let language = language(&unit(
        "T1",
        "Hello <x id=\"1\" equiv-text=\"%1\"/><g id=\"2\">!</g>",
        "<target>Bonjour <x id=\"1\" equiv-text=\"%1\"/></target>",
        "",
    ));
    let refreshed = refresh(&generated(&unit("T1", "Hello %1!", "", "")), &language);
    assert_eq!(refreshed.content, language);
    assert_eq!(refreshed.result.preserved, 1);
}

#[test]
fn only_unprefixed_equiv_text_identifies_the_source_placeholder() {
    for attributes in [
        r#"tool:equiv-text="%2" equiv-text="%1""#,
        r#"equiv-text="%1" tool:equiv-text="%2""#,
    ] {
        let source = format!(r#"Invoice <x xmlns:tool="urn:cat" id="1" {attributes}/>"#);
        let target = r#"<target state="final">Facture <x id="1" equiv-text="%1"/></target>"#;
        let note = r#"<note from="Translator">Keep the invoice number.</note>"#;
        let language = language(&unit("T1", &source, target, note))
            .replace("<trans-unit", r#"<trans-unit approved="yes""#);
        let current = refresh(&generated(&unit("T1", "Invoice %1", "", "")), &language);
        assert_eq!(current.content, language);

        let changed = refresh(&generated(&unit("T1", "Invoice %2", "", "")), &language);
        assert_eq!(changed.result.changed, ["T1"]);
        assert_eq!(
            changed.content,
            language
                .replace(&source, "Invoice %2")
                .replace(r#"approved="yes""#, r#"approved="no""#)
                .replace(r#"state="final""#, r#"state="needs-review-translation""#)
        );
    }
}

#[test]
fn foreign_names_cannot_supply_a_missing_placeholder_or_hide_source_markup() {
    for source in [
        r#"Invoice <x xmlns:t="urn:cat" id="1" t:equiv-text="%1"/>"#,
        r#"Invoice <t:x xmlns:t="urn:cat" equiv-text="%1"/>"#,
        r#"Invoice <t:g xmlns:t="urn:cat">%1</t:g>"#,
    ] {
        let language = language(&unit("T1", source, "<target>Facture %1</target>", ""));
        assert_eq!(
            language_code(&generated(&unit("T1", "Invoice %1", "", "")), &language),
            "unreadable-source"
        );
    }
}

#[test]
fn constructs_the_refresh_cannot_carry_stop_it_and_name_the_unit() {
    let generated_file = generated(&unit("T1", "Goodbye %1", "", ""));
    let placeholder = language(&unit(
        "T1",
        "Hello <x id=\"1\"/>",
        "<target>Bonjour <x id=\"1\"/></target>",
        "",
    ));
    let segmented = language(&unit(
        "T1",
        "Hello",
        "<seg-source><mrk mtype=\"seg\" mid=\"1\">Hello</mrk></seg-source>",
        "",
    ));
    let foreign = generated_file.replace("%1", "<t:x xmlns:t=\"urn:example:tool\"/>");
    let plain = language(&unit("T1", "Hello", "<target>Bonjour</target>", ""));
    for (generated, language, code) in [
        (&generated_file, &placeholder, "unreadable-source"),
        (&generated_file, &segmented, "segmented-source"),
        (&foreign, &plain, "unsupported-content"),
    ] {
        let RefreshError::Language(rejection) = rejected(generated, language) else {
            panic!("{code} is about the language file");
        };
        assert_eq!(rejection.code, code);
        assert!(rejection.detail.contains("'T1'"), "{rejection}");
    }
}

#[test]
fn new_units_go_where_the_generated_file_has_them() {
    let translated = |id: &str| unit(id, id, "<target>x</target>", "");
    let added = |id: &str| unit(id, id, "<target state=\"new\" xml:space=\"preserve\"/>", "");
    let generated: String = ["A", "B", "C", "D", "E"]
        .iter()
        .map(|id| unit(id, id, "", ""))
        .collect();
    let refreshed = refresh(
        &self::generated(&generated),
        &language(&[translated("D"), translated("B")].concat()),
    );
    let expected = [
        added("A"),
        translated("D"),
        added("E"),
        translated("B"),
        added("C"),
    ]
    .concat();
    // A has no unit before it, so it opens the file.
    assert_eq!(refreshed.content, language(&expected));
    assert_eq!(refreshed.result.added, ["A", "C", "E"]);
}

#[test]
fn units_are_added_to_an_empty_language_file() {
    let wanted = generated(&generated_unit("T1", "Hello"));
    let empty_group = language("");
    let mut files = vec![
        empty_group.clone(),
        empty_group.replace(
            "<group id=\"body\">\n      </group>",
            "<group id=\"body\"/>",
        ),
        empty_group.replace("\n      <group id=\"body\">\n      </group>", ""),
        empty_group.replace(
            "<body>\n      <group id=\"body\">\n      </group>\n    </body>",
            "<body/>",
        ),
    ];
    files.push(empty_group.replace('\n', "").replace("> ", ">"));
    for file in files {
        let refreshed = refresh(&wanted, &file);
        assert_eq!(refreshed.result.added, ["T1"], "{file}");
        let units = parse_xliff(&refreshed.content).expect("valid xliff");
        assert_eq!(units["T1"].source, "Hello", "{}", refreshed.content);
        assert_eq!(
            refreshed.content.contains('\n'),
            file.contains('\n'),
            "{}",
            refreshed.content
        );
    }
}

#[test]
fn an_empty_project_refreshes() {
    for empty in [
        language(""),
        language("").replace("<group id=\"body\">\n      </group>", ""),
    ] {
        let refreshed = refresh(&generated(""), &empty);
        assert_eq!(refreshed.content, empty);
        assert_eq!(refreshed.result.preserved, 0);
        assert!(refreshed.result.added.is_empty() && refreshed.result.removed.is_empty());
    }
}

#[test]
fn an_explicit_empty_source_is_a_source() {
    for empty in ["<source></source>", "<source/>"] {
        let generated = generated(&unit("T1", "", "", "")).replace("<source></source>", empty);
        let language = language(&unit("T1", "", "<target>x</target>", ""));
        let refreshed = refresh(&generated, &language);
        assert_eq!(refreshed.content, language);
        assert_eq!(refreshed.result.preserved, 1);
    }
}

/// Each input has one fault, and each is refused in either file.
#[test]
fn inputs_with_ambiguous_units_are_refused() {
    let one = unit("T1", "Hello", "", "");
    let good = language(&one);
    for (file, code) in [
        (language(&one.repeat(2)), "duplicate-unit-id"),
        ("<unrelated/>".to_string(), "not-xliff"),
        (
            good.replace(NAMESPACE, "urn:example:other"),
            "unsupported-version",
        ),
        (
            good.replace("version=\"1.2\"", "version=\"2.0\""),
            "unsupported-version",
        ),
        (
            good.replace("xliff version=\"1.2\"", "xliff"),
            "unsupported-version",
        ),
        (
            format!("<xliff version=\"1.2\" xmlns=\"{NAMESPACE}\"/>"),
            "missing-file",
        ),
        (
            format!("<xliff version=\"1.2\" xmlns=\"{NAMESPACE}\"><file/></xliff>"),
            "missing-body",
        ),
        (good.replace("</file>", "</file><file/>"), "multiple-files"),
        (good.replace("</body>", "</body><body/>"), "multiple-bodies"),
        (
            good.replace("          <source>Hello</source>\n", ""),
            "missing-source",
        ),
        (
            good.replace("</source>", "</source><source>Hi</source>"),
            "duplicate-source",
        ),
        (
            good.replace("</source>", "</source><target/><target/>"),
            "duplicate-target",
        ),
        (good.replace(" id=\"T1\"", ""), "missing-unit-id"),
        (good.replace(" id=\"T1\"", " id=\" \""), "missing-unit-id"),
        (
            good.replace("<body>", "<header><trans-unit id=\"T2\"/></header><body>"),
            "misplaced-unit",
        ),
        (good.replace("</source>", "</target>"), "malformed-xml"),
        (good.replace("</xliff>", ""), "malformed-xml"),
        (
            good.replace("</xliff>", "</xliff><xliff version=\"1.2\"/>"),
            "malformed-xml",
        ),
        (good.replace("Hello", "&undeclared;"), "malformed-xml"),
        (good.replace("<source", "<p:source"), "malformed-xml"),
        (format!("\u{feff}\u{feff}{good}"), "malformed-xml"),
        (String::new(), "not-xliff"),
        (good.replace("utf-8", "iso-8859-1"), "unsupported-encoding"),
    ] {
        match rejected(&good, &file) {
            RefreshError::Language(rejection) => assert_eq!(rejection.code, code, "{file}"),
            other => panic!("{code}: {other:?}"),
        }
        match rejected(&file, &good) {
            RefreshError::Generated(rejection) => assert_eq!(rejection.code, code, "{file}"),
            other => panic!("{code}: {other:?}"),
        }
    }
}

#[test]
fn a_refusal_names_the_unit_and_its_lines() {
    let one = unit("T1", "Hello", "", "");
    let error = rejected(&generated(&one), &language(&one.repeat(2)));
    assert_eq!(
        error,
        RefreshError::Language(XliffRejection::new(
            "duplicate-unit-id",
            "trans-unit id 'T1' is on line 6 and on line 9"
        ))
    );
}

#[test]
fn the_header_is_read_in_any_valid_spelling() {
    let one = unit("T1", "Hello", "<target>Bonjour</target>", "");
    let file = language(&one);
    let header = "datatype=\"xml\" source-language=\"en-US\" target-language=\"fr-FR\" original=\"Test App\"";
    for spelling in [
        "datatype='xml' source-language='en-US' target-language='fr-FR' original='Retain Me'",
        "original = \"A &amp; B > C\"\n    target-language\t=\t\"fr-CA\" datatype=\"xml\" source-language=\"en-GB\"",
        "datatype=\"xml\" source-language=\"en-US\" target-language=\"fr-FR\" original=\"target-language=&quot;single&quot;\"",
    ] {
        let file = file.replace(header, spelling);
        assert!(file.contains(spelling));
        // The name gives another culture, and the header wins.
        let refreshed = refresh_named(&generated(&one), &file, "Test App.da-DK.xlf").unwrap();
        assert_eq!(refreshed.content, file);
    }
}

#[test]
fn prefixed_xliff_keeps_its_prefix() {
    let prefixed = |file: String| {
        file.replace("</", "</x:")
            .replace('<', "<x:")
            .replace("<x:/x:", "</x:")
            .replace("<x:?", "<?")
            .replace("xmlns=", "xmlns:x=")
    };
    let language_file = prefixed(language(&unit(
        "T1",
        "Hello",
        "<target>Bonjour</target>",
        "",
    )));
    let generated = generated(&[unit("T1", "Hi", "", ""), generated_unit("T2", "Two")].concat());
    let refreshed = refresh(&generated, &language_file);
    let added = generated_unit("T2", "Two").replace(
        "</source>\n",
        "</source>\n          <target state=\"new\" xml:space=\"preserve\"/>\n",
    );
    let expected = language(
        &[
            unit(
                "T1",
                "Hi",
                "<target state=\"needs-review-translation\">Bonjour</target>",
                "",
            ),
            added,
        ]
        .concat(),
    );
    assert_eq!(refreshed.content, prefixed(expected));
}

#[test]
fn missing_header_declarations_are_filled_in() {
    let one = unit("T1", "Hello", "<target>Bonjour</target>", "");
    let bare = language(&one).replace(
        " source-language=\"en-US\" target-language=\"fr-FR\" original=\"Test App\"",
        " target-language=\" \"",
    );
    let refreshed = refresh(&generated(&one), &bare).content;
    assert!(
        refreshed.contains(
            "<file datatype=\"xml\" target-language=\"fr-FR\" source-language=\"en-US\" original=\"Test App\">"
        ),
        "{refreshed}"
    );

    // The generated file has no `original` either, so its name gives it.
    let unnamed = generated(&one).replace(" original=\"Test App\"", "");
    assert_eq!(refresh(&unnamed, &bare).content, refreshed);

    for name in ["Danish.xlf", "Test App.xlf", "Test App.g.xlf"] {
        match refresh_named(&generated(&one), &bare, name) {
            Err(RefreshError::Language(rejection)) => {
                assert_eq!(rejection.code, "unknown-target-language")
            }
            other => panic!("{name}: {other:?}"),
        }
    }
    for name in ["fr-FR.xlf", "App.fr.xlf", "App.zh-Hans-CN.xlf"] {
        refresh_named(&generated(&one), &bare, name).expect(name);
    }
}

#[test]
fn a_file_translated_from_another_language_is_refused() {
    let one = unit("T1", "Hello", "", "");
    let german = language(&one).replace("source-language=\"en-US\"", "source-language=\"de-DE\"");
    assert_eq!(
        language_code(&generated(&one), &german),
        "source-language-mismatch"
    );
}

#[test]
fn line_endings_byte_order_mark_and_declaration_are_kept() {
    let windows = |units: &str| {
        format!(
            "\u{feff}{}",
            language(units)
                .replace(
                    "encoding=\"utf-8\"",
                    "encoding=\"UTF-8\" standalone=\"yes\""
                )
                .replace('\n', "\r\n")
        )
    };
    let current = unit("T1", "Two\nlines", "<target>Deux\nlignes</target>", "");
    let generated = generated(
        &[
            unit("T1", "Two\nlines", "", ""),
            generated_unit("T2", "a\nb"),
        ]
        .concat(),
    );
    let refreshed = refresh(&generated, &windows(&current));
    let added = generated_unit("T2", "a\nb").replace(
        "</source>\n",
        "</source>\n          <target state=\"new\" xml:space=\"preserve\"/>\n",
    );
    assert_eq!(refreshed.content, windows(&[current, added].concat()));
    assert_eq!(refreshed.result.preserved, 1);
}

#[test]
fn a_returning_unit_is_what_it_was_before_it_was_removed() {
    for target in [
        "<target state=\"translated\">Bonjour <x id=\"1\"/></target>",
        "<target state=\"needs-review-l10n\" state-qualifier=\"leveraged-mt\">Bonjour</target>",
        "<target state=\"final\">Bonjour</target>",
        "<target>Bonjour</target>",
        "<target/>",
        "",
    ] {
        for approved in ["", " approved=\"yes\"", " approved=\"no\" translate=\"no\""] {
            let gone = unit("T1", "Hello", target, "          <note>Mine</note>\n")
                .replace(" translate=\"yes\"", approved);
            let kept = unit("T2", "Two", "<target>Deux</target>", "");
            let before = language(&[gone, kept].concat());
            let both =
                generated(&[unit("T1", "Hello", "", ""), unit("T2", "Two", "", "")].concat());
            let without = generated(&unit("T2", "Two", "", ""));

            let removed = refresh(&without, &before);
            assert_eq!(removed.result.removed, ["T1"]);
            assert_eq!(removed.result.preserved, 1);
            let units = parse_xliff(&removed.content).expect("valid xliff");
            assert!(units["T1"].removed && !units["T2"].removed);
            let listed: Vec<TranslationUnit> = units.into_values().collect();
            assert!(find_untranslated(&listed).is_empty());

            let restored = refresh(&both, &removed.content);
            assert_eq!(restored.content, before);
        }
    }
}

#[test]
fn a_unit_that_returns_with_another_source_needs_review() {
    let before = language(&unit(
        "T1",
        "Hello",
        "<target state=\"translated\">Bonjour</target>",
        "",
    ));
    let removed = refresh(&generated(""), &before);
    let returned = refresh(&generated(&unit("T1", "Goodbye", "", "")), &removed.content);
    assert_eq!(returned.result.changed, ["T1"]);
    assert_eq!(
        returned.content,
        language(&unit(
            "T1",
            "Goodbye",
            "<target state=\"needs-review-translation\">Bonjour</target>",
            ""
        ))
    );
}

#[test]
fn a_unit_of_a_compact_file_is_marked_and_restored() {
    let compact = language("").replace('\n', "").replace(
        "<group id=\"body\">",
        "<group id=\"body\"><trans-unit id=\"T1\"><source>a</source><target>b</target></trans-unit>",
    );
    let removed = refresh(&generated(""), &compact);
    assert!(!removed.content.contains('\n'));
    assert!(removed
        .content
        .contains("</target><note from=\"al-explorer xlf refresh\""));
    let restored = refresh(&generated(&unit("T1", "a", "", "")), &removed.content);
    assert_eq!(restored.content, compact);
}

#[test]
fn alternative_translations_stay_and_are_not_read_as_the_target() {
    let alternative = "          <alt-trans match-quality=\"80\"><source>Hi</source><target state=\"final\">Salut</target></alt-trans>\n";
    let language = language(&unit(
        "T1",
        "Hello",
        "<target>Bonjour</target>",
        alternative,
    ));
    let refreshed = refresh(&generated(&unit("T1", "Hello", "", "")), &language);
    assert_eq!(refreshed.content, language);
    let units = parse_xliff(&language).expect("valid xliff");
    assert_eq!(units["T1"].source, "Hello");
    assert_eq!(units["T1"].target.as_deref(), Some("Bonjour"));
}

#[test]
fn review_states_are_read_and_written_as_they_are() {
    for state in ["needs-review-l10n", "signed-off", "x-agency-hold"] {
        let file = language(&unit(
            "T1",
            "Hello",
            &format!("<target state=\"{state}\">Bonjour</target>"),
            "",
        ));
        let units = parse_xliff(&file).expect("valid xliff");
        assert_eq!(
            units["T1"].state,
            TranslationState::Other(state.to_string())
        );
        assert_eq!(
            serde_json::to_value(&units["T1"].state).unwrap(),
            serde_json::json!(state)
        );
        let units: Vec<TranslationUnit> = units.into_values().collect();
        let written = generate_xliff("App", "en-US", "fr-FR", &units);
        assert!(written.contains(&format!("state=\"{state}\"")), "{written}");
    }
}

#[cfg(unix)]
#[test]
fn replacing_a_file_keeps_its_permissions() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    let path = dir.path().join("fr-FR.xlf");
    for wanted in [0o664, 0o644, 0o600] {
        std::fs::write(&path, "old").unwrap();
        std::fs::set_permissions(&path, PermissionsExt::from_mode(wanted)).unwrap();
        replace_xlf(&path, "new").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
        assert_eq!(mode(&path), wanted);
    }
    // A new file gets what any other new file gets.
    let (plain, new) = (dir.path().join("plain"), dir.path().join("new.xlf"));
    std::fs::write(&plain, "").unwrap();
    replace_xlf(&new, "new").unwrap();
    assert_eq!(mode(&new), mode(&plain));
    let names = std::fs::read_dir(dir.path()).unwrap().count();
    assert_eq!(names, 3, "a temporary file is left over");
}
