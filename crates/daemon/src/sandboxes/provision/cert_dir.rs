//! Makes the CAs a sandbox trusts beyond its image's visible to every kind of client: the
//! host's roots, such as the CA of a corporate TLS-inspecting proxy, and microsandbox's
//! interception CA. The guest agent only appends them to the system bundle, so fbkd also adds
//! them one by one to the certificate directory, for clients that look certificates up by hash
//! in `/etc/ssl/certs`, and points the variables that Python, curl and Node read at the bundle,
//! because those clients bring their own roots otherwise.

use super::{
    ExitError, HOST_CAS_PATH, INTERCEPTION_CA_PATH, SYSTEM_BUNDLE_PATH, check_exit, has_network,
};
use microsandbox::{MicrosandboxError, Sandbox};
use std::collections::BTreeMap;
use std::time::Duration;
use thiserror::Error;

/// Guest path of the certificate directory, which OpenSSL also reaches as `/usr/lib/ssl/certs`.
const CERT_DIR: &str = "/etc/ssl/certs";

/// The variables that point clients at a CA bundle instead of the roots they bring along.
const BUNDLE_VARS: [&str; 4] = [
    "SSL_CERT_FILE",
    "REQUESTS_CA_BUNDLE",
    "CURL_CA_BUNDLE",
    "NODE_EXTRA_CA_CERTS",
];

/// How long adding the CAs gets in the sandbox.
const LINK_TIMEOUT: Duration = Duration::from_secs(30);

/// Writes each certificate of the PEM files after `$1` that exist to its own
/// `firebrick-<file>-<n>.pem` in the directory at `$1`, after removing the ones of an earlier
/// boot, and (re)creates the directory's hash links. `openssl rehash` warns about the bundle,
/// which holds more than one certificate, so its output is only shown on failure.
const LINK_SCRIPT: &str = r#"set -e
dir=$1
shift
command -v openssl >/dev/null 2>&1 || { echo "openssl is not installed" >&2; exit 1; }
[ -d "$dir" ] || { echo "$dir doesn't exist" >&2; exit 1; }
rm -f "$dir"/firebrick-*.pem
for file in "$@"; do
  [ -f "$file" ] || continue
  name=$(basename "$file" .pem)
  awk -v prefix="$dir/firebrick-$name-" '
    /-----BEGIN CERTIFICATE-----/ { n++; out = prefix n ".pem" }
    out { print > out }
    /-----END CERTIFICATE-----/ { close(out); out = "" }
  ' "$file"
done
out=$(openssl rehash "$dir" 2>&1) || { echo "$out" >&2; exit 1; }
"#;

/// Returns the variables with each of [`BUNDLE_VARS`] that isn't set pointing at the system
/// bundle when the sandbox `has_network`. Without a network the variables that point at the
/// bundle are removed, and the others are the user's, so they stay.
pub fn with_bundle_vars(
    mut env: BTreeMap<String, String>,
    has_network: bool,
) -> BTreeMap<String, String> {
    for name in BUNDLE_VARS {
        if has_network {
            env.entry(name.to_string())
                .or_insert_with(|| SYSTEM_BUNDLE_PATH.to_string());
        } else if env.get(name).map(String::as_str) == Some(SYSTEM_BUNDLE_PATH) {
            env.remove(name);
        }
    }

    env
}

/// Errors of adding the CAs in a sandbox.
#[derive(Error, Debug)]
enum LinkError {
    /// Running the script in the guest failed, for example because the image has no shell.
    #[error(transparent)]
    Exec(#[from] MicrosandboxError),
    /// The script exited non-zero, with the reason on stderr.
    #[error("the link {0}")]
    Exited(#[from] ExitError),
}

/// Adds the host's roots and the interception CA to [`CERT_DIR`] as root when the running
/// sandbox has a network. A failure logs a warning: the sandbox still trusts them through the
/// bundle.
pub async fn apply(sb: &Sandbox) {
    if !has_network(&sb.config().spec) {
        return;
    }

    if let Err(err) = link(sb).await {
        tracing::warn!(
            "failed to add the host's root CAs and the TLS interception CA to {CERT_DIR} in \
             sandbox {}: {err}",
            sb.name()
        );
    }
}

/// Runs the link script as root.
async fn link(sb: &Sandbox) -> Result<(), LinkError> {
    let output = sb
        .exec_with("sh", |exec| {
            exec.args([
                "-c",
                LINK_SCRIPT,
                "add-cas-to-cert-dir",
                CERT_DIR,
                HOST_CAS_PATH,
                INTERCEPTION_CA_PATH,
            ])
            .user("root")
            .cwd("/")
            .timeout(LINK_TIMEOUT)
        })
        .await?;

    Ok(check_exit(&output)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect()
    }

    /// The variables fbkd points at the system bundle.
    fn bundle_vars() -> BTreeMap<String, String> {
        BUNDLE_VARS
            .iter()
            .map(|name| (name.to_string(), SYSTEM_BUNDLE_PATH.to_string()))
            .collect()
    }

    #[test]
    fn with_bundle_vars_points_the_unset_variables_at_the_bundle_with_a_network() {
        let mut expected = bundle_vars();
        expected.insert("NODE_EXTRA_CA_CERTS".to_string(), "/opt/my.pem".to_string());
        expected.insert("PORT".to_string(), "3000".to_string());

        let env = vars(&[("NODE_EXTRA_CA_CERTS", "/opt/my.pem"), ("PORT", "3000")]);
        let once = with_bundle_vars(env, true);

        assert_eq!(once, expected);
        assert_eq!(with_bundle_vars(once, true), expected);
    }

    #[test]
    fn with_bundle_vars_removes_only_its_values_without_a_network() {
        let mut env = bundle_vars();
        env.insert("SSL_CERT_FILE".to_string(), "/opt/my.pem".to_string());

        assert_eq!(
            with_bundle_vars(env, false),
            vars(&[("SSL_CERT_FILE", "/opt/my.pem")])
        );
    }
}
