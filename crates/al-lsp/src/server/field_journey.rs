//! Field Journey uses the editor's report actions and the CLI's read-only source scan.
use al_analysis::queries::references::journey::selection_name;
use al_project::project::AlProject;
use al_workspace::Workspace;
use serde_json::{json, Value};
use tower_lsp::lsp_types::{
    CodeAction, CodeActionKind, CodeActionOrCommand, Command, Position, Url,
};

fn local_source(project: &AlProject, uri: &Url) -> Option<std::path::PathBuf> {
    let file = uri.to_file_path().ok()?;
    (uri.scheme() == "file"
        && uri.query().is_none()
        && uri.fragment().is_none()
        && file.starts_with(&project.root)
        && !super::diagnostics::is_cache_path(uri)
        && file.extension()?.eq_ignore_ascii_case("al"))
    .then_some(file)
}

fn packages(project: &AlProject) -> impl Iterator<Item = String> {
    project
        .all_dependencies()
        .into_iter()
        .map(|dep| dep.name)
        .filter(|name| !name.trim().is_empty() && !name.contains(char::is_control))
}

pub(super) fn actions(ws: &Workspace, uri: &Url, position: Position) -> Vec<CodeActionOrCommand> {
    let Some((text, tree)) = al_source::parsing::get_or_parse(&ws.documents, uri) else {
        return Vec::new();
    };
    let pos: al_analysis::queries::Position = position.into();
    let Some(field) = al_syntax::find_node_at_position(&tree, &text, pos.into())
        .and_then(|node| selection_name(&text, node, pos))
    else {
        return Vec::new();
    };
    let Ok(guard) = ws.project.try_read() else {
        return Vec::new();
    };
    let Some(project) = guard.as_ref().filter(|p| local_source(p, uri).is_some()) else {
        return Vec::new();
    };
    // Zed already presents a code-action menu. No second picker or package I/O on hover.
    std::iter::once(None)
        .chain(packages(project).map(Some))
        .map(|package| {
            let mut arg =
                json!({"report":"field-journey", "object":field, "uri":uri, "position":position});
            let mut title = format!("AL: Field Journey for {field} (saved project");
            if let Some(name) = package {
                title.push_str(&format!(" + {name}"));
                arg["includePackage"] = json!(name);
            }
            title.push(')');
            CodeActionOrCommand::CodeAction(CodeAction {
                title: title.clone(),
                kind: Some(CodeActionKind::REFACTOR),
                command: Some(Command {
                    title,
                    command: "al.showReport".into(),
                    arguments: Some(vec![arg]),
                }),
                ..Default::default()
            })
        })
        .collect()
}

pub(super) async fn arguments(ws: &Workspace, args: &[Value]) -> Result<Vec<String>, String> {
    let [arg] = args else {
        return Err("Expected one Field Journey argument".into());
    };
    let (uri, pos) = super::commands::lens_target(args, "al.showReport")?;
    let (root, file) = {
        let guard = ws.project.read().await;
        let project = guard.as_ref().ok_or("Open an AL project first")?;
        let file = local_source(project, &uri).ok_or("Select a local project AL file")?;
        if let Some(value) = arg.get("includePackage") {
            if !packages(project).any(|name| Some(name.as_str()) == value.as_str()) {
                return Err("Select one named project dependency".into());
            }
        }
        (project.root.clone(), file)
    };
    let text = ws
        .documents
        .get_text_arc(&uri)
        .ok_or("Open the selected AL file first")?;
    let source = file.clone();
    let project = root.clone();
    tokio::task::spawn_blocking(move || check_saved_source(&source, &project, &text))
        .await
        .map_err(|error| error.to_string())??;
    let one_based = |n: u32| {
        n.checked_add(1)
            .ok_or("Invalid Field Journey position")
            .map(|v| v.to_string())
    };
    let mut cli = vec![
        "field-journey".into(),
        file.to_str().ok_or("Invalid source path")?.into(),
        one_based(pos.line)?,
        one_based(pos.character)?,
        "--source-dir".into(),
        root.to_str().ok_or("Invalid project path")?.into(),
    ];
    if let Some(name) = arg.get("includePackage").and_then(Value::as_str) {
        // Bind even a flag-looking manifest name as a single option value.
        cli.push(format!("--include-package={name}"));
    }
    Ok(cli)
}

