# 71. Look up sandboxes as microsandbox records

## Status

Accepted.

## Context

microsandbox 0.8 merged its `Sandbox` and `SandboxHandle` types. `Sandbox::get`
and `Sandbox::list_with` now return `Sandbox` resources:

- The first guest operation on a resource prepares it: it connects to a running
  sandbox and starts a stopped one, attached to the calling process. An attached
  VM stops when its owner exits, so a stopped sandbox that `fbkd` only meant to
  inspect, such as one whose listeners or DNS servers it reads, would boot and
  then die with the daemon.
- `config()` and `status()` look the sandbox up again on every call and return a
  `Result`. `fbkd` reads the status and the config of every sandbox of a listing
  several times, and expects them to come from one observation.
- The stored config as JSON, which holds the `manifest_digest` `fbkd` compares
  for `UpgradeSandbox` (ADR 0041), and `connect_or_start_detached` are only on
  the old handle.

The old handle still exists as `SandboxRecord`, with the same methods.
microsandbox's own CLI reads records through the configured context:
`configured_context().sandbox_ops().get(..)` and `.list(..)`.

## Decision

`fbkd` looks sandboxes up as `SandboxRecord`s through the configured context, in
the `records` module of `firebrick-daemon`, and keeps working with them the way
it worked with `SandboxHandle`: one observation of status and config per lookup,
`connect()` for a running sandbox and `connect_or_start_detached()` to boot one.

Where it holds a connected `Sandbox`, such as one it just created or started, it
reads the config with `records::spec`, which calls the asynchronous
`Sandbox::config()` and keeps the local spec.

Snapshots follow microsandbox's rename: a single capture is now a `Checkpoint`,
and `Snapshot` is the history of captures. microsandbox binds a history to the
sandbox instance it captured, and a recreated sandbox is a new instance with the
same name, so `fbkd` captures each recreate into a new history of its own and
removes that history with its checkpoint afterwards. It still recreates the
sandbox from the checkpoint's path (ADR 0021).

## Consequences

- No lookup boots a sandbox, and every sandbox `fbkd` starts runs detached, so
  it survives a restart of the daemon, as before.
- `fbkd` depends on `SandboxOps`, a trait microsandbox documents as the provider
  interface rather than the SDK's front door. A later release may change it more
  freely than `Sandbox`.
- A config read on a connected `Sandbox` can now fail. `fbkd` treats a failure
  like the other errors of that step: it logs a warning, or the step fails.
- microsandbox 0.8 migrates its database in place when it first opens it, so an
  older `fbkd` can't use the sandboxes afterwards.
