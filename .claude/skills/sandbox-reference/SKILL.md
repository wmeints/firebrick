---
name: sandbox-reference
description: "Look up how the microsandbox crate behaves before relying on it: its API for creating, starting, modifying and exec'ing into sandboxes, secrets, network policy, SSH, runtime setup and on-disk state. Use when changing code in crates/daemon that calls microsandbox, when designing a feature that depends on what microsandbox can or can't do, or when debugging a microsandbox error."
---

# Sandbox reference

`fbkd` drives sandboxes through the `microsandbox` crate. Its docs site doesn't
cover everything the code relies on, so answer questions from the crate source
of the exact version in `Cargo.lock`, and start from the facts below instead of
rediscovering them.

## Find the source

Read the version from the lockfile, never from `crates/daemon/Cargo.toml` (it
holds the minimum version) or from a version you remember:

```bash
V=$(grep -A1 '^name = "microsandbox"$' Cargo.lock | sed -n 's/^version = "\(.*\)"/\1/p')
R=$(ls -d ~/.cargo/registry/src/index.crates.io-*/ | head -1)
M=${R}microsandbox-$V/lib            # the SDK
N=${R}microsandbox-network-$V/lib    # network policy, secrets proxy, TLS
```

Run `cargo fetch` if the directories don't exist. Search with `grep -rn` and
read with the Read tool. To answer a broad question, give an `Explore` agent the
paths above.

| Topic                           | Where                                                         |
| ------------------------------- | ------------------------------------------------------------- |
| `Sandbox` (get, list, remove)   | `$M/sandbox/mod.rs`                                           |
| Create-time settings            | `$M/sandbox/builder.rs` (`SandboxBuilder`)                    |
| Start, stop, status of a record | `$M/sandbox/handle.rs` (`SandboxRecord`)                      |
| Change an existing sandbox      | `$M/sandbox/modify.rs`                                        |
| Exec and PTY sessions           | `$M/sandbox/exec/`, `exec_stream_with` in `$M/sandbox/mod.rs` |
| SSH server                      | `$M/sandbox/ssh.rs`                                           |
| Runtime install and version     | `$M/setup/`                                                   |
| Errors                          | `$M/error.rs` (`MicrosandboxError`)                           |
| Home dir, db and config paths   | `${R}microsandbox-utils-$V/lib/lib.rs`, `$M/config/`          |
| Network rules                   | `$N/model/policy/` (`builder.rs`, `types.rs`)                 |
| Secret substitution in requests | `$N/engine/secrets/handler.rs`                                |
| Policy evaluation, DNS queries  | `$N/model/policy/types.rs`, `$N/engine/dns/forwarder.rs`      |
| Deny responses                  | `$N/engine/tcp/proxy.rs`, `$N/engine/netstack/poll.rs`        |

## How firebrick uses it

All calls live in `crates/daemon/src`. Reuse these before adding new ones:

- `sandboxes/` - `Sandbox::builder(..).image().cpus().memory().label()
  .volume()` and `.init(..)` to create, `records::get` and `records::list_with`
  (paged, filtered by label) for `SandboxRecord`s, `connect_or_start_detached`,
  `stop`, `remove`, `status_snapshot`, and `modify().label(..)`.
- `sandboxes/provision/network.rs` - `NetworkPolicy::builder()` from the
  `microsandbox-network` crate (`microsandbox` doesn't re-export the rule
  builder or `Destination`), and `builder.network(|n| n.policy(..).tls(|t|
  t).http(..))` at create time.
- `secrets.rs` - `builder.secret(..)` at create time, and `modify().secret(..)`
  / `modify().remove_secret(..)` on existing sandboxes.
- `server/attach.rs` - `exec_stream_with(command, |e| e.args(..).stdin_pipe()
  .tty(true))` for `fbk run`.
- `guest/open.rs` - a long-running `exec_stream_with("sh", ..)` per sandbox as a
  guest-to-host channel: the relay echoes lines from a FIFO and `fbkd` reads its
  stdout, because the network policy and vsock routes are fixed at create time
  (ADR 0026).
- `server/tunnel.rs` / `ssh.rs` - `microsandbox::sandbox::ssh::SshServer` behind
  `fbk ssh-proxy`.
