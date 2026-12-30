//! A mutex that counts the changes made to what it holds, so a poller can tell
//! "nothing happened" without copying the value and comparing it.

use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LockResult, Mutex, MutexGuard, PoisonError};

/// Used like a [`Mutex`]. Every mutable use of the value counts as a change,
/// so no writer has to report one, and none can forget to. A use that changed
/// nothing in the end counts too: the count can say "changed" too often, never
/// too seldom.
pub(crate) struct Counted<T> {
    value: Mutex<T>,
    changes: AtomicU64,
}

impl<T> Counted<T> {
    pub(crate) fn new(value: T) -> Self {
        Self {
            value: Mutex::new(value),
            changes: AtomicU64::new(0),
        }
    }

    pub(crate) fn lock(&self) -> LockResult<CountedGuard<'_, T>> {
        let guard = |value| CountedGuard {
            value,
            changes: &self.changes,
        };
        match self.value.lock() {
            Ok(value) => Ok(guard(value)),
            Err(poisoned) => Err(PoisonError::new(guard(poisoned.into_inner()))),
        }
    }

    /// The changes so far. It belongs to a value read under the same lock.
    pub(crate) fn changes(&self) -> u64 {
        self.changes.load(Ordering::SeqCst)
    }
}

pub(crate) struct CountedGuard<'a, T> {
    value: MutexGuard<'a, T>,
    changes: &'a AtomicU64,
}

impl<T> Deref for CountedGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.value
    }
}

impl<T> DerefMut for CountedGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        self.changes.fetch_add(1, Ordering::SeqCst);
        &mut self.value
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_write_counts_and_a_read_does_not() {
        let cell = Counted::new(vec![1]);
        assert_eq!(cell.lock().unwrap().len(), 1);
        assert_eq!(cell.changes(), 0);
        cell.lock().unwrap().push(2);
        assert_eq!(cell.changes(), 1);
        let mut held = cell.lock().unwrap();
        held[0] = 3;
        held[1] = 4;
        assert_eq!(cell.changes(), 3);
    }
}
