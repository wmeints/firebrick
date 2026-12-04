//! Installation of the microsandbox runtime (`msb` and `libkrunfw`) the daemon runs sandboxes with.
//!
//! The runtime archive is embedded in `fbkd` at build time, so installing it never needs
//! network access. Release builds embed Firebrick's own guest kernel in `libkrunfw` (ADR 0070).

use std::path::Path;

use anyhow::{Context, Result, bail};
use microsandbox::config::GlobalConfig;
use microsandbox::setup::{InstallOptions, InstallSource, ResolvedRuntime, RuntimeOrigin, Version};

/// Makes sure the microsandbox runtime matches the one embedded in `fbkd`.
///
/// A missing runtime is extracted from the embedded archive, and a runtime in the microsandbox
/// home that differs from it in any byte is replaced by it. Comparing `libkrunfw` too replaces a
/// guest kernel of the same microsandbox version, such as microsandbox's own kernel after an
/// upgrade to a build with Firebrick's. A runtime configured outside the home with another
/// version, or a partial installation, is an error.
pub async fn ensure(config: &GlobalConfig) -> Result<ResolvedRuntime> {
    let runtime = microsandbox::setup::ensure_runtime(config, embedded(false))
        .await
        .context("failed to ensure the microsandbox runtime is installed")?;
    let runtime = match runtime.origin {
        RuntimeOrigin::Installed => runtime,
        RuntimeOrigin::Home => refresh_home(config, runtime).await?,
        _ => check_explicit(runtime)?,
    };
    tracing::info!(
        path = %runtime.msb_path.display(),
        origin = ?runtime.origin,
        "microsandbox runtime ready"
    );
    Ok(runtime)
}

/// Replaces the runtime in the microsandbox home when it differs from the embedded one.
async fn refresh_home(config: &GlobalConfig, runtime: ResolvedRuntime) -> Result<ResolvedRuntime> {
    if matches_embedded(config, &runtime).await? {
        return Ok(runtime);
    }
    tracing::info!(
        path = %runtime.msb_path.display(),
        "the installed microsandbox runtime differs from the one embedded in fbkd"
    );
    let installed = installed_version(&runtime)?;
    upgrade(config, installed, &expected_version()?).await
}

/// Fails when a runtime configured outside the home has another version than the embedded one.
///
/// Only the version is compared: the user chose that runtime, so its kernel is theirs too.
fn check_explicit(runtime: ResolvedRuntime) -> Result<ResolvedRuntime> {
    let expected = expected_version()?;
    let installed = installed_version(&runtime)?;
    if installed.as_ref() != Some(&expected) {
        bail!(
            "microsandbox runtime {} has version {}, but fbkd needs {expected}",
            runtime.msb_path.display(),
            describe(installed.as_ref())
        );
    }
    Ok(runtime)
}

/// Whether the runtime's `msb` and `libkrunfw` equal the embedded ones, byte for byte.
///
/// Unpacks the embedded archive into a temporary directory in the microsandbox home, which a
/// runtime in the home implies exists. A file of the runtime that can't be read counts as
/// different, so it gets replaced.
async fn matches_embedded(config: &GlobalConfig, runtime: &ResolvedRuntime) -> Result<bool> {
    let home = config.home();
    let stage = tempfile::Builder::new()
        .prefix(".fbkd-runtime-")
        .tempdir_in(&home)
        .with_context(|| format!("failed to create a directory in {}", home.display()))?;
    let stage_config = GlobalConfig {
        home: Some(stage.path().to_path_buf()),
        ..Default::default()
    };
    let options = InstallOptions {
        verify: false,
        ..embedded(false)
    };
    let embedded = microsandbox::setup::install_runtime(&stage_config, options)
        .await
        .context("failed to unpack the embedded microsandbox runtime")?;
    let (msb, libkrunfw) = (runtime.msb_path.clone(), runtime.libkrunfw_path.clone());
    // Reads and removes about 80 MB, so off the async workers.
    tokio::task::spawn_blocking(move || {
        let same = same_contents(&embedded.msb_path, &msb)
            .and_then(|same| Ok(same && same_contents(&embedded.libkrunfw_path, &libkrunfw)?));
        if let Err(error) = stage.close() {
            tracing::warn!(%error, "failed to remove the unpacked microsandbox runtime");
        }
        same
    })
    .await
    .context("the runtime comparison panicked")?
}