- `runtime.rs` - `setup::ensure_runtime`, `setup::install_runtime` and
  `setup::resolve_runtime_version` with the runtime embedded through the
  `embed-binaries` feature.

## Known behavior

Verified against microsandbox 0.7.11, with the names of 0.8.4 (see **SDK 0.8**).
Items about the guest agent or the embedded runtime, such as the exec `PATH`,
`/run`, vsock, devpts and the TTY exit race, were verified on 0.7.8 by running
VMs and only checked against the 0.7.11 host source. Recheck an item in the
source before you build on it when `Cargo.lock` has a newer version.

**SDK 0.8**

- `SandboxHandle` is now `SandboxRecord`, and `Snapshot` (one capture) is now
  `Checkpoint`; `Snapshot` is the history of captures of a sandbox. A forced
  `remove(true)` of a capture is `Checkpoint::destroy(true)`.
- `Sandbox::get` and `Sandbox::list_with` return `Sandbox` resources, not
  records. Their first guest operation (exec, fs, SSH, `ensure_running`)
  connects to a running sandbox and starts a stopped one **attached** to the
  calling process (`prepare_runtime` in `$M/sandbox/readiness.rs`), and their
  `config()` and `status()` look the sandbox up again on every call.
  `firebrick-daemon` reads records through `configured_context().sandbox_ops()`
  in its `records` module instead (ADR 0071), like microsandbox's own CLI.
- `Sandbox::config()` is async and returns a `SandboxConfigInspection`; use
  `local_spec()` for the `SandboxSpec`. `records::spec` wraps that.
- `Sandbox` is `#[must_use]`: dropping the owner of an attached run stops the VM
  through its watchdog pipe. A detached create or start disarms that
  (`finish_detached_creation`), so dropping its `Sandbox` keeps the VM running.
- `Sandbox::remove(name)` is an associated function; the record's `remove()`
  removes a stopped sandbox.

**Lifecycle**

- `start_detached()` on a sandbox that is already running fails with
  `MicrosandboxError::SandboxStillRunning`. `connect_or_start_detached()`
  connects to a running sandbox, waits for a starting one, starts a stopped one,
  absorbs that race, and rejects draining and paused sandboxes.
- `SandboxRecord::pause()` suspends a running VM without a snapshot and its
  status becomes `Paused`; `resume()` continues the same processes
  (`$M/sandbox/pause.rs`). firebrick never pauses sandboxes itself, but `msb`
  can, so code that stops or recreates a sandbox has to expect `Paused`.
- The database never stores `Paused`. Looking up and listing records ask the
  runtime of a `Running` sandbox for its pause state with a 250 ms timeout and
  report `Running` when it doesn't answer (`projected_status` in
  `$M/sandbox/pause.rs`), so `status_snapshot()` can't be trusted to tell a
  paused sandbox apart on a busy host. `SandboxRecord::pause_state()` asks
  without a timeout; `current_status` in `sandboxes/status.rs` uses it.
- A failed request to a runtime's control endpoint closes microsandbox's shared
  session to it, and the next caller on that session fails with `ClientError {
  kind: Closed, delivery: NotSent }`. Only the request after that opens a new
  session, so retry such an error.
- Listing rejects an empty cursor. Only call `.cursor(..)` with the cursor of
  the previous page.
- Listing reads a page of rows and then reconciles each sandbox with its runtime
  state (`$M/context/local/sandbox/mod.rs`, `list_sandbox_handle_state` and
  `reconcile_sandbox_runtime_state`). When another process removes a sandbox in
  between, the whole listing fails with `SandboxNotFound`. `sandboxes::list_all`
  starts the listing over in that case. Verified on 0.8.4.
- `.init(path)` hands PID 1 to an init binary in the image after agentd's setup.
  `.init("auto")` probes common init paths and refuses to boot an image that has
  none, so firebrick passes an explicit path (ADR 0007).

- Every `msb` process runs a metrics sampler, by default once per second
  (`run_metrics_sampler` in `microsandbox-runtime`). It calls `mincore` over all
  guest memory, which costs about 10% of a host core for an idle 4 GiB sandbox
  on macOS. `SandboxBuilder::disable_metrics_sample()` turns it off; `modify()`
  can't change it. `fbkd` turns it off (ADR 0060). Verified on 0.7.14.

