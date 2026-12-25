//! Another connection on a library's database, held in a write transaction.

use std::path::Path;
use std::time::Duration;

use super::Scratch;

/// Another connection that holds a library's database write lock until it is released or
/// dropped, as the Python worker's reindex does while its transaction lasts.
pub struct WriteLock {
    release: Option<std::sync::mpsc::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl WriteLock {
    /// Returns once the lock is held. `root` must be a library of `scratch`.
    pub fn take(scratch: &Scratch, root: &Path) -> WriteLock {
        super::assert_library_is_scratch(scratch, root);
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let root = root.to_path_buf();
        let thread = std::thread::spawn(move || {
            let log = super::capture_log().0;
            arbor_core::db::with_connection(&root, &log, |conn| {
                let io = |e: rusqlite::Error| arbor_core::ApiError::io(e.to_string());
                conn.execute_batch("BEGIN IMMEDIATE").map_err(io)?;
                held_tx.send(()).unwrap();
                // Released by the test, or when the test fails and drops its end.
                let _ = release_rx.recv_timeout(Duration::from_secs(60));
                conn.execute_batch("COMMIT").map_err(io)
            })
            .unwrap();
        });
        held_rx.recv_timeout(Duration::from_secs(30)).unwrap();
        WriteLock {
            release: Some(release_tx),
            thread: Some(thread),
        }
    }

    /// Lets the lock go and waits until it has.
    pub fn release(self) {}
}

impl Drop for WriteLock {
    fn drop(&mut self) {
        drop(self.release.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
