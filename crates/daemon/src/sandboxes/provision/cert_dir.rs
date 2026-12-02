//! Adds microsandbox's interception CA to the guest's certificate directory. microsandbox only
//! appends the CA to the system bundle, so clients that look certificates up by hash in
//! `/etc/ssl/certs`, such as OpenSSL with `SSL_CERT_DIR` and no bundle, don't trust it.

use super::{ExitError, check_exit};
use microsandbox::{MicrosandboxError, Sandbox};
use std::time::Duration;
use thiserror::Error;

/// Guest path of the interception CA microsandbox writes when TLS interception is on.
const CA_PATH: &str = "/.msb/tls/ca.pem";

/// Guest path of the certificate directory, which OpenSSL also reaches as `/usr/lib/ssl/certs`.
pub const CERT_DIR: &str = "/etc/ssl/certs";

/// How long linking the CA gets in the sandbox.
const LINK_TIMEOUT: Duration = Duration::from_secs(30);

/// Links the CA at `$1` into the directory at `$2` and (re)creates the directory's hash links.
/// The link follows the CA microsandbox writes on each boot. `openssl rehash` warns about the
/// bundle, which holds more than one certificate, so its output is only shown on failure.
const LINK_SCRIPT: &str = r#"set -e
ca=$1
dir=$2
command -v openssl >/dev/null 2>&1 || { echo "openssl is not installed" >&2; exit 1; }
[ -d "$dir" ] || { echo "$dir doesn't exist" >&2; exit 1; }
ln -sf "$ca" "$dir/firebrick-interception-ca.pem"
out=$(openssl rehash "$dir" 2>&1) || { echo "$out" >&2; exit 1; }
"#;

/// Errors of linking the CA in a sandbox.
#[derive(Error, Debug)]
enum LinkError {
    /// Running the script in the guest failed, for example because the image has no shell.
    #[error(transparent)]
    Exec(#[from] MicrosandboxError),
    /// The script exited non-zero, with the reason on stderr.
    #[error("the link {0}")]
    Exited(#[from] ExitError),
}

/// Links the interception CA into [`CERT_DIR`] as root when the running sandbox has TLS
/// interception. A failure logs a warning: the sandbox still trusts the CA through the bundle.
pub async fn apply(sb: &Sandbox) {
    if !super::java::intercepts(&sb.config().spec) {
        return;
    }

    if let Err(err) = link(sb).await {
        tracing::warn!(
            "failed to add the TLS interception CA to {CERT_DIR} in sandbox {}: {err}",
            sb.name()
        );
    }
}

/// Runs the link script as root.
async fn link(sb: &Sandbox) -> Result<(), LinkError> {
    let output = sb
        .exec_with("sh", |exec| {
            exec.args(["-c", LINK_SCRIPT, "link-interception-ca", CA_PATH, CERT_DIR])
                .user("root")
                .cwd("/")
                .timeout(LINK_TIMEOUT)
        })
        .await?;

    Ok(check_exit(&output)?)
}
