//! Makes the CAs a sandbox trusts beyond its image's visible to every kind of client: the
//! host's roots, such as the CA of a corporate TLS-inspecting proxy, and microsandbox's
//! interception CA. The guest agent appends them to the system bundle, but its path differs per
//! distribution, `update-ca-certificates` rebuilds it without them, and clients that look
//! certificates up by hash in `/etc/ssl/certs` don't read it. So right after each boot, before
//! anything installs tools, fbkd writes Firebrick's own bundle, the image's system bundle with
//! the CAs appended, at [`BUNDLE_PATH`], points the variables that Python, curl and Node read
//! at it, and adds the CAs one by one to the certificate directory.

use super::{BUNDLE_PATH, ExitError, HOST_CAS_PATH, INTERCEPTION_CA_PATH, check_exit, has_network};
use crate::records;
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

/// The system bundles of the images, in the order the [`SCRIPT`] looks for them: Debian, Ubuntu
/// and Alpine; RHEL and Fedora; SUSE.
const SYSTEM_BUNDLES: [&str; 3] = [
    "/etc/ssl/certs/ca-certificates.crt",
    "/etc/pki/tls/certs/ca-bundle.crt",
    "/etc/ssl/ca-bundle.pem",
];

/// Writes Firebrick's bundle at `$1`: the certificates of the first of the system bundles in `$3`,
/// separated by spaces, that the image has, followed by those of the PEM files after `$3` that
/// exist, replacing the old bundle at once. Then writes each certificate of those files to its
/// own `firebrick-<file>-<n>.pem` in the directory at `$2`, after removing the ones of an earlier
/// boot, and (re)creates the directory's hash links.
///
/// Only `BEGIN CERTIFICATE` blocks are carried over, not OpenSSL's `TRUSTED CERTIFICATE` form,
/// which none of the system bundles uses. The bundle is first written with every certificate,
/// before any `openssl verify` runs, and then replaced with the checked one, so a script that
/// times out or is killed while checking still leaves a complete bundle behind.
///
/// Both leave out a certificate whose signature doesn't verify, such as a legacy root signed with
/// MD2 from the Windows root store, which the guest agent also appends to the system bundle, and
/// print `dropped <subject>` on stdout. Node ignores such a root in `NODE_EXTRA_CA_CERTS` and
/// Claude Code warns about it on every start; as a trust anchor it makes no difference to
/// OpenSSL. One `openssl verify` per file checks all of its certificates against the others in
/// it, because the guest may be slow and the host can bring hundreds of roots. Only OpenSSL's
/// signature failure (error 7) at the certificate itself leaves it out: a certificate whose
/// issuer isn't in the file fails with another error and stays. When `openssl verify` can't
/// check a file, because it rejects an option, such as OpenSSL 1.0.2, which has no
/// `-auth_level`, can't read the file or prints neither an `: OK` nor a `verification failed`
/// line for one of its certificates, every certificate of the file stays and the script prints
/// `unchecked <file>: <openssl's first error line>`, or its first other line that isn't the
/// subject OpenSSL prints before a certificate's error. When `openssl` is missing, the script exits
/// non-zero after writing the unchecked bundle. `openssl rehash` warns about the bundles, which
/// hold more than one certificate, so its output is only shown on failure.
const SCRIPT: &str = include_str!("trusted_cas.sh");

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

/// What the [`SCRIPT`] reported on stdout.
#[derive(Debug, PartialEq, Eq)]
enum Report<'a> {
    /// It left out the certificate with the subject, whose signature doesn't verify.
    Dropped(&'a str),
    /// `openssl verify` couldn't check the file, so it kept the file's certificates unchecked.
    Unchecked {
        /// The file whose certificates it kept.
        file: &'a str,
        /// `openssl`'s first error line.
        reason: &'a str,
    },
}

/// Returns the reports in the script's stdout, skipping lines it doesn't recognize.
fn reports(stdout: &str) -> impl Iterator<Item = Report<'_>> {
    stdout.lines().filter_map(|line| {
        if let Some(subject) = line.strip_prefix("dropped ") {
            return Some(Report::Dropped(subject));
        }
        let (file, reason) = line.strip_prefix("unchecked ")?.split_once(": ")?;
        Some(Report::Unchecked { file, reason })
    })
}

