---
title: Troubleshooting
description: Fixes for the failures people hit most often when they install and run Firebrick.
---

Find the error you see below. Each entry names the symptom, the fix, and the
page that has the detail.

## KVM is missing or not usable

On Linux, or in a WSL distribution, `ls -l /dev/kvm` prints `No such file or
directory`, or `test -r /dev/kvm && test -w /dev/kvm && echo "KVM is usable"`
doesn't print `KVM is usable`.

- **`/dev/kvm` is missing**: enable hardware virtualization in the firmware, or
  load the KVM module for your CPU with `sudo modprobe kvm_intel` or `sudo
  modprobe kvm_amd`. On WSL, enable nested virtualization.
- **`/dev/kvm` exists, but KVM isn't usable**: add your user to the `kvm` group
  with `sudo usermod -aG kvm "$USER"`, then log out and in again. On WSL, run
  `wsl --shutdown` from PowerShell instead and open the distribution again.

See [System requirements](/docs/installation/#system-requirements) and
[Windows: run Firebrick in WSL 2](/docs/installation/#windows-run-firebrick-in-wsl-2).

## glibc is older than 2.35

The release binaries need glibc 2.35 or newer. On an older distribution, `fbk`
and `fbkd` don't start, and the dynamic loader prints lines like these, with the
versions your build needs:

```text
fbk: /lib/aarch64-linux-gnu/libc.so.6: version `GLIBC_2.33' not found (required by fbk)
```

Check your version with `ldd --version | head -1`. Use a distribution with glibc
2.35 or newer, such as Ubuntu 22.04, or build the binaries on the machine
instead; see [Installing with Cargo](/docs/installation/#installing-with-cargo)
and [Building from source](/docs/installation/#building-from-source).

## mise install fails in the sandbox

`fbk start` or `fbk run` prints mise's error and exits with a non-zero status:

```text
Error: ... mise install failed in sandbox my-project: ...
mise ERROR Failed to install npm:@openai/codexx@latest: package not found: @openai/codexx
```

The sandbox keeps running, so you can connect and fix the config. There are two
common causes:

- **A wrong tool name**, such as the typo above. Correct the name in `mise.toml`
  and run `fbk start` again, or set `mise.enabled: false` in `.firebrick.yml` to
  skip the install.
- **A host the network policy blocks.** With `network.enforce: true`, mise can
  only download from the hosts you allow, and the error names the blocked host.
  Find the hosts with `fbk network log`, allow them with `fbk network allow`,
  and run `fbk start` again. Each failed attempt only reaches the first blocked
  host, so repeat this until the install succeeds.

See
[Installing an agent for the project](/docs/agents/#installing-an-agent-for-the-project)
and
[Installing with the network policy enforced](/docs/agents/#installing-with-the-network-policy-enforced).

## mise can't verify the attestations of a tool

With the network policy enforced, `mise use` or `mise install` of a tool such as
`uv` fails while it verifies the download, even with the `mise` and `github`
presets applied before the `mise` preset included `tuf-repo-cdn.sigstore.dev`:

```text
mise ERROR Failed to install aqua:astral-sh/uv@latest: GitHub artifact attestations verification failed: ... Trust root error: TUF error: TUF repository load failed: transport error: timestamp.json not found
```

mise checks the tool's GitHub attestations against Sigstore's trust root, which
it downloads from `tuf-repo-cdn.sigstore.dev`. `fbk network log` shows that host
as denied. `.firebrick.yml` keeps the rules a preset had when you applied it, so
apply the `mise` preset again to add the host, and install the tool again:

```sh
fbk network presets apply mise
```

Or allow just that host:

```sh
fbk network allow tuf-repo-cdn.sigstore.dev
```

See
[Installing with the network policy enforced](/docs/agents/#installing-with-the-network-policy-enforced).

## fbk run fails with session failed to start

`fbk run <command>` exits with:

```text
Error: code: 'Internal error', message: "session failed to start"
```

The command couldn't start in the sandbox. Most often it isn't installed there,
for example an agent you installed with `mise use -g` before `fbk rm` or `fbk
upgrade`, which delete the sandbox's disk. Check whether the sandbox has it:

```sh
fbk run -- bash -lc 'command -v claude'
```

When that prints nothing, install the command, or pin it in the project's
`mise.toml` so every sandbox gets it. The `fbkd` log has the reason, such as
`spawn "claude": No such file or directory`; see
[File locations](/docs/configuration/#file-locations) for where it is.

See [Installing an agent](/docs/agents/) and
[Sandbox lifecycle](/docs/lifecycle/).

## A host port is already in use

`fbk start` prints a warning, and the sandbox still starts without that forward:

```text
warning: couldn't forward localhost:3000: <reason>
```

`fbk port forward` fails with `couldn't forward localhost:<port>: <reason>` and
changes nothing. Free the port and run `fbk start` again.

See [Forwarding ports](/docs/networking/#forwarding-ports).

## The browser warns about the certificate of a forwarded port

Run `fbk cert trust` and restart the browser. On Linux, Chrome and Firefox only
pick up the certificate authority when `certutil` is installed, or when they
read the system store, as on Arch; `fbk cert trust` prints a note when it
skipped them. If the browser warned only after an update or a restart of `fbkd`,
check its log for `replaced the localhost certificate authority`: it then made a
new CA, which you have to trust again.

When the page doesn't load at all, the daemon log says `the TLS handshake with
the guest failed`: the dev server serves plain HTTP, so open it with `http://`,
or it requires client certificates or old TLS versions, which don't work through
a forward.

See [HTTPS dev servers](/docs/networking/#https-dev-servers).

## SSH sessions start in /bin/sh and SHELL isn't set

SSH sessions run in `/bin/sh`, and clients that require `SHELL`, such as the
Codex desktop app, can't work. A sandbox created by Firebrick 0.9 or earlier
runs SSH sessions this way. Recreate it:

```sh
fbk rm --force
fbk start
```

See [SSH host names](/docs/editor-support/#ssh-host-names).

## The daemon doesn't restart after an upgrade

After you upgrade from Firebrick 0.9.0 or earlier, an `fbk` command prints:

```text
the firebrick daemon is older than fbk <version> and can't be restarted by fbk; stop the fbkd process and try again
```

Stop the old daemon once. Sandboxes keep running, and the next `fbk` command
starts the new daemon:

```sh
pkill -TERM -x fbkd
```

On Windows, run `Stop-Process -Name fbkd` instead. When the restarted daemon
still has another version, the `fbkd` next to `fbk`, or on your `PATH`, isn't
the one you installed; `fbk` names the binary it started, so you can replace it.

See
[Upgrading and uninstalling](/docs/installation/#upgrading-and-uninstalling).

## A paused sandbox can't be started or upgraded

`fbk` refuses to act on a paused sandbox:

```text
sandbox my-project is paused; try again once it has stopped
sandbox my-project is paused; stop it before upgrading
```

There's no resume command. Stop the sandbox with `fbk stop`, then run `fbk
start` or `fbk upgrade` again.

See [`fbk upgrade`](/docs/command-line-reference/#fbk-upgrade).

## Cilium or IPsec tools fail with Protocol not supported

Cilium in a Kind cluster inside the sandbox, `ip xfrm` and other IPsec tools
fail with `Protocol not supported` (`EPROTONOSUPPORT`) when they open a
`NETLINK_XFRM` socket. Check whether your sandbox has the socket with:

```sh
python3 -c 'import socket; socket.socket(socket.AF_NETLINK, socket.SOCK_RAW, 6).close()'
```

It prints nothing when the socket works, and fails with `OSError: [Errno 93]
Protocol not supported` when it doesn't.

The release archives and the Homebrew formula ship their own sandbox kernel with
the options that Kind needs with Cilium or with kube-proxy, so the socket works,
also with the Linux release in WSL 2. `fbkd` installs that kernel when it
starts, and `fbk` restarts a daemon of an older version for you. A running
sandbox keeps the kernel it booted with, so if the check fails after an upgrade,
restart the sandbox:

```sh
fbk stop
fbk start
```

With binaries you built with `cargo install`, the sandbox runs microsandbox's
kernel, which is built without `CONFIG_XFRM_USER` and can't load modules. There,
run Kind with its default network plugin, `kindnet`, instead of Cilium: remove
`disableDefaultCNI: true` from the `networking` section of your Kind config, or
create the cluster without a config:

```sh
kind create cluster
```

A build from source gets the kernel with `mise run install-dev`; see
[Building from source](/docs/installation/#building-from-source).
