//! Graph data structures for the AL insight engine.
//!
//! Uses `petgraph::DiGraph` with typed nodes and edges to represent
//! the full relationship graph across all loaded packages and workspace files.

use al_syntax::IdentifierText;
use std::collections::HashMap;
use std::sync::Arc;

use petgraph::graph::{DiGraph, NodeIndex};
use petgraph::visit::EdgeRef;
use serde::Serialize;

use al_symbols::{ObjectKind, SymbolEntry};

/// AL object kinds that can publish events. A subscriber's parsed attribute
/// names the publisher object but not its kind, so event resolution searches
/// these kinds in order. Shared by both the package-scoped and workspace-scoped
/// resolution paths so they can never desync.
const EVENT_PUBLISHER_KINDS: [ObjectKind; 10] = [
    ObjectKind::Codeunit,
    ObjectKind::Table,
    ObjectKind::Page,
    ObjectKind::Report,
    ObjectKind::XmlPort,
    ObjectKind::Query,
    ObjectKind::Interface,
    ObjectKind::TableExtension,
    ObjectKind::PageExtension,
    ObjectKind::ReportExtension,
];

/// Events the platform raises for table and page triggers. No package or
/// source file declares them, so a subscriber to one of these names on an
/// existing object gets a synthesized Event node. Any other undeclared name
/// leaves the subscriber an orphan.
const PLATFORM_EVENTS: [(ObjectKind, &[&str]); 2] = [
    (
        ObjectKind::Table,
        &[
            "onafterdeleteevent",
            "onafterinsertevent",
            "onaftermodifyevent",
            "onafterrenameevent",
            "onaftervalidateevent",
            "onbeforedeleteevent",
            "onbeforeinsertevent",
            "onbeforemodifyevent",
            "onbeforerenameevent",
            "onbeforevalidateevent",
        ],
    ),
    (
        ObjectKind::Page,
        &[
            "onafteractionevent",
            "onaftergetcurrrecordevent",
            "onaftergetrecordevent",
            "onaftervalidateevent",
            "onbeforeactionevent",
            "onbeforevalidateevent",
            "onclosepageevent",
            "ondeleterecordevent",
            "oninsertrecordevent",
            "onmodifyrecordevent",
            "onnewrecordevent",
            "onopenpageevent",
            "onqueryclosepageevent",
        ],
    ),
];

/// True when the platform raises `event_lower` for objects of `kind`.
fn is_platform_event(kind: ObjectKind, event_lower: &str) -> bool {
    PLATFORM_EVENTS
        .iter()
        .any(|(k, names)| *k == kind && names.contains(&event_lower))
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type")]
pub enum InsightNode {
    Object {
        kind: ObjectKind,
        id: i32,
        name: String,
        package: String,
    },
    Procedure {
        object_kind: ObjectKind,
        object_name: String,
        name: String,
        is_local: bool,
    },
    /// An event publisher (method with IntegrationEvent or BusinessEvent attribute).
    Event {
        object_kind: ObjectKind,
        object_name: String,
        name: String,
        event_type: EventNodeType,
    },
    /// An event subscriber (method with EventSubscriber attribute).
    Subscriber {
        object_kind: ObjectKind,
        object_name: String,
        name: String,
        /// The publisher's kind, from the attribute's `ObjectType::` argument.
        #[serde(skip_serializing_if = "Option::is_none")]
        target_kind: Option<ObjectKind>,
        /// The publisher's name. An attribute may name it by ID (`Codeunit,
        /// 80`), and Microsoft's packages always do; the ID is replaced by the
        /// name once every object is known (`resolve_subscriber_edges`).
        target_object: String,
        target_event: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum EventNodeType {
    Integration,
    Business,
}

/// The spelling that reaches the `al subscribers` JSON, so renaming a variant
/// is a compile-visible change to the published contract rather than a silent
/// one through a `{:?}`.
impl std::fmt::Display for EventNodeType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Integration => "Integration",
            Self::Business => "Business",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
pub enum InsightEdge {
    /// Object A extends Object B (table extension, page extension, etc.)
    Extends,
    Calls,
    Publishes,
    SubscribesTo,
    Contains,
    /// Table A has a field with TableRelation to Table B.
    RelatesTo,
    /// Procedure A triggers table events on Record B (Insert/Modify/Delete/Validate).
    Triggers,
}

impl std::fmt::Display for InsightEdge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            InsightEdge::Extends => write!(f, "extends"),
            InsightEdge::Calls => write!(f, "calls"),
            InsightEdge::Publishes => write!(f, "publishes"),
            InsightEdge::SubscribesTo => write!(f, "subscribes_to"),
            InsightEdge::Contains => write!(f, "contains"),
            InsightEdge::RelatesTo => write!(f, "relates_to"),
            InsightEdge::Triggers => write!(f, "triggers"),
        }
    }
}

/// Ordered so callers that iterate the index can do so in a stable order:
/// `index` is a `HashMap`, and iterating it directly made results depend on
/// key hashes.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum NodeKey {
    /// Object node: (kind, name_lowercase)
    Object(ObjectKind, String),
    /// Procedure node: (object_kind, object_name_lowercase, method_name_lowercase)
    Procedure(ObjectKind, String, String),
    /// Event node: (object_kind, object_name_lowercase, event_name_lowercase)
    Event(ObjectKind, String, String),
    /// Subscriber node: (object_kind, object_name_lowercase, method_name_lowercase)
    Subscriber(ObjectKind, String, String),
}

/// The insight graph: a directed graph of AL objects, procedures, events, and subscribers.
///
/// Internal fields are `pub(crate)` so the rest of `al-insight` (queries,
/// search, index helpers) can read the underlying `petgraph` directly, but external
/// crates must go through the read-only accessors below. This stops downstream
/// crates from building on a transient internal layout.
pub struct InsightGraph {
    pub graph: DiGraph<InsightNode, InsightEdge>,
    /// Lookup table: `NodeKey` -> `Vec<NodeIndex>`.
    ///
    /// Multiple packages can define objects with the same (kind, name), so each
    /// key maps to a list of node indices rather than a single one.  This avoids
    /// cross-package collisions in `ensure_node` while still letting
    /// `get_node` return the first (and usually only) match for callers that
    /// only care about name resolution.
    pub index: HashMap<NodeKey, Vec<NodeIndex>>,
    /// Inserted-edge set used by `add_edge` for O(1) dedup. Replaces the
    /// previous `edges_connecting(...).any(...)` scan which was O(degree)
    /// per insert — O(degree²) overall on hot Object nodes that accumulate
    /// thousands of `Contains` edges.
    pub(crate) edge_set: std::collections::HashSet<(NodeIndex, NodeIndex, InsightEdge)>,
    /// Key of every procedure and event in `index`, without its object. Most
    /// members that a body uses are fields, and a name that is not here needs
    /// no further lookup.
    member_names: std::collections::HashSet<String>,
}

/// Byte totals for allocations owned by an insight graph. Allocator/RSS
/// overhead remains intentionally outside this deterministic accounting.
#[derive(Debug, Clone, Copy, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InsightGraphMemoryStats {
    pub node_payload_bytes: usize,
    pub index_bytes: usize,
    pub edge_bytes: usize,
    pub tracked_bytes: usize,
}

impl InsightGraph {
    pub fn new() -> Self {
        Self {
            graph: DiGraph::new(),
            index: HashMap::new(),
            edge_set: std::collections::HashSet::new(),
            member_names: std::collections::HashSet::new(),
        }
    }