/// Writes Firebrick's bundle and adds the host's roots and the interception CA to [`CERT_DIR`]
/// as root when the sandbox that just booted has a network. A failure logs a warning: the
/// system bundle still holds the CAs.
pub async fn apply(sb: &Sandbox) {
    match records::spec(sb).await {
        Ok(spec) if has_network(&spec) => {}
        Ok(_) => return,
        Err(err) => {
            tracing::warn!(
                "can't read the config of sandbox {}, so its CAs stay as they are: {err}",
                sb.name()
            );
            return;
        }
    }

    if let Err(err) = link(sb).await {
        tracing::warn!("{}", failure(sb.name(), &err));
    }
}

/// Returns the warning for the error of [`link`] in the sandbox with the name. A timeout can come
/// at any step of the script and loses what it printed, so it names what may be wrong instead.
fn failure(sandbox: &str, err: &LinkError) -> String {
    match err {
        LinkError::Exec(MicrosandboxError::ExecTimeout(limit)) => format!(
            "adding the host's root CAs and the TLS interception CA in sandbox {sandbox} took \
             longer than {limit:?}: {BUNDLE_PATH} may be missing, be left from an earlier boot \
             or still hold certificates whose signature doesn't verify, {CERT_DIR} may lack some \
             of the CAs, and the certificates the script left out or kept unchecked aren't listed"
        ),
        _ => format!(
            "couldn't finish writing {BUNDLE_PATH} and adding the host's root CAs and the TLS \
             interception CA to {CERT_DIR} in sandbox {sandbox}: {err}"
        ),
    }
}

/// Runs the [`SCRIPT`] as root and logs the certificates it left out or kept unchecked.
async fn link(sb: &Sandbox) -> Result<(), LinkError> {
    let systems = SYSTEM_BUNDLES.join(" ");
    let output = sb
        .exec_with("sh", |exec| {
            exec.args([
                "-c",
                SCRIPT,
                "trust-cas",
                BUNDLE_PATH,
                CERT_DIR,
                systems.as_str(),
                HOST_CAS_PATH,
                INTERCEPTION_CA_PATH,
            ])
            .user("root")
            .cwd("/")
            .timeout(SCRIPT_TIMEOUT)
        })
        .await?;

    for report in reports(&String::from_utf8_lossy(output.stdout_bytes())) {
        log(sb.name(), report);
    }

    Ok(check_exit(&output)?)
}

/// Logs the report of the script in the sandbox with the name.
fn log(sandbox: &str, report: Report<'_>) {
    match report {
        Report::Dropped(subject) => tracing::info!(
            "left the certificate with {subject} out of {BUNDLE_PATH} and {CERT_DIR} in sandbox \
             {sandbox}: it names itself as its issuer, but its own key doesn't verify its \
             signature"
        ),
        Report::Unchecked { file, reason } => tracing::warn!(
            "kept the certificates of {file} in {BUNDLE_PATH} and {CERT_DIR} unchecked in \
             sandbox {sandbox}: openssl verify couldn't check them: {reason}"
        ),
    }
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

    #[test]
    fn reports_reads_the_dropped_and_the_unchecked_lines() {
        let stdout = "dropped subject=CN = Old Root\n\
                      unchecked /.msb/tls/host-cas.pem: verify: Unknown option: -auth_level\n\
                      something else\n";

        assert_eq!(
            reports(stdout).collect::<Vec<_>>(),
            [
                Report::Dropped("subject=CN = Old Root"),
                Report::Unchecked {
                    file: "/.msb/tls/host-cas.pem",
                    reason: "verify: Unknown option: -auth_level",
                },
            ]
        );
    }

    #[test]
    fn failure_of_a_timeout_names_what_may_not_have_finished() {
        let err = LinkError::Exec(MicrosandboxError::ExecTimeout(SCRIPT_TIMEOUT));
        let warning = failure("dev", &err);

        assert!(
            warning.contains("in sandbox dev took longer than 30s"),
            "{warning}"
        );
        assert!(
            warning.contains(&format!("{BUNDLE_PATH} may be missing")),
            "{warning}"
        );
        assert!(
            warning.contains(&format!("{CERT_DIR} may lack some of the CAs")),
            "{warning}"
        );
        assert!(!warning.contains("couldn't finish writing"), "{warning}");
    }
}