/// Whether the installed file has the contents of the embedded one.
///
/// An installed file that can't be read doesn't; an embedded one that can't be read is an error.
fn same_contents(embedded: &Path, installed: &Path) -> Result<bool> {
    let embedded = std::fs::read(embedded)
        .with_context(|| format!("failed to read the embedded {}", embedded.display()))?;
    match std::fs::read(installed) {
        Ok(installed) => Ok(embedded == installed),
        Err(error) => {
            tracing::warn!(path = %installed.display(), %error, "failed to read the runtime file");
            Ok(false)
        }
    }
}

/// Replaces the runtime in the microsandbox home with the embedded one.
async fn upgrade(
    config: &GlobalConfig,
    installed: Option<Version>,
    expected: &Version,
) -> Result<ResolvedRuntime> {
    tracing::info!(
        from = describe(installed.as_ref()),
        to = %expected,
        "upgrading microsandbox runtime"
    );
    microsandbox::setup::install_runtime(config, embedded(true))
        .await
        .context("failed to upgrade the microsandbox runtime")
}

/// Returns the options that install the embedded runtime archive.
fn embedded(force: bool) -> InstallOptions {
    InstallOptions {
        source: InstallSource::EmbeddedArchive,
        force,
        ..Default::default()
    }
}

/// Returns the runtime version embedded in `fbkd`.
fn expected_version() -> Result<Version> {
    let version = InstallOptions::default().version;
    Version::parse(&version)
        .with_context(|| format!("invalid embedded microsandbox runtime version {version}"))
}

/// Reads the version of the resolved `msb`; `None` means it predates version metadata.
///
/// An unreadable `msb` in the microsandbox home also counts as `None`, so it gets replaced.
fn installed_version(runtime: &ResolvedRuntime) -> Result<Option<Version>> {
    match microsandbox::setup::resolve_runtime_version(&runtime.msb_path) {
        Ok(version) => Ok(version),
        Err(error) if runtime.origin == RuntimeOrigin::Home => {
            tracing::warn!(%error, "failed to read the microsandbox runtime version");
            Ok(None)
        }
        Err(error) => Err(error).with_context(|| {
            format!(
                "failed to read the version of {}",
                runtime.msb_path.display()
            )
        }),
    }
}

