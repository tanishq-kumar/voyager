//! Cooperative cancellation primitives for queries, streams, and transactions.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::watch;

/// Cooperative, thread-safe handle for cancelling an in-flight query or stream.
///
/// Cloning a `CancelHandle` returns a linked handle backed by the same shared signal.
/// Calling [`CancelHandle::cancel`] is non-blocking and safe from synchronous threads,
/// async tasks, and drop handlers.
#[derive(Clone, Debug)]
pub struct CancelHandle {
    inner: Arc<CancelInner>,
}

#[derive(Debug)]
struct CancelInner {
    cancelled: AtomicBool,
    tx: watch::Sender<bool>,
}

impl Default for CancelHandle {
    fn default() -> Self {
        Self::new()
    }
}

impl CancelHandle {
    /// Creates an uncancelled [`CancelHandle`].
    pub fn new() -> Self {
        let (tx, _rx) = watch::channel(false);
        Self {
            inner: Arc::new(CancelInner {
                cancelled: AtomicBool::new(false),
                tx,
            }),
        }
    }

    /// Signals cancellation and wakes any tasks waiting in [`CancelHandle::cancelled`].
    ///
    /// Returns `true` if this call transitioned the handle from uncancelled to cancelled.
    pub fn cancel(&self) -> bool {
        let already = self.inner.cancelled.swap(true, Ordering::AcqRel);
        if !already {
            let _ = self.inner.tx.send(true);
            true
        } else {
            false
        }
    }

    /// Returns `true` once [`CancelHandle::cancel`] has been called.
    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::Acquire)
    }

    /// Completes once [`CancelHandle::cancel`] has been triggered on this handle or a clone.
    pub async fn cancelled(&self) {
        if self.is_cancelled() {
            return;
        }
        let mut rx = self.inner.tx.subscribe();
        if *rx.borrow_and_update() || self.is_cancelled() {
            return;
        }
        while rx.changed().await.is_ok() {
            if *rx.borrow() || self.is_cancelled() {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::CancelHandle;

    #[tokio::test]
    async fn cancel_wakes_waiter_even_when_triggered_before_await() {
        let handle = CancelHandle::new();
        assert!(!handle.is_cancelled());
        assert!(handle.cancel());
        assert!(!handle.cancel());
        assert!(handle.is_cancelled());
        tokio::time::timeout(std::time::Duration::from_millis(200), handle.cancelled())
            .await
            .expect("already-cancelled handle resolves immediately");
    }

    #[tokio::test]
    async fn cancel_on_clone_wakes_concurrent_waiter() {
        let handle = CancelHandle::new();
        let trigger = handle.clone();
        let waiter = tokio::spawn(async move {
            handle.cancelled().await;
        });
        tokio::task::yield_now().await;
        assert!(trigger.cancel());
        tokio::time::timeout(std::time::Duration::from_millis(500), waiter)
            .await
            .expect("waiter woke promptly")
            .expect("waiter task succeeded");
    }
}
