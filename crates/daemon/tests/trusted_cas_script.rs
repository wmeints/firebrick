//! Tests for the script that writes Firebrick's CA bundle in a sandbox, run on the host against
//! a stub `openssl`, so they can make `openssl verify` fail in ways a real one doesn't.
//!
//! They spawn processes, so they live in a test binary of their own. The script and the stubs
//! are shell scripts, so the tests run on Unix only.
#![cfg(unix)]

use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use tempfile::TempDir;

/// The script fbkd runs in the sandbox after each boot.
const SCRIPT: &str = include_str!("../src/sandboxes/provision/trusted_cas.sh");

/// The `openssl verify` arguments before the certificates: the options and the `-CAfile`.
const VERIFY_OPTIONS: usize = 7;

/// A PEM block that the script splits like a certificate; only `openssl` reads its body.
fn pem(body: &str) -> String {
    format!("-----BEGIN CERTIFICATE-----\n{body}\n-----END CERTIFICATE-----\n")
}

/// Writes an executable file with the content.
///
/// A child shell writes it, so this process never holds a file descriptor open for writing on
/// it. Otherwise a test that forks at the same time could pass that descriptor to its child until
/// the child execs, and running the file would fail with "Text file busy".
fn write_executable(path: &Path, content: &str) {
    let written = Command::new("/bin/sh")
        .args(["-c", r#"printf '%s' "$2" > "$1" && chmod 755 "$1""#, "sh"])
        .arg(path)
        .arg(content)
        .status()
        .unwrap();
    assert!(written.success(), "writing {} failed", path.display());
}

/// The files of one run of the script: a system bundle with `SYS1` and `SYS2`, the host's roots
/// with `HOST1`, the interception CA with `CA1`, an empty certificate directory and a stub
/// `openssl` with the body.
struct Guest {
    root: TempDir,
}

impl Guest {
    fn new(openssl: &str) -> Self {
        let root = TempDir::new().unwrap();
        let guest = Self { root };
        let files = [
            ("system.crt", pem("SYS1") + &pem("SYS2")),
            ("host-cas.pem", pem("HOST1")),
            ("ca.pem", pem("CA1")),
        ];
        std::fs::create_dir_all(guest.path("bin")).unwrap();
        std::fs::create_dir_all(guest.path("certs")).unwrap();
        std::fs::create_dir_all(guest.path("tmp")).unwrap();
        for (name, content) in files {
            std::fs::write(guest.path(name), content).unwrap();
        }
        write_executable(
            &guest.path("bin/openssl"),
            &format!("#!/bin/sh\n{openssl}\n"),
        );

        guest
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.path().join(name)
    }

    /// Runs the script with the stub first on `PATH`. The system bundles it looks for start with
    /// one the guest doesn't have.
    fn run(&self) -> Output {
        let path = format!(
            "{}:{}",
            self.path("bin").display(),
            std::env::var("PATH").unwrap()
        );
        let systems = format!(
            "{} {}",
            self.path("missing.crt").display(),
            self.path("system.crt").display()
        );
        Command::new("sh")
            .arg("-c")
            .arg(SCRIPT)
            .arg("trust-cas")
            .arg(self.path("bundle/ca-certificates.crt"))
            .arg(self.path("certs"))
            .arg(systems)
            .args(["host-cas.pem", "ca.pem"].map(|name| self.path(name)))
            .env("PATH", path)
            .env("TMPDIR", self.path("tmp"))
            .output()
            .unwrap()
    }

    /// Returns the bodies of the certificates in Firebrick's bundle, in order.
    fn bundle(&self) -> Vec<String> {
        bodies(&self.path("bundle/ca-certificates.crt"))
    }

    /// Returns the bodies of the certificates in Firebrick's files in the certificate directory.
    fn cert_dir(&self) -> Vec<String> {
        let mut bodies: Vec<String> = std::fs::read_dir(self.path("certs"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("firebrick-")
            })
            .flat_map(|path| self::bodies(&path))
            .collect();
        bodies.sort();
        bodies
    }
}

/// Returns the bodies of the PEM blocks in the file, or panics when it doesn't exist.
fn bodies(path: &Path) -> Vec<String> {
    let content = std::fs::read_to_string(path)
        .unwrap_or_else(|err| panic!("couldn't read {}: {err}", path.display()));
    content
        .lines()
        .filter(|line| !line.starts_with("-----"))
        .map(str::to_string)
        .collect()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// Every certificate of the system bundle and the extra files, in the bundle's order: the
/// system bundle's, then those of the extra files by the names of their split files.
const ALL: [&str; 4] = ["SYS1", "SYS2", "CA1", "HOST1"];

#[test]
fn a_script_killed_while_checking_leaves_the_bundle_with_every_certificate() {
    // `openssl verify` kills the script, as a timeout of the exec in the sandbox does.
    let guest = Guest::new(r#"[ "$1" = verify ] && kill -9 "$PPID"; exit 0"#);

    let output = guest.run();

    assert_eq!(output.status.signal(), Some(9), "{output:?}");
    assert_eq!(guest.bundle(), ALL);
}

#[test]
fn a_verify_that_rejects_an_option_keeps_the_certificates_and_reports_each_file() {
    let openssl = r#"case $1 in
verify) echo 'verify: Unknown option: -auth_level' >&2; echo 'usage: verify [options]' >&2; exit 1 ;;
esac"#;
    let guest = Guest::new(openssl);

    let output = guest.run();

    assert!(output.status.success(), "{output:?}");
    let reason = "verify: Unknown option: -auth_level";
    let expected = ["system.crt", "host-cas.pem", "ca.pem"]
        .map(|name| format!("unchecked {}: {reason}\n", guest.path(name).display()))
        .concat();
    assert_eq!(stdout(&output), expected);
    assert_eq!(guest.bundle(), ALL);
    assert_eq!(guest.cert_dir(), ["CA1", "HOST1"]);
}

#[test]
fn a_verify_that_cant_read_a_file_reports_its_first_error_line() {
    // The CA file is the last option.
    let openssl = format!(
        r#"case $1 in
verify) echo 'Loading the CA file'; echo "Error loading file ${VERIFY_OPTIONS}"; exit 1 ;;
esac"#
    );
    let guest = Guest::new(&openssl);

    let output = guest.run();

    assert!(output.status.success(), "{output:?}");
    let expected = ["system.crt", "host-cas.pem", "ca.pem"]
        .map(|name| {
            let file = guest.path(name);
            let file = file.display();
            format!("unchecked {file}: Error loading file {file}\n")
        })
        .concat();
    assert_eq!(stdout(&output), expected);
    assert_eq!(guest.bundle(), ALL);
}

#[test]
fn a_verify_without_a_verdict_for_a_certificate_reports_its_file() {
    // Prints a verdict for the first certificate of each file only: a failure that keeps it,
    // after its subject.
    let openssl = format!(
        r#"case $1 in
verify)
  shift {VERIFY_OPTIONS}
  echo "CN = First"
  echo "error 20 at 0 depth lookup: unable to get local issuer certificate"
  echo "error $1: verification failed"
  echo 'something unexpected' ;;
esac"#
    );
    let guest = Guest::new(&openssl);

    let output = guest.run();

    assert!(output.status.success(), "{output:?}");
    let system = guest.path("system.crt");
    assert_eq!(
        stdout(&output),
        format!("unchecked {}: something unexpected\n", system.display())
    );
    assert_eq!(guest.bundle(), ALL);
}

#[test]
fn a_certificate_whose_signature_doesnt_verify_is_left_out_and_reported() {
    // The first certificate of each file fails with a signature failure, the others are fine.
    let openssl = format!(
        r#"case $1 in
verify)
  shift {VERIFY_OPTIONS}
  echo "CN = Old Root"
  echo "error 7 at 0 depth lookup: certificate signature failure"
  echo "error $1: verification failed"
  shift
  for cert; do echo "$cert: OK"; done ;;
x509) echo "subject=CN = Old Root" ;;
esac"#
    );
    let guest = Guest::new(&openssl);

    let output = guest.run();

    assert!(output.status.success(), "{output:?}");
    assert_eq!(stdout(&output), "dropped subject=CN = Old Root\n".repeat(3));
    assert_eq!(guest.bundle(), ["SYS2"]);
    assert!(guest.cert_dir().is_empty());
}
