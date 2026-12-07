//! Lets the JVMs in a sandbox trust the CAs Firebrick's bundle holds beyond a JDK's own: the
//! host's roots, such as the CA of a corporate TLS-inspecting proxy, and microsandbox's
//! interception CA. A JDK only reads its own `lib/security/cacerts`, so fbkd builds one PKCS12
//! trust store from the bundle and points every JVM at it with `JAVA_TOOL_OPTIONS`. The store
//! doesn't belong to a JDK, so it also covers JDKs installed after the sandbox started.

use super::{BUNDLE_PATH, ExitError, check_exit, has_network};
use crate::records;
use microsandbox::{MicrosandboxError, Sandbox};
use std::collections::BTreeMap;
use std::time::Duration;
use thiserror::Error;

/// The variable every JVM reads extra options from.
pub const TOOL_OPTIONS_VAR: &str = "JAVA_TOOL_OPTIONS";

/// Guest path of the trust store.
pub const STORE_PATH: &str = "/etc/ssl/certs/java/firebrick.p12";

/// The options that point a JVM at the trust store. The store holds only public CA
/// certificates, so its password protects nothing secret.
pub const TRUST_STORE_OPTIONS: &str = "-Djavax.net.ssl.trustStore=/etc/ssl/certs/java/firebrick.p12 \
     -Djavax.net.ssl.trustStorePassword=changeit";

/// How long building the trust store gets in the sandbox.
const BUILD_TIMEOUT: Duration = Duration::from_secs(30);

/// Builds the trust store at `$2` from the bundle at `$1`, as a separate file that replaces the
/// old store at once. `openssl pkcs12` writes mode `0600`, which only root could read. Names
/// the reason when the guest lacks openssl, the bundle or `-jdktrust` (OpenSSL 3.2 or newer).
const BUILD_SCRIPT: &str = r#"set -e
bundle=$1
store=$2
command -v openssl >/dev/null 2>&1 || { echo "openssl is not installed" >&2; exit 1; }
[ -f "$bundle" ] || { echo "$bundle doesn't exist" >&2; exit 1; }
openssl pkcs12 -help 2>&1 | grep -q -- -jdktrust || {
  echo "$(openssl version) can't write Java trust stores; it needs OpenSSL 3.2 or newer" >&2
  exit 1
}
install -d -m 755 "${store%/*}"
openssl pkcs12 -export -nokeys -jdktrust anyExtendedKeyUsage -in "$bundle" \
  -out "$store.tmp" -passout pass:changeit
chmod 644 "$store.tmp"
mv -f "$store.tmp" "$store"
"#;

/// The property a JVM reads the path of its trust store from.
const TRUST_STORE_PROPERTY: &str = "-Djavax.net.ssl.trustStore=";