**Image pull progress**

- `SandboxBuilder::create_detached_with_pull_progress()` returns a
  `PullProgressHandle` and a `JoinHandle` of the create. Events are sent with
  `try_send` into a channel of 1024, so they can be dropped. A pull from cached
  image metadata sends only `Resolving`, `Resolved` and `Complete`; a layer
  whose tarball is cached sends `LayerDownloadComplete` with its full size and
  no `LayerDownloadProgress`. `Resolved.total_download_bytes` is `None` when the
  manifest has no layer sizes. `fbkd` turns them into progress in
  `sandboxes/provision/pull.rs` (ADR 0024).
- A failed pull returns `MicrosandboxError::Image(ImageError::Registry(..))`
  with an `oci_client::errors::OciDistributionError`. Docker Hub and GHCR answer
  an unknown repository with `UnauthorizedError`, an unknown tag with
  `RegistryError` whose envelope has `ManifestUnknown`, and an unreachable host
  gives `RequestError`. Neither type is re-exported by `microsandbox`, so the
  daemon depends on `microsandbox-image` and `oci-client` directly (ADR 0025). A
  failed pull leaves no sandbox behind.
- The SDK has no call that only pulls an image: `Image` can get, list, inspect,
  load, save and remove images, but the pull runs inside a create. The default
  `PullPolicy::IfMissing` uses a cached tag without asking the registry; use
  `.pull_policy(PullPolicy::Always)` to notice a tag that moved. `fbkd` pulls
  for `fbk upgrade` by creating and removing a probe sandbox (ADR 0041).
- A sandbox's config stores the manifest digest of the image it was created from
  as `manifest_digest`, also after a create from a snapshot, but the field is
  `pub(crate)`. Read it from `SandboxRecord::config_json()`.
  `config().spec.image` is `RootfsSource::Oci` with the reference as created; a
  create from a snapshot sets it to the snapshot's reference.

**Volumes**

- `.volume(path, |m| m.owned_with(|v| v.disk().size(mib)))` attaches a
  sandbox-owned ext4 disk (`/dev/vdX`, virtio-blk) at `path`. Microsandbox
  formats it at create time as
  `$MSB_HOME/sandboxes/<name>/owned-volumes/<id>/disk.raw`, keeps it across
  stops and restarts and deletes it on `remove()`. The size must be positive.
  The sandbox's `config().spec.mounts` lists it as `VolumeMount::Owned` with
  `OwnedVolumeStorage::Disk { capacity_mib }`. `fbkd` puts Docker's data on such
  a disk because the root filesystem is overlayfs (ADR 0015).
- The overlayfs root's writable layer sits on a sandbox-owned ext4 root disk
  (`upper.ext4`). Without `.root_disk(mib)` it gets
  `DEFAULT_OCI_UPPER_SIZE_MIB`, 4 GiB. `.root_disk(..)` needs an OCI image set
  first, so call it after `.image(..)`. The config stores it as
  `RootfsSource::Oci(oci).root_disk`: `None` or `RootDisk::Managed { size_mib:
  None }` means 4096 MiB. A sandbox created from a snapshot gets `Managed {
  size_mib: None }`, also when the snapshot's disk is larger; `fbkd` records the
  old size afterwards with `modify().root_disk_size(..).next_start()`. `fbkd`
  sizes it from `volumes.root` (ADR 0059).

- Every bind mount gets a guest-write quota: `MountBuilder::quota(mib)`, or
  `DEFAULT_BIND_QUOTA_MIB` (4 GiB) without it (`$M/runtime/spawn.rs`). It counts
  what the guest adds beyond the directory's size at its first write after a
  boot; past it writes fail with `ENOSPC`. The count isn't lowered on delete,
  but at the limit the passthrough filesystem walks the tree for the real size
  (`microsandbox-filesystem-$V/lib/backends/passthroughfs/quota.rs`). It's
  stored as `VolumeMount::Bind { quota_mib }` and `modify()` can't change it.
  `fbkd` sets the workspace's from `volumes.workspace` (ADR 0072). Verified on
  0.8.4 from the source.

**Guest kernel**

