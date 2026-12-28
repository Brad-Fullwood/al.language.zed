//! Cancellation of blocking work and requests to the editor.
//!
//! `JoinHandle::abort` drops the task's future at its next await, but a
//! `spawn_blocking` closure that has started runs to the end. A debounced task
//! runs its body through [`cancellable`], and the blocking work it starts
//! through [`spawn_blocking`] sees a flag that is set when that body is
//! dropped. The file walks check the flag between files.
//!
//! A task can also hand a value to the blocking work it starts, through
//! [`holding`]. The MCP server holds its call slot that way, so a cancelled
//! call keeps its slot until its blocking work has returned.

use std::any::Any;
use std::future::Future;
use std::sync::Arc;

use al_project::cancel::{CancelFlag, CancelOnDrop};

/// Finish an outgoing request even if its caller is cancelled. tower-lsp
/// 0.20 keeps the reply sender after dropping the waiting future and panics
/// on the editor's next response. Only the round trip belongs here: acting
/// on its result must remain in the cancellable caller.
pub(super) async fn editor_request<T: Send + 'static>(
    request: impl Future<Output = tower_lsp::jsonrpc::Result<T>> + Send + 'static,
) -> tower_lsp::jsonrpc::Result<T> {
    use futures::FutureExt;

    // Start the request in the caller so cancelling before the first poll
    // cannot leave an unsent edit or navigation queued in a detached task.
    let mut request = Box::pin(request);
    if let Some(result) = request.as_mut().now_or_never() {
        return result;
    }
    // Dropping a JoinHandle detaches the task without aborting it.
    tokio::spawn(request).await.unwrap_or_else(|error| {
        tracing::warn!(%error, "editor request task failed");
        Err(tower_lsp::jsonrpc::Error::internal_error())
    })
}

tokio::task_local! {
    static RUN: CancelFlag;
    static HELD: Arc<dyn Any + Send + Sync>;
}

/// Run `work` with `held` kept alive by every closure it starts through
/// [`spawn_blocking`], until the last of them returns.
pub(crate) async fn holding<F: Future>(held: Arc<dyn Any + Send + Sync>, work: F) -> F::Output {
    HELD.scope(held, work).await
}

/// Run `work` with a cancel flag that is set when this future is dropped.
pub(crate) async fn cancellable<F: Future>(work: F) -> F::Output {
    let flag = CancelFlag::default();
    let _set_on_drop = CancelOnDrop(flag.clone());
    RUN.scope(flag, work).await
}

/// Whether the debounced task this runs in was aborted. False outside one.
pub(crate) fn is_cancelled() -> bool {
    RUN.try_with(CancelFlag::is_set).unwrap_or(false)
}

/// `tokio::task::spawn_blocking` with the calling task's cancel flag set for
/// the closure's thread, and the value of [`holding`] kept until it returns.
pub(crate) fn spawn_blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> tokio::task::JoinHandle<T> {
    let flag = RUN.try_with(CancelFlag::clone).unwrap_or_default();
    let held = HELD.try_with(Arc::clone).ok();
    tokio::task::spawn_blocking(move || {
        #[cfg(test)]
        if let Some(pause) = test_pause::pause_for(held.as_ref()) {
            pause.wait();
        }
        let output = al_project::cancel::run_with(&flag, work);
        drop(held);
        output
    })
}

/// Lets a test stop the blocking work of the MCP calls that hold a permit of
/// one semaphore, so it can look at the slots while that work runs.
#[cfg(test)]
pub(crate) mod test_pause {
    use std::any::Any;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::Duration;

    #[derive(PartialEq, Eq)]
    enum Key {
        /// The semaphore whose permit the work holds.
        Semaphore(usize),
        Workspace(usize),
        /// The daemon method whose offloaded work it is.
        Method(&'static str),
    }

    pub(crate) struct Pause {
        key: Key,
        released: Mutex<bool>,
        wake: Condvar,
        arrived: AtomicUsize,
        /// What the paused work counted, for a test to read.
        noted: AtomicUsize,
    }

    static PAUSES: Mutex<Vec<Arc<Pause>>> = Mutex::new(Vec::new());

    /// Releases the paused work when dropped.
    pub(crate) struct PauseGuard(Arc<Pause>);

    impl PauseGuard {
        /// How many closures have stopped at the pause.
        pub(crate) fn arrived(&self) -> usize {
            self.0.arrived.load(Ordering::SeqCst)
        }

        /// The sum of what the paused closures passed to [`Pause::note`].
        pub(crate) fn noted(&self) -> usize {
            self.0.noted.load(Ordering::SeqCst)
        }
    }

