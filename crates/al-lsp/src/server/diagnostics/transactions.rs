//! Keep verified transaction warnings on the correct open-buffer sites until
//! the next call graph pass. Edits only change ranges or flag a replacement.
//! Syntax checks and relocation use the parsed overlay on a worker.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use tower_lsp::lsp_types::{
    Diagnostic, NumberOrString, Position, Range, TextDocumentContentChangeEvent, Url,
};
use tree_sitter::{Node, Tree};

/// Local evidence for a verified warning. Only the quiet-time graph pass
/// can prove reachability, but a removed call or write disproves its old site.
#[derive(Debug, PartialEq, Eq, Hash)]
enum TransactionEvidence {
    Commit(Option<String>),
    SubscriberCommit(Vec<String>),
    Write(String, bool),
    TryFunction,
}

/// A call in a different object, overload or field trigger must not inherit
/// the previous routine's warning just because it spells the same thing.
#[derive(Debug, PartialEq, Eq, Hash)]
struct TransactionRoutine {
    owners: Vec<Vec<String>>,
    name: Arc<str>,
    parameters: Vec<String>,
    trigger: bool,
}

// A section (field, action, control) has no separate name field in the
// grammar. Compare its header tokens, preserving quoted names and literals.
// The same comparison handles whitespace and comments in parameter lists.
fn header_tokens(node: Node<'_>, source: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    al_syntax::traversal::walk_with_ancestors(node, |child, _| {
        if child.is_extra() || child.kind() == "object_body" {
            return false;
        }
        if child.child_count() != 0 {
            return true;
        }
        let text = &source[child.byte_range()];
        tokens.push(match child.kind() {
            "string" | "verbatim_string" => text.to_owned(),
            "quoted_identifier" => al_syntax::identifier_key(
                &al_syntax::clean_identifier_text(text).unwrap_or_default(),
            ),
            _ => al_syntax::identifier_key(text),
        });
        false
    });
    tokens
}

impl TransactionRoutine {
    fn new(procedure: Node<'_>, name: &str, source: &str) -> Self {
        let owners = std::iter::successors(procedure.parent(), |node| node.parent())
            .filter(|node| matches!(node.kind(), "object_declaration" | "object_section"))
            .map(|node| header_tokens(node, source))
            .collect();
        Self {
            owners,
            name: al_syntax::identifier_key(name).into(),
            parameters: procedure
                .child_by_field_name("parameters")
                .map(|node| header_tokens(node, source))
                .unwrap_or_default(),
            trigger: procedure.kind() == "trigger_declaration",
        }
    }
}

#[derive(Debug, PartialEq, Eq, Hash)]
pub(super) struct TransactionAnchor {
    routine: Arc<TransactionRoutine>,
    evidence: TransactionEvidence,
}

type TransactionAnchors = BTreeMap<(Position, Position), TransactionAnchor>;

pub(super) enum TransactionLookup {
    Positions(Vec<Position>),
    Names(HashSet<Arc<str>>),
}

impl TransactionLookup {
    pub(super) fn positions(diagnostics: &[Diagnostic]) -> Self {
        Self::Positions(diagnostics.iter().map(|d| d.range.start).collect())
    }

    fn procedures<'tree>(self, tree: &'tree Tree, source: &str) -> Vec<Node<'tree>> {
        let is_routine =
            |node: Node<'_>| matches!(node.kind(), "procedure_declaration" | "trigger_declaration");
        let mut procedures = Vec::new();
        match self {
            Self::Positions(positions) => {
                let lines = al_syntax::SourceLines::new(source.as_bytes());
                let mut seen = HashSet::new();
                for position in positions {
                    let pos = al_syntax::types::SyntaxPosition {
                        line: position.line,
                        character: position.character,
                    };
                    if let Some(procedure) = lines
                        .node_at_position(tree, pos)
                        .and_then(|node| al_syntax::find_ancestor(node, is_routine))
                        .filter(|procedure| seen.insert(procedure.id()))
                    {
                        procedures.push(procedure);
                    }
                }
            }
            Self::Names(names) => {
                // Skip unrelated bodies, including their entire statement trees.
                al_syntax::traversal::walk_with_ancestors(tree.root_node(), |node, _| {
                    if !is_routine(node) {
                        return true;
                    }
                    if node
                        .child_by_field_name("name")
                        .and_then(|name| al_syntax::node_text_clean(name, source.as_bytes()))
                        .is_some_and(|name| {
                            names.contains(al_syntax::identifier_key(&name).as_str())
                        })
                    {
                        procedures.push(node);
                    }
                    false
                });
            }
        }
        procedures
    }
}