- The guest kernel is the prebuilt `libkrunfw` of the microsandbox release
  (`bundle_download_url(PREBUILT_VERSION, ..)` in `$M/build.rs`), built from the
  `krunfw` branch of `superradcompany/libkrunfw`. Its configs
  (`config-libkrunfw_<arch>`) set no `CONFIG_MODULES`, so a missing feature
  can't be loaded at runtime; it has to be enabled upstream.
- `CONFIG_XFRM_USER` isn't set, so opening a `NETLINK_XFRM` socket fails with
  `EPROTONOSUPPORT`. Cilium, `ip xfrm` and IPsec tools don't work (#316;
  upstream fix superradcompany/libkrunfw#44). Verified on 0.7.16.

**Guest filesystem**

- `/run` isn't a tmpfs: it sits on the overlayfs root, whose upper layer
  persists across `stop` and `start`. PID files, sockets and other runtime state
  from the previous boot are still there after a restart, and a stale PID can
  match an unrelated process in the new boot. An init that starts daemons must
  remove their runtime state first; `firebrick-base` removes `/run/docker.pid`,
  `/run/docker` and `/run/containerd` before it starts `dockerd` (ADR 0016).
- `SandboxBuilder::script(name, content)` stores a script in the spec; the
  runtime writes it to the sandbox's `runtime/scripts/` on the host at every
  spawn and the guest sees it at `/.msb/scripts/<name>`. Exec sessions get
  `/.msb/scripts` first on `PATH`, so a script shadows a guest program of the
  same name. `fbkd` uses a `firebrick-clipboard` script as the marker of
  sandboxes that share the host clipboard (ADR 0048).
- A guest connection to vsock CID 2 fails both on a port without a route and on
  a route whose host socket nobody listens on, so the guest can't tell the two
  apart from the failure.

**Changing existing sandboxes**

- `modify()` changes cpus, max_cpus, memory, max_memory, root disk size, env,
  labels, workdir, secrets and published ports. Use `.next_start()` or
  `.restart()` to choose when changes apply. It can't change the shell or the
  scripts, so those need a recreate.
- `modify().root_disk_size(mib)` only grows a managed or flat root disk: a
  smaller or equal size fails the apply with a conflict. On a stopped sandbox
  `apply()` grows `upper.ext4` right away and keeps its contents; a running one
  needs `.next_start()` and grows on the next boot. Verified on 0.7.14, also on
  a sandbox recreated from a snapshot that has booted once.
- `SandboxBuilder::env` and `modify().env(..)` reject the `MSB_` prefix, an
  empty key, `=` or NUL in a key and NUL in a value (`validate_env`); create,
  start and modify all check this. At create time microsandbox merges the
  image's variables into `config().spec.env` (`merge_image_defaults`), so the
  stored list mixes image and builder variables; `fbkd` names its own in the
  `firebrick.env` label. Env has no live path: `modify().env(..)` /
  `.remove_env(..)` on a running sandbox need `.next_start()` or `.restart()`,
  and every exec merges `spec.env` with its own env (`build_exec_request`).
- The network policy has no `modify()` setting: it's fixed when the sandbox is
  created. Changing rules means recreating the sandbox, which `fbkd` does from a
  disk snapshot (ADR 0021).
- A label change on a running sandbox applies live: `apply()` without a policy
  stores it in both the saved and the active config, without restarting the VM.
  Only a running sandbox without an active config snapshot still needs
  `.restart()`. With `.next_start()` it's stored right away and visible through
  `records::get(..)` and `.config()`, without restarting the VM; `fbkd` stores
  `firebrick.ports` this way.
- Published ports (`SandboxBuilder::port`) target the guest's interface IP, not
  its loopback, so `fbkd` forwards ports through SSH `direct-tcpip` instead (ADR
  0019). `modify().port(..)` / `.remove_port(..)` can change them, but only with
  `.restart()` or `.next_start()`.

**Snapshots**

