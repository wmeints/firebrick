//! Applies the parts of a sandbox's spec to the sandbox: its environment variables, the host's
//! DNS servers, the host's git identity, the Java trust store, the workspace's mise tools, the
//! image pull and the network policy with the upstream roots that TLS interception trusts.

pub mod dns;
pub mod env;
pub(crate) mod git;
pub(crate) mod java;
pub mod mise;
pub(crate) mod network;
pub(crate) mod pull;
pub(crate) mod trusted_cas;
#[cfg(windows)]
pub(crate) mod upstream_roots;

use microsandbox::sandbox::{ExecOutput, SandboxSpec};
use std::collections::BTreeMap;
use thiserror::Error;

/// A command in the guest that exited non-zero.
#[derive(Error, Debug, PartialEq, Eq)]
#[error("exited with code {code}: {stderr}")]
pub struct ExitError {
    /// The exit code.
    pub code: i32,
    /// What the command wrote to stderr, without surrounding whitespace.
    pub stderr: String,
}

impl ExitError {
    /// Returns the error of a command that exited with the code and wrote the stderr.
    fn new(code: i32, stderr: &[u8]) -> Self {
        Self {
            code,
            stderr: String::from_utf8_lossy(stderr).trim().to_string(),
        }
    }
}

/// Whether the sandbox with the spec has a network. A sandbox with one trusts CAs beyond its
/// image's: the host's roots, which microsandbox writes to [`HOST_CAS_PATH`], and with TLS
/// interception the CA at [`INTERCEPTION_CA_PATH`].
pub fn has_network(spec: &SandboxSpec) -> bool {
    spec.network.enabled
}

/// Returns the variables that let the clients in a sandbox trust the CAs beyond its image's when
/// it `has_network`: the Java trust store options and the variables that point at the system
/// bundle. Without a network it removes them again.
pub fn with_trust_env(
    env: BTreeMap<String, String>,
    has_network: bool,
) -> BTreeMap<String, String> {
    trusted_cas::with_bundle_vars(java::with_tool_options(env, has_network), has_network)
}

/// Guest path of the host's root CAs, which microsandbox writes with `trust_host_cas`.
pub const HOST_CAS_PATH: &str = "/.msb/tls/host-cas.pem";

/// Guest path of the CA microsandbox intercepts TLS with.
pub const INTERCEPTION_CA_PATH: &str = "/.msb/tls/ca.pem";

/// Guest path of Firebrick's bundle: the image's system bundle with both of these CAs, which
/// [`trusted_cas`] writes after each boot.
pub const BUNDLE_PATH: &str = "/etc/firebrick/ca-certificates.crt";

/// Fails with an [`ExitError`] when the command of the output exited non-zero.
pub(crate) fn check_exit(output: &ExecOutput) -> Result<(), ExitError> {
    let status = output.status();

    if status.success {
        return Ok(());
    }

    Err(ExitError::new(status.code, output.stderr_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_error_names_the_code_and_the_trimmed_stderr() {
        let err = ExitError::new(1, b"openssl is not installed\n");

        assert_eq!(
            err.to_string(),
            "exited with code 1: openssl is not installed"
        );
    }
}