/// Errors of building the trust store in a sandbox.
#[derive(Error, Debug)]
pub enum BuildError {
    /// Running the build in the guest failed, for example because the image has no shell.
    #[error(transparent)]
    Exec(#[from] MicrosandboxError),
    /// The build exited non-zero, with the reason on stderr.
    #[error("the build {0}")]
    Exited(#[from] ExitError),
}

/// Returns the variables with [`TRUST_STORE_OPTIONS`] at the end of `JAVA_TOOL_OPTIONS` when
/// the sandbox `has_network`, after the options the variables already have, and without them
/// otherwise. A value that already sets its own trust store is left alone, so the user's store
/// wins. The options are removed first, so this can be applied again to the variables it
/// returned.
pub fn with_tool_options(
    mut env: BTreeMap<String, String>,
    has_network: bool,
) -> BTreeMap<String, String> {
    let own = env
        .remove(TOOL_OPTIONS_VAR)
        .and_then(|value| without_trust_store(&value));
    let value = if has_network {
        Some(with_trust_store(own))
    } else {
        own
    };

    if let Some(value) = value {
        env.insert(TOOL_OPTIONS_VAR.to_string(), value);
    }

    env
}

/// Returns the user's part of the value: the value without [`TRUST_STORE_OPTIONS`] at its end,
/// or `None` when it holds nothing else.
fn without_trust_store(value: &str) -> Option<String> {
    if value == TRUST_STORE_OPTIONS {
        return None;
    }

    let own = value
        .strip_suffix(TRUST_STORE_OPTIONS)
        .and_then(|own| own.strip_suffix(' '))
        .unwrap_or(value);

    Some(own.to_string())
}

/// Returns the user's options followed by [`TRUST_STORE_OPTIONS`], or the user's options alone
/// when they set a trust store of their own.
fn with_trust_store(own: Option<String>) -> String {
    match own {
        Some(own) if own.contains(TRUST_STORE_PROPERTY) => own,
        Some(own) if !own.trim().is_empty() => format!("{} {TRUST_STORE_OPTIONS}", own.trim()),
        _ => TRUST_STORE_OPTIONS.to_string(),
    }
}

/// (Re)builds the trust store as root from Firebrick's bundle when the running sandbox
/// has a network, so the store follows changes to the bundle. A failed build logs a warning and
/// returns the reason, so the caller can show it: the sandbox is still usable without the
/// store, but Java trusts neither the host's roots nor the interception CA. When the sandbox's
/// config can't be read, it only logs a warning and leaves the store as it is, because the
/// image isn't the reason.
pub async fn apply(sb: &Sandbox) -> Result<(), BuildError> {
    let spec = records::spec_or_warn(sb, "its Java trust store isn't rebuilt").await;
    if !spec.is_some_and(|spec| has_network(&spec)) {
        return Ok(());
    }

    let result = build(sb).await;

    if let Err(err) = &result {
        tracing::warn!(
            "failed to build the Java trust store {STORE_PATH} in sandbox {}, so Java doesn't \
             trust the host's root CAs or the TLS interception CA: {err}",
            sb.name()
        );
    }

    result
}

/// Runs the build of the trust store as root.
async fn build(sb: &Sandbox) -> Result<(), BuildError> {
    let output = sb
        .exec_with("sh", |exec| {
            exec.args(build_args())
                .user("root")
                .cwd("/")
                .timeout(BUILD_TIMEOUT)
        })
        .await?;

    Ok(check_exit(&output)?)
}

/// Returns the arguments of `sh` that build the trust store.
fn build_args() -> [&'static str; 5] {
    [
        "-c",
        BUILD_SCRIPT,
        "build-java-trust-store",
        BUNDLE_PATH,
        STORE_PATH,
    ]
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

    /// Environment variables by name.
    type Env = BTreeMap<String, String>;

    /// Checks that `with_tool_options` turns each environment into the expected one, and leaves
    /// the result unchanged when it's applied again.
    fn assert_tool_options(cases: &[(Env, Env)], has_network: bool) {
        for (env, expected) in cases {
            let once = with_tool_options(env.clone(), has_network);
            let twice = with_tool_options(once.clone(), has_network);

            assert_eq!(&once, expected, "{env:?}, network: {has_network}");
            assert_eq!(&twice, expected, "{env:?} twice, network: {has_network}");
        }
    }

    #[test]
    fn with_tool_options_adds_the_options_once_with_a_network() {
        let (java, options) = (TOOL_OPTIONS_VAR, TRUST_STORE_OPTIONS);
        let appended = format!("-Xmx1g {options}");
        let own_store = vars(&[(java, "-Djavax.net.ssl.trustStore=/opt/my.p12")]);
        let cases = [
            (
                vars(&[("PORT", "3000")]),
                vars(&[("PORT", "3000"), (java, options)]),
            ),
            (vars(&[(java, "-Xmx1g")]), vars(&[(java, &appended)])),
            (vars(&[(java, " -Xmx1g ")]), vars(&[(java, &appended)])),
            (vars(&[(java, "")]), vars(&[(java, options)])),
            (own_store.clone(), own_store),
        ];

        assert_tool_options(&cases, true);
    }

    #[test]
    fn with_tool_options_removes_only_its_options_without_a_network() {
        let (java, options) = (TOOL_OPTIONS_VAR, TRUST_STORE_OPTIONS);
        let users = vars(&[(java, "-Xmx1g"), ("PORT", "3000")]);
        let cases = [
            (
                vars(&[(java, &format!("-Xmx1g {options}"))]),
                vars(&[(java, "-Xmx1g")]),
            ),
            (vars(&[(java, options)]), vars(&[])),
            (vars(&[(java, "")]), vars(&[(java, "")])),
            (users.clone(), users),
            (vars(&[]), vars(&[])),
        ];

        assert_tool_options(&cases, false);
    }
}
