//! Events around a procedure: the subscribers of an event publisher and the
//! publisher behind an event subscriber.
//!
//! These back the event code lenses, so a developer reaches the other side of
//! an event from the line they are on.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

use al_syntax::IdentifierText;
use al_workspace::Workspace;
use url::Url;

use super::{Location, Position};

/// The meaning of the object argument depends on its original spelling,
/// even when its unquoted text is identical to a publisher ID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PublisherObject {
    Name(String),
    Id(i64),
}

impl From<al_syntax::SubscriberArgument> for PublisherObject {
    fn from(argument: al_syntax::SubscriberArgument) -> Self {
        match argument.numeric_id {
            Some(id) => Self::Id(id),
            None => Self::Name(argument.name),
        }
    }
}

impl std::fmt::Display for PublisherObject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Name(name) => f.write_str(name),
            Self::Id(id) => id.fmt(f),
        }
    }
}

/// What a procedure is in the event model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventRole {
    /// Declares an event with `[IntegrationEvent]`, `[BusinessEvent]` or
    /// `[InternalEvent]`.
    Publisher {
        object_type: String,
        object: String,
        event: String,
    },
    /// Handles an event with `[EventSubscriber]`.
    Subscriber {
        object_type: String,
        object: PublisherObject,
        event: String,
    },
}

/// The event role of the procedure whose declaration contains `position`.
pub fn event_role(text: &str, tree: &tree_sitter::Tree, position: Position) -> Option<EventRole> {
    let node = al_syntax::find_node_at_position(tree, text, position.into())?;
    event_role_at_node(text, node)
}

pub(super) fn event_role_at_node(text: &str, mut node: tree_sitter::Node<'_>) -> Option<EventRole> {
    while node.kind() != "procedure_declaration" {
        node = node.parent()?;
    }
    procedure_role(node, text.as_bytes())
}

/// The event role of a `procedure_declaration` node.
fn procedure_role(procedure: tree_sitter::Node<'_>, source: &[u8]) -> Option<EventRole> {
    let mut is_publisher = false;
    for (name, attr) in al_insight::calls::procedure_attribute_nodes(procedure, source) {
        if let Some(sub) = al_syntax::event_subscriber_attribute(attr, source) {
            return Some(EventRole::Subscriber {
                object_type: sub.object_type,
                object: sub.object?.into(),
                event: sub.event?.name,
            });
        }
        is_publisher |= al_symbols::EventType::from_attribute(name).is_some();
    }
    if !is_publisher {
        return None;
    }
    let event = procedure
        .child_by_field_name("name")
        .and_then(|name| name.utf8_text(source).ok())
        .map(al_syntax::clean_attr_arg)?;
    let parent = al_syntax::find_ancestor(procedure, |n| n.kind() == "object_declaration")?;
    let object = al_syntax::extract_object_name(parent, source)?;
    let object_type = parent
        .child_by_field_name("kind")?
        .utf8_text(source)
        .ok()?
        .to_ascii_lowercase();
    Some(EventRole::Publisher {
        object_type,
        object,
        event,
    })
}

/// The name and id of the object of kind `keyword` that `argument` (an id
/// such as `80` or a name such as `Sales-Post`) names: a workspace object
/// first, then a package object. `None` when neither holds one.
pub(super) fn resolve_publisher_object(
    workspace: &Workspace,
    keyword: &str,
    argument: &PublisherObject,
) -> Option<(String, Option<i64>)> {
    let in_workspace = match argument {
        PublisherObject::Id(id) => workspace.file_index.object_infos.iter().find_map(|infos| {
            infos
                .value()
                .iter()
                .find(|info| info.id == Some(*id) && info.kind.eq_ignore_ascii_case(keyword))
                .cloned()
        }),
        PublisherObject::Name(argument) => workspace
            .file_index
            .object_paths(argument)
            .iter()
            .find_map(|path| {
                workspace
                    .file_index
                    .object_info_named(path, argument, Some(keyword))
            }),
    };
    if let Some(info) = in_workspace {
        return Some((info.name, info.id));
    }
    let kind = keyword.parse::<al_symbols::model::ObjectKind>().ok()?;
    let entry = match argument {
        PublisherObject::Id(id) => i32::try_from(*id)
            .ok()
            .and_then(|id| workspace.symbols.get_by_id(kind, id).into_iter().next()),
        PublisherObject::Name(argument) => workspace
            .symbols
            .get_by_name(argument)
            .into_iter()
            .find(|entry| entry.kind == kind),
    }?;
    Some((
        entry.name.clone(),
        (entry.id > 0).then_some(i64::from(entry.id)),
    ))
}