- A snapshot group is bound to the sandbox instance it first captured. A sandbox
  recreated under the same name is a new instance, so
  `Checkpoint::builder(..).from_sandbox(name)`, which files the capture in a
  group named after the sandbox, fails the second time with
  `InvalidConfig("snapshot group is bound to another sandbox instance ..")`.
  `SandboxRecord::snapshot_with(group, |c| c.initial_checkpoint(name))` captures
  into a new group instead, and `Snapshot::open(group_dir).remove()` removes the
  group with its checkpoints. `fbkd` uses one group per recreate. Verified on
  0.8.4.
- `Checkpoint::builder(name).from_sandbox(sb).create()` takes a disk snapshot:
  the root disk's writable layer and the sandbox-owned volumes, such as the
  Docker disk. Stop the sandbox first. `.full()` also captures memory and
  devices; firebrick doesn't use it.
- The snapshot is filed in a group named after the source sandbox. A bare name
  selects a group head, not the snapshot, so `Checkpoint::open`,
  `Checkpoint::remove_by_reference` and `override_snapshot` with the snapshot's
  own name fail with `SnapshotNotFound`. Use the path from `Checkpoint::path()`.
- `SandboxBuilder::override_snapshot(snapshot)` (public, `#[doc(hidden)]`) takes
  the root filesystem from the snapshot and keeps every other builder setting:
  labels, init, workdir, mounts, resources, secrets and network. The snapshot's
  owned volumes replace builder mounts at the same guest path, so a
  `.volume(..owned..)` at the same path gets the captured disk back. Calling
  `.image(..)` afterwards makes the create fail with `from_snapshot is mutually
  exclusive with explicit rootfs configuration`; `.override_image(..)` drops the
  pending snapshot instead. The new sandbox copies the snapshot's payloads, so
  the snapshot can be removed right after it boots.
- A snapshot pins its image by manifest digest, so it can't move to another
  image: a create with another resolved digest fails with `snapshot image digest
  mismatch`, `.image(..)` after `override_snapshot` fails the create, and
  `RestoreBuilder` has no image setter. Owned volumes are formatted empty at
  create time and only come back together with the snapshot's root filesystem; a
  sandbox created from a snapshot keeps its owned disk as a qcow2 chain
  (`runtime/owned-disks/`) instead of a `disk.raw` (ADR 0041).
- `RestoreBuilder` also restores a snapshot, but has no setters for init,
  labels, env, workdir or secrets.
- `Sandbox::remove()` doesn't remove the sandbox's snapshots.
- `Checkpoint::remove_by_reference` takes an exclusive `flock` on the snapshot's
  entry in `<group>/.msb-leases/` and fails right away with
  `MicrosandboxError::Custom("snapshot is in use by an active operation: ..")`
  while any reader holds it, such as a listing or a create from the snapshot in
  another task or process (`$M/context/local/snapshot/store.rs`). Removing a
  whole group with `Snapshot::remove` reports a reader of one of its checkpoints
  as `MicrosandboxError::SnapshotIntegrity("checkpoint is in use by an active
  reader: ..")` instead (`group/remove_history.rs`). Neither waits, so
  `remove_snapshot` in `sandboxes/recreate.rs` tries again on both. Verified on
  0.8.4.

**Secrets**

- The guest only sees a placeholder such as `$MSB_GH_TOKEN`. The host proxy
  swaps in the real value on requests to the secret's allowed hosts, including
  inside decoded `Authorization: Basic` credentials, so git over HTTPS works.
- Since 0.8.5, create and modify move a `.value(..)` secret into a host secret
  store and keep only a `SecretSource::Store` reference (`msb-managed/<..>`) in
  the database; the SDK resolves it when it spawns the VM. The store is the OS
  credential store (macOS keychain, Linux kernel keyring, Windows Credential
  Manager) unless `managed.json`, `MSB_SECRET_STORE` or `config.json`
  `secrets.store` says `file`, which keeps it under `$MSB_HOME/secrets/`. `fbkd`
  and the tests use `file` (ADR 0073). Entries without a `source`, from 0.8.4
  and earlier, keep their inline value and still start. Verified on 0.8.5 from
  the source.

**Network**

- Rules are an ordered list and the first match decides. Destinations are
  `.ip(..)` (stored as a /32 or /128 `Cidr`), `.cidr(..)`, `.domain(..)` and
  `.domain_suffix(..)`, which also matches the domain itself and its subdomains.
  There is no `*.example.com` wildcard syntax, and a suffix with a single label
  such as `com` fails to build.
