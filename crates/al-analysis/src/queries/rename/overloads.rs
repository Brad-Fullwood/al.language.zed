//! An unresolved call has no declaration key. Before discarding it, check
//! whether it could belong to the procedure being renamed.

use std::ops::RangeInclusive;

use al_syntax::binding::{is_member_access, outermost_name};
use al_workspace::Workspace;
use tree_sitter::Tree;
use url::Url;

use super::{capture, BindKey, RenameError};
use crate::queries::{definition, Position};
use crate::resolution::{self, calls, ResolvedMemberKind};

struct Group {
    first: BindKey,
    object: std::ops::Range<usize>,
    target: Option<RangeInclusive<usize>>,
    others: Vec<Option<RangeInclusive<usize>>>,
}

impl Group {
    fn at(workspace: &Workspace, key: &BindKey, name: &str) -> Option<Self> {
        let uri = Url::parse(&key.0).ok()?;
        let (text, tree) = capture::parsed(workspace, &uri)?;
        let pos = Position {
            line: key.1,
            character: key.2,
        };
        let node = outermost_name(al_syntax::find_node_at_position(&tree, &text, pos.into())?);
        let declaration = node.parent()?;
        if declaration.child_by_field_name("name") != Some(node)
            || !matches!(
                declaration.kind(),
                "procedure_declaration" | "event_procedure_declaration"
            )
        {
            return None;
        }
        let object = al_syntax::find_ancestor(node, |n| n.kind() == "object_declaration")?;
        let names = definition::procedure_names_in_scope(&tree, text.as_bytes(), name, node);
        let first = al_syntax::ts_range_to_syntax(&names.first()?.range(), text.as_bytes()).start;
        let others = names
            .into_iter()
            .filter(|n| *n != node)
            .map(|n| n.parent().and_then(calls::parameter_counts))
            .collect();
        Some(Self {
            first: (key.0.clone(), first.line, first.character),
            object: object.byte_range(),
            target: calls::parameter_counts(declaration),
            others,
        })
    }

    fn could_be_missing(&self, arguments: Option<usize>) -> bool {
        let Some(count) = arguments else { return true };
        let Some(target) = &self.target else {
            return true;
        };
        // A call ambiguous only between two other overloads cannot refer
        // to this one. A count accepted by none is an unfinished edit.
        let another = self
            .others
            .iter()
            .any(|range| range.as_ref().is_none_or(|r| r.contains(&count)));
        target.contains(&count) == another
    }
}

pub(super) fn check(
    workspace: &Workspace,
    targets: &[BindKey],
    name: &str,
) -> Result<(), RenameError> {
    let groups: Vec<_> = targets
        .iter()
        .filter_map(|key| Group::at(workspace, key, name))
        .collect();
    if groups.is_empty() {
        return Ok(());
    }
    let overloaded = groups.iter().any(|group| !group.others.is_empty());
    let filter = crate::queries::identifier_prefilter(workspace, name);
    // Never copy every source buffer for a preflight. Filter the shared
    // index entries and read open documents in preference to stale parses.
    let relevant = |text: &str, tree: &Tree| {
        (overloaded || tree.root_node().has_error())
            && filter
                .as_ref()
                .is_none_or(|re| re.is_match(text.as_bytes()))
    };
    for uri in workspace.documents.open_uris() {
        if let Some((text, tree)) = al_source::parsing::get_or_parse(&workspace.documents, &uri) {
            if relevant(&text, &tree) {
                check_file(workspace, &uri, &text, &tree, name, &groups)?;
            }
        }
    }
    let paths: Vec<_> = workspace
        .file_index
        .files
        .iter()
        .map(|f| f.key().clone())
        .collect();
    for path in paths {
        let Some(entry) = workspace.file_index.cached_parse_entry(&path) else {
            continue;
        };
        if !relevant(&entry.0, &entry.1) {
            continue;
        }
        let Ok(uri) = Url::from_file_path(path) else {
            continue;
        };
        if !workspace.documents.contains(&uri) {
            check_file(workspace, &uri, &entry.0, &entry.1, name, &groups)?;
        }
    }
    Ok(())
}

fn check_file(
    workspace: &Workspace,
    uri: &Url,
    text: &str,
    tree: &Tree,
    name: &str,
    groups: &[Group],
) -> Result<(), RenameError> {
    for range in al_syntax::find_variable_references(tree, text, name) {
        let Some(node) = tree
            .root_node()
            .descendant_for_byte_range(range.start_byte, range.end_byte)
            .map(outermost_name)
        else {
            continue;
        };
        if !(is_member_access(node)
            || calls::is_recovered_call(node)
            || node
                .parent()
                .is_some_and(|n| n.kind() == "primary_expression"))
        {
            continue;
        }
        let arguments = calls::argument_count(node);
        if !groups.iter().any(|g| g.could_be_missing(arguments)) {
            continue;
        }
        let site: Position = al_syntax::ts_range_to_syntax(&range, text.as_bytes())
            .start
            .into();
        if super::binding::cursor_decl_loc(workspace, uri, site, node, text)?.is_some() {
            continue;
        }
        // Recovery can detach the whole var section from its procedure.
        // Close only this call in a temporary parse to recover the receiver
        // with the normal type resolver. Never derive edits from that parse.
        let recovered = calls::is_recovered_call(node).then(|| {
            let prefix = format!("{}(); end; }}", &text[..range.end_byte]);
            let parsed = al_syntax::AlParser::new().parse(&prefix);
            (prefix, parsed.tree)
        });
        let (text, tree) = recovered
            .as_ref()
            .map_or((text, tree), |(s, t)| (s.as_str(), t));
        // Name-only lookup identifies the group, never an edit target.
        let group = if let Some(access) = resolution::access_path_at(tree, text, site) {
            let Some(receiver) = resolution::resolve_expression_type(
                workspace,
                uri,
                text,
                tree,
                &access.receiver,
                site,
            )?
            else {
                continue;
            };
            let Some(member) = resolution::resolve_member(workspace, uri, &receiver, name)? else {
                continue;
            };
            let ResolvedMemberKind::Procedure {
                range: Some(range), ..
            } = member.kind
            else {
                continue;
            };
            let key = (
                member.uri.as_ref().unwrap_or(uri).to_string(),
                range.start.line,
                range.start.character,
            );
            groups.iter().find(|g| g.first == key)
        } else {
            groups
                .iter()
                .find(|g| g.first.0 == uri.as_str() && g.object.contains(&range.start_byte))
        };
        if group.is_some_and(|g| g.could_be_missing(arguments)) {
            return Err(RenameError::UnresolvedCall {
                procedure: name.to_string(),
                path: uri
                    .to_file_path()
                    .map_or_else(|_| uri.to_string(), |p| p.display().to_string()),
                line: site.line + 1,
            });
        }
    }
    Ok(())
}