#[derive(Debug, Default)]
pub(crate) struct CachedTransactions {
    pub(crate) diagnostics: Vec<Diagnostic>,
    anchors: Option<TransactionAnchors>,
    verified_buffer: std::sync::Weak<String>,
    needs_relocation: bool,
}

pub(super) fn is_transaction(d: &Diagnostic) -> bool {
    use al_analysis::queries::transaction_lint::{
        COMMIT_AFTER_DATABASE_CHANGE, DATABASE_WRITE_IN_TRY_STACK,
    };
    matches!(&d.code, Some(NumberOrString::String(code)) if matches!(code.as_str(), COMMIT_AFTER_DATABASE_CHANGE | DATABASE_WRITE_IN_TRY_STACK))
}

fn advance(mut pos: Position, text: &str) -> Position {
    for ch in text.chars() {
        if ch == '\n' {
            pos.line += 1;
            pos.character = 0;
        } else {
            pos.character += ch.len_utf16() as u32;
        }
    }
    pos
}

impl CachedTransactions {
    pub(super) fn verified(
        text: &Arc<String>,
        diagnostics: Vec<Diagnostic>,
        anchors: Option<TransactionAnchors>,
    ) -> Self {
        Self {
            diagnostics,
            anchors,
            verified_buffer: Arc::downgrade(text),
            needs_relocation: false,
        }
    }

    pub(super) fn visible(&self) -> Option<&[Diagnostic]> {
        (!self.needs_relocation).then_some(&self.diagnostics)
    }

    pub(super) fn lookup(&self) -> TransactionLookup {
        if self.needs_relocation {
            TransactionLookup::Names(
                self.anchors
                    .iter()
                    .flat_map(|anchors| anchors.values())
                    .map(|a| Arc::clone(&a.routine.name))
                    .collect(),
            )
        } else {
            TransactionLookup::positions(&self.diagnostics)
        }
    }

    // Each incremental range is relative to the preceding change in the batch.
    pub(crate) fn remap(&mut self, changes: &[TextDocumentContentChangeEvent]) {
        if self.diagnostics.is_empty() || self.needs_relocation {
            return;
        }
        for change in changes {
            if self.diagnostics.is_empty() {
                break;
            }
            // A replacement can contain several unrelated edits. Even a
            // single-line range can cover a whole file. Match affected
            // sites in the final overlay outside the generation write lock.
            let Some(range) = change.range else {
                self.needs_relocation = true;
                return;
            };
            if range.start < range.end
                && (changes.len() > 1 || !change.text.is_empty())
                && self
                    .diagnostics
                    .iter()
                    .any(|d| d.range.start < range.end && d.range.end > range.start)
            {
                self.needs_relocation = true;
                return;
            }
            self.remap_range(range, advance(range.start, &change.text));
        }
    }

    fn remap_range(&mut self, range: Range, end: Position) {
        let shift = |pos: Position| {
            Position::new(
                end.line + (pos.line - range.end.line),
                if pos.line == range.end.line {
                    end.character + (pos.character - range.end.character)
                } else {
                    pos.character
                },
            )
        };
        let mut old = self.anchors.take();
        let mut moved = TransactionAnchors::new();
        self.diagnostics.retain_mut(|d| {
            let key = (d.range.start, d.range.end);
            if d.range.start >= range.end {
                d.range = Range::new(shift(d.range.start), shift(d.range.end));
            } else if d.range.end > range.start {
                return false;
            }
            if let Some(anchor) = old.as_mut().and_then(|map| map.remove(&key)) {
                moved.insert((d.range.start, d.range.end), anchor);
            }
            true
        });
        self.anchors = old.map(|_| moved);
    }