- `NetworkPolicy::default()` is `from_profiles([NetworkProfile::Public])`: DNS
  plus the `Public` group, with default egress deny. `Private` (RFC 1918, ULA,
  CGN `100.64.0.0/10`), `Loopback`, `LinkLocal` and `Host` aren't allowed, so a
  sandbox without `enforce` can't reach the LAN. Only an IP or CIDR allow rule
  in an enforced policy reaches it.
- DNS rebinding protection (`rebind_protection`, on by default) answers
  `NXDOMAIN` when a DNS answer contains a private or reserved address that no
  explicit allow rule for an address covers (`policies_allow_rebind_address` in
  `$N/engine/dns/forwarder.rs`). Only `Cidr` (IP) and `Group` rules without
  ports count; domain rules don't, so a host name that resolves to a LAN address
  needs an IP or CIDR rule. It also applies to queries the guest sends to its
  own resolver, such as `1.1.1.1`.
- `NetworkPolicy::builder().default_deny()` also denies ingress; use
  `.default_egress(Action::Deny)` to deny only egress.
- Domain rules also match DNS queries to the sandbox's resolver: a domain deny
  rule makes the name return NXDOMAIN. `Rule::allow_dns()` allows UDP/TCP 53 to
  the gateway; without it, a default-deny policy resolves nothing.
