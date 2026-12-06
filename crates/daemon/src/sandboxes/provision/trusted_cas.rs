//! Makes the CAs a sandbox trusts beyond its image's visible to every kind of client: the
//! host's roots, such as the CA of a corporate TLS-inspecting proxy, and microsandbox's
//! interception CA. The guest agent appends them to the system bundle, but its path differs per
//! distribution, `update-ca-certificates` rebuilds it without them, and clients that look
//! certificates up by hash in `/etc/ssl/certs` don't read it. So right after each boot, before
//! anything installs tools, fbkd writes Firebrick's own bundle, the image's system bundle with
//! the CAs appended, at [`BUNDLE_PATH`], points the variables that Python, curl and Node read
//! at it, and adds the CAs one by one to the certificate directory.

use super::{BUNDLE_PATH, ExitError, HOST_CAS_PATH, INTERCEPTION_CA_PATH, check_exit, has_network};
use microsandbox::{MicrosandboxError, Sandbox};
use std::collections::BTreeMap;
use std::time::Duration;
use thiserror::Error;

/// Guest path of the certificate directory, which OpenSSL also reaches as `/usr/lib/ssl/certs`.
const CERT_DIR: &str = "/etc/ssl/certs";

/// The variables that point clients at a CA bundle instead of, or for Node on top of, the roots
/// they bring along.
const BUNDLE_VARS: [&str; 4] = [
    "SSL_CERT_FILE",
    "REQUESTS_CA_BUNDLE",
    "CURL_CA_BUNDLE",
    "NODE_EXTRA_CA_CERTS",
];

/// How long adding the CAs gets in the sandbox.
const SCRIPT_TIMEOUT: Duration = Duration::from_secs(30);