    pub fn memory_stats(&self) -> InsightGraphMemoryStats {
        let node_payload_bytes = self
            .graph
            .node_weights()
            .map(|node| match node {
                InsightNode::Object { name, package, .. } => {
                    std::mem::size_of_val(node) + name.capacity() + package.capacity()
                }
                InsightNode::Procedure {
                    object_name, name, ..
                }
                | InsightNode::Event {
                    object_name, name, ..
                } => std::mem::size_of_val(node) + object_name.capacity() + name.capacity(),
                InsightNode::Subscriber {
                    object_name,
                    name,
                    target_object,
                    target_event,
                    ..
                } => {
                    std::mem::size_of_val(node)
                        + object_name.capacity()
                        + name.capacity()
                        + target_object.capacity()
                        + target_event.capacity()
                }
            })
            .sum::<usize>();
        let index_bytes = self
            .index
            .iter()
            .map(|(key, nodes)| {
                let key_bytes = match key {
                    NodeKey::Object(_, a) => a.capacity(),
                    NodeKey::Procedure(_, a, b)
                    | NodeKey::Event(_, a, b)
                    | NodeKey::Subscriber(_, a, b) => a.capacity() + b.capacity(),
                };
                std::mem::size_of_val(key)
                    + key_bytes
                    + nodes.capacity() * std::mem::size_of::<NodeIndex>()
            })
            .sum::<usize>()
            + self
                .member_names
                .iter()
                .map(|name| std::mem::size_of_val(name) + name.capacity())
                .sum::<usize>();
        let edge_bytes = self.graph.edge_count() * std::mem::size_of::<InsightEdge>()
            + self.edge_set.len() * std::mem::size_of::<(NodeIndex, NodeIndex, InsightEdge)>();
        InsightGraphMemoryStats {
            node_payload_bytes,
            index_bytes,
            edge_bytes,
            tracked_bytes: node_payload_bytes + index_bytes + edge_bytes,
        }
    }

    /// Get or insert a node, returning its index.
    ///
    /// Reuses an existing node only when it has the **same identity** as the
    /// incoming one. For `Object` nodes identity includes the declaring
    /// package, so objects from different packages that share a `(kind, name)`
    /// each get their own graph node — the documented behavior, which the
    /// previous "return the first node for this key" implementation silently
    /// broke (dropping the second package's id/package payload and making the
    /// `Vec<NodeIndex>` index / [`get_nodes`](Self::get_nodes) multi-match
    /// machinery unreachable).
    ///
    /// Member nodes (`Procedure`/`Event`/`Subscriber`) carry no package of
    /// their own and stay one-per-key; their owning object nodes are what
    /// distinguish the packages.
    pub fn ensure_node(&mut self, key: NodeKey, node: InsightNode) -> NodeIndex {
        if let Some(indices) = self.index.get(&key) {
            for &existing in indices {
                if same_node_identity(&self.graph[existing], &node) {
                    return existing;
                }
            }
        }
        if let NodeKey::Procedure(_, _, name) | NodeKey::Event(_, _, name) = &key {
            if !self.member_names.contains(name) {
                self.member_names.insert(name.clone());
            }
        }
        let idx = self.graph.add_node(node);
        self.index.entry(key).or_default().push(idx);
        idx
    }

    /// Whether some object declares a procedure or event with this key.
    pub(crate) fn has_member_named(&self, key: &str) -> bool {
        self.member_names.contains(key)
    }

    /// The node for `key` declared by `package`, falling back to the first
    /// node for the key when no package matches.
    pub fn get_node_in_package(&self, key: &NodeKey, package: &str) -> Option<NodeIndex> {
        let indices = self.index.get(key)?;
        indices
            .iter()
            .copied()
            .find(|&idx| match &self.graph[idx] {
                InsightNode::Object { package: p, .. } => p.eq_ignore_ascii_case(package),
                _ => false,
            })
            .or_else(|| indices.first().copied())
    }

    /// Look up the first node for a key (preserves existing call-site semantics).
    pub fn get_node(&self, key: &NodeKey) -> Option<NodeIndex> {
        self.index.get(key)?.first().copied()
    }

    /// Look up all nodes for a key.
    ///
    /// Useful when subscriber resolution should connect to every matching event
    /// regardless of which package defines it.
    pub fn get_nodes(&self, key: &NodeKey) -> &[NodeIndex] {
        self.index.get(key).map(Vec::as_slice).unwrap_or(&[])
    }

    /// Add an edge between two nodes (idempotent — won't duplicate the same edge type).
    ///
    /// O(1) dedup via `edge_set`. Previous implementation scanned
    /// `edges_connecting(from, to)` on every insert, which was O(degree) per
    /// call and O(degree²) on hot Object nodes with thousands of edges.
    /// The HashSet is paid for once at graph-build time;
    /// the InsightGraph is short-lived (rebuilt on workspace mutations).
    pub fn add_edge(&mut self, from: NodeIndex, to: NodeIndex, edge: InsightEdge) {
        if self.edge_set.insert((from, to, edge)) {
            self.graph.add_edge(from, to, edge);
        }
    }

    /// Connect every Subscriber node in the graph to its target Event
    /// node(s) with a `SubscribesTo` edge.
    ///
    /// Subscriber nodes added by the workspace-enrichment pass
    /// (`insight::calls::register_workspace_nodes`) stored their target on
    /// the node but never got an edge — only `build()`'s
    /// `resolve_relationships` created edges, and that pass only sees
    /// package entries (which don't carry `EventSubscriber` attributes in
    /// Microsoft symbol packages at all). Net effect: `trace` could never
    /// descend from an event to its subscribers.
    ///
    /// Must run after ALL nodes are registered (packages + workspace).
    /// Idempotent: `add_edge` dedups, so re-running after a rebuild is safe.
    ///
    /// When the target event has no declared Event node, the target object
    /// exists and the name is in `PLATFORM_EVENTS` for that object's kind
    /// (e.g. `OnAfterInsertEvent` on a table), an Event node is synthesized
    /// under that object so the chain stays traceable. A subscriber to any
    /// other undeclared event gets no edge and is reported as an orphan.
    pub fn resolve_subscriber_edges(&mut self) {
        self.name_numeric_subscriber_targets();
        let subscribers: Vec<(NodeIndex, Option<ObjectKind>, String, String)> = self
            .graph
            .node_indices()
            .filter_map(|idx| {
                if let InsightNode::Subscriber {
                    target_kind,
                    target_object,
                    target_event,
                    ..
                } = &self.graph[idx]
                {
                    if target_object.is_empty() || target_event.is_empty() {
                        return None;
                    }
                    Some((
                        idx,
                        *target_kind,
                        target_object.identifier_key(),
                        target_event.identifier_key(),
                    ))
                } else {
                    None
                }
            })
            .collect();

        // Same kind rule as `resolve_relationships`: the attribute's
        // `ObjectType::` names the publisher kind. Without it, search every
        // kind that can publish events.
        for (sub_idx, target_kind, obj_lower, evt_lower) in subscribers {
            let kinds: &[ObjectKind] = match &target_kind {
                Some(kind) => std::slice::from_ref(kind),
                None => &EVENT_PUBLISHER_KINDS,
            };
            let mut connected = false;
            for &kind in kinds {
                let key = NodeKey::Event(kind, obj_lower.clone(), evt_lower.clone());
                let event_indices: Vec<NodeIndex> = self.get_nodes(&key).to_vec();
                if event_indices.is_empty() {
                    continue;
                }
                for event_idx in event_indices {
                    self.add_edge(sub_idx, event_idx, InsightEdge::SubscribesTo);
                }
                connected = true;
                break;
            }
            if connected {
                continue;
            }
            // No declared event. Synthesize a platform trigger event under the
            // target object when the object is known.
            for &kind in kinds {
                if !is_platform_event(kind, &evt_lower) {
                    continue;
                }
                let obj_key = NodeKey::Object(kind, obj_lower.clone());
                let Some(obj_idx) = self.get_node(&obj_key) else {
                    continue;
                };
                let display_object = match &self.graph[obj_idx] {
                    InsightNode::Object { name, .. } => name.clone(),
                    _ => obj_lower.clone(),
                };
                // Recover the event's display name from the subscriber node
                // (the lowercase key loses casing).
                let display_event = match &self.graph[sub_idx] {
                    InsightNode::Subscriber { target_event, .. } => target_event.clone(),
                    _ => evt_lower.clone(),
                };
                let event_key = NodeKey::Event(kind, obj_lower.clone(), evt_lower.clone());
                let event_idx = self.ensure_node(
                    event_key,
                    InsightNode::Event {
                        object_kind: kind,
                        object_name: display_object,
                        name: display_event,
                        event_type: EventNodeType::Integration,
                    },
                );
                self.add_edge(obj_idx, event_idx, InsightEdge::Publishes);
                self.add_edge(sub_idx, event_idx, InsightEdge::SubscribesTo);
                break;
            }
        }
    }