- The netstack intercepts all guest UDP and TCP port 53 traffic, whatever the
  destination. A query to the gateway goes to the host's DNS servers, which the
  forwarder reads once when the VM starts (`read_host_dns_servers`, or the
  system's DNS client per query on Windows) and never refreshes. A query to any
  other address takes the "direct path": the policy must allow port 53 to that
  address (otherwise NXDOMAIN, an answer, so glibc doesn't try its next server;
  an IP or CIDR deny rule without ports before the allow rule also denies it),
  and the forwarder then opens a new client per query, after the same domain
  rules, rebind protection and resolved-address cache. The UDP clients open a
  new socket per query; the gateway path caches its TCP client. `fbkd` uses the
  direct path to follow the host's DNS servers (ADR 0066). Verified on 0.7.15.
- Up to 0.8.4 the forwarder dropped the zone of a scoped link-local host server
  such as `fe80::1%en0`, so a host with only such a server resolved nothing in
  the guest (#358). 0.8.5 keeps it (superradcompany/microsandbox#2255) and also
  re-reads the host's servers when its DNS configuration changes (#2316).
  Verified on 0.8.5 from the source only.
- `SandboxBuilder::disable_network()` removes the guest's network device
  (`spec.network.enabled = false`) and sets `NetworkPolicy::none()`. Nothing in
  the guest resolves or connects. `builder.secret(..)` afterwards only turns TLS
  interception on and doesn't bring the device back, so creating such a sandbox
  with secrets works. Exec sessions, the SSH server and its `direct-tcpip`
  forwards still work, because they go through agentd, not the guest network.
  `fbkd` uses it for `network.enabled: false`.
- `builder.network(..)` starts from the network config set so far, so it can be
  combined with `builder.secret(..)`. `.tls(|t| t)` replaces the TLS settings
  with interception on port 443 enabled. Secrets turn interception on too.
- The guest trusts the interception CA in its system store
  (`/etc/ssl/certs/ca-certificates.crt`), so `curl` in a Debian image accepts
  intercepted HTTPS.
- With `trust_host_cas`, the `msb` process, not the SDK, collects the host's
  roots with `rustls_native_certs` at every boot (`collect_host_cas` in
  `$N/engine/tls/host_cas.rs`), without filtering, and writes them to
  `/.msb/tls/host-cas.pem`; the guest agent appends them to the system bundle as
  well. On Windows they include legacy roots such as VeriSign's MD2-signed Class
  3 root, whose self-signature OpenSSL 3 and Node can't verify, so
  `trusted_cas.rs` leaves such roots out of Firebrick's bundle. Verified on
  0.7.16.
- `.http(|h| h.deny_response(true).deny_message(..))` answers a denied HTTP/1.x
  request, also over intercepted HTTPS, with `403 Forbidden` and the message
  (`{host}` is the denied host). Since 0.7.11 this needs
  `.deny_response_format(HttpDenyResponseFormat::Text)`: the default JSON format
  ignores `deny_message` and answers
  `{"code":"network_policy_denied","message":..,"domain":..}`, with the message
  from `network_deny_message` used as-is, without `{host}`. Deny responses are
  on by default, so a sandbox without `.http(..)` gets the JSON page. Secret
  violations only get a deny response in JSON format. The network deny response
  is only sent when the walk ends at the default deny. A domain deny rule defers
  when the connection opens, and when no later rule can allow the flow
  microsandbox treats it as an explicit deny: the connection is reset without
  the page, for every denied host, as soon as the policy has any domain deny
  rule. IP and CIDR denies and non-HTTP traffic are reset or closed.
- Strict mode (`NetworkConfig::strict`) is on by default: a host allowed only by
  a domain rule is only reachable over HTTP(S) whose host name can be checked,
  so SSH to `github.com:22` needs an IP or CIDR rule. With interception on, QUIC
  (UDP/443) is dropped.
- microsandbox has no event API for denied connections; it only logs them at
  `debug` level.
- On hosts without IPv6 egress, the guest still gets IPv6 and its IPv6
  connections are reset. `firebrick-base` disables guest IPv6 (ADR 0007).

**SSH**

- The SSH server needs no `sshd` in the guest and supports exec, PTY, SFTP and
  `direct-tcpip` port forwarding. It doesn't support agent forwarding (see
  `docs/architecture/11-risks-and-technical-debt.md`).
- `direct-tcpip` connects through agentd from inside the guest, so
  `127.0.0.1:<port>` is the guest's loopback; the login user doesn't matter. A
  rejected channel (nothing listening) is logged by microsandbox at `debug`.
- The server runs every session with `spec.runtime.shell` (default `/bin/sh`):
  `<shell>` for an interactive session, `<shell> -c <command>` for a command
  (`start_exec` in `$M/sandbox/ssh.rs`). It sets no `SHELL` and doesn't read the
  login shell from `/etc/passwd`; the env is `spec.env` plus the client's
  `SetEnv`. `SandboxBuilder::shell(..)` sets the shell; `fbkd` points it at its
  `firebrick-login` script (ADR 0054).
- `server_with(|o| o.host_key(key).authorized_key(base64))` takes in-memory
  keys, so an in-process client needs no key files. `sb.ssh().connect()` returns
  an `SshClient` without access to its `russh` handle, so it can't open
  `direct-tcpip` channels; `forward/ssh.rs` connects its own `russh` client.

**Terminals**

- A TTY exec without a `TERM` env gets the host process's `TERM` (or `xterm`
  when it's unset or `dumb`), so `fbkd` passes on the terminal it was started
  from. `server/attach.rs` sets `TERM` explicitly.
- The SSH server sets `TERM` in the guest from the client's PTY request
  (`ssh.rs`), so the host side can't choose it for SSH sessions.
- An exec stream ends at `ExecExited`: the reader in
  `$M/sandbox/exec/session.rs` stops there and drops anything after it. On a TTY
  exec the guest agent can report the exit before it has read the last terminal
  output, so output written as the process exits, such as curl's `-w` status
  code, is sometimes lost. The `vm-tests` wait in the shell after such a command
  (`fetch` in `tests/grpc.rs`).

- agentd opens a TTY exec's terminal as root and doesn't chown it to the session
  user, and mounts devpts without `gid` or `mode`, so `/dev/pts/N` is
  `root:root` `600`. A non-root session can't open its own terminal by path
  (`stty -F $(tty)` fails with `Permission denied`). `firebrick-base`'s init
  remounts devpts with `gid=1000,mode=0660` (ADR 0039).
- agentd sends `ExecExited` for a TTY exec only after the terminal reads EOF,
  that is, after every process holding the terminal has closed it
  (`pty_reader_task` in `crates/agentd/lib/session.rs` upstream). A background
  process that keeps the terminal open keeps the session, and `fbk run`, open
  after the shell exits.

**Host state**

- State lives in `$MSB_HOME`: `bin/msb`, `db/msb.db`, `config.json`,
  `sandbox-tls/<id>/` (since 0.8 each sandbox's own interception CA, created
  with the sandbox; on Windows possibly in a store in the user's profile; 0.7
  shared one CA in `tls/`) and `sandboxes/<name>/logs/`. microsandbox falls back
  to `~/.microsandbox`, but `fbkd` sets `MSB_HOME` to firebrick's own home,
  `$XDG_STATE_HOME/firebrick/msb` (`~/.local/state/firebrick/msb`), when it's
  unset or empty (ADR 0023). Sandboxes from firebrick 0.3.0 and earlier stay in
  `~/.microsandbox`.
- `LocalBackend::builder().home(..)` with `set_default_backend` only moves the
  home of the SDK process. The `msb` VM processes it spawns only inherit the
  environment and resolve paths such as the TLS interception CA from `MSB_HOME`,
  so changing the home means setting `MSB_HOME`.
- Unix sockets live under `MSB_HOME`, and their paths can't be longer than 108
  bytes, so an isolated `MSB_HOME` needs a short path under `/tmp`. The session
  scratchpad is too long.
- A newer `msb` migrates `db/msb.db` in place, and an older crate then fails
  every call with "database schema is newer than this msb binary". In firebrick
  that surfaces as `Internal: failed to list sandboxes`. `.cargo/config.toml`
  sets `MSB_HOME=/tmp/firebrick-msb` for cargo commands so the tests don't use
  the user's database; never move or change `~/.microsandbox` to make them pass.
- To run firebrick or `msb` against real VMs, use the `smoke-test` skill. It
  isolates `MSB_HOME` and the daemon from the user's, and loads locally built
  images with `msb load`, so no registry is needed.

**Windows (preview)**

Verified on Windows 11 x64 with WHP and microsandbox 0.7.8 (ADR 0050, 0051).

- The runtime is `msb.exe` and `libkrunfw.dll`; `msb.exe run` boots VMs with WHP
  enabled and no other setup.
- A vsock route's host path must be a local named pipe (`\\.\pipe\<name>`,
  checked in `$M/sandbox/builder.rs`), and only stream routes work. microsandbox
  opens the pipe as a client (`WindowsNamedPipePortBackend`), so `fbkd` serves
  it.