/// Writes Firebrick's bundle at `$1`: the certificates of the first system bundle the image has
/// (Debian, Ubuntu and Alpine; RHEL and Fedora; SUSE) followed by those of the PEM files after
/// `$2` that exist, replacing the old bundle at once. Then writes each certificate of those
/// files to its own `firebrick-<file>-<n>.pem` in the directory at `$2`, after removing the ones
/// of an earlier boot, and (re)creates the directory's hash links.
///
/// Only `BEGIN CERTIFICATE` blocks are carried over, not OpenSSL's `TRUSTED CERTIFICATE` form,
/// which none of the system bundles uses. The bundle is first written with every certificate and
/// then replaced with the checked one, so a script that times out while checking still leaves a
/// complete bundle behind.
///
/// Both leave out a certificate whose signature doesn't verify, such as a legacy root signed with
/// MD2 from the Windows root store, which the guest agent also appends to the system bundle, and
/// print its subject on stdout. Node ignores such a root in `NODE_EXTRA_CA_CERTS` and Claude Code
/// warns about it on every start; as a trust anchor it makes no difference to OpenSSL. One
/// `openssl verify` per file checks all of its certificates against the others in it, because
/// the guest may be slow and the host can bring hundreds of roots. Only OpenSSL's signature
/// failure (error 7) at the certificate itself leaves it out: a certificate whose issuer isn't
/// in the file fails with another error and stays, and when `openssl` is missing or can't run the
/// check, such as OpenSSL 1.0.2, which has no `-auth_level`, every certificate stays.
/// `openssl rehash` warns about the bundles, which hold more than one certificate, so its output
/// is only shown on failure.
const SCRIPT: &str = r#"set -e
bundle=$1
dir=$2
shift 2
split() {
  awk -v prefix="$2" '
    /-----BEGIN CERTIFICATE-----/ { n++; out = prefix n ".pem" }
    out { print > out }
    /-----END CERTIFICATE-----/ { close(out); out = "" }
  ' "$1"
}
unverifiable() {
  command -v openssl >/dev/null 2>&1 || return 0
  [ -f "$2" ] || return 0
  ca=$1
  shift
  openssl verify -check_ss_sig -no_check_time -auth_level 0 -CAfile "$ca" "$@" 2>&1 | awk '
    /^error 7 at 0 depth / { bad = 1 }
    /^error .*: verification failed$/ {
      if (bad) { sub(/^error /, ""); sub(/: verification failed$/, ""); print }
      bad = 0
    }
    /: OK$/ { bad = 0 }
  '
}
concat() {
  [ -f "$1" ] || return 0
  cat "$@"
}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir "$work/system" "$work/extra"
: > "$work/dropped"
for system in /etc/ssl/certs/ca-certificates.crt /etc/pki/tls/certs/ca-bundle.crt \
  /etc/ssl/ca-bundle.pem; do
  [ -f "$system" ] || continue
  split "$system" "$work/system/"
  unverifiable "$system" "$work"/system/*.pem >> "$work/dropped"
  break
done
for file in "$@"; do
  [ -f "$file" ] || continue
  prefix=$work/extra/firebrick-$(basename "$file" .pem)-
  split "$file" "$prefix"
  unverifiable "$file" "$prefix"*.pem >> "$work/dropped"
done
mkdir -p "${bundle%/*}"
{ concat "$work"/system/*.pem; concat "$work"/extra/*.pem; } > "$bundle.tmp"
chmod 644 "$bundle.tmp"
mv -f "$bundle.tmp" "$bundle"
while IFS= read -r cert; do
  [ -f "$cert" ] || continue
  openssl x509 -in "$cert" -noout -subject
  rm -f "$cert"
done < "$work/dropped"
{ concat "$work"/system/*.pem; concat "$work"/extra/*.pem; } > "$bundle.tmp"
chmod 644 "$bundle.tmp"
mv -f "$bundle.tmp" "$bundle"
command -v openssl >/dev/null 2>&1 || {
  echo "openssl is not installed, so $bundle holds every certificate unchecked and $dir has none of them" >&2
  exit 1
}
[ -d "$dir" ] || { echo "$dir doesn't exist" >&2; exit 1; }
rm -f "$dir"/firebrick-*.pem
copy() {
  [ -f "$1" ] || return 0
  cp "$@" "$dir/"
}
copy "$work"/extra/*.pem
out=$(openssl rehash "$dir" 2>&1) || { echo "$out" >&2; exit 1; }
"#;

/// Returns the variables with each of [`BUNDLE_VARS`] that isn't set pointing at Firebrick's
/// bundle when the sandbox `has_network`. Without a network the variables that point at the
/// bundle are removed, and the others are the user's, so they stay.
pub fn with_bundle_vars(
    mut env: BTreeMap<String, String>,
    has_network: bool,
) -> BTreeMap<String, String> {
    for name in BUNDLE_VARS {
        if has_network {
            env.entry(name.to_string())
                .or_insert_with(|| BUNDLE_PATH.to_string());
        } else if env.get(name).map(String::as_str) == Some(BUNDLE_PATH) {
            env.remove(name);
        }
    }

    env
}

/// Errors of writing the bundle and adding the CAs to the certificate directory.
#[derive(Error, Debug)]
enum LinkError {
    /// Running the script in the guest failed, for example because the image has no shell.
    #[error(transparent)]
    Exec(#[from] MicrosandboxError),
    /// The script exited non-zero, with the reason on stderr.
    #[error("the script {0}")]
    Exited(#[from] ExitError),
}

/// Writes Firebrick's bundle and adds the host's roots and the interception CA to [`CERT_DIR`]
/// as root when the sandbox that just booted has a network. A failure logs a warning: the
/// system bundle still holds the CAs.
pub async fn apply(sb: &Sandbox) {
    if !has_network(&sb.config().spec) {
        return;
    }

    if let Err(err) = link(sb).await {
        tracing::warn!(
            "failed to write {BUNDLE_PATH} or add the host's root CAs and the TLS interception \
             CA to {CERT_DIR} in sandbox {}: {err}",
            sb.name()
        );
    }
}

/// Runs the [`SCRIPT`] as root and logs the certificates it left out.
async fn link(sb: &Sandbox) -> Result<(), LinkError> {
    let output = sb
        .exec_with("sh", |exec| {
            exec.args([
                "-c",
                SCRIPT,
                "trust-cas",
                BUNDLE_PATH,
                CERT_DIR,
                HOST_CAS_PATH,
                INTERCEPTION_CA_PATH,
            ])
            .user("root")
            .cwd("/")
            .timeout(SCRIPT_TIMEOUT)
        })
        .await?;

    for subject in String::from_utf8_lossy(output.stdout_bytes()).lines() {
        tracing::info!(
            "left the certificate with {subject} out of {BUNDLE_PATH} and {CERT_DIR} in sandbox \
             {}: it names itself as its issuer, but its own key doesn't verify its signature",
            sb.name()
        );
    }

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
            .map(|name| (name.to_string(), BUNDLE_PATH.to_string()))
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
