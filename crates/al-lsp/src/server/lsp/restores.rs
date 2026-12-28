//! A close removes the buffer before its saved source can be read. Track
//! that interval separately from the generation lock so a slow disk cannot
//! stop didChange, didOpen or a second close of the same URI.

use std::{collections::HashMap, sync::Arc, time::Duration};

use super::{content_modified_error, watch, AlServer, Result, Url};

#[derive(Default)]
pub(super) struct Restores(watch::Sender<HashMap<Url, Arc<()>>>);

pub(super) struct Restore<'a> {
    restores: &'a Restores,
    uri: Url,
    id: Arc<()>,
}

impl Restores {
    pub(super) fn begin(&self, uri: &Url) -> Restore<'_> {
        let id = Arc::new(());
        self.0.send_modify(|active| {
            active.insert(uri.clone(), id.clone());
        });
        Restore {
            restores: self,
            uri: uri.clone(),
            id,
        }
    }

    pub(super) fn supersede(&self, uri: &Url) -> bool {
        self.0
            .send_if_modified(|active| active.remove(uri).is_some())
    }
}

impl Restore<'_> {
    pub(super) fn is_current(&self) -> bool {
        self.restores
            .0
            .borrow()
            .get(&self.uri)
            .is_some_and(|id| Arc::ptr_eq(id, &self.id))
    }
}

impl Drop for Restore<'_> {
    fn drop(&mut self) {
        // Dropping a superseded read must not wake readers of a newer close.
        self.restores.0.send_if_modified(|active| {
            if active
                .get(&self.uri)
                .is_some_and(|id| Arc::ptr_eq(id, &self.id))
            {
                active.remove(&self.uri);
                return true;
            }
            false
        });
    }
}

impl AlServer {
    /// A code action runs off the generation lock. Keep the check of a
    /// target's exact buffer or index entry atomic with respect to closing it.
    pub(crate) fn with_restored_target(&self, uri: &Url, check: impl FnOnce() -> bool) -> bool {
        let active = self.restores.0.borrow();
        !active.contains_key(uri) && check()
    }

    /// Cross-file positions need both an initialized index and the disk
    /// coordinates of tabs the editor has already closed. The read guard
    /// serializes the observation of an empty set with the next close.
    pub(super) async fn await_indexed(
        &self,
        uri: Option<&Url>,
    ) -> Result<tokio::sync::RwLockReadGuard<'_, ()>> {
        let mut generation = self.await_ready().await?;
        if self.restores.0.borrow().is_empty() {
            return Ok(generation);
        }
        let source = uri.and_then(|uri| self.workspace.documents.get_text_arc(uri));
        let mut changes = self.restores.0.subscribe();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            drop(generation);
            // Never hold a generation guard while the restore needs a writer.
            // A stalled share must not occupy all LSP request slots forever.
            match tokio::time::timeout_at(deadline, changes.wait_for(HashMap::is_empty)).await {
                Ok(Ok(_)) => {}
                _ => return Err(content_modified_error()),
            }
            generation = self.workspace.generation_lock.read().await;
            if self.restores.0.borrow().is_empty() {
                break;
            }
        }
        if let (Some(uri), Some(source)) = (uri, source) {
            if self
                .workspace
                .documents
                .get_text_arc(uri)
                .is_none_or(|now| !Arc::ptr_eq(&source, &now))
            {
                return Err(content_modified_error());
            }
        }
        Ok(generation)
    }
}
