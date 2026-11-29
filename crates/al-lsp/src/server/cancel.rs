//! Stops the blocking work of a debounced pass that a newer edit aborted.
//!
//! `JoinHandle::abort` drops the task's future at its next await, but a
//! `spawn_blocking` closure that has started runs to the end. A debounced task
//! runs its body through [`cancellable`], and the blocking work it starts
//! through [`spawn_blocking`] sees a flag that is set when that body is
//! dropped. The file walks check the flag between files.

use std::future::Future;

use al_project::cancel::{CancelFlag, CancelOnDrop};

tokio::task_local! {
    static RUN: CancelFlag;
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
/// the closure's thread.
pub(crate) fn spawn_blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> tokio::task::JoinHandle<T> {
    let flag = RUN.try_with(CancelFlag::clone).unwrap_or_default();
    tokio::task::spawn_blocking(move || al_project::cancel::run_with(&flag, work))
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