    /// Replace a subscriber target given by object ID with the object's name.
    ///
    /// `[EventSubscriber(ObjectType::Codeunit, 80, ...)]` is valid AL, and
    /// every subscriber in a symbol package is written that way. Matching the
    /// raw `80` against object names left all of them unbound: `dead-code`
    /// called live subscribers orphaned and `trace` showed no package
    /// subscriber at all.
    fn name_numeric_subscriber_targets(&mut self) {
        let mut names: HashMap<(ObjectKind, i32), String> = HashMap::new();
        for node in self.graph.node_weights() {
            if let InsightNode::Object { kind, id, name, .. } = node {
                names.entry((*kind, *id)).or_insert_with(|| name.clone());
            }
        }
        let indices: Vec<NodeIndex> = self.graph.node_indices().collect();
        for idx in indices {
            if let InsightNode::Subscriber {
                target_kind,
                target_object,
                ..
            } = &mut self.graph[idx]
            {
                let Ok(id) = target_object.trim().parse::<i32>() else {
                    continue;
                };
                let kinds: &[ObjectKind] = match target_kind {
                    Some(kind) => std::slice::from_ref(kind),
                    None => &EVENT_PUBLISHER_KINDS,
                };
                if let Some(name) = kinds.iter().find_map(|kind| names.get(&(*kind, id))) {
                    *target_object = name.clone();
                }
            }
        }
    }

    /// Remove all outgoing edges from `node`. Used for invalidation when
    /// a file changes and its call edges need re-extraction.
    ///
    /// petgraph's `remove_edge` swaps the **last** edge index into the removed
    /// slot, invalidating any `EdgeIndex` collected beforehand. Removing two or
    /// more edges from a pre-collected list therefore deleted the wrong edge or
    /// left edges behind while desyncing `edge_set`. Re-resolving the first
    /// outgoing edge on every iteration keeps every index live at the moment it
    /// is used.
    pub fn remove_edges_from(&mut self, node: NodeIndex) {
        while let Some((edge_id, source, target, weight)) = self
            .graph
            .edges(node)
            .next()
            .map(|e| (e.id(), e.source(), e.target(), *e.weight()))
        {
            self.graph.remove_edge(edge_id);
            self.edge_set.remove(&(source, target, weight));
        }
    }

    pub fn node_count(&self) -> usize {
        self.graph.node_count()
    }

    /// One line per node and per edge, sorted. Two graphs with the same
    /// nodes and edges give the same lines whatever order the nodes were
    /// added in.
    pub fn sorted_description(&self) -> Vec<String> {
        use petgraph::visit::EdgeRef;
        let mut lines: Vec<String> = self
            .graph
            .node_indices()
            .map(|idx| format!("node {:?}", self.graph[idx]))
            .chain(self.graph.edge_references().map(|edge| {
                format!(
                    "edge {:?} {:?} {:?}",
                    self.graph[edge.source()],
                    edge.weight(),
                    self.graph[edge.target()]
                )
            }))
            .collect();
        lines.sort();
        lines
    }

    pub fn edge_count(&self) -> usize {
        self.graph.edge_count()
    }

    /// Build the graph from a symbol index.
    ///
    /// Populates Object, Procedure, Event, and Subscriber nodes with
    /// Extends, Contains, Publishes, and SubscribesTo edges.
    ///
    /// Cold builds for a full BC workspace (~600 tables, thousands of fields)
    /// can take 50–200 ms. The work is wrapped in a `tracing::info_span` and
    /// emits a one-shot log line with elapsed time and final node/edge
    /// counts so latency is observable from `RUST_LOG=al_insight=info`.
    pub fn build_from_index(&mut self, symbols: &al_symbols::SymbolIndex) {
        let span = tracing::info_span!("insight_graph.build", entries = symbols.len());
        let _enter = span.enter();
        let started = std::time::Instant::now();

        let all_entries = symbols.all_entries();

        for entry in &all_entries {
            self.add_object_and_members(entry);
        }

        for entry in &all_entries {
            self.resolve_relationships(entry, symbols);
        }

        let elapsed = started.elapsed();
        tracing::debug!(
            entries = all_entries.len(),
            nodes = self.node_count(),
            edges = self.edge_count(),
            elapsed_ms = elapsed.as_millis() as u64,
            "insight_graph.build complete"
        );
    }

    fn add_object_and_members(&mut self, entry: &Arc<SymbolEntry>) {
        let obj_key = NodeKey::Object(entry.kind, entry.name.identifier_key());
        let obj_idx = self.ensure_node(
            obj_key,
            InsightNode::Object {
                kind: entry.kind,
                id: entry.id,
                name: entry.name.clone(),
                package: entry.package.clone(),
            },
        );

        for method in &entry.methods {
            // AL attribute names are case-insensitive, and workspace-derived
            // `SymbolEntry` attributes preserve the source casing — a source
            // `[eventsubscriber(...)]` must not be mis-classified as a plain
            // procedure.
            let is_event = method.attributes.iter().any(|a| {
                is_attr(a, super::attr_names::INTEGRATION_EVENT)
                    || is_attr(a, super::attr_names::BUSINESS_EVENT)
            });
            let is_subscriber = method
                .attributes
                .iter()
                .any(|a| is_attr(a, super::attr_names::EVENT_SUBSCRIBER));

            if is_event {
                let event_type = if method
                    .attributes
                    .iter()
                    .any(|a| is_attr(a, super::attr_names::BUSINESS_EVENT))
                {
                    EventNodeType::Business
                } else {
                    EventNodeType::Integration
                };

                let key = NodeKey::Event(
                    entry.kind,
                    entry.name.identifier_key(),
                    method.name.identifier_key(),
                );
                let event_idx = self.ensure_node(
                    key,
                    InsightNode::Event {
                        object_kind: entry.kind,
                        object_name: entry.name.clone(),
                        name: method.name.clone(),
                        event_type,
                    },
                );
                self.add_edge(obj_idx, event_idx, InsightEdge::Publishes);
            } else if is_subscriber {
                let (target_kind, target_object, target_event) =
                    parse_subscriber_target_full(&method.attributes);

                let key = NodeKey::Subscriber(
                    entry.kind,
                    entry.name.identifier_key(),
                    method.name.identifier_key(),
                );
                let sub_idx = self.ensure_node(
                    key,
                    InsightNode::Subscriber {
                        object_kind: entry.kind,
                        object_name: entry.name.clone(),
                        name: method.name.clone(),
                        target_kind,
                        target_object,
                        target_event,
                    },
                );
                self.add_edge(obj_idx, sub_idx, InsightEdge::Contains);
            } else {
                let key = NodeKey::Procedure(
                    entry.kind,
                    entry.name.identifier_key(),
                    method.name.identifier_key(),
                );
                let proc_idx = self.ensure_node(
                    key,
                    InsightNode::Procedure {
                        object_kind: entry.kind,
                        object_name: entry.name.clone(),
                        name: method.name.clone(),
                        is_local: method.is_local,
                    },
                );
                self.add_edge(obj_idx, proc_idx, InsightEdge::Contains);
            }
        }
    }

