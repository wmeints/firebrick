//! Tests that a D-Bus call survives a process that holds more than 1024 file descriptors.
//!
//! microsandbox reads registry credentials from the OS keyring before each image pull, which on
//! Linux is a call to the Secret Service over D-Bus, through the libdbus that `libdbus-sys`
//! builds into `fbkd`. A libdbus that emulates `poll()` with `select()` writes past its `fd_set`
//! when the connection gets a descriptor of 1024 or higher, and the process aborts (#356).
//!
//! The call runs in a child process with a fake session bus, so an abort fails this test instead
//! of killing the test binary, and the test never reaches the user's own keyring.
#![cfg(target_os = "linux")]

use nix::sys::resource::{Resource, getrlimit, setrlimit};
use std::fs::File;
use std::io::Read;
use std::os::unix::net::UnixListener;
use std::process::Command;
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;
use tempfile::TempDir;

/// The test that `keyring_lookup_survives_more_than_1024_fds` runs in a child process.
const CHILD: &str = "keyring_lookup_with_more_than_1024_fds";

/// Set for the child process only, so the child test does nothing when run on its own, for
/// example with `--include-ignored`, where it would reach the user's own keyring.
const CHILD_MARKER: &str = "FBK_DBUS_HIGH_FDS_CHILD";

/// How many descriptors the child opens before the call, so the D-Bus socket lands above 1024.
const HELD_FDS: u64 = 1200;

#[test]
fn keyring_lookup_survives_more_than_1024_fds() {
    let dir = TempDir::new().unwrap();
    let socket = dir.path().join("bus");
    let connected = serve_fake_bus(UnixListener::bind(&socket).unwrap());

    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", CHILD, "--ignored", "--nocapture"])
        .env(CHILD_MARKER, "1")
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            format!("unix:path={}", socket.display()),
        )
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "the keyring lookup failed with {}:\n{}{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    assert!(
        connected.recv_timeout(Duration::from_secs(5)).is_ok(),
        "the keyring lookup never connected to the fake session bus"
    );
}

#[test]
#[ignore = "runs in a child process of keyring_lookup_survives_more_than_1024_fds"]
fn keyring_lookup_with_more_than_1024_fds() {
    if std::env::var_os(CHILD_MARKER).is_none() {
        return;
    }
    allow_open_fds(HELD_FDS + 64);
    let held: Vec<File> = (0..HELD_FDS)
        .map(|_| File::open("/dev/null").expect("can't open enough file descriptors"))
        .collect();

    // The fake bus hangs up, so the lookup fails; the test only needs it to return.
    let result = microsandbox::config::get_registry_keyring_auth("registry.invalid");

    assert!(result.is_err(), "{result:?}");
    drop(held);
}

/// Raises the soft limit on open files to at least `count`, which needs a hard limit that high.
fn allow_open_fds(count: u64) {
    let (soft, hard) = getrlimit(Resource::RLIMIT_NOFILE).unwrap();
    assert!(
        hard >= count,
        "the hard limit on open files is {hard}, the test needs {count}"
    );
    setrlimit(Resource::RLIMIT_NOFILE, soft.max(count), hard).unwrap();
}

/// Accepts D-Bus connections on `listener` and hangs up on each after reading its first bytes,
/// so a client polls its socket once and then gets an error. The receiver gets a message for
/// each connection.
fn serve_fake_bus(listener: UnixListener) -> Receiver<()> {
    let (connected, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let _ = connected.send(());
            let _ = stream.read(&mut [0; 256]);
        }
    });
    receiver
}
