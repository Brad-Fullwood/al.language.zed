//! The units `xlf generate` extracts against the `.g.xlf` that alc 18.1 wrote
//! for the same sources.
//!
//! `tests/fixtures/xliff_alc/src` is a synthetic project compiled with
//! `alc` 18.1 and `features: ["TranslationFile"]` (expected-translationfile.g.xlf) and with
//! `["TranslationFile", "GenerateCaptions"]` (expected-generatecaptions.g.xlf).
//! The ids and the `al-object-target` of every unit must match exactly.

use std::collections::BTreeMap;
use std::path::PathBuf;

use al_analysis::xliff::{extract_translation_units_with, parse_xliff, XliffOptions};
use al_workspace::Workspace;

fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/xliff_alc")
}

fn project_workspace() -> Workspace {
    let workspace = Workspace::new();
    let mut paths: Vec<_> = std::fs::read_dir(fixture_dir().join("src"))
        .expect("fixture src")
        .map(|entry| entry.expect("entry").path())
        .collect();
    paths.sort();
    for path in paths {
        let text = std::fs::read_to_string(&path).expect("read al file");
        workspace.file_index.add_file(path, text);
    }
    workspace
}

fn ids_with_targets(
    units: impl IntoIterator<Item = (String, Option<String>)>,
) -> BTreeMap<String, Option<String>> {
    units.into_iter().collect()
}

fn check(expected_file: &str, options: XliffOptions) {
    let expected_text =
        std::fs::read_to_string(fixture_dir().join(expected_file)).expect("expected");
    let expected = ids_with_targets(
        parse_xliff(expected_text.trim_start_matches('\u{feff}'))
            .expect("valid xliff")
            .into_values()
            .map(|unit| (unit.id, unit.object_target)),
    );
    let actual = ids_with_targets(
        extract_translation_units_with(&project_workspace(), options)
            .into_iter()
            .map(|unit| (unit.id, unit.object_target)),
    );
    let only_alc: Vec<_> = expected
        .keys()
        .filter(|id| !actual.contains_key(*id))
        .collect();
    let only_ours: Vec<_> = actual
        .keys()
        .filter(|id| !expected.contains_key(*id))
        .collect();
    let target_diffs: Vec<_> = expected
        .iter()
        .filter(|(id, target)| actual.get(*id).is_some_and(|ours| ours != *target))
        .map(|(id, target)| format!("{id}: alc {target:?}, ours {:?}", actual[id]))
        .collect();
    assert!(
        only_alc.is_empty() && only_ours.is_empty() && target_diffs.is_empty(),
        "only in alc: {only_alc:#?}\nonly in ours: {only_ours:#?}\nal-object-target: {target_diffs:#?}"
    );
}

#[test]
fn translation_file_matches_alc() {
    check("expected-translationfile.g.xlf", XliffOptions::default());
}

#[test]
fn generate_captions_matches_alc() {
    check(
        "expected-generatecaptions.g.xlf",
        XliffOptions::from_features(&["TranslationFile", "GenerateCaptions"]),
    );
}

/// `xlf generate` writes the units in the order of the `.g.xlf` inside the
/// `.app` the native build writes for the same sources.
#[test]
fn generate_orders_units_as_the_native_build_does() {
    let mut objects = Vec::new();
    let workspace = project_workspace();
    let mut paths: Vec<_> = workspace
        .file_index
        .files
        .iter()
        .map(|entry| entry.key().clone())
        .collect();
    paths.sort();
    for path in &paths {
        let text = workspace
            .file_index
            .files
            .get(path)
            .expect("file")
            .value()
            .clone();
        objects.extend(al_emit::extract_objects(&text, &path.to_string_lossy()));
    }
    let emitted = al_emit::translation::text_data_xliffs(&objects, &Default::default(), 15)
        .into_iter()
        .find(|(culture, _)| *culture == "en-US")
        .map(|(_, xliff)| xliff)
        .expect("units");
    let emitted = String::from_utf8(emitted).expect("utf-8");
    let emitted_ids: Vec<String> = emitted
        .split("<trans-unit id=\"")
        .skip(1)
        .map(|rest| rest.split('"').next().unwrap_or_default().to_string())
        .collect();
    let generated: Vec<String> =
        extract_translation_units_with(&workspace, XliffOptions::default())
            .into_iter()
            .map(|unit| unit.id)
            .collect();
    let in_both: Vec<&String> = generated
        .iter()
        .filter(|id| emitted_ids.contains(id))
        .collect();
    let emitted_in_both: Vec<&String> = emitted_ids
        .iter()
        .filter(|id| generated.contains(id))
        .collect();
    assert!(
        in_both.len() >= 15,
        "too few shared units: {}",
        in_both.len()
    );
    assert_eq!(in_both, emitted_in_both);
}
