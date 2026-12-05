//! The version `fbk` and `fbkd` report, which names the commit of a local dev install.

use std::sync::LazyLock;

/// The commit a local dev install was built from, such as `5683786c` or `5683786c-dirty`. The
/// `install-dev` task sets it at compile time; other builds leave it unset.
const DEV_COMMIT: Option<&str> = option_env!("FIREBRICK_DEV_COMMIT");

/// Returns the version of this build: the package version, followed by `-<commit>` when it was
/// built with `FIREBRICK_DEV_COMMIT`, such as `0.16.0-5683786c-dirty`.
pub fn version() -> &'static str {
    static VERSION: LazyLock<String> =
        LazyLock::new(|| with_commit(env!("CARGO_PKG_VERSION"), DEV_COMMIT));
    &VERSION
}

/// Appends `commit` to `version`, unless it is missing or empty.
fn with_commit(version: &str, commit: Option<&str>) -> String {
    match commit.filter(|commit| !commit.is_empty()) {
        Some(commit) => format!("{version}-{commit}"),
        None => version.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_is_the_package_version_with_the_dev_commit() {
        let expected = match option_env!("FIREBRICK_DEV_COMMIT") {
            Some(commit) => format!("{}-{commit}", env!("CARGO_PKG_VERSION")),
            None => env!("CARGO_PKG_VERSION").to_string(),
        };

        assert_eq!(version(), expected);
    }

    #[test]
    fn with_commit_appends_the_commit() {
        assert_eq!(
            with_commit("0.16.0", Some("5683786c-dirty")),
            "0.16.0-5683786c-dirty"
        );
    }

    #[test]
    fn with_commit_keeps_the_version_without_a_commit() {
        assert_eq!(with_commit("0.16.0", None), "0.16.0");
        assert_eq!(with_commit("0.16.0", Some("")), "0.16.0");
    }
}