/// Subscribers can name a publisher by id. Resolve it at query time so a
/// change in another file cannot leave a cached procedure pointing to an old name.
pub(super) fn publisher_name<'a>(
    workspace: &Workspace,
    kind: &str,
    object: &'a PublisherObject,
) -> Option<std::borrow::Cow<'a, str>> {
    match object {
        PublisherObject::Id(_) => resolve_publisher_object(workspace, kind, object)
            .map(|(name, _)| std::borrow::Cow::Owned(name)),
        PublisherObject::Name(name) => Some(std::borrow::Cow::Borrowed(name)),
    }
}

/// AL object names are unique only within an object kind.
pub(super) type EventKey = (String, String, String);
pub(super) fn event_key(kind: &str, object: &str, event: &str) -> EventKey {
    (
        kind.identifier_key(),
        object.identifier_key(),
        event.identifier_key(),
    )
}

/// Keep the literal target with its own parse. Another file (or a package)
/// can rename or replace a publisher without changing the subscriber text.
pub(super) struct Subscription {
    kind: String,
    object: PublisherObject,
    event: String,
    location: Location,
}

fn subscriptions_of(file: &al_workspace::IndexedFile) -> Vec<Subscription> {
    // This fixed filter should not evict the workspace's changing list of
    // procedure names. Build it just once, including on the first cold pass.
    static ATTRIBUTE: LazyLock<aho_corasick::AhoCorasick> = LazyLock::new(|| {
        aho_corasick::AhoCorasick::builder()
            .ascii_case_insensitive(true)
            .build([al_insight::attr_names::EVENT_SUBSCRIBER])
            .expect("single fixed ASCII attribute")
    });
    let (text, tree) = &*file.entry;
    let mut subscriptions = Vec::new();
    if !ATTRIBUTE.is_match(text.as_bytes()) {
        return subscriptions;
    }
    let Ok(uri) = Url::from_file_path(&file.path) else {
        return subscriptions;
    };
    let source = text.as_bytes();
    al_syntax::traversal::walk_with_ancestors(tree.root_node(), |node, _| {
        if node.kind() != "procedure_declaration" {
            return true;
        }
        if let Some(EventRole::Subscriber {
            object_type,
            object,
            event,
        }) = procedure_role(node, source)
        {
            if let Some(name) = node.child_by_field_name("name") {
                subscriptions.push(Subscription {
                    kind: object_type,
                    object,
                    event,
                    location: Location {
                        uri: uri.clone(),
                        range: al_syntax::ts_range_to_syntax(&name.range(), source).into(),
                    },
                });
            }
        }
        false // An event attribute cannot be nested in the body.
    });
    subscriptions
}

fn subscription_rows(workspace: &Workspace) -> Result<Vec<Arc<Vec<Subscription>>>, String> {
    let files = crate::workspace_sources::coherent_entries_retrying(workspace)
        .map_err(|error| error.to_string())?;
    let cache = super::diagnostics::native_pass_cache(workspace);
    // The reference pass filters files by the current document's names.
    // Subscriber links span documents and need an independent, complete set.
    super::pass_rows::per_file(&cache.subscriptions, (), &files, |file| {
        if al_project::cancel::cancelled() {
            return Err("event subscriber lookup cancelled".into());
        }
        Ok(subscriptions_of(file))
    })
}

/// Subscribers in file and declaration order, resolved against the current publishers.
pub(super) fn workspace_subscribers(
    workspace: &Workspace,
) -> Result<HashMap<EventKey, Vec<Location>>, String> {
    let mut subscribers: HashMap<EventKey, Vec<Location>> = HashMap::new();
    for file in subscription_rows(workspace)? {
        if al_project::cancel::cancelled() {
            return Err("event subscriber lookup cancelled".into());
        }
        for sub in file.iter() {
            let Some(object) = publisher_name(workspace, &sub.kind, &sub.object) else {
                continue;
            };
            subscribers
                .entry(event_key(&sub.kind, &object, &sub.event))
                .or_default()
                .push(sub.location.clone());
        }
    }
    Ok(subscribers)
}

/// Where each subscriber of `object`'s `event` is declared.
pub fn subscriber_locations(
    workspace: &Workspace,
    object_type: &str,
    object: &str,
    event: &str,
) -> Result<Vec<Location>, String> {
    Ok(workspace_subscribers(workspace)?
        .remove(&event_key(object_type, object, event))
        .unwrap_or_default())
}

/// Use the current buffer, or the indexed source if the editor closed the
/// document between resolving a lens and following it. Keep the column even
/// for a closed file: several procedures can share the same line.
pub fn workspace_event_role(
    workspace: &Workspace,
    uri: &Url,
    position: Position,
) -> Option<EventRole> {
    if let Some((text, tree)) = al_source::parsing::get_or_parse(&workspace.documents, uri) {
        return event_role(&text, &tree, position);
    }
    let entry = workspace
        .file_index
        .cached_parse_entry(&uri.to_file_path().ok()?)?;
    event_role(&entry.0, &entry.1, position)
}