    /// Resolve cross-object relationships (Extends, SubscribesTo).
    fn resolve_relationships(
        &mut self,
        entry: &Arc<SymbolEntry>,
        _symbols: &al_symbols::SymbolIndex,
    ) {
        if let Some(ref extends_name) = entry.extends {
            if let Some(base_kind) = entry.kind.base_kind() {
                let ext_key = NodeKey::Object(entry.kind, entry.name.identifier_key());
                let base_key = NodeKey::Object(base_kind, extends_name.identifier_key());

                // Objects are per-package now, so resolve the extension
                // node in its own package rather than taking the first node
                // that happens to share the (kind, name) key.
                if let (Some(ext_idx), Some(base_idx)) = (
                    self.get_node_in_package(&ext_key, &entry.package),
                    self.get_node_in_package(&base_key, &entry.package),
                ) {
                    self.add_edge(ext_idx, base_idx, InsightEdge::Extends);
                }
            }
        }

        for method in &entry.methods {
            if method
                .attributes
                .iter()
                .any(|a| is_attr(a, super::attr_names::EVENT_SUBSCRIBER))
            {
                let (target_kind, target_object, target_event) =
                    parse_subscriber_target_full(&method.attributes);

                let sub_key = NodeKey::Subscriber(
                    entry.kind,
                    entry.name.identifier_key(),
                    method.name.identifier_key(),
                );

                let target_obj_lower = target_object.identifier_key();
                let target_event_lower = target_event.identifier_key();

                // When the attribute encodes the publisher object type, use it directly.
                // Otherwise fall back to searching all known object kinds.
                let kinds_to_try: Vec<ObjectKind> = if let Some(k) = target_kind {
                    vec![k]
                } else {
                    EVENT_PUBLISHER_KINDS.to_vec()
                };

                let sub_idx = self.get_node(&sub_key);
                for kind in &kinds_to_try {
                    let event_key =
                        NodeKey::Event(*kind, target_obj_lower.clone(), target_event_lower.clone());
                    // Connect subscriber to ALL matching event nodes across packages,
                    // but only within the first kind that has matches. Cross-kind
                    // events that happen to share a name are semantically distinct;
                    // linking to both would create false-positive subscriptions.
                    // A missing ObjectType searches every publisher kind.
                    let event_indices: Vec<NodeIndex> = self.get_nodes(&event_key).to_vec();
                    if event_indices.is_empty() {
                        continue;
                    }
                    for event_idx in event_indices {
                        if let Some(sub) = sub_idx {
                            self.add_edge(sub, event_idx, InsightEdge::SubscribesTo);
                        }
                    }
                    break;
                }
            }
        }

        if matches!(entry.kind, ObjectKind::Table | ObjectKind::TableExtension) {
            for field in &entry.fields {
                for prop in &field.properties {
                    // A FlowField reads another table through its CalcFormula, which
                    // is a relation between the two objects as well.
                    if prop.name.eq_ignore_ascii_case("CalcFormula") {
                        if let Some(formula) = crate::analysis::parse_calc_formula(&prop.value) {
                            let src_key = NodeKey::Object(entry.kind, entry.name.identifier_key());
                            let target_key =
                                NodeKey::Object(ObjectKind::Table, formula.table.identifier_key());
                            if let (Some(src_idx), Some(target_idx)) = (
                                self.get_node_in_package(&src_key, &entry.package),
                                self.get_node_in_package(&target_key, &entry.package),
                            ) {
                                self.add_edge(src_idx, target_idx, InsightEdge::RelatesTo);
                            }
                        }
                    }
                    if prop.name.eq_ignore_ascii_case("TableRelation") && !prop.value.is_empty() {
                        // Extract the table name from the TableRelation value.
                        // AL syntax supports trailing WHERE/FIELD/IF clauses and
                        // dotted field references (e.g. `"Item" WHERE(...)`), so a
                        // naive quote-strip would yield a bogus table name. Reuse
                        // the canonical parser from `analysis`.
                        // The conditional form (`IF (…) TableA ELSE TableB`)
                        // relates the field to *every* branch table.
                        let related_tables: Vec<String> =
                            crate::analysis::extract_table_relation_tables(&prop.value)
                                .into_iter()
                                .map(str::to_string)
                                .collect();
                        if related_tables.is_empty() {
                            continue;
                        }

                        let src_key = NodeKey::Object(entry.kind, entry.name.identifier_key());
                        for related_table in related_tables {
                            let target_key =
                                NodeKey::Object(ObjectKind::Table, related_table.identifier_key());

                            if let (Some(src_idx), Some(target_idx)) = (
                                self.get_node_in_package(&src_key, &entry.package),
                                self.get_node_in_package(&target_key, &entry.package),
                            ) {
                                self.add_edge(src_idx, target_idx, InsightEdge::RelatesTo);
                            }
                        }
                    }
                }
            }
        }
    }
}

impl Default for InsightGraph {
    fn default() -> Self {
        Self::new()
    }
}

/// Case-insensitive AL attribute-name comparison.
///
/// AL attribute names are case-insensitive and workspace-derived
/// `SymbolEntry` attributes preserve the source casing, so `[eventsubscriber]`
/// and `[EventSubscriber]` must compare equal (see `calls.rs`, which already
/// handles this).
fn is_attr(attribute: &al_symbols::AttributeSymbol, name: &str) -> bool {
    attribute.name.trim().eq_ignore_ascii_case(name)
}

/// Whether an existing node and an incoming one describe the *same* graph
/// entity, for [`InsightGraph::ensure_node`] deduplication.
///
/// Object nodes are distinguished by their declaring package so two packages
/// defining the same `(kind, name)` each keep their own node. Member nodes
/// carry no package and stay one-per-key.
fn same_node_identity(existing: &InsightNode, incoming: &InsightNode) -> bool {
    match (existing, incoming) {
        (InsightNode::Object { package: a, .. }, InsightNode::Object { package: b, .. }) => {
            a.eq_ignore_ascii_case(b)
        }
        (InsightNode::Object { .. }, _) | (_, InsightNode::Object { .. }) => false,
        _ => std::mem::discriminant(existing) == std::mem::discriminant(incoming),
    }
}

/// Parse EventSubscriber attribute to extract target object kind (if determinable),
/// target object name, and target event name.
///
/// Returns `(target_kind, target_object_name, target_event_name)` where `target_kind`
/// is `None` when the object type cannot be determined from arg[0].
fn parse_subscriber_target_full(
    attributes: &[al_symbols::AttributeSymbol],
) -> (Option<ObjectKind>, String, String) {
    for attr in attributes {
        if is_attr(attr, super::attr_names::EVENT_SUBSCRIBER) {
            // arg[0]: "ObjectType::Codeunit" — extract the type name
            let kind = attr.arguments.first().and_then(|s| {
                let s = s.trim();
                let type_str = if let Some(pos) = s.find("::") {
                    &s[pos + 2..]
                } else {
                    s
                };
                type_str.parse::<ObjectKind>().ok()
            });

            let target_object = attr
                .arguments
                .get(1)
                .map(|s| {
                    let s = s.trim();
                    if let Some(pos) = s.find("::") {
                        clean_quotes(&s[pos + 2..])
                    } else {
                        clean_quotes(s)
                    }
                })
                .unwrap_or_default();
            let target_event = attr
                .arguments
                .get(2)
                .map(|s| clean_quotes(s.trim()))
                .unwrap_or_default();
            return (kind, target_object, target_event);
        }
    }
    (None, String::new(), String::new())
}

