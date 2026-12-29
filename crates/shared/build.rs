//! Names the checked-out commit in a build that was not given one.
//!
//! A Nix build exports `SIPHON_COMMIT`, and `src/build.rs` reads it as it is. A
//! plain `cargo build` gets `<commit>-local`: the script runs again when another
//! commit is checked out and not on every edit, so it cannot say whether the
//! files still match that commit.

use std::path::Path;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=SIPHON_COMMIT");
    if std::env::var_os("SIPHON_COMMIT").is_some() {
        return;
    }
    let Some(commit) = git(&["rev-parse", "HEAD"]) else {
        return;
    };
    // `HEAD` changes with a checkout, its log with a commit on a branch too.
    // Cargo runs the script every time for a path that does not exist.
    for file in ["HEAD", "logs/HEAD"] {
        let path = git(&["rev-parse", "--path-format=absolute", "--git-path", file]);
        if let Some(path) = path.filter(|path| Path::new(path).exists()) {
            println!("cargo:rerun-if-changed={path}");
        }
    }
    println!("cargo:rustc-env=SIPHON_COMMIT={commit}-local");
}

/// What git prints, or `None` without git or outside a checkout.
fn git(args: &[&str]) -> Option<String> {
    let output = Command::new("git").args(args).output().ok()?;
    let text = String::from_utf8(output.stdout).ok()?;
    let text = text.trim();
    (output.status.success() && !text.is_empty()).then(|| text.to_owned())
}
