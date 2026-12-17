# 72. Make the workspace write quota configurable

## Status

Accepted

## Context

Microsandbox 0.8 gives every bind mount a guest-write quota, so a sandbox can't
fill the host disk through a mount. Without `MountBuilder::quota(..)` it's
`DEFAULT_BIND_QUOTA_MIB`, 4 GiB. The quota counts what the guest adds beyond the
size of the directory when the guest first writes to it after a boot; writes
past it fail with `ENOSPC`. It's stored with the sandbox when it's created, and
`modify()` can't change it.

`fbkd` never set a quota, so every workspace got 4 GiB. An agent that builds a
project for hours, filling a Rust `target` directory or `node_modules`, runs out
of space in the workspace while the host disk has room (#351).

## Decision

The optional `volumes.workspace` field in `.firebrick.yml` sets the quota of the
workspace mount, next to `volumes.root` and `volumes.docker` and in the same
units. It defaults to `4 GiB`, microsandbox's own default, so the protection
stays the same unless the user asks for more. The gRPC `SandboxVolumes` message
mirrors it as `workspace`; an empty value means the default.

`fbkd` passes it to the workspace bind mount with `MountBuilder::quota(..)` when
it creates a sandbox. Like the Docker disk, recreating a sandbox for `fbk
network` or `fbk upgrade` keeps the quota it was created with, read back from
its stored mounts. The extra `mounts` keep microsandbox's default.

## Consequences

- Users can raise the quota for large builds without giving up the protection of
  the host disk.
- A changed `volumes.workspace` only applies when the sandbox is created, so
  users recreate it with `fbk rm --force && fbk start`.
- Like the other `volumes`, the agent can raise `volumes.workspace` in
  `.firebrick.yml` without approval. It takes effect only when the user
  recreates the sandbox, so `fbk start` on an existing sandbox can't lift the
  quota.
