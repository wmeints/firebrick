# 74. Patch libdbus-sys to build libdbus with poll()

## Status

Accepted

## Context

The `grpc` integration tests sometimes aborted with `*** stack smashing
detected ***` in libdbus's `_dbus_poll`, and the whole run was lost (#356).
microsandbox's default `keyring` feature enables `dbus/vendored`, so
`libdbus-sys` 0.2.7 compiles libdbus into `fbkd`. Its build script never defines
`HAVE_POLL`, so `_dbus_poll` emulates `poll()` with `select()` and three
`fd_set`s on the stack. An `fd_set` holds descriptors 0 to 1023: a D-Bus socket
of 1024 or higher writes past it and overwrites the stack canary.

microsandbox reads registry credentials from the OS keyring before each image
pull, which on Linux is a call to the Secret Service over D-Bus. A test process
that runs many sandboxes at once holds more than 1024 descriptors, and so could
a busy `fbkd`.

Upstream fixed the build script in diwic/dbus-rs#523, but no `libdbus-sys`
release after 0.2.7 has the fix yet. The options were:

- **Limit the test threads.** Makes the crash less likely in the tests only;
  `fbkd` keeps the bug.
- **Turn off microsandbox's `keyring` feature.** Links no libdbus, but `fbkd`
  would no longer read registry credentials that `msb login` stored in the
  keyring, nor honor `MSB_SECRET_STORE=keyring`, on any platform.
- **Patch `libdbus-sys`** to the upstream commit that merged the fix.

## Decision

The workspace `Cargo.toml` patches `libdbus-sys` with `[patch.crates-io]` to
diwic/dbus-rs at the merge commit of #523, pinned by its full hash. That commit
is 0.2.7 plus the fix and a few corrected FFI signatures that `dbus` 0.9.12 is
compatible with. The `dbus_high_fds` test of `firebrick-daemon` makes the
keyring lookup in a child process that holds 1200 descriptors, against a fake
session bus, and fails when the child aborts.

## Consequences

- The tests and the `fbkd` that the release builds survive D-Bus calls with any
  number of open descriptors.
- Builds fetch `libdbus-sys` and its libdbus submodule from GitHub and
  freedesktop.org's GitLab instead of crates.io, and `cargo audit` can't match
  advisories against a git source.
- `[patch]` doesn't reach the crates published to crates.io, so an `fbkd` built
  from crates.io (`cargo install firebrick-daemon`) still links 0.2.7 and keeps
  the bug.
- Drop the patch once a `libdbus-sys` release after 0.2.7 has the fix.