- A bind mount host must be a plain path such as `C:\Users\me\project`. A
  verbatim `\\?\C:\...` path, which `fs::canonicalize` returns on Windows, is
  refused, so use `dunce::canonicalize`. microsandbox makes host paths absolute
  but doesn't canonicalize them.
- A detached start spawns `msb.exe` with `DETACHED_PROCESS |
  CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB` (`$M/runtime/spawn.rs`).
  In a job object without `JOB_OBJECT_LIMIT_BREAKAWAY_OK` that fails with `Io(Os
  { code: 5, .. })` ("access denied"). Cargo 1.99 runs test binaries in such a
  job, so the `vm-tests` can't boot VMs under `cargo test` on Windows; `mise run
  integration-tests` runs the binaries itself.
- With WHP a VM's memory is committed when it boots. A VM that doesn't fit in
  the free commit exits before its agent starts, with `BootStart … sandbox
  process exited (exit code: 0) before agent relay became available`.
  `scripts/vm-tests.ps1` caps the parallel tests by the free commit for that.
- `MSB_HOME=/tmp/firebrick-msb` from `.cargo/config.toml` resolves to
  `C:\tmp\firebrick-msb` on the current drive. Don't switch between that and the
  `C:\` spelling in one home; the database then fails with a disk I/O error.

**Debugging**

- `fbkd` maps many errors to a generic gRPC `Internal` status. Read the daemon
  log (`$XDG_STATE_HOME/firebrick/`, by default `~/.local/state/firebrick/`) or
  call the crate directly to see the real `MicrosandboxError`.
- `msb` reproduces behavior without firebrick, for example `msb run <image> --
  <cmd>`, `msb create --name <n> --log-level debug <image>` and `msb exec <n> --
  <cmd>`. Run it as `$MSB` inside a `smoke-test` environment, and remove what
  you create with `msb stop` and `msb rm`.

## Keep this skill current

When you confirm a new behavior or limitation that a later change could depend
on, add it under **Known behavior** in the same change. When a dependency update
changes one of the items, update or remove it.
