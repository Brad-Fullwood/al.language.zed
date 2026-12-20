//! Reuse of the last call graph build after edits inside procedure bodies.
//!
//! A full build registers every package symbol, every workspace object and
//! every dependency source object as insight graph nodes, rewrites the
//! workspace entries of the symbol index, and resolves the call edges of the
//! workspace and of the dependency summaries. An edit inside a procedure body
//! changes none of the nodes or entries, only workspace call edges. After
//! such an edit the build keeps the insight graph and the node table of the
//! last full build, adds the workspace edges from the call rows of each file
//! (read again only for the edited files, see `call_rows.rs`), and replays
//! the recorded dependency summary edges.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use al_insight::calls::{SummarizedFile, SummaryEdges, SummaryPass};
use al_insight::graph::InsightGraph;
use al_insight::index::{CallGraph, NodeTable};

use crate::{CallGraphBuildError, DependencyFingerprint, Workspace};

/// What one full build read and made, kept for the builds after it.
struct KeptBuild {
    insight: Arc<InsightGraph>,
    insight_revision: u64,
    dependency_fingerprint: DependencyFingerprint,
    /// `SymbolIndex::generation` after the build wrote the workspace entries.
    symbols_generation: u64,
    /// [`al_insight::calls::workspace_objects_fingerprint`] per file with
    /// objects.
    fingerprints: HashMap<PathBuf, Vec<u8>>,
    nodes: NodeTable,
    high_fanout: Option<Arc<SummaryEdges>>,
    all: Option<Arc<SummaryEdges>>,
}

impl KeptBuild {
    fn matches(&self, insight: &Arc<InsightGraph>, fingerprint: &DependencyFingerprint) -> bool {
        Arc::ptr_eq(&self.insight, insight) && self.dependency_fingerprint == *fingerprint
    }
}

/// The files edited since the last build took the list.
pub(crate) enum EditedFiles {
    Known(HashSet<PathBuf>),
    /// An invalidation that named no files: the next build is a full one.
    Unknown,
}

pub(crate) struct CallGraphReuse {
    kept: Mutex<Option<KeptBuild>>,
    edited: Mutex<EditedFiles>,
    reused_builds: AtomicU64,
    summary_replays: AtomicU64,
    /// Files whose call sites a build or a pass read, across builds. For
    /// tests.
    call_site_files: AtomicU64,
    pub(crate) rows: Mutex<crate::call_rows::CallRowCache>,
}

impl Default for CallGraphReuse {
    fn default() -> Self {
        Self {
            kept: Mutex::new(None),
            edited: Mutex::new(EditedFiles::Unknown),
            reused_builds: AtomicU64::new(0),
            summary_replays: AtomicU64::new(0),
            call_site_files: AtomicU64::new(0),
            rows: Mutex::default(),
        }
    }
}

impl CallGraphReuse {
    pub(crate) fn note_edit(&self, path: &Path) {
        self.note_edits([path]);
    }

    /// Record an entire disk generation under one lock. A build either
    /// observes the complete batch or leaves it for the next revision.
    pub(crate) fn note_edits<'a>(&self, paths: impl IntoIterator<Item = &'a Path>) {
        let mut edited = self.edited.lock().unwrap_or_else(PoisonError::into_inner);
        if let EditedFiles::Known(known) = &mut *edited {
            known.extend(paths.into_iter().map(Path::to_path_buf));
        }
    }

    pub(crate) fn note_unknown_edit(&self) {
        *self.edited.lock().unwrap_or_else(PoisonError::into_inner) = EditedFiles::Unknown;
    }

    /// Drop the kept build, so its graph is freed before the next full build.
    pub(crate) fn forget(&self) {
        *self.kept.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// Tag the kept build with insight revision `to` when it is tagged with
    /// `from`.
    pub(crate) fn advance_kept_revision(&self, from: u64, to: u64) {
        let mut kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(kept) = kept.as_mut().filter(|kept| kept.insight_revision == from) {
            kept.insight_revision = to;
        }
    }

    /// Take the edits for a build. The returned guard puts them back unless
    /// the build keeps them.
    fn take_edits(&self) -> TakenEdits<'_> {
        TakenEdits {
            reuse: self,
            taken: Some(self.take_edited()),
        }
    }

    fn take_edited(&self) -> EditedFiles {
        std::mem::replace(
            &mut *self.edited.lock().unwrap_or_else(PoisonError::into_inner),
            EditedFiles::Known(HashSet::new()),
        )
    }

    /// Put back the edits a failed build took. An unknown set stays unknown,
    /// and the kept build goes, as in an invalidation that names no files.
    fn restore_edited(&self, taken: EditedFiles) {
        match taken {
            EditedFiles::Known(paths) => {
                for path in &paths {
                    self.note_edit(path);
                }
            }
            EditedFiles::Unknown => {
                self.note_unknown_edit();
                self.forget();
            }
        }
    }
}

