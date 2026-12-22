# 75. Apply changed resources when a sandbox starts

## Status

Accepted

## Context

The `resources` in `.firebrick.yml` set a sandbox's vCPUs and memory when the
sandbox is created. To change them, a user had to run `fbk rm --force && fbk
start`, which throws away everything outside the workspace, including the
packages installed in the sandbox and its Docker disk.

Microsandbox 0.8.5 can change the vCPUs and memory of an existing sandbox with
`modify().cpus(..).memory(..)`. On a stopped sandbox, the change applies when it
boots. A running sandbox can't be resized: the runtime has no live CPU and
memory resize yet, so the change waits for a restart.

## Decision

`fbk start` and `fbk run` send the spec's `resources` for an existing sandbox
too, filled in with the defaults when the spec has none. When `fbkd` starts a
stopped sandbox with other vCPUs or memory than requested, it changes them
before the boot, like it applies `env` and grows the root disk
([ADR 0059](0059-size-the-root-disk-and-grow-it-on-start.md)). A request without
`resources`, such as `fbk start <name>`, keeps the sandbox's own.

`fbkd` never restarts a running sandbox for it. `SandboxStarted` sets
`resources_pending_restart` instead, and the CLI tells the user to run `fbk stop
&& fbk start`. When the change fails, the start fails and the sandbox stays
stopped with its old resources, like a failed `env` change. Values microsandbox
refuses fail it with `INVALID_ARGUMENT` and its reason, so the user knows what
to change in `.firebrick.yml`; other failures are `INTERNAL`.

`resources` stays outside the approval of
[ADR 0037](0037-approve-mounts-and-network-changes-in-the-spec.md): vCPUs and
memory don't change what the sandbox can reach.

## Consequences

- Changed vCPUs or memory apply after `fbk stop && fbk start`, and the sandbox
  keeps its root filesystem, Docker disk and settings.
- Removing the `resources` section from an existing workspace moves its sandbox
  back to the defaults on its next start, because the CLI sends the defaults.
- The agent can change the vCPUs and memory of its own sandbox by editing
  `.firebrick.yml`; they apply on the next start without asking.
- `fbk network` and `fbk upgrade` keep recreating a sandbox with its current
  resources.
