// makiwm: stripped of calloop deadline timers and Wayland client notifications. Transactions
// still track completion (completed when the last clone drops) so that layout code that hands out
// blockers behaves identically; the daemon may poll `TransactionBlocker::is_released()`.
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

/// Transaction between windows.
#[derive(Debug, Clone)]
pub struct Transaction {
    inner: Arc<Inner>,
}

/// Blocker for a [`Transaction`].
#[derive(Debug)]
pub struct TransactionBlocker(Weak<Inner>);

#[derive(Debug)]
struct Inner {
    /// Whether the transaction is completed.
    completed: AtomicBool,
}

impl Transaction {
    /// Creates a new transaction.
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Inner {
                completed: AtomicBool::new(false),
            }),
        }
    }

    /// Gets a blocker for this transaction.
    pub fn blocker(&self) -> TransactionBlocker {
        TransactionBlocker(Arc::downgrade(&self.inner))
    }

    /// Returns whether this transaction has already completed.
    pub fn is_completed(&self) -> bool {
        self.inner.completed.load(Ordering::Relaxed)
    }

    /// Returns whether this is the last instance of this transaction.
    pub fn is_last(&self) -> bool {
        Arc::strong_count(&self.inner) == 1
    }

    // makiwm: explicit completion, replacing the calloop deadline timer.
    pub fn complete(&self) {
        self.inner.completed.store(true, Ordering::Relaxed);
    }
}

impl Drop for Transaction {
    fn drop(&mut self) {
        if self.is_last() {
            self.inner.completed.store(true, Ordering::Relaxed);
        }
    }
}

impl TransactionBlocker {
    pub fn completed() -> Self {
        Self(Weak::new())
    }

    // makiwm: replaces smithay's Blocker::state().
    pub fn is_released(&self) -> bool {
        self.0
            .upgrade()
            .is_none_or(|x| x.completed.load(Ordering::Relaxed))
    }
}
