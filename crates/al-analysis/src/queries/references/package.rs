//! Opt-in, read-only reference search in one named dependency.
use std::collections::{HashMap, HashSet};

use super::{
    visit_occurrences, FileVisitor, Location, Position, SearchScope, Url, Workspace,
    WorkspaceStateError,
};
use al_symbols::{source_index, virtual_file, SourceAvailability};

#[derive(Debug, thiserror::Error)]
pub enum PackageReferenceError {
    #[error(transparent)]
    Workspace(#[from] WorkspaceStateError),
    #[error("No loaded dependency named '{0}'")]
    Missing(String),
    #[error("Multiple loaded dependencies named '{0}'")]
    Ambiguous(String),
    #[error("Cannot read dependency source: {0}")]
    Source(#[from] std::io::Error),
}

/// Extend the workspace walk without adding virtual documents to the file
/// index shared with rename, highlights and subsequent workspace requests.
pub fn references_including_package(
    workspace: &Workspace,
    uri: &Url,
    position: Position,
    include_declaration: bool,
    package: &str,
) -> Result<Vec<Location>, PackageReferenceError> {
    let mut locations = Vec::new();
    let mut seen = HashSet::new();
    visit_occurrences(
        workspace,
        uri,
        position,
        SearchScope::Workspace { scope_locals: true },
        al_project::cancel::cancelled,
        |name, visit| visit_package(workspace, package, &[name], visit).map(|_| ()),
        |site| {
            let range = site.range;
            if (include_declaration || !site.declaration)
                && seen.insert((
                    site.uri.clone(),
                    range.start.line,
                    range.start.character,
                    range.end.line,
                    range.end.character,
                ))
            {
                locations.push(Location {
                    uri: site.uri.clone(),
                    range,
                });
            }
        },
    )?;
    Ok(locations)
}

/// Return whether any original source was available, even if the name
/// prefilter ruled out every file.
pub(in crate::queries) fn visit_package(
    workspace: &Workspace,
    package: &str,
    names: &[&str],
    visit: &mut FileVisitor<'_>,
) -> Result<bool, PackageReferenceError> {
    let symbols = &workspace.symbols;
    let entries = symbols.search_in_package(package, "");
    let mut paths = entries
        .iter()
        .filter_map(|entry| symbols.app_path_for_entry(entry));
    let path = paths
        .next()
        .ok_or_else(|| PackageReferenceError::Missing(package.into()))?;
    if paths.any(|other| other != path) {
        return Err(PackageReferenceError::Ambiguous(package.into()));
    }

    // Summary indexes omit identifier spans. Read the archive once for the
    // prefilter, then materialise only candidates with a navigation target.
    let index = source_index::get_or_build(&path)?;
    let mut objects = HashMap::new();
    for entry in &entries {
        if let Some(source) = index.source_path_for_entry(entry) {
            objects.entry(source).or_insert(entry);
        }
    }
    let filter = crate::queries::identifier_set_prefilter(workspace, names);
    let mut available = false;
    let defines = index.preprocessor_symbols();
    for (source, text) in index.extract_all_sources()? {
        if al_project::cancel::cancelled() {
            break;
        }
        let Some(entry) = objects.get(source.as_str()) else {
            continue;
        };
        if filter
            .as_ref()
            .is_some_and(|f| !f.is_match(text.as_bytes()))
            || names.is_empty()
        {
            available = true;
            continue;
        }
        let file = virtual_file::get_or_create_with_availability(entry, Some(&path))?;
        if file.availability != SourceAvailability::EmbeddedSource {
            continue;
        }
        let Ok(uri) = Url::from_file_path(file.path) else {
            continue;
        };
        available = true;
        let parsed = al_syntax::AlParser::parse_quick_with_symbols(&text, &defines);
        visit(&uri, &text, &parsed.tree)?;
    }
    Ok(available)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queries::transaction_lint::tests::{
        install_dependency_source_package, open_and_index,
    };

    const PACKAGE: &str = "Dependency Source";
    const TARGET: &str = "codeunit 50100 Ledger\n{\n    procedure Post() begin end;\n}";
    const AT: Position = Position {
        line: 2,
        character: 14,
    };

    #[test]
    fn embedded_calls_use_the_receiver_and_exact_virtual_source_spans() {
        let ws = Workspace::new();
        let uri = Url::parse("file:///proj/Ledger.al").unwrap();
        open_and_index(&ws, &uri, TARGET);
        open_and_index(
            &ws,
            &Url::parse("file:///proj/Other.al").unwrap(),
            &TARGET.replace("50100 Ledger", "50101 Other"),
        );
        let writer = r#"codeunit 70001 "Dependency Writer"
{
    procedure RunPosting()
    var
        A: Codeunit Ledger;
        B: Codeunit Other;
    begin
        A.Post(); B.Post(); A.PostLater();
        Message('🚀'); A.Post();
    end;
}"#;
        let _dir = install_dependency_source_package(&ws, &[("src/Writer.al", writer)]);
        assert!(super::super::references(&ws, &uri, AT, false)
            .unwrap()
            .is_empty());
        let hits = references_including_package(&ws, &uri, AT, false, PACKAGE).unwrap();
        let entry = ws.symbols.get_by_name("Dependency Writer").pop().unwrap();
        let path = crate::queries::virtual_file_path(&ws, &entry).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), writer);
        let expected = Url::from_file_path(path).unwrap();
        assert_eq!(hits.len(), 2, "{hits:?}");
        for (hit, (line, column)) in hits.iter().zip([(7, 10), (8, 25)]) {
            assert_eq!(hit.uri, expected);
            assert_eq!(
                hit.range.start,
                Position {
                    line,
                    character: column
                }
            );
            assert_eq!(
                hit.range.end,
                Position {
                    line,
                    character: column + 4
                }
            );
        }
        // Even when the virtual file is already the starting document the
        // archive pass must not repeat either occurrence.
        ws.documents
            .open(expected.clone(), writer.to_owned())
            .unwrap();
        let again =
            references_including_package(&ws, &expected, hits[0].range.start, false, PACKAGE)
                .unwrap();
        assert_eq!(again.len(), 2, "{again:?}");
        assert!(super::super::references(&ws, &uri, AT, false)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn embedded_subscribers_distinguish_namespaces() {
        let ws = Workspace::new();
        let uri = Url::parse("file:///proj/P.al").unwrap();
        let publisher = "namespace Actual;\ncodeunit 50100 P\n{\n    [IntegrationEvent(false, false)]\n    procedure OnDone() begin end;\n}";
        open_and_index(&ws, &uri, publisher);
        open_and_index(
            &ws,
            &Url::parse("file:///proj/Q.al").unwrap(),
            &publisher
                .replace("Actual", "Other")
                .replace("50100", "50101"),
        );
        let listener = r#"codeunit 70001 "Dependency Writer"
{
    [EventSubscriber(ObjectType::Codeunit, Codeunit::Actual.P, 'OnDone', '', false, false)]
    local procedure First() begin end;
    [EventSubscriber(ObjectType::Codeunit, Codeunit::Other.P, 'OnDone', '', false, false)]
    local procedure Second() begin end;
}"#;
        let _dir = install_dependency_source_package(&ws, &[("src/Writer.al", listener)]);
        let hits = references_including_package(
            &ws,
            &uri,
            Position {
                line: 4,
                character: 14,
            },
            false,
            PACKAGE,
        )
        .unwrap();
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert_eq!(hits[0].range.start.line, 2);
    }

    #[test]
    fn metadata_only_dependency_adds_no_locations() {
        let ws = Workspace::new();
        let uri = Url::parse("file:///proj/Ledger.al").unwrap();
        open_and_index(&ws, &uri, TARGET);
        let _dir = install_dependency_source_package(&ws, &[]);
        let hits = references_including_package(&ws, &uri, AT, true, PACKAGE).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].uri, uri);
        assert_eq!(hits[0].range.start, AT);
        assert!(matches!(
            references_including_package(&ws, &uri, AT, true, "Missing"),
            Err(PackageReferenceError::Missing(_))
        ));
    }
}