fn clean_quotes(s: &str) -> String {
    let s = s.trim();
    let s = s.strip_prefix('"').unwrap_or(s);
    let s = s.strip_suffix('"').unwrap_or(s);
    let s = s.strip_prefix('\'').unwrap_or(s);
    let s = s.strip_suffix('\'').unwrap_or(s);
    s.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use al_symbols::*;

    fn make_codeunit(id: i32, name: &str, methods: Vec<MethodSymbol>) -> SymbolEntry {
        SymbolEntry {
            kind: ObjectKind::Codeunit,
            id,
            name: name.to_string(),
            package: "TestPkg".to_string(),
            methods,
            ..Default::default()
        }
    }

    fn make_table(id: i32, name: &str) -> SymbolEntry {
        SymbolEntry {
            kind: ObjectKind::Table,
            id,
            name: name.to_string(),
            package: "TestPkg".to_string(),
            fields: vec![FieldSymbol {
                id: 1,
                name: "No.".to_string(),
                type_name: "Code".to_string(),
                properties: vec![],
            }],
            ..Default::default()
        }
    }

    fn make_table_ext(id: i32, name: &str, extends: &str) -> SymbolEntry {
        SymbolEntry {
            kind: ObjectKind::TableExtension,
            id,
            name: name.to_string(),
            extends: Some(extends.to_string()),
            package: "ExtPkg".to_string(),
            fields: vec![FieldSymbol {
                id: 50100,
                name: "Custom".to_string(),
                type_name: "Boolean".to_string(),
                properties: vec![],
            }],
            ..Default::default()
        }
    }

    fn integration_event(name: &str) -> MethodSymbol {
        MethodSymbol {
            name: name.to_string(),
            parameters: Vec::new(),
            return_type: None,
            attributes: vec![AttributeSymbol {
                name: "IntegrationEvent".to_string(),
                arguments: vec!["false".to_string(), "false".to_string()],
            }],
            is_local: false,
        }
    }

    fn business_event(name: &str) -> MethodSymbol {
        MethodSymbol {
            name: name.to_string(),
            parameters: Vec::new(),
            return_type: None,
            attributes: vec![AttributeSymbol {
                name: "BusinessEvent".to_string(),
                arguments: vec!["false".to_string()],
            }],
            is_local: false,
        }
    }

    fn event_subscriber(
        name: &str,
        target_type: &str,
        target_name: &str,
        target_event: &str,
    ) -> MethodSymbol {
        MethodSymbol {
            name: name.to_string(),
            parameters: Vec::new(),
            return_type: None,
            attributes: vec![AttributeSymbol {
                name: "EventSubscriber".to_string(),
                arguments: vec![
                    format!("ObjectType::{}", target_type),
                    format!("{}::\"{}\"", target_type, target_name),
                    format!("'{}'", target_event),
                    "''".to_string(),
                    "false".to_string(),
                    "false".to_string(),
                ],
            }],
            is_local: false,
        }
    }

    fn regular_method(name: &str) -> MethodSymbol {
        MethodSymbol {
            name: name.to_string(),
            parameters: Vec::new(),
            return_type: None,
            attributes: Vec::new(),
            is_local: false,
        }
    }

    #[test]
    fn empty_graph() {
        let g = InsightGraph::new();
        assert_eq!(g.node_count(), 0);
        assert_eq!(g.edge_count(), 0);
    }

    #[test]
    fn build_from_empty_index() {
        let index = SymbolIndex::new();
        let mut g = InsightGraph::new();
        g.build_from_index(&index);
        assert_eq!(g.node_count(), 0);
        assert_eq!(g.edge_count(), 0);
    }

    #[test]
    fn object_nodes_created() {
        let index = SymbolIndex::new();
        index.add_entries(&[
            make_table(18, "Customer"),
            make_codeunit(80, "Sales-Post", vec![regular_method("PostDocument")]),
        ]);

        let mut g = InsightGraph::new();
        g.build_from_index(&index);

        assert_eq!(g.node_count(), 3);
        assert!(g
            .get_node(&NodeKey::Object(ObjectKind::Table, "customer".to_string()))
            .is_some());
        assert!(g
            .get_node(&NodeKey::Object(
                ObjectKind::Codeunit,
                "sales-post".to_string()
            ))
            .is_some());
    }

    #[test]
    fn procedure_nodes_and_contains_edges() {
        let index = SymbolIndex::new();
        index.add_entries(&[make_codeunit(
            80,
            "Sales-Post",
            vec![
                regular_method("PostDocument"),
                regular_method("CheckHeader"),
            ],
        )]);

        let mut g = InsightGraph::new();
        g.build_from_index(&index);

        assert_eq!(g.node_count(), 3);

        let obj = g
            .get_node(&NodeKey::Object(
                ObjectKind::Codeunit,
                "sales-post".to_string(),
            ))
            .unwrap();
        let proc = g
            .get_node(&NodeKey::Procedure(
                ObjectKind::Codeunit,
                "sales-post".to_string(),
                "postdocument".to_string(),
            ))
            .unwrap();

        assert!(g.graph.find_edge(obj, proc).is_some());
        assert_eq!(
            *g.graph
                .edge_weight(g.graph.find_edge(obj, proc).unwrap())
                .unwrap(),
            InsightEdge::Contains
        );
    }

    #[test]
    fn event_nodes_and_publishes_edges() {
        let index = SymbolIndex::new();
        index.add_entries(&[make_codeunit(
            80,
            "Sales-Post",
            vec![
                integration_event("OnAfterPost"),
                business_event("OnBeforeRelease"),
                regular_method("PostDocument"),
            ],
        )]);

        let mut g = InsightGraph::new();
        g.build_from_index(&index);

        assert_eq!(g.node_count(), 4);

        let obj = g
            .get_node(&NodeKey::Object(
                ObjectKind::Codeunit,
                "sales-post".to_string(),
            ))
            .unwrap();
        let event = g
            .get_node(&NodeKey::Event(
                ObjectKind::Codeunit,
                "sales-post".to_string(),
                "onafterpost".to_string(),
            ))
            .unwrap();

        assert!(g.graph.find_edge(obj, event).is_some());
        assert_eq!(
            *g.graph
                .edge_weight(g.graph.find_edge(obj, event).unwrap())
                .unwrap(),
            InsightEdge::Publishes
        );

        if let InsightNode::Event { event_type, .. } = &g.graph[event] {
            assert_eq!(*event_type, EventNodeType::Integration);
        } else {
            panic!("Expected Event node");
        }
    }

    /// Microsoft's packages write every subscriber target as `Codeunit`,
    /// `80`; AL source may too. Codeunit 80 and table 80 both exist, so the
    /// kind has to pick the object.
    #[test]
    fn a_subscriber_naming_its_publisher_by_id_binds_to_the_event() {
        let index = SymbolIndex::new();
        let mut by_id = event_subscriber("HandleAfterPost", "Codeunit", "", "OnAfterPost");
        by_id.attributes[0].arguments[0] = "Codeunit".to_string();
        by_id.attributes[0].arguments[1] = "80".to_string();
        index.add_entries(&[
            make_codeunit(80, "Sales-Post", vec![integration_event("OnAfterPost")]),
            SymbolEntry {
                kind: ObjectKind::Table,
                id: 80,
                name: "Gen. Journal Template".to_string(),
                ..Default::default()
            },
            make_codeunit(50100, "My Subscriber", vec![by_id]),
        ]);

        let mut g = InsightGraph::new();
        g.build_from_index(&index);
        g.resolve_subscriber_edges();

        let sub = g
            .get_node(&NodeKey::Subscriber(
                ObjectKind::Codeunit,
                "my subscriber".to_string(),
                "handleafterpost".to_string(),
            ))
            .unwrap();
        let event = g
            .get_node(&NodeKey::Event(
                ObjectKind::Codeunit,
                "sales-post".to_string(),
                "onafterpost".to_string(),
            ))
            .unwrap();
        assert!(g.graph.find_edge(sub, event).is_some());
        let InsightNode::Subscriber { target_object, .. } = &g.graph[sub] else {
            panic!("not a subscriber node");
        };
        assert_eq!(target_object, "Sales-Post");
    }

    #[test]
    fn subscriber_nodes_and_subscribes_to_edges() {
        let index = SymbolIndex::new();
        index.add_entries(&[
            make_codeunit(80, "Sales-Post", vec![integration_event("OnAfterPost")]),
            make_codeunit(
                50100,
                "My Subscriber",
                vec![event_subscriber(
                    "HandleAfterPost",
                    "Codeunit",
                    "Sales-Post",
                    "OnAfterPost",
                )],
            ),
        ]);

        let mut g = InsightGraph::new();
        g.build_from_index(&index);

        assert_eq!(g.node_count(), 4);

        let sub = g
            .get_node(&NodeKey::Subscriber(
                ObjectKind::Codeunit,
                "my subscriber".to_string(),
                "handleafterpost".to_string(),
            ))
            .unwrap();
        let event = g
            .get_node(&NodeKey::Event(
                ObjectKind::Codeunit,
                "sales-post".to_string(),
                "onafterpost".to_string(),
            ))
            .unwrap();

        assert!(g.graph.find_edge(sub, event).is_some());
        assert_eq!(
            *g.graph
                .edge_weight(g.graph.find_edge(sub, event).unwrap())
                .unwrap(),
            InsightEdge::SubscribesTo
        );
    }

    /// Number of `SubscribesTo` edges leaving the subscriber `object.method`
    /// of a codeunit, after both resolution passes.
    fn subscribes_to_count(entries: &[SymbolEntry], object: &str, method: &str) -> usize {
        let index = SymbolIndex::new();
        index.add_entries(entries);
        let mut g = InsightGraph::new();
        g.build_from_index(&index);
        g.resolve_subscriber_edges();
        let sub = g
            .get_node(&NodeKey::Subscriber(
                ObjectKind::Codeunit,
                object.to_lowercase(),
                method.to_lowercase(),
            ))
            .expect("subscriber node");
        g.graph
            .edges(sub)
            .filter(|e| *e.weight() == InsightEdge::SubscribesTo)
            .count()
    }

    #[test]
    fn misspelled_event_subscriber_is_orphan() {
        let entries = [
            make_codeunit(50100, "Pub", vec![integration_event("OnAfterPost")]),
            make_codeunit(
                50101,
                "Sub",
                vec![event_subscriber(
                    "Handle",
                    "Codeunit",
                    "Pub",
                    "OnAfterPostTypo",
                )],
            ),
        ];
        assert_eq!(subscribes_to_count(&entries, "Sub", "Handle"), 0);
    }

    /// A page named like the target codeunit declares the event. The
    /// attribute says `ObjectType::Codeunit`, so the page event is not it.
    #[test]
    fn subscriber_target_kind_is_respected() {
        let mut page = make_codeunit(50100, "Pub", vec![integration_event("OnAfterPost")]);
        page.kind = ObjectKind::Page;
        let entries = [
            page,
            make_codeunit(50101, "Pub", vec![]),
            make_codeunit(
                50102,
                "Sub",
                vec![event_subscriber("Handle", "Codeunit", "Pub", "OnAfterPost")],
            ),
        ];
        assert_eq!(subscribes_to_count(&entries, "Sub", "Handle"), 0);
    }

    #[test]
    fn table_platform_event_subscriber_resolves() {
        let entries = [
            make_table(18, "Customer"),
            make_codeunit(
                50101,
                "Sub",
                vec![event_subscriber(
                    "Handle",
                    "Table",
                    "Customer",
                    "OnAfterInsertEvent",
                )],
            ),
        ];
        assert_eq!(subscribes_to_count(&entries, "Sub", "Handle"), 1);
    }

    #[test]
    fn package_integration_event_subscriber_resolves() {
        let mut publisher = make_codeunit(80, "Sales-Post", vec![integration_event("OnAfterPost")]);
        publisher.package = "Base Application".to_string();
        let entries = [
            publisher,
            make_codeunit(
                50101,
                "Sub",
                vec![event_subscriber(
                    "Handle",
                    "Codeunit",
                    "Sales-Post",
                    "OnAfterPost",
                )],
            ),
        ];
        assert_eq!(subscribes_to_count(&entries, "Sub", "Handle"), 1);
    }

    #[test]
    fn extends_edges() {
        let index = SymbolIndex::new();
        index.add_entries(&[
            make_table(18, "Customer"),
            make_table_ext(50100, "Cust Ext", "Customer"),
        ]);

        let mut g = InsightGraph::new();
        g.build_from_index(&index);

        let ext = g
            .get_node(&NodeKey::Object(
                ObjectKind::TableExtension,
                "cust ext".to_string(),
            ))
            .unwrap();
        let base = g
            .get_node(&NodeKey::Object(ObjectKind::Table, "customer".to_string()))
            .unwrap();

        assert!(g.graph.find_edge(ext, base).is_some());
        assert_eq!(
            *g.graph
                .edge_weight(g.graph.find_edge(ext, base).unwrap())
                .unwrap(),
            InsightEdge::Extends
        );
    }

    #[test]
    fn circular_event_chain_handled() {
        // Codeunit A publishes EventA, Codeunit B subscribes to EventA and publishes EventB,
        // Codeunit C subscribes to EventB and publishes EventC, Codeunit A subscribes to EventC.
        // This creates a cycle: A -> B -> C -> A
        let index = SymbolIndex::new();
        index.add_entries(&[
            make_codeunit(
                1,
                "CU-A",
                vec![
                    integration_event("EventA"),
                    event_subscriber("HandleEventC", "Codeunit", "CU-C", "EventC"),
                ],
            ),
            make_codeunit(
                2,
                "CU-B",
                vec![
                    integration_event("EventB"),
                    event_subscriber("HandleEventA", "Codeunit", "CU-A", "EventA"),
                ],
            ),
            make_codeunit(
                3,
                "CU-C",
                vec![
                    integration_event("EventC"),
                    event_subscriber("HandleEventB", "Codeunit", "CU-B", "EventB"),
                ],
            ),
        ]);

        let mut g = InsightGraph::new();
        g.build_from_index(&index);

        assert_eq!(g.node_count(), 9);

        assert!(g
            .get_node(&NodeKey::Subscriber(
                ObjectKind::Codeunit,
                "cu-a".to_string(),
                "handleeventc".to_string(),
            ))
            .is_some());
    }

    #[test]
    fn idempotent_edge_insertion() {
        let mut g = InsightGraph::new();
        let a = g.ensure_node(
            NodeKey::Object(ObjectKind::Table, "a".to_string()),
            InsightNode::Object {
                kind: ObjectKind::Table,
                id: 1,
                name: "A".to_string(),
                package: "pkg".to_string(),
            },
        );
        let b = g.ensure_node(
            NodeKey::Object(ObjectKind::Table, "b".to_string()),
            InsightNode::Object {
                kind: ObjectKind::Table,
                id: 2,
                name: "B".to_string(),
                package: "pkg".to_string(),
            },
        );

        g.add_edge(a, b, InsightEdge::Extends);
        g.add_edge(a, b, InsightEdge::Extends);
        assert_eq!(g.edge_count(), 1);
    }

    #[test]
    fn different_edge_types_between_same_nodes_both_stored() {
        // Verify that add_edge deduplication is type-aware:
        // adding two edges of different types between the same nodes should
        // result in 2 edges, not 1.
        let mut g = InsightGraph::new();
        let a = g.ensure_node(
            NodeKey::Object(ObjectKind::Table, "a".to_string()),
            InsightNode::Object {
                kind: ObjectKind::Table,
                id: 1,
                name: "A".to_string(),
                package: "pkg".to_string(),
            },
        );
        let b = g.ensure_node(
            NodeKey::Object(ObjectKind::Table, "b".to_string()),
            InsightNode::Object {
                kind: ObjectKind::Table,
                id: 2,
                name: "B".to_string(),
                package: "pkg".to_string(),
            },
        );

        g.add_edge(a, b, InsightEdge::Contains);
        g.add_edge(a, b, InsightEdge::Extends);
        assert_eq!(g.edge_count(), 2);

        // Duplicate of the same type still blocked
        g.add_edge(a, b, InsightEdge::Contains);
        assert_eq!(g.edge_count(), 2);
    }

    #[test]
    fn table_relation_edges() {
        use al_symbols::{FieldSymbol, PropertyValue};

        let index = SymbolIndex::new();

        let customer = SymbolEntry {
            kind: ObjectKind::Table,
            id: 18,
            name: "Customer".to_string(),
            package: "TestPkg".to_string(),
            fields: vec![FieldSymbol {
                id: 1,
                name: "No.".to_string(),
                type_name: "Code".to_string(),
                properties: vec![],
            }],
            ..Default::default()
        };

        let sales_header = SymbolEntry {
            kind: ObjectKind::Table,
            id: 36,
            name: "Sales Header".to_string(),
            package: "TestPkg".to_string(),
            fields: vec![FieldSymbol {
                id: 2,
                name: "Sell-to Customer No.".to_string(),
                type_name: "Code".to_string(),
                properties: vec![PropertyValue {
                    name: "TableRelation".to_string(),
                    value: "Customer".to_string(),
                }],
            }],
            ..Default::default()
        };

        index.add_entries(&[customer, sales_header]);

        let mut g = InsightGraph::new();
        g.build_from_index(&index);

        let sh_idx = g
            .get_node(&NodeKey::Object(
                ObjectKind::Table,
                "sales header".to_string(),
            ))
            .unwrap();
        let cust_idx = g
            .get_node(&NodeKey::Object(ObjectKind::Table, "customer".to_string()))
            .unwrap();

        let edge = g.graph.find_edge(sh_idx, cust_idx).unwrap();
        assert_eq!(*g.graph.edge_weight(edge).unwrap(), InsightEdge::RelatesTo);
    }

    #[test]
    fn table_relation_edges_with_clauses() {
        // Regression: real AL TableRelation values carry trailing WHERE/FIELD/IF
        // clauses and may be quoted. The edge target must be the bare table name
        // ("Item"), not the whole filter expression.
        use al_symbols::{FieldSymbol, PropertyValue};

        let index = SymbolIndex::new();

        let item = SymbolEntry {
            kind: ObjectKind::Table,
            id: 27,
            name: "Item".to_string(),
            package: "TestPkg".to_string(),
            fields: vec![FieldSymbol {
                id: 1,
                name: "No.".to_string(),
                type_name: "Code".to_string(),
                properties: vec![],
            }],
            ..Default::default()
        };

        let sales_line = SymbolEntry {
            kind: ObjectKind::Table,
            id: 37,
            name: "Sales Line".to_string(),
            package: "TestPkg".to_string(),
            fields: vec![FieldSymbol {
                id: 2,
                name: "No.".to_string(),
                type_name: "Code".to_string(),
                properties: vec![PropertyValue {
                    name: "TableRelation".to_string(),
                    value: "\"Item\" WHERE(\"Type\" = CONST(Inventory))".to_string(),
                }],
            }],
            ..Default::default()
        };

        index.add_entries(&[item, sales_line]);

        let mut g = InsightGraph::new();
        g.build_from_index(&index);

        // The edge must point at the "item" table node, which only exists if the
        // WHERE clause was correctly stripped from the relation value.
        let sl_idx = g
            .get_node(&NodeKey::Object(
                ObjectKind::Table,
                "sales line".to_string(),
            ))
            .unwrap();
        let item_idx = g
            .get_node(&NodeKey::Object(ObjectKind::Table, "item".to_string()))
            .unwrap();

        let edge = g
            .graph
            .find_edge(sl_idx, item_idx)
            .expect("RelatesTo edge to Item table should exist");
        assert_eq!(*g.graph.edge_weight(edge).unwrap(), InsightEdge::RelatesTo);

        // And there must be no spurious node named after the full filter text.
        assert!(
            g.get_node(&NodeKey::Object(
                ObjectKind::Table,
                "item\" where(\"type\" = const(inventory))".to_string(),
            ))
            .is_none(),
            "filter expression must not leak into a table node key"
        );
    }

    #[test]
    fn calc_formula_adds_a_relates_to_edge() {
        let index = SymbolIndex::new();
        let log = SymbolEntry {
            kind: ObjectKind::Table,
            id: 50001,
            name: "Change Log".to_string(),
            package: "TestPkg".to_string(),
            ..Default::default()
        };
        let line = SymbolEntry {
            kind: ObjectKind::Table,
            id: 50002,
            name: "Line".to_string(),
            package: "TestPkg".to_string(),
            fields: vec![FieldSymbol {
                id: 2,
                name: "Changes".to_string(),
                type_name: "Integer".to_string(),
                properties: vec![PropertyValue {
                    name: "CalcFormula".to_string(),
                    value: "count(\"Change Log\" where(\"Doc\" = field(\"No.\")))".to_string(),
                }],
            }],
            ..Default::default()
        };
        index.add_entries(&[log, line]);
        let mut g = InsightGraph::new();
        g.build_from_index(&index);
        let from = g
            .get_node(&NodeKey::Object(ObjectKind::Table, "line".to_string()))
            .unwrap();
        let to = g
            .get_node(&NodeKey::Object(
                ObjectKind::Table,
                "change log".to_string(),
            ))
            .unwrap();
        let edge = g.graph.find_edge(from, to).expect("CalcFormula edge");
        assert_eq!(*g.graph.edge_weight(edge).unwrap(), InsightEdge::RelatesTo);
    }

    #[test]
    fn triggers_edge_display() {
        assert_eq!(format!("{}", InsightEdge::Triggers), "triggers");
    }

    #[test]
    fn remove_edges_from_clears_outgoing() {
        let mut g = InsightGraph::new();

        let a = g.ensure_node(
            NodeKey::Procedure(ObjectKind::Codeunit, "cu".to_string(), "proc_a".to_string()),
            InsightNode::Procedure {
                object_kind: ObjectKind::Codeunit,
                object_name: "CU".to_string(),
                name: "ProcA".to_string(),
                is_local: false,
            },
        );
        let b = g.ensure_node(
            NodeKey::Procedure(ObjectKind::Codeunit, "cu".to_string(), "proc_b".to_string()),
            InsightNode::Procedure {
                object_kind: ObjectKind::Codeunit,
                object_name: "CU".to_string(),
                name: "ProcB".to_string(),
                is_local: false,
            },
        );

        g.add_edge(a, b, InsightEdge::Calls);
        assert_eq!(g.edge_count(), 1);

        g.remove_edges_from(a);
        assert_eq!(g.edge_count(), 0);
    }

    #[test]
    fn ensure_node_returns_existing() {
        let mut g = InsightGraph::new();
        let key = NodeKey::Object(ObjectKind::Table, "customer".to_string());
        let node = InsightNode::Object {
            kind: ObjectKind::Table,
            id: 18,
            name: "Customer".to_string(),
            package: "Base".to_string(),
        };

        let idx1 = g.ensure_node(key.clone(), node.clone());
        let idx2 = g.ensure_node(key, node);
        assert_eq!(idx1, idx2);
        assert_eq!(g.node_count(), 1);
    }

    fn proc_node(name: &str) -> InsightNode {
        InsightNode::Procedure {
            object_kind: ObjectKind::Codeunit,
            object_name: "CU".to_string(),
            name: name.to_string(),
            is_local: false,
        }
    }

    fn proc_key(name: &str) -> NodeKey {
        NodeKey::Procedure(
            ObjectKind::Codeunit,
            "cu".to_string(),
            name.to_ascii_lowercase(),
        )
    }

    /// petgraph's `remove_edge` swaps the last edge index into the removed
    /// slot, so removing a pre-collected list of >=2 edges deleted the wrong
    /// edge / left edges behind while desyncing `edge_set`. A single-edge test
    /// structurally cannot catch it.
    #[test]
    fn remove_edges_from_clears_every_outgoing_edge() {
        let mut g = InsightGraph::new();
        let a = g.ensure_node(proc_key("a"), proc_node("A"));
        let b = g.ensure_node(proc_key("b"), proc_node("B"));
        let c = g.ensure_node(proc_key("c"), proc_node("C"));
        let d = g.ensure_node(proc_key("d"), proc_node("D"));
        let e = g.ensure_node(proc_key("e"), proc_node("E"));

        g.add_edge(a, b, InsightEdge::Calls);
        g.add_edge(a, c, InsightEdge::Calls);
        g.add_edge(a, d, InsightEdge::Calls);
        // Edges that must survive, including one added *after* a's edges so it
        // occupies the highest EdgeIndex.
        g.add_edge(b, c, InsightEdge::Calls);
        g.add_edge(d, e, InsightEdge::Calls);
        assert_eq!(g.edge_count(), 5);

        g.remove_edges_from(a);

        assert_eq!(g.edge_count(), 2, "only a's outgoing edges may be removed");
        assert!(g.graph.find_edge(b, c).is_some(), "b->c must survive");
        assert!(g.graph.find_edge(d, e).is_some(), "d->e must survive");
        assert!(g.graph.find_edge(a, b).is_none());
        assert!(g.graph.find_edge(a, c).is_none());
        assert!(g.graph.find_edge(a, d).is_none());

        // `edge_set` must stay in sync, otherwise re-adding a removed edge is
        // silently dropped by add_edge's dedup.
        g.add_edge(a, b, InsightEdge::Calls);
        assert_eq!(g.edge_count(), 3, "edge_set desynced: re-add was dropped");
    }

    /// Documented behavior: objects from different packages that share a
    /// (kind, name) each get their own graph node.
    #[test]
    fn ensure_node_gives_each_package_its_own_object_node() {
        let mut g = InsightGraph::new();
        let key = NodeKey::Object(ObjectKind::Table, "customer".to_string());

        let base = g.ensure_node(
            key.clone(),
            InsightNode::Object {
                kind: ObjectKind::Table,
                id: 18,
                name: "Customer".to_string(),
                package: "Base".to_string(),
            },
        );
        let other = g.ensure_node(
            key.clone(),
            InsightNode::Object {
                kind: ObjectKind::Table,
                id: 50100,
                name: "Customer".to_string(),
                package: "OtherApp".to_string(),
            },
        );
        // Re-inserting the first package must reuse its node.
        let base_again = g.ensure_node(
            key.clone(),
            InsightNode::Object {
                kind: ObjectKind::Table,
                id: 18,
                name: "Customer".to_string(),
                package: "Base".to_string(),
            },
        );

        assert_ne!(base, other, "two packages must not share one node");
        assert_eq!(base, base_again);
        assert_eq!(g.node_count(), 2);
        assert_eq!(g.get_nodes(&key).len(), 2);
        assert_eq!(g.get_node_in_package(&key, "OtherApp"), Some(other));
        assert_eq!(g.get_node_in_package(&key, "Base"), Some(base));
    }

    /// AL attributes are case-insensitive; workspace-derived entries preserve
    /// the source casing.
    #[test]
    fn lowercase_attributes_still_classify_events_and_subscribers() {
        let index = SymbolIndex::new();
        index.add_entries(&[
            make_codeunit(
                1,
                "Publisher",
                vec![MethodSymbol {
                    name: "OnAfterPost".to_string(),
                    parameters: Vec::new(),
                    return_type: None,
                    attributes: vec![AttributeSymbol {
                        name: "integrationevent".to_string(),
                        arguments: vec!["false".to_string(), "false".to_string()],
                    }],
                    is_local: false,
                }],
            ),
            make_codeunit(
                2,
                "Subscriber",
                vec![MethodSymbol {
                    name: "Handle".to_string(),
                    parameters: Vec::new(),
                    return_type: None,
                    attributes: vec![AttributeSymbol {
                        name: "eventsubscriber".to_string(),
                        arguments: vec![
                            "ObjectType::Codeunit".to_string(),
                            "Codeunit::\"Publisher\"".to_string(),
                            "'OnAfterPost'".to_string(),
                        ],
                    }],
                    is_local: false,
                }],
            ),
        ]);

        let mut g = InsightGraph::new();
        g.build_from_index(&index);

        let event = g
            .get_node(&NodeKey::Event(
                ObjectKind::Codeunit,
                "publisher".to_string(),
                "onafterpost".to_string(),
            ))
            .expect("lowercase [integrationevent] must produce an Event node");
        let subscriber = g
            .get_node(&NodeKey::Subscriber(
                ObjectKind::Codeunit,
                "subscriber".to_string(),
                "handle".to_string(),
            ))
            .expect("lowercase [eventsubscriber] must produce a Subscriber node");
        assert!(
            g.graph.find_edge(subscriber, event).is_some(),
            "subscriber must be wired to the event"
        );
    }

    #[test]
    fn conditional_table_relation_links_every_branch_table() {
        let index = SymbolIndex::new();
        let mut source = make_table(50100, "Doc Line");
        source.fields = vec![FieldSymbol {
            id: 1,
            name: "No.".to_string(),
            type_name: "Code".to_string(),
            properties: vec![PropertyValue {
                name: "TableRelation".to_string(),
                value: "IF (Type=CONST(Item)) Item.\"No.\" ELSE IF (Type=CONST(Resource)) Resource.\"No.\""
                    .to_string(),
            }],
        }];
        index.add_entries(&[source, make_table(27, "Item"), make_table(156, "Resource")]);

        let mut g = InsightGraph::new();
        g.build_from_index(&index);

        let line = g
            .get_node(&NodeKey::Object(ObjectKind::Table, "doc line".to_string()))
            .unwrap();
        for table in ["item", "resource"] {
            let target = g
                .get_node(&NodeKey::Object(ObjectKind::Table, table.to_string()))
                .unwrap();
            assert!(
                g.graph
                    .edges_connecting(line, target)
                    .any(|e| *e.weight() == InsightEdge::RelatesTo),
                "conditional TableRelation must relate to '{table}'"
            );
        }
    }
}