    pub(super) fn retain_supported(&mut self, text: &Arc<String>, current: TransactionAnchors) {
        if !self.needs_relocation && self.verified_buffer.ptr_eq(&Arc::downgrade(text)) {
            return;
        }
        if std::mem::take(&mut self.needs_relocation) {
            // Group identical effects in source order. Each current site can
            // support at most one finding, even after deleting a duplicate.
            let mut available = HashMap::<_, Vec<_>>::new();
            for (range, anchor) in current.iter().rev() {
                available.entry(anchor).or_default().push(*range);
            }
            let old = self.anchors.take().unwrap_or_default();
            self.diagnostics.retain_mut(|d| {
                let Some(anchor) = old.get(&(d.range.start, d.range.end)) else {
                    return false;
                };
                let Some((start, end)) = available.get_mut(anchor).and_then(Vec::pop) else {
                    return false;
                };
                d.range = Range::new(start, end);
                true
            });
            self.diagnostics.sort_by_key(|d| d.range.start);
            self.anchors = Some(current);
            return;
        }
        let Some(previous) = &self.anchors else {
            return;
        };
        self.diagnostics.retain(|d| {
            previous
                .get(&(d.range.start, d.range.end))
                .is_none_or(|anchor| current.get(&(d.range.start, d.range.end)) == Some(anchor))
        });
    }
}

/// Reuse the transaction lint collector on the open overlay only. Never
/// request the workspace call graph or read a saved file on the edit path.
pub(super) async fn transaction_anchors(
    workspace: &al_workspace::Workspace,
    uri: &Url,
    text: &Arc<String>,
    lookup: TransactionLookup,
) -> Option<TransactionAnchors> {
    match &lookup {
        TransactionLookup::Positions(p) if p.is_empty() => return None,
        TransactionLookup::Names(n) if n.is_empty() => return Some(TransactionAnchors::new()),
        _ => {}
    }
    let (source, tree) = workspace.documents.get_cached_parse(uri)?;
    if !Arc::ptr_eq(&source, text) {
        return None;
    }
    crate::server::cancel::spawn_blocking(move || {
        let range = |r: al_insight::calls::SourceRange| {
            (
                Position::new(r.start_line, r.start_character),
                Position::new(r.end_line, r.end_character),
            )
        };
        let mut anchors = TransactionAnchors::new();
        let mut overloads = HashMap::new();
        for procedure in lookup.procedures(&tree, &source) {
            let Some(mut sites) =
                al_insight::calls::procedure_effect_sites(procedure, &tree, &source)
            else {
                continue;
            };
            if !sites.commits.is_empty() {
                use al_analysis::queries::transaction_lint::CommitOverloads;
                let scope =
                    al_syntax::find_ancestor(procedure, |n| n.kind() == "object_declaration")
                        .unwrap_or(tree.root_node());
                overloads
                    .entry(scope.id())
                    .or_insert_with(|| CommitOverloads::in_object(scope, &source))
                    .retain_builtin(scope, &mut sites);
            }
            let is_try = sites
                .attributes
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case("TryFunction"));
            let routine = Arc::new(TransactionRoutine::new(procedure, &sites.name, &source));
            let mut insert = |site, evidence| {
                anchors.insert(
                    range(site),
                    TransactionAnchor {
                        routine: Arc::clone(&routine),
                        evidence,
                    },
                );
            };
            if is_try {
                insert(sites.declaration_range, TransactionEvidence::TryFunction);
            }
            let subscriber = sites
                .attributes
                .iter()
                .find(|(name, _)| {
                    name.eq_ignore_ascii_case(al_insight::attr_names::EVENT_SUBSCRIBER)
                })
                .map(|(_, raw)| {
                    // Malformed source can place the attribute beside the
                    // declaration. Keep exact raw evidence in that case.
                    al_insight::calls::procedure_attribute_nodes(procedure, source.as_bytes())
                        .find(|(name, _)| {
                            name.eq_ignore_ascii_case(al_insight::attr_names::EVENT_SUBSCRIBER)
                        })
                        .map(|(_, attr)| header_tokens(attr, &source))
                        .unwrap_or_else(|| vec![raw.clone()])
                });
            for commit in &sites.commits {
                let prior = sites
                    .writes
                    .first()
                    .filter(|w| w.byte_start < commit.byte_start);
                // An earlier local write is sufficient on its own. Otherwise
                // a changed subscription needs a fresh publisher resolution.
                let evidence = match (prior, &subscriber) {
                    (Some(write), _) => {
                        TransactionEvidence::Commit(Some(al_syntax::identifier_key(&write.label)))
                    }
                    (None, Some(attr)) => TransactionEvidence::SubscriberCommit(attr.clone()),
                    _ => TransactionEvidence::Commit(None),
                };
                insert(commit.range, evidence);
            }
            for write in sites.writes {
                insert(
                    write.range,
                    TransactionEvidence::Write(al_syntax::identifier_key(&write.label), is_try),
                );
            }
        }
        anchors
    })
    .await
    .ok()
}
