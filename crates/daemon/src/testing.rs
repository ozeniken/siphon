//! Helpers shared by the unit tests.

use std::future::Future;
use std::path::Path;
use std::path::PathBuf;

/// Runs one future to its end on a runtime of its own.
#[cfg(not(miri))]
pub fn run<F: Future>(future: F) -> F::Output {
    compio::runtime::Runtime::new()
        .expect("runtime")
        .block_on(future)
}

/// A recorded segment under `captures/`. The fixtures are gitignored, so a test
/// skips in a checkout without them.
pub fn fixture(relative: &str) -> Option<PathBuf> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../captures")
        .join(relative);
    path.exists().then_some(path)
}