/// Formats an installed version for messages.
fn describe(version: Option<&Version>) -> String {
    version.map_or_else(|| "unknown".to_owned(), Version::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Writes a copy of the test binary, an executable without an `msb` version section.
    fn replace_with_unversioned_binary(path: &std::path::Path) {
        std::fs::copy(std::env::current_exe().unwrap(), path).unwrap();
    }

    fn modified(path: &std::path::Path) -> std::time::SystemTime {
        std::fs::metadata(path).unwrap().modified().unwrap()
    }

    fn config_in(home: &tempfile::TempDir) -> GlobalConfig {
        GlobalConfig {
            home: Some(home.path().to_path_buf()),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn installs_embedded_runtime_when_absent_and_reuses_it() {
        let home = tempfile::tempdir().unwrap();
        let config = config_in(&home);

        let installed = ensure(&config).await.unwrap();
        let runtime = ensure(&config).await.unwrap();

        assert_eq!(installed.origin, RuntimeOrigin::Installed);
        assert!(installed.msb_path.starts_with(home.path()));
        assert!(installed.libkrunfw_path.is_file());
        assert_eq!(runtime.origin, RuntimeOrigin::Home);
        assert_eq!(runtime.msb_path, installed.msb_path);
        assert_eq!(modified(&runtime.msb_path), modified(&installed.msb_path));
    }

    #[tokio::test]
    async fn upgrades_outdated_home_runtime() {
        let home = tempfile::tempdir().unwrap();
        let config = config_in(&home);
        let installed = ensure(&config).await.unwrap();
        replace_with_unversioned_binary(&installed.msb_path);

        let runtime = ensure(&config).await.unwrap();

        assert_eq!(runtime.msb_path, installed.msb_path);
        let version = microsandbox::setup::resolve_runtime_version(&runtime.msb_path).unwrap();
        assert_eq!(version, Some(expected_version().unwrap()));
    }

    #[tokio::test]
    async fn replaces_other_kernel_of_the_same_version() {
        let home = tempfile::tempdir().unwrap();
        let config = config_in(&home);
        let installed = ensure(&config).await.unwrap();
        let kernel = std::fs::read(&installed.libkrunfw_path).unwrap();
        std::fs::write(&installed.libkrunfw_path, b"another kernel").unwrap();

        let runtime = ensure(&config).await.unwrap();

        assert_eq!(runtime.libkrunfw_path, installed.libkrunfw_path);
        assert!(std::fs::read(&runtime.libkrunfw_path).unwrap() == kernel);
        let leftovers: Vec<_> = std::fs::read_dir(home.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name.to_string_lossy().starts_with(".fbkd-runtime-"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[tokio::test]
    async fn replaces_unreadable_home_runtime() {
        let home = tempfile::tempdir().unwrap();
        let config = config_in(&home);
        let installed = ensure(&config).await.unwrap();
        std::fs::write(&installed.msb_path, "#!/bin/sh\n").unwrap();

        let runtime = ensure(&config).await.unwrap();

        let version = microsandbox::setup::resolve_runtime_version(&runtime.msb_path).unwrap();
        assert_eq!(version, Some(expected_version().unwrap()));
    }

    #[tokio::test]
    async fn accepts_current_explicit_runtime() {
        let source = tempfile::tempdir().unwrap();
        let installed = ensure(&config_in(&source)).await.unwrap();
        // The user chose the runtime, so fbkd keeps its kernel too.
        std::fs::write(&installed.libkrunfw_path, b"the user's kernel").unwrap();
        let home = tempfile::tempdir().unwrap();
        let mut config = config_in(&home);
        config.paths.msb = Some(installed.msb_path.clone());
        config.paths.libkrunfw = Some(installed.libkrunfw_path.clone());

        let runtime = ensure(&config).await.unwrap();

        assert_eq!(runtime.origin, RuntimeOrigin::Configuration);
        assert_eq!(runtime.msb_path, installed.msb_path);
        assert!(!home.path().join("bin").exists());
        let kernel = std::fs::read(&installed.libkrunfw_path).unwrap();
        assert_eq!(kernel, b"the user's kernel");
    }

    #[tokio::test]
    async fn rejects_outdated_explicit_runtime() {
        let home = tempfile::tempdir().unwrap();
        let explicit = tempfile::tempdir().unwrap();
        let msb = explicit.path().join("msb");
        let libkrunfw = explicit.path().join("libkrunfw.so");
        replace_with_unversioned_binary(&msb);
        std::fs::write(&libkrunfw, b"").unwrap();
        let mut config = config_in(&home);
        config.paths.msb = Some(msb.clone());
        config.paths.libkrunfw = Some(libkrunfw);

        let error = ensure(&config).await.unwrap_err();

        assert!(format!("{error:#}").contains("fbkd needs"), "{error:#}");
        assert!(!home.path().join("bin").exists());
    }

    #[tokio::test]
    async fn rejects_partial_runtime() {
        let home = tempfile::tempdir().unwrap();
        let config = config_in(&home);
        let installed = ensure(&config).await.unwrap();
        std::fs::remove_file(&installed.libkrunfw_path).unwrap();

        let error = ensure(&config).await.unwrap_err();

        assert!(format!("{error:#}").contains("expected both"), "{error:#}");
    }
}
