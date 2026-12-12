//! Temporary names for one native installation or private execution. A stage ID
//! never enters a module key, archive digest or published path.

use core::sync::atomic::{AtomicU64, Ordering};

pub(crate) struct StageId {
    pub(crate) pid: u32,
    pub(crate) sequence: u64,
}

impl StageId {
    /// Read the current PID for each operation so a fork cannot inherit its
    /// parent's namespace. The sequence only distinguishes concurrent names.
    /// An exclusive create still has to succeed before the caller owns a path.
    pub(crate) fn next() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Self { pid: std::process::id(), sequence: NEXT.fetch_add(1, Ordering::Relaxed) }
    }
}