    impl Drop for PauseGuard {
        fn drop(&mut self) {
            PAUSES
                .lock()
                .unwrap()
                .retain(|pause| !Arc::ptr_eq(pause, &self.0));
            *self.0.released.lock().unwrap() = true;
            self.0.wake.notify_all();
        }
    }

    fn register(key: Key) -> PauseGuard {
        let pause = Arc::new(Pause {
            key,
            released: Mutex::new(false),
            wake: Condvar::new(),
            arrived: AtomicUsize::new(0),
            noted: AtomicUsize::new(0),
        });
        PAUSES.lock().unwrap().push(Arc::clone(&pause));
        PauseGuard(pause)
    }

    fn find(key: &Key) -> Option<Arc<Pause>> {
        PAUSES
            .lock()
            .unwrap()
            .iter()
            .find(|pause| pause.key == *key)
            .cloned()
    }

    /// Pause the blocking work started under a permit of `semaphore`.
    pub(crate) fn pause_work_of(semaphore: &Arc<tokio::sync::Semaphore>) -> PauseGuard {
        register(Key::Semaphore(Arc::as_ptr(semaphore) as usize))
    }

    pub(crate) fn pause_workspace(workspace: &Arc<al_workspace::Workspace>) -> PauseGuard {
        register(Key::Workspace(Arc::as_ptr(workspace) as usize))
    }

    pub(crate) fn pause_for_workspace(
        workspace: &Arc<al_workspace::Workspace>,
    ) -> Option<Arc<Pause>> {
        find(&Key::Workspace(Arc::as_ptr(workspace) as usize))
    }

    /// Pause the offloaded work of the daemon `method`. A test that uses it
    /// owns that method name: no other test may offload it meanwhile.
    pub(crate) fn pause_method(method: &'static str) -> PauseGuard {
        register(Key::Method(method))
    }

    pub(crate) fn pause_for_method(method: &'static str) -> Option<Arc<Pause>> {
        find(&Key::Method(method))
    }

    pub(super) fn pause_for(held: Option<&Arc<dyn Any + Send + Sync>>) -> Option<Arc<Pause>> {
        let permit =
            held.and_then(|held| held.downcast_ref::<tokio::sync::OwnedSemaphorePermit>())?;
        find(&Key::Semaphore(Arc::as_ptr(permit.semaphore()) as usize))
    }

    impl Pause {
        /// Add `count` to what the test reads with [`PauseGuard::noted`].
        pub(crate) fn note(&self, count: usize) {
            self.noted.fetch_add(count, Ordering::SeqCst);
        }

        pub(crate) fn wait(&self) {
            self.arrived.fetch_add(1, Ordering::SeqCst);
            let released = self.released.lock().unwrap();
            let _ = self
                .wake
                .wait_timeout_while(released, Duration::from_secs(60), |released| !*released);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// Aborting a debounced task sets the flag its running blocking work
    /// reads. Before the flag the work ran until its own end.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn aborting_the_task_cancels_its_blocking_work() {
        let (started_tx, started) = std::sync::mpsc::channel();
        let (seen_tx, seen) = std::sync::mpsc::channel();
        let task = tokio::spawn(cancellable(async move {
            spawn_blocking(move || {
                let source = tempfile::NamedTempFile::new().unwrap();
                std::fs::write(source.path(), b"too large").unwrap();
                let refusal = al_types::regular_file::read_regular_capped(
                    source.path(),
                    4,
                    "read breakpoint source",
                )
                .unwrap_err();
                assert!(refusal.to_string().contains("read breakpoint source"));
                assert!(!al_project::cancel::cancelled());
                started_tx.send(()).ok();
                let start = Instant::now();
                while !al_project::cancel::cancelled() && start.elapsed() < Duration::from_secs(30)
                {
                    std::thread::sleep(Duration::from_millis(1));
                }
                seen_tx.send(al_project::cancel::cancelled()).ok();
            })
            .await
            .ok();
        }));
        started.recv_timeout(Duration::from_secs(30)).unwrap();
        task.abort();
        let cancelled =
            tokio::task::spawn_blocking(move || seen.recv_timeout(Duration::from_secs(60)))
                .await
                .unwrap()
                .unwrap();
        assert!(cancelled, "the blocking work ran on after the abort");
    }

    #[tokio::test]
    async fn work_outside_a_debounced_task_is_never_cancelled() {
        assert!(!is_cancelled());
        assert!(!spawn_blocking(al_project::cancel::cancelled).await.unwrap());
    }
}