/// The edits a build took. Dropped without [`TakenEdits::keep`], on every
/// early return and error of the build, it puts them back, so the build after
/// a failed one still checks them.
struct TakenEdits<'a> {
    reuse: &'a CallGraphReuse,
    taken: Option<EditedFiles>,
}

impl TakenEdits<'_> {
    fn edits(&self) -> &EditedFiles {
        self.taken.as_ref().unwrap_or(&EditedFiles::Unknown)
    }

    /// The build succeeded and the edits are its own.
    fn keep(mut self) {
        self.taken = None;
    }
}

impl Drop for TakenEdits<'_> {
    fn drop(&mut self) {
        if let Some(taken) = self.taken.take() {
            self.reuse.restore_edited(taken);
        }
    }
}

/// A call graph and the insight graph it was built from.
pub(crate) type BuiltGraphs = (Arc<InsightGraph>, CallGraph);

impl Workspace {
    /// The graphs after edits that changed no declaration, from the kept
    /// build. `None` when a full build is needed: nothing is kept, the
    /// insight graph was invalidated, the packages or the symbol index
    /// changed, an edited file declares other objects, entries or procedures
    /// than the kept build read, or the workspace edges fail to resolve.
    pub(crate) fn reuse_call_graph(
        &self,
        insight_revision: u64,
        dependency_fingerprint: &DependencyFingerprint,
        dependency_files: &[SummarizedFile<'_>],
    ) -> Option<BuiltGraphs> {
        let taken = self.call_graph_reuse.take_edits();
        let EditedFiles::Known(edited) = taken.edits() else {
            return None;
        };
        let (insight, nodes, high_fanout) = {
            let kept = self
                .call_graph_reuse
                .kept
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let kept = kept.as_ref()?;
            if kept.insight_revision != insight_revision
                || kept.dependency_fingerprint != *dependency_fingerprint
                || kept.symbols_generation != self.symbols.generation()
            {
                return None;
            }
            for path in edited {
                let objects =
                    al_insight::calls::collect_workspace_objects_in(&self.file_index, path).ok()?;
                let now = al_insight::calls::workspace_objects_fingerprint(&objects);
                let before = kept.fingerprints.get(path).map_or_else(
                    || al_insight::calls::workspace_objects_fingerprint(&[]),
                    Clone::clone,
                );
                if now != before {
                    return None;
                }
            }
            (
                Arc::clone(&kept.insight),
                kept.nodes.clone(),
                kept.high_fanout.clone(),
            )
        };

        let mut call_graph = CallGraph::with_node_table(&nodes, &insight);
        let rows = self.workspace_call_rows(&insight).ok()?;
        al_insight::calls::populate_call_edges_from_rows(
            rows.iter().flat_map(|file| file.iter()),
            &mut call_graph,
        )
        .ok()?;
        al_insight::calls::link_interface_implementers(&self.symbols, &insight, &mut call_graph);
        let replayed = high_fanout.as_deref().is_some_and(|recorded| {
            al_insight::calls::replay_summary_pass(recorded, &mut call_graph)
        });
        if replayed {
            self.call_graph_reuse
                .summary_replays
                .fetch_add(1, Ordering::Relaxed);
        } else {
            let recorded = al_insight::calls::run_summary_pass_recorded(
                dependency_files,
                &self.symbols,
                &insight,
                &mut call_graph,
                SummaryPass::HighFanout,
            )
            .ok()?;
            let mut kept = self
                .call_graph_reuse
                .kept
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(kept) = kept
                .as_mut()
                .filter(|kept| kept.matches(&insight, dependency_fingerprint))
            {
                kept.high_fanout = recorded.map(Arc::new);
            }
        }
        self.call_graph_reuse
            .reused_builds
            .fetch_add(1, Ordering::Relaxed);
        taken.keep();
        Some((insight, call_graph))
    }

    /// A full call graph build. The workspace entries are written to the
    /// symbol index before the package nodes are built from it, so the graph
    /// holds the current workspace entries and not the ones of the build
    /// before. What the build read is kept by [`Self::keep_call_graph_build`].
    pub(crate) fn full_call_graph_build(
        &self,
        dependency_files: &[SummarizedFile<'_>],
    ) -> Result<(BuiltGraphs, FullBuildRecord), CallGraphBuildError> {
        // Edits from here on are checked by the next build. A build that
        // fails puts them back, so the build after it still checks them.
        let taken = self.call_graph_reuse.take_edits();
        let objects = al_insight::calls::collect_workspace_objects(&self.file_index)?;
        al_insight::calls::write_workspace_entries(&self.symbols, &objects);
        let symbols_generation = self.symbols.generation();
        let mut fingerprints: HashMap<PathBuf, Vec<u8>> = HashMap::new();
        for file in objects.chunk_by(|a, b| a.path == b.path) {
            fingerprints.insert(
                file[0].path.clone(),
                al_insight::calls::workspace_objects_fingerprint(file),
            );
        }

        let mut graph = InsightGraph::new();
        graph.build_from_index(&self.symbols);
        al_insight::calls::add_workspace_object_nodes(&objects, &mut graph);
        drop(objects);
        al_insight::calls::register_dependency_summary_nodes(dependency_files, &mut graph)?;
        let insight = Arc::new(graph);

        let mut call_graph = CallGraph::build_from_insight(&insight);
        let nodes = call_graph.node_table();
        let rows = self.workspace_call_rows(&insight)?;
        al_insight::calls::populate_call_edges_from_rows(
            rows.iter().flat_map(|file| file.iter()),
            &mut call_graph,
        )?;
        drop(rows);
        al_insight::calls::link_interface_implementers(&self.symbols, &insight, &mut call_graph);
        let high_fanout = al_insight::calls::run_summary_pass_recorded(
            dependency_files,
            &self.symbols,
            &insight,
            &mut call_graph,
            SummaryPass::HighFanout,
        )?;
        taken.keep();
        Ok((
            (insight, call_graph),
            FullBuildRecord {
                symbols_generation,
                fingerprints,
                nodes,
                high_fanout: high_fanout.map(Arc::new),
            },
        ))
    }

    /// Keep what a published full build read, tagged with the insight
    /// revision read before it started.
    pub(crate) fn keep_call_graph_build(
        &self,
        insight: &Arc<InsightGraph>,
        insight_revision: u64,
        dependency_fingerprint: DependencyFingerprint,
        record: FullBuildRecord,
    ) {
        *self
            .call_graph_reuse
            .kept
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(KeptBuild {
            insight: Arc::clone(insight),
            insight_revision,
            dependency_fingerprint,
            symbols_generation: record.symbols_generation,
            fingerprints: record.fingerprints,
            nodes: record.nodes,
            high_fanout: record.high_fanout,
            all: None,
        });
    }

    /// [`al_insight::calls::resolve_all_summary_call_edges`] on a graph of
    /// `insight`, replaying the edges recorded by an earlier call on a graph
    /// of the same insight graph when the nodes they read are in the same
    /// state.
    pub fn resolve_all_summary_call_edges_reusing(
        &self,
        insight: &Arc<InsightGraph>,
        call_graph: &mut CallGraph,
    ) -> Result<(), CallGraphBuildError> {
        let (fingerprint, dependency_sources) = self.get_or_build_dependency_source_generation()?;
        let dependency_files = dependency_sources.files();
        let recorded = {
            let kept = self
                .call_graph_reuse
                .kept
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            kept.as_ref()
                .filter(|kept| {
                    kept.matches(insight, &fingerprint)
                        && kept.symbols_generation == self.symbols.generation()
                })
                .map(|kept| kept.all.clone())
        };
        let Some(recorded) = recorded else {
            // The graph is not the kept one: resolve without recording.
            al_insight::calls::resolve_all_summary_call_edges(
                &dependency_files,
                &self.symbols,
                insight,
                call_graph,
            )?;
            return Ok(());
        };
        if recorded
            .as_deref()
            .is_some_and(|recorded| al_insight::calls::replay_summary_pass(recorded, call_graph))
        {
            self.call_graph_reuse
                .summary_replays
                .fetch_add(1, Ordering::Relaxed);
            return Ok(());
        }
        let recorded = al_insight::calls::run_summary_pass_recorded(
            &dependency_files,
            &self.symbols,
            insight,
            call_graph,
            SummaryPass::All,
        )?;
        let mut kept = self
            .call_graph_reuse
            .kept
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(kept) = kept
            .as_mut()
            .filter(|kept| kept.matches(insight, &fingerprint))
        {
            kept.all = recorded.map(Arc::new);
        }
        Ok(())
    }

    /// How many call graph builds reused the kept build, and how many
    /// dependency summary passes were replayed, since this workspace was
    /// created. For tests.
    #[doc(hidden)]
    pub fn call_graph_reuse_counts(&self) -> (u64, u64) {
        (
            self.call_graph_reuse.reused_builds.load(Ordering::Relaxed),
            self.call_graph_reuse
                .summary_replays
                .load(Ordering::Relaxed),
        )
    }

    /// Count `files` whose call sites a build or a pass read.
    #[doc(hidden)]
    pub fn note_call_site_files(&self, files: usize) {
        self.call_graph_reuse
            .call_site_files
            .fetch_add(files as u64, Ordering::Relaxed);
    }

    /// How many files have had their call sites read, across the call graph
    /// builds and the transaction passes of this workspace. For tests.
    #[doc(hidden)]
    pub fn call_site_files_read(&self) -> u64 {
        self.call_graph_reuse
            .call_site_files
            .load(Ordering::Relaxed)
    }

    /// Bytes held by the recorded dependency summary passes of the kept
    /// build, without allocator overhead. For tests.
    #[doc(hidden)]
    pub fn kept_summary_edges_bytes(&self) -> usize {
        let kept = self
            .call_graph_reuse
            .kept
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        kept.as_ref().map_or(0, |kept| {
            [&kept.high_fanout, &kept.all]
                .into_iter()
                .flatten()
                .map(|recorded| recorded.heap_bytes())
                .sum()
        })
    }
}

/// What [`Workspace::full_call_graph_build`] read, for
/// [`Workspace::keep_call_graph_build`].
pub(crate) struct FullBuildRecord {
    symbols_generation: u64,
    fingerprints: HashMap<PathBuf, Vec<u8>>,
    nodes: NodeTable,
    high_fanout: Option<Arc<SummaryEdges>>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_full_build_keeps_the_edited_paths() {
        let workspace = Workspace::new();
        let real = PathBuf::from("/ws/Real.al");
        let missing = PathBuf::from("/ws/Missing.al");
        workspace
            .file_index
            .add_file(real.clone(), "codeunit 50000 Real {}".to_string());
        // The object of the parsed file, with no parse behind it: collecting
        // the workspace objects fails on it.
        let infos = workspace
            .file_index
            .object_infos
            .get(&real)
            .expect("the parsed file has its object")
            .value()
            .clone();
        workspace
            .file_index
            .object_infos
            .insert(missing.clone(), infos);

        drop(workspace.call_graph_reuse.take_edited());
        workspace.call_graph_reuse.note_edit(&missing);
        assert!(workspace.full_call_graph_build(&[]).is_err());

        let EditedFiles::Known(paths) = workspace.call_graph_reuse.take_edited() else {
            panic!("the failed build left the edits unknown");
        };
        assert!(
            paths.contains(&missing),
            "the failed build dropped {missing:?}"
        );
    }

    /// A full build that fails inside the row walk, after the objects and the
    /// insight graph were built, puts the edits it took back.
    #[test]
    fn a_full_build_that_fails_in_the_row_walk_keeps_the_edited_paths() {
        let workspace = Workspace::new();
        let path = PathBuf::from("/ws/Real.al");
        workspace.file_index.add_file(
            path.clone(),
            "codeunit 50000 Real\n{\n    procedure Run()\n    begin\n    end;\n}".to_string(),
        );
        drop(workspace.call_graph_reuse.take_edited());
        workspace.call_graph_reuse.note_edit(&path);

        crate::call_rows::FAIL_ROW_WALK.set(true);
        let built = workspace.full_call_graph_build(&[]);
        crate::call_rows::FAIL_ROW_WALK.set(false);
        assert!(
            matches!(
                built,
                Err(CallGraphBuildError::SourceGraph(
                    al_insight::calls::SourceGraphError::MissingCachedParse { .. }
                ))
            ),
            "the build fails in the row walk"
        );

        let EditedFiles::Known(paths) = workspace.call_graph_reuse.take_edited() else {
            panic!("the failed build left the edits unknown");
        };
        assert!(paths.contains(&path), "the failed build dropped {path:?}");
    }

    /// A reuse that finds no kept build gives the edits back, so the full
    /// build after it still sees them.
    #[test]
    fn a_reuse_that_falls_back_keeps_the_edited_paths() {
        let workspace = Workspace::new();
        let path = PathBuf::from("/ws/Real.al");
        drop(workspace.call_graph_reuse.take_edited());
        workspace.call_graph_reuse.note_edit(&path);

        assert!(workspace.reuse_call_graph(0, &Vec::new(), &[]).is_none());

        let EditedFiles::Known(paths) = workspace.call_graph_reuse.take_edited() else {
            panic!("the reuse left the edits unknown");
        };
        assert!(paths.contains(&path), "the reuse dropped {path:?}");
    }
}
