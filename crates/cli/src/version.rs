//! What `fleetos --version` says (specs/version.md). Shared with build.rs, which makes it.

/// The version of a build: the release CI stamps in, else where git says the checkout is,
/// else the crate's; the last two marked as a local build, so neither reads as a release.
pub fn make(release: Option<&str>, describe: Option<&str>, crate_version: &str) -> String {
    fn some(s: Option<&str>) -> Option<&str> {
        s.map(str::trim).filter(|s| !s.is_empty())
    }
    if let Some(release) = some(release) {
        return release.to_owned();
    }
    match some(describe) {
        Some(d) => format!("{} (local build)", d.strip_prefix('v').unwrap_or(d)),
        None => format!("{crate_version} (local build)"),
    }
}

#[cfg(test)]
mod tests {
    use super::make;

    // spec: version.AC-001
    #[test]
    fn a_release_says_its_version_as_is() {
        assert_eq!(make(Some("0.1.29"), Some("v0.1.29-3-g2c596ad"), "0.1.15"), "0.1.29");
    }

    // spec: version.AC-002
    #[test]
    fn a_checkout_says_where_git_puts_it() {
        assert_eq!(make(None, Some("v0.1.29-3-g2c596ad"), "0.1.15"), "0.1.29-3-g2c596ad (local build)");
    }

    // spec: version.AC-003
    #[test]
    fn a_dirty_checkout_says_so() {
        assert_eq!(make(None, Some("v0.1.29-dirty\n"), "0.1.15"), "0.1.29-dirty (local build)");
    }

    // spec: version.AC-004
    #[test]
    fn without_git_the_crate_version_is_marked_local() {
        assert_eq!(make(None, None, "0.1.15"), "0.1.15 (local build)");
        assert_eq!(make(Some(""), Some(""), "0.1.15"), "0.1.15 (local build)");
    }
}
