//! What the Siphon backend and its clients agree on.
//!
//! [`build`] is the commit the binaries were compiled from. [`riffle`] is
//! the typed protocol they speak, [`settings`] the per-client settings a UI
//! persists for itself, [`picture`] the picture folder they share, [`store`] the file layer both that
//! and the daemon's own config are read and written through, [`logging`] where
//! their logs go, [`few`] collections of a few things,
//! [`time`] the clock and calendar, and [`wake`] the task wakes both use.
//!
//! Backend state and client state are deliberately separate: a daemon has one
//! config, but several UIs may attach to it — over a pipe today, over a network
//! one day — and each of those clients keeps its own display settings.

pub mod build;
pub mod few;
pub mod logging;
pub mod picture;
pub mod places;
pub mod riffle;
pub mod settings;
pub mod store;
pub mod time;
pub mod wake;

/// FNV-1a: a short hash whose value is the same in every build, for names that
/// two binaries have to agree on. Not for anything an attacker can choose.
pub(crate) fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}
