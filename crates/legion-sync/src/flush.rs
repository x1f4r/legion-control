//! Whether a write waits for the disk.
//!
//! [`RealFs`](crate::RealFs) and [`RedbIndexStore`](crate::RedbIndexStore) owe a flush after every
//! step a power cut must not undo. That flush is almost all of what a sync costs on a slow disk
//! (about 20 ms each on a hosted Windows runner), and a test that never cuts the power cannot see
//! it: a killed process leaves the page cache behind. The `testing` feature lets such a test skip
//! it. Without the feature there is one variant and nothing to choose.

use std::fs::File;
use std::io;

/// What an open folder or index does with the flush it owes, settled when it is opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Flush {
    /// Wait until the disk has it. The only variant outside tests.
    Disk,
    /// Leave it to the page cache.
    #[cfg(feature = "testing")]
    Skip,
}

impl Flush {
    /// What something opened here and now should do.
    pub(crate) fn here() -> Self {
        #[cfg(feature = "testing")]
        if testing::skipping() {
            return Self::Skip;
        }
        Self::Disk
    }

    /// Whether the disk is to be waited for.
    pub(crate) fn waits(self) -> bool {
        self == Self::Disk
    }

    /// Flushes `file`'s bytes and metadata.
    pub(crate) fn file(self, file: &File) -> io::Result<()> {
        if self.waits() {
            file.sync_all()
        } else {
            Ok(())
        }
    }
}

/// Test-only control over disk flushes. Never compiled into a shipped build.
#[cfg(feature = "testing")]
pub mod testing {
    use std::cell::Cell;
    use std::marker::PhantomData;

    thread_local! {
        static SKIPS: Cell<usize> = const { Cell::new(0) };
    }

    pub(super) fn skipping() -> bool {
        SKIPS.with(Cell::get) > 0
    }

    /// While it lives, folders and indexes opened on this thread do not wait for the disk.
    ///
    /// Holding a guard rather than setting a flag keeps one test's choice out of the next, also
    /// when the harness runs them on the same thread.
    #[must_use = "flushes are skipped only while the guard lives"]
    #[derive(Debug)]
    pub struct SkipDiskFlushes {
        // Counted per thread, so it must be dropped on the thread that made it.
        not_send: PhantomData<*const ()>,
    }

    /// Stops folders and indexes opened on this thread from waiting for the disk.
    pub fn skip_disk_flushes() -> SkipDiskFlushes {
        SKIPS.with(|n| n.set(n.get() + 1));
        SkipDiskFlushes {
            not_send: PhantomData,
        }
    }

    impl Drop for SkipDiskFlushes {
        fn drop(&mut self) {
            SKIPS.with(|n| n.set(n.get() - 1));
        }
    }
}

#[cfg(all(test, feature = "testing"))]
mod tests {
    use super::{Flush, testing::skip_disk_flushes};

    #[test]
    fn flushes_reach_the_disk_unless_a_test_on_this_thread_asks_otherwise() {
        assert!(Flush::here().waits());
        {
            let _outer = skip_disk_flushes();
            {
                let _inner = skip_disk_flushes();
                assert!(!Flush::here().waits());
            }
            assert!(!Flush::here().waits(), "the outer guard still lives");
            let elsewhere = std::thread::spawn(|| Flush::here().waits()).join();
            assert!(elsewhere.unwrap(), "another thread is not affected");
        }
        assert!(Flush::here().waits());
    }

    #[test]
    fn what_is_opened_keeps_the_choice_it_was_opened_with() {
        let dir = tempfile::tempdir().unwrap();
        let durable = crate::RealFs::open(dir.path()).unwrap();
        let _skip = skip_disk_flushes();
        let skipping = crate::RealFs::open(dir.path()).unwrap();
        assert!(durable.flush().waits());
        assert!(!skipping.flush().waits());
    }

    #[test]
    fn an_audit_without_flushes_reports_them_missing() {
        let dir = tempfile::tempdir().unwrap();
        let _skip = skip_disk_flushes();
        let audit = crate::audit_real_fs_durability(&dir.path().join("audited")).unwrap();
        assert!(!audit.sync_created_ancestors && !audit.unsynced_ops.is_empty());
    }
}