fn check_saved_source(
    file: &std::path::Path,
    root: &std::path::Path,
    text: &str,
) -> Result<(), String> {
    // The CLI resolves the nearest app.json. A nested project must never
    // supply a different package with the same name as the offered action.
    let path = file.canonicalize().map_err(|e| e.to_string())?;
    let project_root = root.canonicalize().map_err(|e| e.to_string())?;
    if path
        .ancestors()
        .skip(1)
        .find(|dir| dir.join("app.json").is_file())
        != Some(project_root.as_path())
    {
        return Err("Field Journey source is outside the project".into());
    }
    let saved = al_source::file_index::read_source(file)
        .map_err(|e| e.to_string())?
        .ok_or("Missing Field Journey source")?;
    if !saved
        .text
        .trim_start_matches('\u{feff}')
        .lines()
        .eq(text.trim_start_matches('\u{feff}').lines())
    {
        return Err("Save the selected file before running Field Journey".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::handlers::handle_code_action;
    use al_analysis::queries::references::journey::field_journey_in_scope;
    use std::fs;
    use tower_lsp::lsp_types::Range;

    #[tokio::test]
    async fn field_journey_actions_select_one_saved_dependency() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let file = root.join("Client.al");
        let uri = Url::from_file_path(&file).unwrap();
        let source = "codeunit 50100 Client {\n    procedure Inspect(L: Record Ledger)\n    begin\n        L.\"Net Amount\" := 7;\n    end;\n}";
        fs::write(&file, source).unwrap();
        fs::write(root.join("app.json"), r#"{"id":"00000000-0000-0000-0000-000000000001","name":"Client","publisher":"Test","version":"1.0.0.0","dependencies":[{"id":"00000000-0000-0000-0000-000000000002","name":"Journey Tools","publisher":"Test","version":"1.0.0.0"}]}"#).unwrap();
        fs::create_dir(root.join(".alpackages")).unwrap();
        let archive = root.join(".alpackages/Tools.app");
        let mut entries = vec![
            ("NavxManifest.xml".into(), br#"<Package><App Id="00000000-0000-0000-0000-000000000002" Name="Journey Tools" Publisher="Test" Version="1.0.0.0" /></Package>"#.to_vec()),
            ("SymbolReference.json".into(), br#"{"Tables":[{"Id":70000,"Name":"Ledger"}]}"#.to_vec()),
        ];
        fs::write(
            &archive,
            al_emit::write_app_package(&entries, [1; 16]).unwrap(),
        )
        .unwrap();
        let (service, _socket) = tower_lsp::LspService::new(crate::server::AlLsp::new);
        let server = service.inner();
        let ws = &server.workspace;
        *ws.project.write().await = Some(al_project::project::find_project(root).unwrap());
        ws.documents.open(uri.clone(), source.to_owned()).unwrap();
        let pos = Position::new(3, 12);
        let menu = |kind| {
            handle_code_action(server, &uri, Range::new(pos, pos), &[], Some(&vec![kind]))
                .unwrap_or_default()
                .into_iter()
                .filter_map(|action| {
                    let CodeActionOrCommand::CodeAction(action) = action else {
                        return None;
                    };
                    let cmd = action.command?;
                    (cmd.command == "al.showReport" && cmd.title.contains("Field Journey"))
                        .then(|| cmd.arguments.unwrap())
                })
                .collect::<Vec<_>>()
        };
        assert!(menu(CodeActionKind::QUICKFIX).is_empty());
        let choices = menu(CodeActionKind::REFACTOR);
        let [local, scoped] = choices.as_slice() else {
            panic!("{choices:?}")
        };
        let plain = arguments(ws, local).await.unwrap();
        assert_eq!(
            plain,
            [
                "field-journey",
                file.to_str().unwrap(),
                "4",
                "13",
                "--source-dir",
                root.to_str().unwrap()
            ]
        );
        let cli = arguments(ws, scoped).await.unwrap();
        assert_eq!(&cli[..6], plain.as_slice());
        assert_eq!(cli.len(), 7);
        let package = cli[6].strip_prefix("--include-package=").unwrap();
        assert_eq!(package, "Journey Tools");
        let run = || field_journey_in_scope(&file, 4, 13, &[], false, Some(package));
        assert!(run().err().unwrap().contains("complete embedded AL source"));
        entries.push((
            "src/Ledger.al".into(),
            br#"table 70000 Ledger { fields { field(1; "Net Amount"; Integer) {} } }"#.to_vec(),
        ));
        fs::write(
            &archive,
            al_emit::write_app_package(&entries, [2; 16]).unwrap(),
        )
        .unwrap();
        assert_eq!(run().unwrap().field, "Net Amount");
        for invalid in [json!(["Journey Tools"]), json!(null), json!("--output=bad")] {
            let mut bad = scoped.clone();
            bad[0]["includePackage"] = invalid;
            assert!(arguments(ws, &bad).await.is_err());
        }
        let mut bad = scoped.clone();
        bad[0]["position"]["line"] = json!(u32::MAX);
        assert!(arguments(ws, &bad).await.is_err());
        let mut bad = scoped.clone();
        bad[0]["uri"] = json!("https://example.invalid/Client.al");
        assert!(arguments(ws, &bad).await.is_err());
        fs::write(&file, "").unwrap();
        assert!(arguments(ws, scoped).await.unwrap_err().contains("Save"));
    }
}
