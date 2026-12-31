//! Event discovery: find event publishers and subscribers across all objects.
//!
//! In AL, events are declared via method attributes:
//! - `[IntegrationEvent]` — publisher, can be subscribed to across apps
//! - `[BusinessEvent]` — publisher, semantically "business logic happened"
//! - `[InternalEvent]` — publisher restricted to its own app
//! - `[EventSubscriber]` — subscriber, with arguments specifying the target

use std::sync::Arc;

use super::index::SymbolIndex;
use super::model::{MethodSymbol, ObjectKind, SymbolEntry};

#[derive(Debug, Clone)]
pub struct EventPublisher {
    pub object: Arc<SymbolEntry>,
    pub method: MethodSymbol,
    pub event_type: EventType,
}

#[derive(Debug, Clone)]
pub struct EventSubscriber {
    pub object: Arc<SymbolEntry>,
    pub method: MethodSymbol,
    pub target_object_type: String,
    pub target_object_name: String,
    pub target_event_name: String,
}

/// AL attribute identifiers used by the BC event system.
///
/// These are runtime-ABI strings emitted into `.app` symbol JSON by
/// Microsoft's compiler. They are NOT AL language keywords / built-in
/// functions or object types. They are stable identifiers in the event system that
/// have not been renamed since BC's introduction. Centralised here so any
/// future rename happens in one place and a `grep` for usage is easy.
pub mod attr_names {
    pub const INTEGRATION_EVENT: &str = "IntegrationEvent";
    pub const BUSINESS_EVENT: &str = "BusinessEvent";
    pub const INTERNAL_EVENT: &str = "InternalEvent";
    pub const EVENT_SUBSCRIBER: &str = "EventSubscriber";
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventType {
    Integration,
    Business,
    Internal,
}

impl EventType {
    /// Source declarations and compiled symbols preserve the spelling used in AL.
    pub fn from_attribute(name: &str) -> Option<Self> {
        if name.eq_ignore_ascii_case(attr_names::INTEGRATION_EVENT) {
            Some(Self::Integration)
        } else if name.eq_ignore_ascii_case(attr_names::BUSINESS_EVENT) {
            Some(Self::Business)
        } else if name.eq_ignore_ascii_case(attr_names::INTERNAL_EVENT) {
            Some(Self::Internal)
        } else {
            None
        }
    }
}

impl std::fmt::Display for EventType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Integration => attr_names::INTEGRATION_EVENT,
            Self::Business => attr_names::BUSINESS_EVENT,
            Self::Internal => attr_names::INTERNAL_EVENT,
        })
    }
}

/// One publisher method in the pre-extracted event catalog. The method is
/// referenced by index into `object.methods` so building the catalog never
/// deep-clones symbol payloads.
#[derive(Debug, Clone)]
pub(crate) struct PublisherRef {
    object: Arc<SymbolEntry>,
    method_index: usize,
    event_type: EventType,
}

/// One subscriber method in the pre-extracted event catalog.
#[derive(Debug, Clone)]
pub(crate) struct SubscriberRef {
    object: Arc<SymbolEntry>,
    method_index: usize,
    target_type: String,
    target_name: String,
    target_event: String,
}

/// Publishers and subscribers extracted once per index generation, so event
/// queries filter a small pre-built list instead of scanning every method of
/// every indexed object per call.
#[derive(Debug, Default)]
pub(crate) struct EventCatalog {
    publishers: Vec<PublisherRef>,
    subscribers: Vec<SubscriberRef>,
}

/// Catalog plus the index mutation generation it was built from.
#[derive(Debug)]
pub(crate) struct EventCatalogCache {
    pub(crate) generation: u64,
    pub(crate) catalog: Arc<EventCatalog>,
}

