//! How many children the bridge's threads are running, so a quit can wait until they are gone.
//!
//! A child is killed and waited for by the thread that started it, a moment after the quit token
//! is cancelled. An app that exits in that moment would leave the child running.

use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// The count, shared by every thread that runs a child for one bridge.
#[derive(Default)]
pub struct Children {
    running: Mutex<usize>,
    ended: Condvar,
}

/// One counted child, taken off the count when dropped.
pub struct Counted<'a>(&'a Children);

impl Children {
    fn lock(&self) -> MutexGuard<'_, usize> {
        self.running.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Counts a child. Take it before the quit token is looked at and drop it once the child has
    /// been waited for: then a child [`Children::wait_none`] doesn't see never starts.
    pub fn count(&self) -> Counted<'_> {
        *self.lock() += 1;
        Counted(self)
    }

    /// Waits until none is running, for at most `limit`. With none running it returns at once.
    pub fn wait_none(&self, limit: Duration) {
        let end = Instant::now() + limit;
        let mut running = self.lock();
        while *running > 0 {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            running = self
                .ended
                .wait_timeout(running, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}

impl Drop for Counted<'_> {
    fn drop(&mut self) {
        *self.0.lock() -= 1;
        self.0.ended.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wait_none_waits_for_the_last_child_and_at_most_its_limit() {
        let children = Children::default();
        let begun = Instant::now();
        children.wait_none(Duration::from_secs(5));
        assert!(begun.elapsed() < Duration::from_secs(1), "none: no wait");

        let first = children.count();
        let second = children.count();
        let begun = Instant::now();
        children.wait_none(Duration::from_millis(200));
        let waited = begun.elapsed();
        assert!(
            waited >= Duration::from_millis(200) && waited < Duration::from_secs(2),
            "{waited:?}"
        );

        drop(first);
        std::thread::scope(|scope| {
            scope.spawn(move || {
                std::thread::sleep(Duration::from_millis(100));
                drop(second);
            });
            let begun = Instant::now();
            children.wait_none(Duration::from_secs(10));
            let waited = begun.elapsed();
            assert!(
                waited >= Duration::from_millis(50) && waited < Duration::from_secs(5),
                "{waited:?}"
            );
        });
    }
}