/// The declaration of the event that the subscriber at `position` in `uri`
/// handles, in the workspace or in a symbol package's extracted source.
pub fn publisher_location(
    workspace: &Workspace,
    uri: &Url,
    position: Position,
) -> Option<Location> {
    let EventRole::Subscriber {
        object_type,
        object,
        event,
    } = workspace_event_role(workspace, uri, position)?
    else {
        return None;
    };
    let source = super::source::resolve_event_source(
        workspace,
        Some(object_type.parse().ok()?),
        object,
        event,
    )
    .ok()?;
    Some(Location {
        uri: Url::from_file_path(source.path?).ok()?,
        range: source.selection?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const PUBLISHER: &str = "codeunit 50100 \"Pallet Events\"\n{\n    [IntegrationEvent(false, false)]\n    procedure OnAfterPost(Qty: Decimal)\n    begin\n    end;\n\n    procedure Helper()\n    begin\n    end;\n}\n";

    const SUBSCRIBER: &str = "codeunit 50101 \"Pallet Handler\"\n{\n    [EventSubscriber(ObjectType::Codeunit, Codeunit::\"Pallet Events\", 'OnAfterPost', '', false, false)]\n    local procedure HandleAfterPost(Qty: Decimal)\n    begin\n    end;\n}\n";

    #[test]
    fn only_the_edited_parse_is_revisited_and_removed_handlers_disappear() {
        let ws = Workspace::new();
        let events = std::path::PathBuf::from("/project/Events.al");
        let handler = std::path::PathBuf::from("/project/Handler.al");
        let numeric = SUBSCRIBER
            .replace("Codeunit::\"Pallet Events\"", "50100")
            .replace("EventSubscriber", "eventSUBSCRIBER");
        ws.file_index.add_file(events.clone(), PUBLISHER.to_owned());
        ws.file_index.add_file(handler.clone(), numeric.clone());
        let before = subscription_rows(&ws).unwrap();
        let lookup = |name| subscriber_locations(&ws, "codeunit", name, "OnAfterPost").unwrap();
        assert_eq!(lookup("Pallet Events").len(), 1);
        assert!(before[0].is_empty());
        assert_eq!(before[1].len(), 1);

        ws.file_index
            .add_file(events, PUBLISHER.replace("Pallet Events", "New Events"));
        let renamed = subscription_rows(&ws).unwrap();
        assert!(!Arc::ptr_eq(&before[0], &renamed[0]));
        assert!(Arc::ptr_eq(&before[1], &renamed[1]));
        assert!(lookup("Pallet Events").is_empty());
        assert_eq!(lookup("New Events").len(), 1);

        ws.file_index
            .add_file(handler.clone(), format!("// Moved\n{numeric}"));
        let moved = subscription_rows(&ws).unwrap();
        assert!(Arc::ptr_eq(&renamed[0], &moved[0]));
        assert!(!Arc::ptr_eq(&renamed[1], &moved[1]));
        assert_eq!(lookup("New Events")[0].range.start.line, 4);

        ws.file_index.remove_file(&handler);
        assert!(lookup("New Events").is_empty());
        assert_eq!(subscription_rows(&ws).unwrap().len(), 1);
    }

    #[test]
    fn interrupted_lookup_never_returns_an_empty_count_or_a_stale_location() {
        let ws = Workspace::new();
        let path = std::path::PathBuf::from("/project/Handler.al");
        ws.file_index.add_file(path.clone(), SUBSCRIBER.to_owned());
        let find = || subscriber_locations(&ws, "codeunit", "Pallet Events", "OnAfterPost");
        let cancelled = al_project::cancel::CancelFlag::default();
        cancelled.cancel();
        assert!(al_project::cancel::run_with(&cancelled, find).is_err());
        assert_eq!(find().unwrap().len(), 1);
        assert!(al_project::cancel::run_with(&cancelled, find).is_err());

        ws.file_index
            .add_file(path, SUBSCRIBER.replace("OnAfterPost", "OnAfterPrint"));
        assert!(al_project::cancel::run_with(&cancelled, find).is_err());
        assert!(find().unwrap().is_empty());
    }

    #[test]
    fn closed_subscriber_picks_the_right_object_and_procedure_on_a_shared_line() {
        let ws = Workspace::new();
        let handler = std::path::PathBuf::from("/project/Handler.Codeunit.al");
        let uri = Url::from_file_path(&handler).unwrap();
        let table = PUBLISHER.replacen("codeunit", "table", 1);
        let events = std::path::PathBuf::from("/project/Events.al");
        ws.file_index
            .add_file(events.clone(), format!("{table}{PUBLISHER}"));
        // The column distinguishes the lens from a second procedure below.
        let inline = SUBSCRIBER
            .replace("end;\n}", "end; procedure Other() begin end; }")
            .replace("    local procedure", "    /*🍏*/ local procedure")
            .replace('\n', " ");
        let column = inline[..inline.find("HandleAfterPost").unwrap()]
            .encode_utf16()
            .count() as u32;
        ws.file_index.add_file(handler.clone(), inline);
        let location = publisher_location(
            &ws,
            &uri,
            Position {
                line: 0,
                character: column,
            },
        )
        .unwrap();
        let row = table.lines().count() as u32 + 3;
        assert_eq!(location.uri, Url::from_file_path(events).unwrap());
        assert_eq!(
            location.range.start,
            Position {
                line: row,
                character: 14
            }
        );
        assert_eq!(
            location.range.end,
            Position {
                line: row,
                character: 25
            }
        );

        ws.file_index
            .add_file(handler.clone(), SUBSCRIBER.to_owned());
        let report = super::super::source::event_source(&ws, &handler, 4).unwrap();
        assert_eq!(report.line, Some(row + 1));
        assert!(serde_json::to_value(report)
            .unwrap()
            .get("selection")
            .is_none());
    }

    #[test]
    fn line_lookup_does_not_fall_back_from_an_unknown_id_to_a_numeric_name() {
        let ws = Workspace::new();
        let handler = std::path::PathBuf::from("/project/Sub.al");
        let events = std::path::PathBuf::from("/project/Pub.al");
        ws.file_index
            .add_file(events, PUBLISHER.replace("Pallet Events", "50104"));
        for (selector, line) in [
            (r#"Codeunit::"50104""#, Some(4)),
            ("50104", None),
            ("50100", Some(4)),
        ] {
            let source = SUBSCRIBER.replace(
                r#"Codeunit::"Pallet Events""#,
                &format!("/* source, type */ {selector}"),
            );
            ws.file_index.add_file(handler.clone(), source);
            let report = super::super::source::event_source(&ws, &handler, 3).unwrap();
            assert_eq!(report.line, line, "{selector}");
            assert_eq!(report.selection.is_some(), line.is_some(), "{selector}");
            assert_eq!(report.target_object, "50104");
        }
    }

    fn parse(text: &str) -> tree_sitter::Tree {
        al_syntax::AlParser::parse_quick(text).tree
    }

    #[test]
    fn a_procedure_with_an_event_attribute_is_a_publisher() {
        let tree = parse(PUBLISHER);
        assert_eq!(
            event_role(
                PUBLISHER,
                &tree,
                Position {
                    line: 3,
                    character: 16
                }
            ),
            Some(EventRole::Publisher {
                object_type: "codeunit".to_string(),
                object: "Pallet Events".to_string(),
                event: "OnAfterPost".to_string(),
            })
        );
        assert_eq!(
            event_role(
                PUBLISHER,
                &tree,
                Position {
                    line: 7,
                    character: 16
                }
            ),
            None,
            "a plain procedure has no event role"
        );
    }

    #[test]
    fn a_procedure_with_an_event_subscriber_attribute_names_its_event() {
        let tree = parse(SUBSCRIBER);
        assert_eq!(
            event_role(
                SUBSCRIBER,
                &tree,
                Position {
                    line: 3,
                    character: 22
                }
            ),
            Some(EventRole::Subscriber {
                object_type: "Codeunit".to_string(),
                object: PublisherObject::Name("Pallet Events".to_string()),
                event: "OnAfterPost".to_string(),
            })
        );
    }

    /// Subscribers are found in the workspace's files, open or not, and
    /// matched to their event regardless of case.
    #[test]
    fn subscribers_are_found_in_workspace_files() {
        let ws = Workspace::new();
        ws.file_index.add_file(
            std::path::PathBuf::from("/project/Handler.Codeunit.al"),
            SUBSCRIBER.replace(
                "local procedure HandleAfterPost",
                "/*🍏 été*/ local procedure \"Log Pêches\"",
            ),
        );
        ws.file_index.add_file(
            std::path::PathBuf::from("/project/Events.Codeunit.al"),
            PUBLISHER.to_string(),
        );

        let found = subscriber_locations(&ws, "codeunit", "pallet events", "onafterpost").unwrap();

        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].uri.path().ends_with("Handler.Codeunit.al"));
        assert_eq!(
            found[0].range.start,
            Position {
                line: 3,
                character: 31
            }
        );
        assert_eq!(
            found[0].range.end,
            Position {
                line: 3,
                character: 43
            }
        );
    }
}
