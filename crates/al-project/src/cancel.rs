//! A flag that stops blocking work whose requester went away.
//!
//! A debounced editor pass runs its file walks on the blocking pool. When a
//! newer edit aborts the pass, the walk would otherwise run to the end for a
//! result nobody reads. The caller sets a [`CancelFlag`] for the thread with
//! [`run_with`], and the walks call [`cancelled`] between files.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// Set once the work it was handed to is no longer wanted.
#[derive(Clone, Default, Debug)]
pub struct CancelFlag(Arc<AtomicBool>);

impl CancelFlag {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    #[must_use]
    pub fn is_set(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }

    /// Whether `other` is a clone of this flag.
    #[must_use]
    pub fn same(&self, other: &CancelFlag) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

/// Sets its flag when dropped, as an aborted task drops its future.
#[derive(Debug)]
pub struct CancelOnDrop(pub CancelFlag);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

thread_local! {
    static CURRENT: RefCell<Option<CancelFlag>> = const { RefCell::new(None) };
}

/// Run `work` with `flag` as this thread's cancel flag.
pub fn run_with<T>(flag: &CancelFlag, work: impl FnOnce() -> T) -> T {
    struct Restore(Option<CancelFlag>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let previous = self.0.take();
            CURRENT.with(|current| *current.borrow_mut() = previous);
        }
    }
    let previous = CURRENT.with(|current| current.borrow_mut().replace(flag.clone()));
    let _restore = Restore(previous);
    work()
}

/// Whether the work running on this thread was cancelled. False outside
/// [`run_with`].
#[must_use]
pub fn cancelled() -> bool {
    CURRENT.with(|current| current.borrow().as_ref().is_some_and(CancelFlag::is_set))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_flag_applies_inside_run_with_only() {
        let flag = CancelFlag::default();
        flag.cancel();
        assert!(run_with(&flag, cancelled));
        assert!(!cancelled());
        let other = CancelFlag::default();
        run_with(&other, || {
            assert!(run_with(&flag, cancelled));
            assert!(!cancelled(), "the outer flag is back after the inner run");
        });
    }

    #[test]
    fn dropping_the_guard_sets_the_flag() {
        let flag = CancelFlag::default();
        drop(CancelOnDrop(flag.clone()));
        assert!(flag.is_set());
    }
}