/// Extract every publisher/subscriber from the index. AL attribute names are
/// case-insensitive, and workspace-derived symbols carry the attribute as
/// typed in source, so matching must ignore case.
pub(crate) fn build_event_catalog(index: &SymbolIndex) -> EventCatalog {
    let mut catalog = EventCatalog::default();
    for entry in index.all_entries() {
        for (method_index, method) in entry.methods.iter().enumerate() {
            for attr in &method.attributes {
                if let Some(event_type) = EventType::from_attribute(&attr.name) {
                    catalog.publishers.push(PublisherRef {
                        object: Arc::clone(&entry),
                        method_index,
                        event_type,
                    });
                } else if attr.name.eq_ignore_ascii_case(attr_names::EVENT_SUBSCRIBER) {
                    let target = SubscriberTarget::from_arguments(&attr.arguments);
                    let target_type = attr
                        .arguments
                        .first()
                        .map(|s| s.trim().to_owned())
                        .unwrap_or_default();
                    let target_name = target
                        .kind
                        .zip(target.id)
                        .and_then(|(kind, id)| {
                            index
                                .get_by_id(kind, id)
                                .first()
                                .map(|object| object.name.clone())
                        })
                        .unwrap_or(target.object);
                    catalog.subscribers.push(SubscriberRef {
                        object: Arc::clone(&entry),
                        method_index,
                        target_type,
                        target_name,
                        target_event: target.event,
                    });
                }
            }
        }
    }
    // DashMap iteration order is arbitrary; sort so results are deterministic.
    catalog.publishers.sort_by(|a, b| {
        (&a.object.name, a.object.kind, a.object.id, a.method_index).cmp(&(
            &b.object.name,
            b.object.kind,
            b.object.id,
            b.method_index,
        ))
    });
    catalog.subscribers.sort_by(|a, b| {
        (&a.object.name, a.object.kind, a.object.id, a.method_index).cmp(&(
            &b.object.name,
            b.object.kind,
            b.object.id,
            b.method_index,
        ))
    });
    catalog
}

/// Find all event publishers and subscribers matching a name pattern.
///
/// The `query` is matched case-insensitively against:
/// - Publisher event method names
/// - Subscriber target event names
/// - Object names containing events
pub fn get_events(index: &SymbolIndex, query: &str) -> EventResults {
    let query_lower = query.to_lowercase();
    let catalog = index.event_catalog();
    let mut publishers = Vec::new();
    let mut subscribers = Vec::new();

    for publisher in &catalog.publishers {
        let Some(method) = publisher.object.methods.get(publisher.method_index) else {
            continue;
        };
        if matches_event_query(&publisher.object.name, &method.name, &query_lower) {
            publishers.push(EventPublisher {
                object: Arc::clone(&publisher.object),
                method: method.clone(),
                event_type: publisher.event_type,
            });
        }
    }
    for subscriber in &catalog.subscribers {
        let Some(method) = subscriber.object.methods.get(subscriber.method_index) else {
            continue;
        };
        if matches_subscriber_query(
            &subscriber.object.name,
            &method.name,
            &subscriber.target_name,
            &subscriber.target_event,
            &query_lower,
        ) {
            subscribers.push(EventSubscriber {
                object: Arc::clone(&subscriber.object),
                method: method.clone(),
                target_object_type: subscriber.target_type.clone(),
                target_object_name: subscriber.target_name.clone(),
                target_event_name: subscriber.target_event.clone(),
            });
        }
    }

    EventResults {
        publishers,
        subscribers,
    }
}

#[derive(Debug, Clone)]
pub struct EventResults {
    pub publishers: Vec<EventPublisher>,
    pub subscribers: Vec<EventSubscriber>,
}

fn matches_event_query(object_name: &str, method_name: &str, query_lower: &str) -> bool {
    if query_lower.is_empty() {
        return true;
    }
    object_name.to_lowercase().contains(query_lower)
        || method_name.to_lowercase().contains(query_lower)
}

fn matches_subscriber_query(
    object_name: &str,
    method_name: &str,
    target_name: &str,
    target_event: &str,
    query_lower: &str,
) -> bool {
    if query_lower.is_empty() {
        return true;
    }
    object_name.to_lowercase().contains(query_lower)
        || method_name.to_lowercase().contains(query_lower)
        || target_name.to_lowercase().contains(query_lower)
        || target_event.to_lowercase().contains(query_lower)
}

/// The parts of EventSubscriber needed to bind a handler to a publisher.
/// Keep the bare ID separate. Codeunit::"80" is a name even when codeunit 80 exists.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SubscriberTarget {
    pub kind: Option<ObjectKind>,
    pub id: Option<i32>,
    pub object: String,
    pub event: String,
}

impl SubscriberTarget {
    /// SymbolReference.json gives arguments as separate strings, including
    /// the scope operator and quotes where the producer preserved them.
    pub fn from_arguments(arguments: &[String]) -> Self {
        let name = |index| {
            arguments
                .get(index)
                .map(|s: &String| al_syntax::clean_attr_arg(s))
                .unwrap_or_default()
        };
        Self {
            kind: name(0).parse().ok(),
            id: arguments.get(1).and_then(|raw| raw.trim().parse().ok()),
            object: name(1),
            event: name(2),
        }
    }
}

