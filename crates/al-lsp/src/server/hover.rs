use tower_lsp::lsp_types::*;

use al_workspace::Workspace;

pub(crate) async fn handle_hover(
    workspace: &Workspace,
    uri: &Url,
    position: Position,
) -> Result<Option<Hover>, String> {
    let core_pos = position.into();
    let Some(result) = al_analysis::queries::hover::hover_full(workspace, uri, core_pos)
        .await
        .map_err(|error| error.to_string())?
    else {
        return Ok(None);
    };
    Ok(Some(Hover {
        contents: HoverContents::Markup(MarkupContent {
            kind: MarkupKind::Markdown,
            value: result.contents,
        }),
        range: result.range.map(|r| r.into()),
    }))
}
