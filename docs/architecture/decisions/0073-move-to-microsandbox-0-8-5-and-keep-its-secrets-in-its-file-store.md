# 73. Move to microsandbox 0.8.5 and keep its secrets in its file store

## Status

Accepted

## Context

On a host whose only DNS server is a scoped IPv6 link-local address, such as a
router's `fe80::…%en0`, no name resolves in a sandbox (#358). The guest's
`/etc/resolv.conf` only lists the sandbox gateway, because `fbkd` passes on IPv4
servers only and the guest has no IPv6
([ADR 0066](0066-point-the-guest-at-the-host-dns-servers.md)). microsandbox
0.8.4's forwarder behind the gateway lost the `%en0` zone: it rejected the
dynamic store's entry as an unparseable IP and fell back to `/etc/resolv.conf`,
whose parser dropped the zone, so it sent every query to `fe80::…` with scope 0,
which the host can't route. microsandbox 0.8.5 keeps the zone
(superradcompany/microsandbox#2255), so `fbkd` moves to 0.8.5.

0.8.5 also stores the literal secret values of new sandboxes in a host secret
store instead of its database, and that store is the OS credential store (the
macOS keychain, the Linux kernel keyring, the Windows Credential Manager) unless
`managed.json`, `MSB_SECRET_STORE` or `config.json` chooses the file store under
`$MSB_HOME/secrets/`. `fbkd` passes every secret to microsandbox as a value read
from its own `secrets.yml`.

The options were:

- **Use the OS credential store.** The values are already in `secrets.yml`, so
  it protects nothing more. A daemon can't answer the keychain's access prompts,
  and a reinstalled `fbkd` is a different binary to the keychain. The `vm-tests`
  would write into the developer's own keychain.
- **Write `"secrets": { "store": "file" }` into the home's `config.json`.**
  Needs no `unsafe` code, but `fbkd` would edit microsandbox's config in a home
  the user chose with `MSB_HOME`.
- **Set `MSB_SECRET_STORE=file`** when it's unset, like `MSB_HOME`
  ([ADR 0023](0023-keep-a-firebrick-microsandbox-home-in-the-xdg-state-directory.md)).

## Decision

`fbkd` sets `MSB_SECRET_STORE=file` at startup when the variable is unset or
empty, before it starts any thread, so the SDK and the `msb` processes it spawns
use the owner-private file store in the microsandbox home. The cargo `[env]` and
`scripts/vm-tests.ps1` set it for the tests as well. A non-empty
`MSB_SECRET_STORE` and a `managed.json` override still win, but `secrets.store`
in the home's `config.json` doesn't: the variable ranks above it. `fbkd` logs
the store it uses and what chose it when it starts.

## Consequences

- DNS works on networks whose only DNS server is IPv6 link-local: the gateway
  forwards to it with the interface scope.
- Secret values live in `$MSB_HOME/secrets/managed/` instead of microsandbox's
  database, both readable only by the user, as before.
- A sandbox looks up its secrets only in the store that is active when it
  starts, so the store has to stay the same for the sandboxes in a home. A
  sandbox that `fbkd` created doesn't start under an `msb` or a shell whose
  `config.json` or `MSB_SECRET_STORE` selects the keyring.
- Sandboxes created by 0.8.4 keep their secrets in the database until they're
  recreated; `msb secret migrate` can move them.
- 0.8.5 also refreshes the gateway's upstream servers when the host's DNS
  configuration changes (superradcompany/microsandbox#2316), which may make the
  workaround of [ADR 0066](0066-point-the-guest-at-the-host-dns-servers.md)
  unnecessary.