impl From<al_syntax::EventSubscriberAttribute> for SubscriberTarget {
    fn from(attr: al_syntax::EventSubscriberAttribute) -> Self {
        Self {
            kind: attr.object_type.parse().ok(),
            id: attr
                .object
                .as_ref()
                .and_then(|arg| arg.numeric_id)
                .and_then(|id| id.try_into().ok()),
            object: attr.object.map(|arg| arg.name).unwrap_or_default(),
            event: attr.event.map(|arg| arg.name).unwrap_or_default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::*;

    fn make_codeunit_with_events() -> Vec<SymbolEntry> {
        vec![
            SymbolEntry {
                kind: ObjectKind::Codeunit,
                id: 50100,
                name: "Sales Event Publisher".to_string(),
                package: "TestPkg".to_string(),
                methods: vec![
                    MethodSymbol {
                        name: "OnAfterPostSalesOrder".to_string(),
                        parameters: Vec::new(),
                        return_type: None,
                        attributes: vec![AttributeSymbol {
                            name: "IntegrationEvent".to_string(),
                            arguments: vec!["false".to_string(), "false".to_string()],
                        }],
                        is_local: false,
                        is_internal: false,
                        is_protected: false,
                    },
                    MethodSymbol {
                        name: "OnBeforeRelease".to_string(),
                        parameters: Vec::new(),
                        return_type: None,
                        attributes: vec![AttributeSymbol {
                            name: "BusinessEvent".to_string(),
                            arguments: vec!["false".to_string()],
                        }],
                        is_local: false,
                        is_internal: false,
                        is_protected: false,
                    },
                    MethodSymbol {
                        name: "RegularMethod".to_string(),
                        parameters: Vec::new(),
                        return_type: None,
                        attributes: Vec::new(),
                        is_local: false,
                        is_internal: false,
                        is_protected: false,
                    },
                ],
                ..Default::default()
            },
            SymbolEntry {
                kind: ObjectKind::Codeunit,
                id: 50101,
                name: "Sales Subscriber".to_string(),
                package: "TestPkg".to_string(),
                methods: vec![MethodSymbol {
                    name: "HandlePostSalesOrder".to_string(),
                    parameters: Vec::new(),
                    return_type: None,
                    attributes: vec![AttributeSymbol {
                        name: "EventSubscriber".to_string(),
                        arguments: vec![
                            "ObjectType::Codeunit".to_string(),
                            "Codeunit::\"Sales Event Publisher\"".to_string(),
                            "'OnAfterPostSalesOrder'".to_string(),
                            "''".to_string(),
                            "false".to_string(),
                            "false".to_string(),
                        ],
                    }],
                    is_local: false,
                    is_internal: false,
                    is_protected: false,
                }],
                ..Default::default()
            },
        ]
    }

    #[test]
    fn find_publishers_by_method_name() {
        let index = SymbolIndex::new();
        index.add_entries(&make_codeunit_with_events());

        let results = get_events(&index, "PostSalesOrder");
        assert_eq!(results.publishers.len(), 1);
        assert_eq!(results.publishers[0].method.name, "OnAfterPostSalesOrder");
        assert_eq!(results.publishers[0].event_type, EventType::Integration);
    }

    #[test]
    fn find_business_events() {
        let index = SymbolIndex::new();
        index.add_entries(&make_codeunit_with_events());

        let results = get_events(&index, "Release");
        assert_eq!(results.publishers.len(), 1);
        assert_eq!(results.publishers[0].event_type, EventType::Business);
    }

    #[test]
    fn internal_event_keeps_its_type_in_the_catalog() {
        let index = SymbolIndex::new();
        let mut objects = make_codeunit_with_events();
        let attr = &mut objects[0].methods[1].attributes[0];
        attr.name = "iNtErNaLEvent".to_string();
        index.add_entries(&objects);

        let events = get_events(&index, "Release");
        assert_eq!(events.publishers.len(), 1);
        assert_eq!(events.publishers[0].event_type.to_string(), "InternalEvent");
    }

    #[test]
    fn find_subscribers() {
        let index = SymbolIndex::new();
        index.add_entries(&make_codeunit_with_events());

        let results = get_events(&index, "PostSalesOrder");
        assert_eq!(results.subscribers.len(), 1);
        assert_eq!(
            results.subscribers[0].target_object_name,
            "Sales Event Publisher"
        );
        assert_eq!(
            results.subscribers[0].target_event_name,
            "OnAfterPostSalesOrder"
        );
    }

    #[test]
    fn find_all_events() {
        let index = SymbolIndex::new();
        index.add_entries(&make_codeunit_with_events());

        let results = get_events(&index, "");
        assert_eq!(results.publishers.len(), 2);
        assert_eq!(results.subscribers.len(), 1);
    }

    #[test]
    fn find_by_object_name() {
        let index = SymbolIndex::new();
        index.add_entries(&make_codeunit_with_events());

        let results = get_events(&index, "Sales Event Publisher");
        assert_eq!(results.publishers.len(), 2);
        assert_eq!(results.subscribers.len(), 1);
    }

    #[test]
    fn no_results_for_unmatched_query() {
        let index = SymbolIndex::new();
        index.add_entries(&make_codeunit_with_events());

        let results = get_events(&index, "NonexistentEvent");
        assert!(results.publishers.is_empty());
        assert!(results.subscribers.is_empty());
    }

    /// AL attribute names are case-insensitive and the workspace pipeline
    /// preserves as-typed casing (`[integrationevent]`, `[EVENTSUBSCRIBER]`),
    /// so discovery must match attributes case-insensitively.
    #[test]
    fn attribute_matching_is_case_insensitive() {
        let index = SymbolIndex::new();
        index.add_entries(&[SymbolEntry {
            kind: ObjectKind::Codeunit,
            id: 50_200,
            name: "Casing Publisher".to_string(),
            package: "TestPkg".to_string(),
            methods: vec![
                MethodSymbol {
                    name: "OnLowercasePublisher".to_string(),
                    parameters: Vec::new(),
                    return_type: None,
                    attributes: vec![AttributeSymbol {
                        name: "integrationevent".to_string(),
                        arguments: vec!["false".to_string(), "false".to_string()],
                    }],
                    is_local: false,
                    is_internal: false,
                    is_protected: false,
                },
                MethodSymbol {
                    name: "OnUppercaseBusiness".to_string(),
                    parameters: Vec::new(),
                    return_type: None,
                    attributes: vec![AttributeSymbol {
                        name: "BUSINESSEVENT".to_string(),
                        arguments: vec!["false".to_string()],
                    }],
                    is_local: false,
                    is_internal: false,
                    is_protected: false,
                },
                MethodSymbol {
                    name: "HandleMixedCase".to_string(),
                    parameters: Vec::new(),
                    return_type: None,
                    attributes: vec![AttributeSymbol {
                        name: "eventsubscriber".to_string(),
                        arguments: vec![
                            "ObjectType::Codeunit".to_string(),
                            "Codeunit::\"Casing Publisher\"".to_string(),
                            "'OnLowercasePublisher'".to_string(),
                        ],
                    }],
                    is_local: false,
                    is_internal: false,
                    is_protected: false,
                },
            ],
            ..Default::default()
        }]);

        let results = get_events(&index, "");
        assert_eq!(
            results.publishers.len(),
            2,
            "non-canonical attribute casing must still classify publishers"
        );
        assert_eq!(results.subscribers.len(), 1);
        assert_eq!(
            results.subscribers[0].target_event_name,
            "OnLowercasePublisher"
        );
    }

    /// The cached catalog must be invalidated when the index mutates.
    #[test]
    fn event_results_track_index_mutations() {
        let index = SymbolIndex::new();
        index.add_entries(&make_codeunit_with_events());
        assert_eq!(get_events(&index, "").publishers.len(), 2);

        index.remove_package_entries("TestPkg");
        assert_eq!(get_events(&index, "").publishers.len(), 0);

        index.add_entries(&make_codeunit_with_events());
        assert_eq!(get_events(&index, "").publishers.len(), 2);
    }

    /// A subscriber may name its publisher by a bare object ID. Its target
    /// was reported as the ID, so a query by the publisher's name missed it.
    #[test]
    fn subscriber_bound_by_object_id_reports_the_publisher_name() {
        let index = SymbolIndex::new();
        let mut entries = make_codeunit_with_events();
        entries[1].methods[0].attributes[0].arguments[1] = "50100".to_string();
        index.add_entries(&entries);

        let results = get_events(&index, "Sales Event Publisher");
        assert_eq!(results.subscribers.len(), 1);
        assert_eq!(
            results.subscribers[0].target_object_name,
            "Sales Event Publisher"
        );
    }

    #[test]
    fn subscriber_catalog_preserves_quoted_numbers_and_escaped_names() {
        let index = SymbolIndex::new();
        let mut entries = make_codeunit_with_events();
        let args = &mut entries[1].methods[0].attributes[0].arguments;
        args[1] = r#"Codeunit::Harvest.Test."50100""#.into();
        args[2] = "'On Year''s End'".into();
        index.add_entries(&entries);
        let results = get_events(&index, "On Year's End");
        assert_eq!(results.subscribers.len(), 1);
        assert_eq!(results.subscribers[0].target_object_name, "50100");
    }

    #[test]
    fn parse_subscriber_arguments() {
        let args = vec![
            "ObjectType::Codeunit".to_string(),
            "Codeunit::\"My Codeunit\"".to_string(),
            "'OnAfterPost'".to_string(),
        ];
        let target = SubscriberTarget::from_arguments(&args);
        assert_eq!(target.kind, Some(ObjectKind::Codeunit));
        assert_eq!(target.object, "My Codeunit");
        assert_eq!(target.id, None);
        assert_eq!(target.event, "OnAfterPost");
    }
}
