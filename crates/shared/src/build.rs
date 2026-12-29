//! Build identity baked in at compile time.
//!
//! A Nix build exports `SIPHON_COMMIT` before cargo runs, with `-dirty` behind
//! the commit for a modified tree. In any other build the crate's build script
//! sets it to the checked-out commit with `-local` behind it. Without git it is
//! `local`.

/// The commit the binaries were built from.
pub const COMMIT: &str = match option_env!("SIPHON_COMMIT") {
    Some(commit) => commit,
    None => "local",
};

/// `<version> (<short commit>)`: what the Settings page and `--help` show, and
/// what the two ends of a connection tell each other.
#[must_use]
pub fn version_with_commit() -> String {
    format!("{} ({})", env!("CARGO_PKG_VERSION"), short(COMMIT))
}

/// `commit` with its hash shortened for display. What follows the hash stays.
fn short(commit: &str) -> String {
    let (hash, note) = commit.split_at(commit.find('-').unwrap_or(commit.len()));
    format!("{}{note}", hash.get(..12).unwrap_or(hash))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_short_commit_still_says_how_it_was_built() {
        let hash = "b961a734f0aa5d1c9e7b3a2f4d6e8c0b1a2d3e4f";
        assert_eq!(short(hash), "b961a734f0aa");
        assert_eq!(short(&format!("{hash}-dirty")), "b961a734f0aa-dirty");
        assert_eq!(short(&format!("{hash}-local")), "b961a734f0aa-local");
        assert_eq!(short("local"), "local");
    }
}
