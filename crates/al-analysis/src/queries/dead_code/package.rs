//! A single dependency can supply callers, never findings.
use std::collections::{HashMap, HashSet};

use al_syntax::IdentifierText;
use al_workspace::Workspace;

use super::{collect_unused, UnusedSymbol};
use crate::queries::{
    binding::DeclLocCache, definition::DefinitionSource, references::package::visit_package,
    references::PackageReferenceError, WorkspaceQueryError,
};

#[derive(Debug, thiserror::Error)]
pub enum PackageDeadCodeError {
    #[error(transparent)]
    Workspace(#[from] WorkspaceQueryError),
    #[error(transparent)]
    Package(#[from] PackageReferenceError),
    #[error("No usable embedded AL source in dependency '{0}'")]
    Unavailable(String),
}

/// Suppress only findings whose exact declaration was reached from original
/// package source. A display line cannot distinguish two overloads on one line.
pub fn dead_code_including_package(
    workspace: &Workspace,
    package: &str,
) -> Result<Vec<UnusedSymbol>, PackageDeadCodeError> {
    let mut candidates = HashMap::new();
    let rows = collect_unused(workspace, Some(&mut candidates))?;
    let names: HashSet<_> = candidates
        .values()
        .map(|&i| rows[i].name.identifier_key())
        .collect();
    let mut needles: Vec<_> = names.iter().map(String::as_str).collect();
    needles.sort_unstable();

    // references_including_package would reread the archive and workspace
    // per finding. Batch the same reference binder over each candidate file.
    let mut used = HashSet::new();
    let available = visit_package(workspace, package, &needles, &mut |uri, text, tree| {
        let mut file = DefinitionSource::bound_members(tree, text);
        let mut binder = DeclLocCache::new();
        let mut spans = Vec::new();
        let bytes = text.as_bytes();
        al_syntax::walk_tree(tree.root_node(), &mut |node| {
            if al_syntax::binding::is_reference_name(node, bytes)
                && crate::queries::node_clean_name(node, bytes)
                    .is_some_and(|name| names.contains(&name.identifier_key()))
            {
                let span = node.range();
                if spans.last() != Some(&span) {
                    spans.push(span);
                }
            }
        });
        for span in spans {
            if al_project::cancel::cancelled() {
                break;
            }
            // An unresolved or ambiguous reference binds to its own source
            // position, which cannot equal a workspace declaration.
            let key = binder.bind_in(workspace, uri, &mut file, &span)?;
            if let Some(&i) = candidates.get(&key) {
                used.insert(i);
            }
        }
        Ok(())
    })?;
    if al_project::cancel::cancelled() {
        return Err(WorkspaceQueryError::Cancelled.into());
    }
    if !available {
        return Err(PackageDeadCodeError::Unavailable(package.into()));
    }
    Ok(rows
        .into_iter()
        .enumerate()
        .filter_map(|(i, row)| (!used.contains(&i)).then_some(row))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queries::{
        dead_code::dead_code,
        source::tests::write_package,
        transaction_lint::tests::{install_dependency_source_package, open_and_index},
    };
    use url::Url;

    const PACKAGE: &str = "Dependency Source";
    const WRITER: &str = r#"codeunit 70001 "Dependency Writer"
{
    procedure Invoke()
    var
        L: Codeunit Ledger;
        R: Record Entries;
    begin
        L.Post();
        L.Choose(1);
        R.Amount := 1;
        Message('L.NotCalled()');
    end;
}"#;

    fn workspace() -> Workspace {
        let ws = Workspace::new();
        for (file, text) in [
            (
                "Ledger",
                "codeunit 50100 Ledger {
    procedure Post() begin end;
    procedure Post(N: Integer) begin end;
    procedure Choose(N: Integer) begin end;
    procedure Choose(T: Text) begin end;
    local procedure NotCalled() begin end;
}",
            ),
            (
                "Other",
                "codeunit 50101 Other { procedure Post() begin end; }",
            ),
            (
                "Entries",
                "table 50102 Entries { fields { field(1; Amount; Integer) { } } }",
            ),
            (
                "Others",
                "table 50103 Others { fields { field(1; Amount; Integer) { } } }",
            ),
        ] {
            open_and_index(
                &ws,
                &Url::parse(&format!("file:///proj/{file}.al")).unwrap(),
                text,
            );
        }
        ws
    }

    #[test]
    fn embedded_uses_remove_only_the_bound_overload_and_field() {
        let ws = workspace();
        let _dir = install_dependency_source_package(&ws, &[("src/Writer.al", WRITER)]);
        let baseline = dead_code(&ws).unwrap();
        assert_eq!(baseline.len(), 8, "{baseline:?}");
        let scoped = dead_code_including_package(&ws, PACKAGE).unwrap();
        let expected: Vec<_> = baseline
            .iter()
            .filter(|row| {
                !(row.object == "Ledger" && row.line == Some(2) || row.object == "Entries")
            })
            .collect();
        assert_eq!(scoped.len(), 6, "{scoped:?}");
        assert_eq!(
            serde_json::to_value(scoped).unwrap(),
            serde_json::to_value(expected).unwrap()
        );
        assert_eq!(dead_code(&ws).unwrap().len(), 8);
    }

    #[test]
    fn bare_unresolved_calls_do_not_use_navigation_name_fallback() {
        let ws = workspace();
        let writer = r#"codeunit 70001 "Dependency Writer" {
            procedure Invoke() begin Post(); Unknown.Post(); end;
        }"#;
        let _dir = install_dependency_source_package(&ws, &[("src/Writer.al", writer)]);
        assert_eq!(dead_code_including_package(&ws, PACKAGE).unwrap().len(), 8);
    }

    #[test]
    fn same_line_overloads_have_distinct_declaration_keys() {
        let ws = Workspace::new();
        open_and_index(&ws, &Url::parse("file:///proj/Ledger.al").unwrap(),
            "codeunit 50100 Ledger { procedure Post() begin end; procedure Post(N: Integer) begin end; }");
        let _dir = install_dependency_source_package(&ws, &[("src/Writer.al", WRITER)]);
        assert_eq!(dead_code(&ws).unwrap().len(), 2);
        assert_eq!(dead_code_including_package(&ws, PACKAGE).unwrap().len(), 1);
    }

    #[test]
    fn uses_the_indexed_version_and_rejects_distinct_apps_with_one_name() {
        let ws = workspace();
        let dir = tempfile::tempdir().unwrap();
        let write = |id: u32, version: u32, body: &str| {
            let path = dir.path().join(format!("{id}-{version}.app"));
            let manifest = format!(
                r#"<Package><App Id="00000000-0000-0000-0000-{id:012}" Name="{PACKAGE}" Publisher="Test" Version="{version}.0.0.0" /></Package>"#
            );
            let symbols = r#"{"Codeunits":[{"Id":70001,"Name":"Dependency Writer","Methods":[]}]}"#;
            write_package(&path, &manifest, symbols, &[("src/Writer.al", body)]);
            path
        };
        let old = write(1, 1, WRITER);
        let new = write(
            1,
            2,
            r#"codeunit 70001 "Dependency Writer" { procedure Invoke() begin end; }"#,
        );
        ws.symbols.load_packages(&[new, old]).unwrap();
        assert_eq!(dead_code_including_package(&ws, PACKAGE).unwrap().len(), 8);
        ws.symbols.load_packages(&[write(2, 1, WRITER)]).unwrap();
        assert!(matches!(
            dead_code_including_package(&ws, PACKAGE),
            Err(PackageDeadCodeError::Package(
                PackageReferenceError::Ambiguous(_)
            ))
        ));
    }

    #[test]
    fn metadata_only_package_has_no_usable_source() {
        let ws = workspace();
        let _dir = install_dependency_source_package(&ws, &[]);
        assert!(matches!(
            dead_code_including_package(&ws, PACKAGE),
            Err(PackageDeadCodeError::Unavailable(_))
        ));
    }

    #[test]
    fn missing_and_outline_only_packages_cannot_certify_unused_code() {
        let ws = workspace();
        assert!(matches!(
            dead_code_including_package(&ws, PACKAGE),
            Err(PackageDeadCodeError::Package(
                PackageReferenceError::Missing(_)
            ))
        ));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outline.app");
        write_package(
            &path,
            r#"<Package><App Id="00000000-0000-0000-0000-000000000099" Name="Dependency Source" Publisher="Test" Version="1.0.0.0" /></Package>"#,
            r#"{"Codeunits":[{"Id":70001,"Name":"Dependency Writer","Methods":[{"Name":"Post"}]}]}"#,
            &[],
        );
        ws.symbols.load_packages(&[path]).unwrap();
        let entry = ws.symbols.get_by_name("Dependency Writer").pop().unwrap();
        let file = al_symbols::virtual_file::get_or_create_with_availability(
            &entry,
            ws.symbols.app_path_for_entry(&entry).as_deref(),
        )
        .unwrap();
        assert_eq!(
            file.availability,
            al_symbols::SourceAvailability::GeneratedOutline
        );
        assert!(matches!(
            dead_code_including_package(&ws, PACKAGE),
            Err(PackageDeadCodeError::Unavailable(_))
        ));
    }
}
