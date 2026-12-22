# Runtime view

Every command except `validate` starts by connecting to the daemon over
`$XDG_RUNTIME_DIR/fbkd.sock`, or on Windows the pipe
`\\.\pipe\firebrick-<SID>-fbkd`. When nobody listens on the socket, the CLI
removes a stale socket file, spawns `fbkd` and polls the socket for at most 5
seconds. `fbkd` inherits the CLI's environment without `SSL_CERT_FILE` and
`SSL_CERT_DIR`: the sandbox runtimes inherit the daemon's environment, and
microsandbox's TLS proxy trusts only the paths these variables name instead of
the host's trust store. A workspace's mise config can set them for its own
tools, with paths that hold no roots on the host, such as
`$HOME/.aspnet/dev-certs/trust:/usr/lib/ssl/certs` on macOS, and every
intercepted HTTPS request would then fail. The diagrams below show this step
once, in [Running a session](#running-a-session), and leave it out of the
others.

Once connected, the CLI asks the daemon for its version with `GetVersion`. When
it differs from the CLI's own version, the CLI prints `note: restarting the
firebrick daemon (running 0.8.0, fbk is 0.9.0)`, sends `Shutdown`, waits at most
5 seconds until it can take the daemon's lock, and connects again, which spawns
the new `fbkd`. The daemon shuts down as on SIGTERM, but refuses with
`FAILED_PRECONDITION` while an `Attach`, `SshTunnel`, `StartSandbox` or
`UpgradeSandbox` stream or an `UpdateNetwork` request is in progress; the CLI
then fails and asks the user to close the sessions. A daemon from before
`GetVersion` answers `UNIMPLEMENTED`, and the CLI asks the user to stop `fbkd`
by hand. When the restarted daemon still runs another version, the CLI fails and
names the `fbkd` binary it started (ADR 0055).

`fbkd` takes an exclusive lock on `fbkd.lock` in its data directory when it
starts, and exits when another daemon holds it. The operating system releases
the lock when the process exits, after the daemon closed its port forwards and
listeners, so a CLI that waits for the lock knows the replaced daemon is gone.

Before `fbkd` listens, it exits when the socket already exists, and then makes
sure the microsandbox runtime matches the runtime embedded in its binary. It
extracts the embedded runtime when the runtime is missing, and replaces a
runtime in the microsandbox home when its `msb` or `libkrunfw` differs from the
embedded one in any byte, so a guest kernel of the same microsandbox version is
replaced too
([ADR 0070](decisions/0070-build-the-guest-kernel-from-a-config-fragment.md)).
When `MSB_PATH` or `paths.msb` selects a runtime with another version, `fbkd`
exits instead, and the CLI reports a timeout.

The CLI resolves the sandbox name from `.firebrick.yml` in the working
directory. Without a spec file, it first asks the daemon for a sandbox with the
name older versions derived from the path, such as `home_user_my_project`, and
keeps using it when it exists. Otherwise it names the sandbox `firebrick-`
followed by the first 6 hex digits of the SHA-256 hash of the full working
directory path, such as `firebrick-d9f287`.

Before `fbk start` without a name, or `fbk run`, uses an existing sandbox, the
CLI checks that the sandbox belongs to the working directory. `GetSandbox`
returns the host directory the sandbox bind-mounts as its workspace in
`workspace_host_path`, which microsandbox stores canonicalized. The CLI compares
it with the canonicalized working directory, whether the sandbox is running,
starting or stopped. When they differ, for example because two paths share a
hashed name, the command fails without starting or attaching:

```text
Error: sandbox firebrick-d9f287 belongs to /home/user/my-project; give this directory its own name in .firebrick.yml to use a separate sandbox
```

The other commands that take the sandbox name from the working directory run the
same check before they send a request that changes the sandbox: `fbk stop` and
`fbk rm` without a name, `fbk secret set` and `fbk secret rm` with `--scope
sandbox`, every `fbk network` subcommand, and `fbk port forward` and `fbk port
rm`. Otherwise an agent that changes `name:` in `.firebrick.yml` could make the
user's next `fbk rm` delete another project's sandbox, or `fbk network` recreate
it with this workspace's rules. `fbk network` checks before it writes
`.firebrick.yml`, so a refused command leaves the file unchanged; when it can't
reach the daemon, it still writes the file, because no request reaches a sandbox
then.

A sandbox that doesn't exist yet passes, so `fbk secret set --scope sandbox`,
`fbk network` and `fbk port` work before the first `fbk start`. A sandbox
without a workspace mount, such as one created outside `fbk`, isn't checked. An
explicit name, as in `fbk start <name>`, `fbk stop <name>` and `fbk rm <name>`,
is the user's choice and isn't checked either. The check lives in the CLI rather
than in the daemon, because the daemon only knows the sandbox name, not the
directory the command runs in.

## Running a session

`fbk run <command> [args...]` makes sure the sandbox runs, then attaches the
local terminal to a command in the sandbox through the bidirectional `Attach`
stream.

```mermaid
sequenceDiagram
    actor Dev as Developer
    participant CLI as fbk
    participant D as fbkd
    participant MS as microsandbox
    participant VM as Sandbox VM

    Dev->>CLI: fbk run COMMAND [ARGS...]
    opt Daemon isn't listening
        CLI->>CLI: Remove stale socket
        CLI->>D: Spawn fbkd
        CLI->>CLI: Poll socket (max 5s)
    end
    CLI->>CLI: Resolve spec
    CLI->>D: GetSandbox(name)
    opt workspace_host_path isn't the canonical working directory
        CLI-->>Dev: Error: sandbox NAME belongs to DIR
    end

    loop Until the sandbox runs (max 120s)
        CLI->>D: GetSandbox(name)
        alt NOT_FOUND
            CLI->>D: StartSandbox(name, image, init, mise, mise_config, resources, network, mounts, workspace)
            Note over D,MS: Creates the sandbox, see Starting a sandbox
            opt Image isn't cached
                D-->>CLI: ImagePullProgress (stream)
                CLI-->>Dev: Progress bar on stderr
            end
            opt Workspace has a mise config or the sandbox has dotfiles
                D-->>CLI: MiseInstallProgress (stream)
                CLI-->>Dev: Spinner on stderr
            end
            D-->>CLI: SandboxStarted, ends the stream
        else Stopped or Crashed
            CLI->>D: StartSandbox(name, workspace)
            Note over D,MS: Starts the sandbox, see Starting a sandbox
            opt Workspace has a mise config or the sandbox has dotfiles
                D-->>CLI: MiseInstallProgress (stream)
                CLI-->>Dev: Spinner on stderr
            end
        else Starting
            CLI->>CLI: Wait 250ms and poll again
        else Stopping or Paused
            CLI-->>Dev: Error: try again once it has stopped
        else Running
            Note over CLI: Continue
        end
    end

    CLI->>D: Attach: AttachStart(name, command, args, size)
    D->>MS: records::get(name).connect()
    D->>MS: exec_stream_with(command, args, tty)
    MS->>VM: Start process with a TTY
    D->>MS: Resize TTY to the window size
    CLI->>CLI: Enable raw mode

    par Input
        loop For each read from stdin
            Dev->>CLI: Keystrokes
            CLI->>D: AttachInput(data)
            D->>VM: Write to stdin
        end
    and Window resizes
        loop For each SIGWINCH
            CLI->>D: AttachResize(width, height)
            D->>VM: Resize TTY
        end
    and Output
        loop Until the process exits
            VM-->>D: stdout / stderr
            D-->>CLI: AttachResponse(output)
            CLI-->>Dev: Write to stdout
        end
    end

    VM-->>D: Exited(code)
    D-->>CLI: AttachResponse(exit_code)
    CLI->>CLI: Restore terminal mode
    CLI-->>Dev: Exit with the process exit code
```

When the CLI disconnects before the process exits, the daemon kills the process.
The sandbox keeps running after the session ends.

The daemon runs every session with `TERM=xterm-256color`. Without it,
microsandbox passes on the daemon's own `TERM`, such as `xterm-ghostty`, which
the guest may have no terminfo entry for, so programs like `clear` fail.

## Stopping a sandbox

`fbk stop` stops the sandbox for the working directory. The sandbox and its disk
stay, so it can be started again later. `fbk stop <name>` stops the sandbox with
that name, as listed by `fbk ls`, from any directory: the CLI uses the name as
is and doesn't read `.firebrick.yml`.

`fbkd` asks the guest to shut down and gives it 30 seconds (`STOP_TIMEOUT` in
`crates/daemon/src/sandboxes/mod.rs`). When the sandbox hasn't stopped by then,
`fbkd` kills it, so a guest that ignores the shutdown can't make `fbk stop`
hang. A killed sandbox can lose writes the guest hadn't flushed to its disk yet.
Once the sandbox has stopped, `fbkd` closes its port forwards, so their host
ports are free when `fbk stop` returns. When stopping fails, the forwards stay
open, because the sandbox may still run. When the sandbox doesn't exist anymore,
for example because it was removed with `msb rm`, `fbkd` still closes the
forwards it has open for that name, for `fbk stop` and `fbk rm`.

```mermaid
sequenceDiagram
    actor Dev as Developer
    participant CLI as fbk
    participant D as fbkd
    participant MS as microsandbox

    Dev->>CLI: fbk stop [name]
    opt No name given
        CLI->>CLI: Resolve spec
    end
    CLI->>D: StopSandbox(name)
    D->>MS: records::get(name)
    alt Sandbox doesn't exist
        MS-->>D: SandboxNotFound
        D->>D: Close port forwards with that name
        D-->>CLI: NOT_FOUND
        CLI-->>Dev: Error: sandbox name doesn't exist
    else Sandbox exists
        MS-->>D: Sandbox handle
        D->>MS: stop_with_timeout(30s)
        opt Not stopped within 30s
            MS-->>D: StopTimeout
            D->>MS: kill()
        end
        MS-->>D: Stopped
        D->>D: Close the sandbox's port forwards
        D-->>CLI: StopSandboxResponse
        CLI-->>Dev: Exit 0
    end
```

## Removing a sandbox

`fbk rm [name]` resolves the name like `fbk stop` and sends `RemoveSandbox`.
microsandbox refuses to remove a sandbox that is starting, running, draining or
paused, so `fbkd` turns that refusal into `FAILED_PRECONDITION` and the CLI
explains how to remove the sandbox. With `fbk rm --force`, the request carries
`force: true` and `fbkd` first stops a live sandbox the same way as `fbk stop`,
killing it after 30 seconds. When that stop fails, `fbkd` returns `INTERNAL` and
leaves the sandbox in place. A stopped or crashed sandbox is removed with or
without `--force`. `fbkd` closes the sandbox's port forwards once the sandbox
isn't live anymore, before it removes it, so they also close when the removal
fails. After a removal, `fbkd` stops listening for the sandbox's network log and
clipboard, deletes their sockets and the network record, and syncs the SSH
config and the editors' Remote-SSH settings, so they drop the sandbox's host.

```mermaid
sequenceDiagram
    actor Dev as Developer
    participant CLI as fbk
    participant D as fbkd
    participant MS as microsandbox

    Dev->>CLI: fbk rm [--force] [name]
    opt No name given
        CLI->>CLI: Resolve spec
    end
    CLI->>D: RemoveSandbox(name, force)
    D->>MS: records::get(name)
    alt Sandbox doesn't exist
        MS-->>D: SandboxNotFound
        D->>D: Close port forwards with that name
        D-->>CLI: NOT_FOUND
        CLI-->>Dev: Error: sandbox name doesn't exist
    else Sandbox exists
        MS-->>D: Sandbox handle
        opt force and the sandbox is live
            D->>MS: stop_with_timeout(30s), then kill() on StopTimeout
            MS-->>D: Stopped
        end
        opt force or the sandbox isn't live
            D->>D: Close port forwards
        end
        D->>MS: remove()
        alt Sandbox is still live
            MS-->>D: SandboxStillRunning
            D-->>CLI: FAILED_PRECONDITION
            CLI-->>Dev: Error: sandbox name is running. Stop it with fbk stop, or remove it with fbk rm --force.
        else Sandbox is stopped
            MS-->>D: Removed
            D->>D: Delete the network log and clipboard sockets and the record
            D->>D: Sync SSH config and editor settings
            D-->>CLI: RemoveSandboxResponse
            CLI-->>Dev: Exit 0
        end
    end
```

## Starting a sandbox

`fbk start` creates the sandbox when it doesn't exist yet, or starts the
existing one. The image, init, mise setting, network rules and mounts from the
spec only apply when the sandbox is created; the `ports` apply every time, and
the `env`, the resources and a larger root disk every time the sandbox starts
(see [Setting environment variables](#setting-environment-variables),
[Changing the resources](#changing-the-resources) and
[Growing the root disk](#growing-the-root-disk)). Like `fbk run`, the CLI first
checks the status of the sandbox: it waits for a starting one (max 120s), fails
for a stopping or paused one, and sends `StartSandbox` with the spec's ports,
`env`, `resources` and `volumes.root` for a running, stopped or crashed one. The
daemon's `StartSandbox` is idempotent as well: it returns without starting a
sandbox that is already running or starting, and treats a start that loses a
race with another start as a success.

The daemon parses the `network` rules of every `StartSandbox` and rejects an
invalid one with `INVALID_ARGUMENT` before it looks up the sandbox. When it
creates a sandbox with `enforce: true`, it gives the sandbox a network policy
that checks every outgoing connection in this order: the domain deny rules, DNS
to any server, the IP and CIDR deny rules, the allow rules, then DNS to the
sandbox's resolver, and denies the rest. microsandbox matches domain rules
against DNS queries too, so a host denied by a domain rule doesn't resolve,
whichever server the guest asks, while an IP or CIDR deny rule that covers the
host's DNS server doesn't stop the guest from resolving through it. TLS
interception is on for port 443, so an HTTP or HTTPS request to a host that no
rule matched gets `403 Forbidden` with `firebrick blocked the connection to
<host>: ...`, as long as the policy has no domain deny rule; see
[Risks and technical debt](11-risks-and-technical-debt.md) for the limits.
Without enforcement the sandbox gets microsandbox's default policy
([ADR 0018](decisions/0018-enforce-egress-with-microsandboxs-network-policy.md)).
The proxy verifies upstream servers against the host's roots; on a Windows host
the daemon also writes the Mozilla roots to `tls/upstream-roots.pem` in the
microsandbox home and adds them, because Windows installs most roots only the
first time CryptoAPI needs them. A failure to write the file fails the create
with an error that names the path
([ADR 0062](decisions/0062-trust-the-mozilla-roots-upstream-on-windows-hosts.md)).
With enforcement on, `mise install` only reaches the hosts the rules allow.
Without enforcement, the policy also allows DNS to any server.

microsandbox reads the host's DNS servers only when the VM starts, so they go
stale when the host wakes from sleep or changes networks. On Linux and macOS
hosts, `fbkd` therefore points the guest's `/etc/resolv.conf` at the host's
current DNS servers, at most two reachable IPv4 servers, followed by the sandbox
gateway. It reads them from the dynamic store with `scutil` on macOS and from
`/etc/resolv.conf` elsewhere. It writes them when it starts a sandbox through
`fbk start` or `ssh`, and records them per sandbox. Every 5 seconds it reads the
host's servers again and writes them into each running sandbox whose recorded
servers differ, holding the sandbox's lock; a sandbox that fails or is busy is
tried again at the next check, and one that was recreated or restarted gets them
again. When the host's servers can't be read, the sandboxes keep theirs. It only
touches sandboxes with the `firebrick.dns` label, whose policy allows DNS to any
server ([ADR 0066](decisions/0066-point-the-guest-at-the-host-dns-servers.md)).
When the host has no such server, for example when its only DNS server is a
router's IPv6 link-local address such as `fe80::1%en0`, the guest only lists the
gateway, and microsandbox forwards its queries to that server with the interface
scope
([ADR 0073](decisions/0073-move-to-microsandbox-0-8-5-and-keep-its-secrets-in-its-file-store.md)).

With `enabled: false`, the daemon still validates the rules but creates the
sandbox without a network device, through microsandbox's `disable_network()`.
Nothing in the guest resolves or connects, whatever `enforce`, `allow` and
`deny` say, and `mise install` can't download tools. `fbk run`, `ssh
<leaf>.fbk`, port forwards and the editor integrations keep working: they use
microsandbox's agent channel, not the guest network. This differs from `fbk
network policy disable`, which keeps the network device and only stops enforcing
the rules.

Before the CLI creates a sandbox, it resolves the `host` of each entry in
`mounts` against the directory of `.firebrick.yml`, expanding `~` to `$HOME` and
`~user` to that user's home directory, and canonicalizes it. It refuses a home
directory that isn't absolute, which would resolve against the current
directory. It fails with `can't mount <path>: No such file or directory` or
`can't mount <path>: not a directory` without calling the daemon. The daemon
rejects a mount whose guest path equals the workspace path with
`INVALID_ARGUMENT` before it creates anything, and otherwise bind mounts each
directory like the workspace: owned by `1000:1000`, with host permissions
mirrored, and read-only when `readonly` is set. Starting an existing sandbox
sends no mounts.

The CLI resolves `mise.config` the same way, as long as mise isn't disabled.
When the directory has a `mise.toml`, it sends its canonical path as
`mise_config`, and the approval lists it as a read-only mount at
`/opt/firebrick/dotfiles`. When it has none, the CLI prints `warning: <path> has
no mise.toml, so the sandbox gets no dotfiles` and sends no `mise_config`. The
daemon rejects a relative `mise_config` and a user mount at
`/opt/firebrick/dotfiles` with `INVALID_ARGUMENT`, and otherwise bind mounts the
directory read-only at that path when it creates the sandbox
([ADR 0056](decisions/0056-apply-mise-dotfiles-from-a-read-only-mount.md)).

`StartSandbox` is a server-streaming RPC. When fbkd creates a sandbox whose
image isn't cached, microsandbox downloads it first, which can take minutes for
the `firebrick-base` image. fbkd creates the sandbox with
`create_detached_with_pull_progress`, adds up the downloaded bytes of the
layers, and streams them as `ImagePullProgress` messages, at most one every 100
ms, plus one for each layer that finishes, with the total from the manifest and
a last message with `complete` set. The stream ends with `SandboxStarted` once
the sandbox runs and its mise tools are installed, or with the error status. fbk
shows the progress on stderr:

```sh
$ fbk start
Creating sandbox firebrick...
Pulling ghcr.io/wmeints/firebrick-base:0.3.0 [=========>          ] 312.00 MiB / 845.00 MiB (37%)
```

When stderr isn't a terminal, fbk prints `Pulling image <ref>...` when the
download starts and `Pulled image <ref>` when it ends, without the updates in
between. An image that is cached sends no layer downloads, and starting an
existing sandbox pulls nothing, so in both cases fbk shows no pull output. When
the manifest has no layer sizes, the bar shows the downloaded bytes only. When
the pull or the start fails, fbk clears the bar and shows the error. fbkd runs
the start in a task of its own, so a client that disconnects doesn't stop it;
progress that can't be sent is dropped
([ADR 0024](decisions/0024-stream-image-pull-progress-from-startsandbox.md)).

A failed pull creates no sandbox, and the error names the image:

- The registry has no such repository or tag (`MANIFEST_UNKNOWN`, `NAME_UNKNOWN`
  or `NOT_FOUND`): `NOT_FOUND` with `failed to create sandbox: image <ref>
  doesn't exist`.
- The registry answers `401 Unauthorized`: `NOT_FOUND` with `image <ref> doesn't
  exist, or its registry needs a login`. Docker Hub and GHCR answer an unknown
  repository this way, so it can't be told apart from a private image.
- The registry can't be reached, for example because DNS or the connection
  fails: `UNAVAILABLE` with `couldn't reach the registry of image <ref>; check
  the network connection`.
- Any other registry error: `INTERNAL` with `failed to pull image <ref>`.

fbkd matches on the typed errors of `microsandbox-image` and `oci-client`
instead of their messages
([ADR 0025](decisions/0025-match-image-pull-errors-on-their-types.md)).

When `StartSandbox` creates a sandbox, or starts one that was stopped or
crashed, fbkd installs the workspace's mise tools before it returns. It looks
for `mise.toml`, `.mise.toml`, `mise/config.toml`, `.config/mise.toml` and
`.tool-versions` at the root of the mounted workspace, runs `mise trust <file>`
for each one that exists, and then `mise install --yes` once, in the workspace
and as the image's default user. It trusts each file by path, because `mise
trust --all` would also trust configs in subdirectories. Trusting the config
without asking is safe because mise runs inside the sandbox and can reach no
more than the agent already can: the guest, the workspace and the network (see
[ADR 0017](decisions/0017-trust-the-workspaces-mise-config-inside-the-sandbox.md)).
Nothing runs when the sandbox was already running or starting, when a start lost
the race with another start, or when the workspace has none of the files and the
sandbox has no dotfiles.

When `/opt/firebrick/dotfiles/mise.toml` exists in the guest, fbkd applies the
user's dotfiles in the same step, in this order: `mise trust` on the dotfiles'
`mise.toml`, `mise trust` on each workspace config, `mise -C
/opt/firebrick/dotfiles dot apply --yes --force`, and then `mise install --yes`
in the workspace, also when the workspace has no mise config, so the tools of a
global config from the dotfiles are installed too. `--force` lets the dotfiles
replace files the image ships, such as `~/.bashrc`. The mount stays for the life
of the sandbox, so this runs on every start and after an upgrade, and symlinks
into it stay valid
([ADR 0056](decisions/0056-apply-mise-dotfiles-from-a-read-only-mount.md)).

The `mise.enabled` option in `.firebrick.yml` (default `true`) turns this off,
the dotfiles included. fbkd stores it as the `firebrick.mise` label when it
creates the sandbox and every later `StartSandbox` follows the label, because
`fbk start <name>` and `fbk run` send `StartSandbox` without the spec. A sandbox
without the label was created before the option existed and installs the tools,
like a request without `mise`.

`mise install` can take many minutes, so fbkd streams its progress on the start
stream, next to the image pull progress. It runs mise with `exec_stream_with`
and sends a `MiseInstallProgress` message when the first mise command starts,
one with the latest non-empty line mise wrote to stdout or stderr, at most one
every 100 ms, and a last one with `complete` set once `mise install` succeeded.
A line that is throttled is sent once the 100 ms have passed, unless a newer
line replaced it, so the latest line shows even when mise goes quiet. fbkd
splits the output into lines itself, also on carriage returns, and removes whole
terminal escape sequences, such as colors, and control characters with
`strip_control` before it sends a line, because mise's output is guest output. A
workspace without a mise config, a sandbox with mise off and an image without
mise send no `MiseInstallProgress`. fbkd enforces the timeouts with
`tokio::time::timeout` and kills mise when they expire. fbk shows a spinner on
stderr with the elapsed time and the latest line, truncated to the terminal
width, and clears it when the install ends or fails:

```sh
$ fbk start
Creating sandbox firebrick...
⠹ Installing mise tools (1m12s): mise node@22.11.0 download node-v22.11.0-linux-x64.tar.gz
```

When stderr isn't a terminal, fbk prints `Installing mise tools...` when the
install starts and `Installed mise tools` when it ends, without the lines in
between. A `MiseInstallProgress` with a `warning` is printed as `warning:
<warning>` on a line of its own, which stays when the spinner is cleared.

An SSH connection to a stopped sandbox starts it through the tunnel instead of
`StartSandbox`, and doesn't install the mise tools, so the SSH handshake never
waits for a long `mise install`. The tools from an earlier install stay on the
sandbox's disk; run `fbk start` to install changed ones.

- `mise trust` or `mise install` exits non-zero or doesn't finish within 30
  minutes: `StartSandbox` returns `FAILED_PRECONDITION` with `mise install
  failed in sandbox <name>:` and the last 10 lines of mise's stderr. The sandbox
  keeps running, so the developer can connect and fix the config.
- Trusting the dotfiles' `mise.toml` or `mise dot apply` exits non-zero or times
  out: fbkd logs a warning and sends a `MiseInstallProgress` with the warning
  `couldn't apply the dotfiles:` and the last 10 lines of mise's stderr, then
  installs the tools as usual.
- The image has no `mise` executable: fbkd logs a warning and `StartSandbox`
  succeeds without telling the client.
- The exec into the guest fails: fbkd logs the error and returns `INTERNAL`.

The SSH config and editor settings are synced after every `StartSandbox`, also
when it failed, so the developer can still connect to a sandbox whose mise step
failed.

### Setting the git identity

Commits in the sandbox get the same author as commits on the host. Every
`StartSandbox` that fbk sends for a workspace, from `fbk start` and `fbk run`,
carries the host's git identity for that workspace in `git_identity`. fbk reads
it with `git -C <workspace> config --get user.name` and `user.email`, so
`includeIf` and a repository-local identity on the host apply. It leaves out a
key that is unset or that it can't read because `git` isn't installed, and, with
a warning on stderr, a key git fails to read otherwise, for example on a broken
config file, and a value with a newline or NUL, which git can't store on one
line. `fbk start <name>` has no workspace and sends no identity, and an SSH
connection that starts a stopped sandbox starts it through the tunnel without
one; the sandbox keeps the identity on its disk from the last start that set it.

Once the sandbox runs, fbkd runs `git config --global user.name <value>` and
`git config --global user.email <value>` as the image's default user, over the
connection it also starts the URL relay with, one exec per key, in `/` and
without a shell, so a value such as `O'Brien; $(id)` is stored literally in the
`agent` user's `~/.gitconfig`. In the workspace, git would also read the config
of its repository, which fails while the host rewrites it. It does this on every
start that carries an identity: when it creates the sandbox, when a stopped
sandbox starts and when the sandbox already runs. A changed host identity
reaches the sandbox on the next `fbk start` or `fbk run` in the workspace, and a
sandbox whose root filesystem `fbk upgrade` replaced gets it back on its next
start, so nothing is stored with the sandbox. A request without `git_identity`,
or without one of the keys, leaves that key in the sandbox alone; fbkd never
unsets a value. A start that fails, for example because `mise install` failed,
doesn't set it. The `/etc/gitconfig` with the GitHub credential helper stays as
it is, and a repository-local identity inside the sandbox still wins over the
global one.

Only `user.name` and `user.email` are copied, and only from the host to the
sandbox: other host git config, such as aliases, hooks, `core.sshCommand` or
`includeIf` targets, doesn't reach the sandbox, and nothing in the sandbox's git
config is written back to the host (see the
[threat model](concepts/threat-model.md)).

- The image has no `git`, or `git config` fails or doesn't finish within 5
  seconds: fbkd logs a warning naming the sandbox and the key, and
  `StartSandbox` succeeds.

### Trusting the host's root CAs and the interception CA

A sandbox trusts two kinds of CAs beyond its image's roots
([ADR 0069](decisions/0069-trust-the-hosts-root-cas-in-every-sandbox.md)):

- The roots of the host's system trust store: the Keychain on macOS, the Windows
  certificate store, or the system bundle on Linux. fbkd creates every sandbox
  with a network with microsandbox's `trust_host_cas`, so microsandbox writes
  them to `/.msb/tls/host-cas.pem` at boot. A sandbox behind a TLS-inspecting
  proxy on the host network, such as Zscaler, then trusts that proxy's CA
  without TLS interception. `fbk` doesn't pass `SSL_CERT_FILE` and
  `SSL_CERT_DIR` to `fbkd`, so a CA named only in those variables isn't one of
  them.
- With TLS interception, microsandbox's interception CA at `/.msb/tls/ca.pem`.

The guest agent appends both files to the image's system bundle, but its path
differs per distribution, and `update-ca-certificates` or `update-ca-trust`
rebuilds it without them, for example when a package installs another CA. So
right after the sandbox boots, when fbkd creates, starts or recreates it and
before it installs the mise tools, fbkd writes Firebrick's own bundle
`/etc/firebrick/ca-certificates.crt` as root: the first system bundle the image
has (`/etc/ssl/certs/ca-certificates.crt`, `/etc/pki/tls/certs/ca-bundle.crt` or
`/etc/ssl/ca-bundle.pem`), followed by the two files, replacing the old bundle
at once. A sandbox that was already running keeps the bundle of its boot.

The bundle leaves out every certificate whose signature doesn't verify, such as
a root that names itself as its issuer but whose own key doesn't verify its
signature. One `openssl verify -check_ss_sig` per file checks all of its
certificates against the others in it: a check per certificate starts too many
processes for a slow guest, and timed out with the 121 roots of a CI runner. A
certificate whose issuer isn't in the file fails with another error and stays.
The Windows root store still holds VeriSign's Class 3 root from 1996, signed
with MD2, which OpenSSL 3 can't verify. The guest agent appends it to the system
bundle and microsandbox writes it to `host-cas.pem`. Node ignores such a
certificate in `NODE_EXTRA_CA_CERTS`, and Claude Code warns about it each time
it starts. As a trust anchor it makes no difference to OpenSSL, which doesn't
check an anchor's own signature. Only OpenSSL's signature failure (error 7)
leaves a certificate out, and fbkd logs its subject at `info`. When `openssl
verify` can't check a file, because it rejects an option, as OpenSSL 1.0.2,
which has no `-auth_level`, can't read the file, or prints neither an `: OK` nor
a `verification failed` line for one of its certificates, the bundle keeps the
file's certificates and fbkd logs a warning naming the file, with `openssl`'s
first error line. When `openssl` is missing, the bundle keeps every certificate
and fbkd warns that the certificate directory has none of them.

The script writes the bundle with every certificate before it checks any, and
replaces it with the checked one afterwards, so a sandbox with a network always
has a complete bundle at `/etc/firebrick/ca-certificates.crt`, even when the
30-second limit of the script runs out during the check. microsandbox drops the
output of a script that times out, and fbkd can't tell at which step it was, so
it warns that the bundle may be missing, be left from an earlier boot or still
hold the certificates that don't verify, that the certificate directory may lack
some of the CAs, and that the certificates left out or kept unchecked aren't
listed. The system bundles the script looks for are an argument from fbkd, not
an environment variable, so a variable of the sandbox can't change them.

microsandbox points `SSL_CERT_FILE`, `REQUESTS_CA_BUNDLE`, `CURL_CA_BUNDLE` and
`NODE_EXTRA_CA_CERTS` at the system bundle only with TLS interception, so fbkd
sets them to Firebrick's bundle in every sandbox with a network, unless the
spec's `env` sets them. It does that when it creates or recreates the sandbox
and when `StartSandbox` syncs the variables of a stopped one, and records them
in the `firebrick.env` label; without a network it removes the ones that point
at the bundle. Python's `requests` and curl would otherwise use roots of their
own, and Node only its built-in roots, which `NODE_EXTRA_CA_CERTS` adds the
bundle to, and they would reject connections the proxy re-signed. Because the
sandbox's variables override the image's, a value the image sets for one of them
is hidden; set it in the spec's `env` instead.

The certificate directory `/etc/ssl/certs`, where OpenSSL looks certificates up
by their hash, gets neither file from the agent. A client that only reads the
directory, such as one started with `SSL_CERT_DIR=/usr/lib/ssl/certs` and no
bundle, would reject them with `self-signed certificate in certificate chain`.
In the same step fbkd therefore writes each certificate of the two files that
the bundle keeps to its own `/etc/ssl/certs/firebrick-<file>-<n>.pem`, after
removing the ones of an earlier boot, and runs `openssl rehash /etc/ssl/certs`.
When the image has no `openssl` or no `/etc/ssl/certs`, or the script fails,
fbkd logs a warning naming the sandbox and the reason; the bundle is first
written with every certificate, before the step needs `openssl`, and the system
bundle still holds the CAs.

microsandbox has no API to turn on `trust_host_cas` for an existing sandbox, so
one created before fbkd set it gets the host's roots the next time it's
recreated: when a change to its network settings recreates it, when `fbk
upgrade` moves it to a new image, or after `fbk rm` and `fbk start`.

### Trusting the host's root CAs and the interception CA in Java

A JDK only reads its own `lib/security/cacerts`, so every HTTPS request from
Java to a server the proxy or the interception re-signed would fail with `PKIX
path building failed`. JDKs are usually installed with mise after the sandbox
starts, so fbkd doesn't import the CAs into a JDK: it keeps one PKCS12 trust
store that belongs to no JDK at `/etc/ssl/certs/java/firebrick.p12`, built from
Firebrick's bundle, and points every JVM at it with `JAVA_TOOL_OPTIONS`:

```text
-Djavax.net.ssl.trustStore=/etc/ssl/certs/java/firebrick.p12 -Djavax.net.ssl.trustStorePassword=changeit
```

When fbkd creates the sandbox, and when `UpdateNetwork` or `UpgradeSandbox`
recreates it, it adds these options to the variables from the spec when the
sandbox has a network, after a `JAVA_TOOL_OPTIONS` of the spec's own, and
records the variable in the `firebrick.env` label. When `StartSandbox` syncs the
variables of a stopped sandbox, it adds them the same way when the sandbox's
stored config has a network, so a sandbox created before fbkd set the options
gets them on its next start, and the user's options are kept. A sandbox without
a network doesn't get the variable, and a recreate without one removes the
options again. fbkd only strips its own options from the end of the value before
it adds them again, so a value it already gave the sandbox doesn't change on the
next start; a user value that sets its own `-Djavax.net.ssl.trustStore=` gets no
options, so the user's store wins, and an empty value stays empty without a
network. Every JVM prints `Picked up JAVA_TOOL_OPTIONS: ...` to stderr. Because
the sandbox's variables override the image's, a `JAVA_TOOL_OPTIONS` that the
image sets is hidden in a sandbox with a network; set it in the spec's `env`
instead.

Once a sandbox with a network runs, after its mise tools are installed, fbkd
(re)builds the store as root, on every start and after a recreate of a running
sandbox, so it follows changes to the system bundle:

```sh
openssl pkcs12 -export -nokeys -jdktrust anyExtendedKeyUsage \
  -in /etc/firebrick/ca-certificates.crt -out /etc/ssl/certs/java/firebrick.p12.tmp \
  -passout pass:changeit
chmod 644 /etc/ssl/certs/java/firebrick.p12.tmp
mv -f /etc/ssl/certs/java/firebrick.p12.tmp /etc/ssl/certs/java/firebrick.p12
```

`openssl pkcs12` writes mode `0600`, which the `agent` user couldn't read. The
store holds only the CA certificates the guest already trusts system-wide, so
its well-known password protects nothing secret and the store widens no trust
(see the [threat model](concepts/threat-model.md)).

- The image has no `openssl`, an OpenSSL older than 3.2, which lacks
  `-jdktrust`, or no system bundle, or the build doesn't finish within 30
  seconds: fbkd logs a warning naming the sandbox and the reason, and
  `StartSandbox` succeeds with the reason in `java_trust_store_error` of
  `SandboxStarted`, such as `the build exited with code 1: openssl is not
  installed`. fbk prints `warning: Java won't trust HTTPS in the sandbox:
  couldn't build its trust store: <reason>; use an image with OpenSSL 3.2 or
  newer`. Java then fails as it did without the store. After `UpdateNetwork` or
  `UpgradeSandbox` fbkd only logs the reason, because the change itself
  succeeded; the next `fbk start` or `fbk run` reports it.

### Trusting the host's root CAs and the interception CA in Docker containers

Containers that Docker or Testcontainers starts in a sandbox have their own
files and environment, but their HTTPS still leaves through the VM's network, so
it is re-signed by a TLS-inspecting proxy on the host network or by the
interception just like the VM's own. The base image registers
`/usr/local/sbin/firebrick-runc` as Docker's default runtime in
`/etc/docker/daemon.json`, and `containerd-shim-runc-v2` calls it with runc's
arguments once the container's `config.json` and root filesystem are ready (ADR
0068). The BuildKit builder in `dockerd` runs `docker build` steps with `runc
run` itself, using the `runc` on its `PATH`, so the image also links the script
as `/usr/local/sbin/runc`, which comes before `/usr/bin/runc`. On `create` and
`run`, while `/.msb/tls/ca.pem` or `/.msb/tls/host-cas.pem` exists, it edits
`config.json` and then runs `/usr/bin/runc` with the same arguments; "the CA"
below is the contents of both files that exist, the interception CA first
([ADR 0069](decisions/0069-trust-the-hosts-root-cas-in-every-sandbox.md)):

1. It mounts Firebrick's bundle read-only at
   `/etc/firebrick/ca-certificates.crt`. When the image has a system bundle, the
   first of `/etc/ssl/certs/ca-certificates.crt`,
   `/etc/pki/tls/certs/ca-bundle.crt` and `/etc/ssl/ca-bundle.pem`, the script
   writes it, followed by the CA, to `firebrick-ca-<n>.pem` in the container's
   bundle directory and mounts that, so CAs the image added itself keep working;
   otherwise it mounts Firebrick's bundle of the VM,
   `/etc/firebrick/ca-certificates.crt`, which holds them already. It leaves the
   image's system bundle alone, so a container that rebuilds it still can.
2. For each of `SSL_CERT_FILE`, `REQUESTS_CA_BUNDLE`, `CURL_CA_BUNDLE` and
   `NODE_EXTRA_CA_CERTS`: a variable the container doesn't set points at
   Firebrick's bundle. A variable the image or `docker run -e` sets keeps its
   value; the script writes the file it names, followed by the CA, to another
   `firebrick-ca-<n>.pem` and mounts that read-only over the file, and a file
   that two variables name is merged once. It reads the file from the innermost
   of Docker's bind mounts that holds the path, as a regular file without
   symlinks below the mount's source, or, when no mount holds it, from the
   image, resolving its symlinks as the container sees them: an absolute target
   starts at the container's root filesystem and `..` stops there, so a link
   never leads to a file of the VM. When the container has no such file, or the
   variable has no value, it points at Firebrick's bundle instead.
3. For `create` and a detached `run`, it writes the CA to `firebrick-cas.pem` in
   the container's bundle directory and mounts it read-only as
   `firebrick-cas.pem` in the image's certificate directory, the first of
   `/etc/ssl/certs` and `/etc/pki/tls/certs` that resolves to a directory. It
   skips this when one of Docker's mounts covers the directory, with the
   symlinks in the mount's destination resolved in the image as runc does,
   because runc would create the file to mount at in the mount's source. Go
   loads every file in these directories besides the system bundle, unless
   `SSL_CERT_DIR` names others, so programs that never see the variables trust
   the CA too, such as `containerd` in a kind node, which systemd starts without
   the environment of the container's first process. OpenSSL looks certificates
   in the directory up by hash and doesn't read the file. A foreground `run`, a
   build step, doesn't get the file: the step's processes get the variables, and
   a mount point in the directory would make a step that empties it fail with
   `EBUSY` and leave a hash link to it in the image when
   `update-ca-certificates` runs.
4. When fbkd has built the Java trust store, it mounts it read-only at
   `/etc/firebrick/firebrick.p12` and adds
   `-Djavax.net.ssl.trustStore=/etc/firebrick/firebrick.p12
   -Djavax.net.ssl.trustStorePassword=changeit` to `JAVA_TOOL_OPTIONS`, after
   the container's own options, unless those set a trust store.
5. For `create` and a detached `run` of a kind node, an image with
   `/kind/version`, `/usr/local/sbin/runc` and `/usr/bin/python3`, it installs
   itself as the node's runc, so the node's `containerd` starts the pods through
   it and they get the steps above too. It mounts, in this order, because runc
   mounts in order and resolves each source in the container's mount namespace:
   - the image's `/usr/local/sbin` at `/usr/lib/firebrick-runc`, where the
     script runs runc from when it exists. runc 1.2 and newer execs a sealed
     copy of itself from an overlay on its own directory, which under a mount of
     the file alone shows the empty mount point, so the whole directory moves;
   - itself over `/usr/local/sbin/runc`;
   - copies of `/.msb/tls/ca.pem`, `/.msb/tls/host-cas.pem` and the Java trust
     store, written to `firebrick-node-<file>` in the bundle directory, at the
     paths the script reads them from. fbkd replaces the trust store whenever a
     client starts the sandbox, and runc can't mount a file whose mount source
     was replaced into a pod, so the node gets copies that live as long as it
     does.

   The node already has Firebrick's bundle at
   `/etc/firebrick/ca-certificates.crt` from step 1, which the script in the
   node uses when a pod's image has no system bundle. A kind node that the
   script in a node creates, kind in kind, has no script to mount and is left
   alone.

For a foreground `run`, the script runs runc as a child process, passes on the
signals it gets and runc's exit code, and then removes the empty files and
directories runc created in the root filesystem to mount at, such as
`/etc/firebrick`, so BuildKit doesn't save them in the step's layer. It skips a
path when part of it is a symlink. For `create` and a detached `run` it replaces
itself with runc, and the mount points stay in the container's writable layer.

Without either file, which happens only without a network or when the host's
trust store is empty, and for every other runc command, the script passes the
arguments on unchanged. The network policy still applies to the containers'
connections, so a host the policy doesn't allow gets the same `403` or reset as
in the VM.

- The edit fails for any reason, for example because `config.json` isn't JSON:
  the script writes `firebrick-runc: the container doesn't trust the host's root
  CAs and the TLS interception CA: <reason>` to stderr, which ends up in
  `/var/log/dockerd.log`, and the container starts without the CA.
- `docker exec` sessions get the mounts, but not the variables. A builder of
  another driver, such as `docker buildx create --driver docker-container`, runs
  its own runc, so its build steps don't trust the CA.
- A container runtime inside a container other than a kind node's, such as
  Docker in Docker or k3s, starts its containers with its own runc, so they
  don't trust the CA, although Go runtimes pull their images. A failed edit in a
  kind node ends up in the node's `containerd` log.

### Setting environment variables

The `env` map in `.firebrick.yml` gives every process in the sandbox plain
configuration, such as `NODE_ENV` or a local service URL:

```yaml
env:
  NODE_ENV: development
  PORT: 3000 # becomes "3000"
  GREETING: "$HOME" # stays the literal string $HOME
```

`fbk start` and `fbk run` send the variables in `StartSandbox`, also for an
existing sandbox; `fbk start <name>` sends none, which keeps the stored ones.
When fbkd creates a sandbox, it sets them with `SandboxBuilder::envs` and
records their names in the `firebrick.env` label. microsandbox hands them to
every exec, so they show up in `fbk run` commands and SSH shells:

```sh
$ fbk run -- printenv GREETING PORT
$HOME
3000
```

When `StartSandbox` starts a stopped or crashed sandbox, fbkd first syncs the
variables named in the label with the request through `modify().env(..)` and
`modify().remove_env(..)` with `.next_start()`, so the sandbox boots with the
new set. Variables the label doesn't name, such as the image's `PATH` and secret
placeholders, stay as they are. microsandbox can't change the environment of a
running sandbox, so fbkd doesn't change one that is running or starting; when
its variables differ from the request, it sets `env_pending_restart` on
`SandboxStarted` and fbk prints `env changes in .firebrick.yml apply after the
sandbox restarts: fbk stop && fbk start`. An SSH connection that starts a
stopped sandbox through the tunnel boots it with the stored variables. The
recreation by `UpdateNetwork` and `UpgradeSandbox` reads the variables the label
names from the old sandbox and sets them on the new one.

Unlike a secret, a variable's value is in the guest as it is: there is no
placeholder and no substitution by the TLS proxy, so anything in the sandbox can
read and send it. A variable with the name of a secret the sandbox gets, global
or scoped to that sandbox, would hide the secret's placeholder, so
`StartSandbox` fails with `INVALID_ARGUMENT` and `env variable <NAME> conflicts
with secret <NAME>; remove one of them` before it creates or changes anything.
Only a request with variables reads the secrets for this check. The other way
around, `SetSecret` fails with `FAILED_PRECONDITION` and `secret <NAME>
conflicts with env variable <NAME> of sandbox <sandbox>; remove one of them`
before it stores anything, when the `firebrick.env` label of a sandbox the
secret would go to names it: the scoped sandbox, or for a global secret every
firebrick sandbox without its own secret with that name. `env` isn't part of the
approved settings: variables only affect processes in the VM and can't widen
what the sandbox reaches on the host or the network.

### Growing the root disk

The root filesystem's writable layer lives on a sandbox-owned ext4 disk whose
size `volumes.root` sets, `16 GiB` by default. fbkd creates a sandbox with that
size. Sandboxes created before the setting existed have microsandbox's default
of 4 GiB, and a user may raise the size later, so a start of an existing sandbox
compares the requested size with the one in the sandbox's config
([ADR 0059](decisions/0059-size-the-root-disk-and-grow-it-on-start.md)):

- **Stopped or crashed, larger size:** after syncing the `env`, fbkd grows the
  disk with `modify().root_disk_size(..)` before it boots the sandbox. The disk
  keeps its contents.
- **Running or starting, larger size:** fbkd leaves the sandbox alone and sets
  `root_disk` on `SandboxStarted` with `REASON_PENDING_RESTART`; fbk prints
  `root disk grows to <size> after the sandbox restarts: fbk stop && fbk start`.
- **Smaller size:** microsandbox can't shrink a disk, so fbkd keeps it and
  reports `REASON_SHRINK_UNSUPPORTED`; fbk tells the user to recreate the
  sandbox with `fbk rm --force && fbk start`.
- **Growing fails, or the disk's size can't be read:** fbkd logs a warning,
  starts the sandbox with its current disk and reports `REASON_GROW_FAILED` with
  the error, which fbk prints.

A disk of the requested size is left alone: microsandbox refuses a request for
the size a disk already has. A request without a root size, such as the one of
`fbk start <name>`, which has no spec to read it from, keeps the disk at any
size and gets no notice; only a new sandbox gets the default size.
`UpdateNetwork` keeps the disk, because it recreates the sandbox from a snapshot
of it. microsandbox records a disk restored from a snapshot without a size,
which reads as 4 GiB, so fbkd records the old size on the recreated sandbox with
`modify().root_disk_size(..)` and `.next_start()`, and `UpgradeSandbox` gives
the new root filesystem the old size, or the default when that is larger.

### Changing the resources

`resources` sets the sandbox's vCPUs and memory, 2 vCPUs and `4 GiB` by default.
fbkd creates a sandbox with them, and a start of an existing sandbox compares
the requested ones with the ones in the sandbox's config
([ADR 0075](decisions/0075-apply-changed-resources-when-a-sandbox-starts.md)):

- **Stopped or crashed, other resources:** after syncing the `env`, fbkd changes
  them with `modify().cpus(..).memory(..)` before it boots the sandbox. The
  sandbox keeps its disks. When microsandbox refuses the values, the start fails
  with `INVALID_ARGUMENT`, its reason and a hint to change `resources` in
  `.firebrick.yml`; any other failure, or a config that can't be read, fails it
  with `INTERNAL` and `failed to set the resources of sandbox <name>`. The
  sandbox stays stopped with its old resources.
- **Running or starting, other resources:** microsandbox can't resize a running
  sandbox, so fbkd leaves it alone and sets `resources_pending_restart` on
  `SandboxStarted`; fbk prints `resources change to <cpu> vCPUs and <memory>
  after the sandbox restarts: fbk stop && fbk start`, such as `8 GiB` for the
  memory. A config that can't be read fails the start with `INTERNAL` and
  `failed to read the resources of sandbox <name>`.

The CLI fills in the defaults when the spec has no `resources`, so removing the
section moves an existing sandbox back to them. A request without `resources`,
such as the one of `fbk start <name>`, keeps the sandbox's own. `UpdateNetwork`
and `UpgradeSandbox` recreate a sandbox with its current resources.

### Forwarding ports

The `ports` in `.firebrick.yml` forward host ports to the sandbox, so a browser
on the host reaches a dev server in the sandbox at `localhost`:

```yaml
ports:
  - 3000 # host localhost:3000 -> guest 127.0.0.1:3000
  - "8080:5173" # host localhost:8080 -> guest 127.0.0.1:5173
```

`fbk start` and `fbk run` send the spec's ports in every `StartSandbox`: when
they create the sandbox, start a stopped one, and for a running one, so editing
the list and running `fbk start` again applies it without a restart. A spec
without `ports` sends an empty list, which closes all forwards. fbkd stores the
list in the sandbox's `firebrick.ports` label. `fbk start <name>` and SSH
connections carry no ports, so fbkd uses the stored list.

Once a successful `StartSandbox` leaves the sandbox running, fbkd reconciles its
forwards with the list: it closes the forwards that aren't listed, opens the new
ones and leaves the unchanged ones and their connections alone. A forward
listens on `127.0.0.1:<host>`, and on `[::1]:<host>` when the host has IPv6
loopback. Each connection it accepts goes to `127.0.0.1:<guest>` in the sandbox
through a `direct-tcpip` channel of microsandbox's SSH server, which agentd
opens from inside the guest, and bytes are copied both ways until both sides are
done. One SSH session per sandbox, with no inactivity timeout, carries all
channels
([ADR 0019](decisions/0019-forward-ports-through-the-ssh-servers-direct-tcpip.md)).
`StartSandbox` returns the open forwards, and `fbk start` prints one line per
forward, such as `Forwarding localhost:8080 -> sandbox port 5173`.

When fbkd starts, it opens the stored forwards of the sandboxes that are already
running. `fbk stop`, `fbk rm` and fbkd's exit close them.

Each connection first waits for the first bytes of either side. When the
client's first byte starts a TLS handshake record, fbkd accepts the handshake
with its localhost server certificate, opens a TLS connection to the guest port
that offers the client's ALPN protocols and server name, finishes the client's
handshake with only the protocol the guest chose, and copies the decrypted bytes
between the two connections. A browser that trusts the localhost CA (see
[Trusting the localhost CA](#trusting-the-localhost-ca)) thus opens an HTTPS dev
server in the sandbox without a warning, whatever certificate the dev server
uses. Plain clients and guests that speak first, such as databases, get the
relay as before
([ADR 0065](decisions/0065-serve-https-on-forwarded-ports-with-a-localhost-ca.md)).

- The host port is in use, by another process or another sandbox's forward, or
  needs privileges: the sandbox still starts. fbkd logs `couldn't forward
  localhost:<host> for sandbox <name>: <error>` as a warning and returns the
  failure, and the CLI prints `warning: couldn't forward localhost:<host>:
  <reason>` to stderr. The next `StartSandbox` tries the port again.
- Nothing listens on the guest port when a connection arrives: fbkd closes that
  host connection and logs it at `debug`. The listener stays up, so a later
  connection works once the guest listens.
- A TLS client connects but the guest port doesn't speak TLS, asks for a client
  certificate or only offers TLS that rustls doesn't support: the guest
  handshake fails, fbkd closes the host connection and logs `a client of port
  <guest> of sandbox <name> speaks TLS, but the TLS handshake with the guest
  failed` at `info`, and the listener stays up.

```mermaid
sequenceDiagram
    actor Dev as Developer
    participant CLI as fbk
    participant D as fbkd
    participant MS as microsandbox
    participant SSH as SSH config
    participant Ed as Editor settings
    participant Zed as Zed settings

    Dev->>CLI: fbk start
    CLI->>CLI: Resolve spec, fill in default image, init and resources
    CLI->>D: GetSandbox(name)
    Note over CLI,D: Starting: poll until running.<br/>Stopping or Paused: error.
    alt NOT_FOUND
        CLI->>CLI: Resolve mount host paths
        CLI->>D: StartSandbox(name, image, init, mise, resources, network, ports, mounts, workspace)
    else Running, Stopped or Crashed
        CLI->>D: StartSandbox(name, workspace, ports)
    end
    D->>D: Parse network rules and ports
    alt Invalid rule or port
        D-->>CLI: INVALID_ARGUMENT
        CLI-->>Dev: Error
    end
    D->>MS: records::get(name)

    alt Sandbox exists
        opt Sandbox has no firebrick.hostname label
            D->>MS: List sandboxes for taken host names
            D->>D: Pick unique project.fbk host name
            D->>MS: Set firebrick.hostname label
        end
        opt Sandbox isn't running or starting
            D->>MS: start_detached()
            Note over D,MS: SandboxStillRunning: another start won, return OK
        end
    else Sandbox doesn't exist
        D->>D: Validate workspace, mounts and resources
        alt Invalid
            D-->>CLI: INVALID_ARGUMENT
            CLI-->>Dev: Error
        end
        D->>MS: List sandboxes for taken host names
        D->>D: Pick unique project.fbk host name
        D->>MS: Create detached sandbox with pull progress (image, init, cpus, memory,<br/>firebrick.hostname, firebrick.mise and firebrick.ports labels,<br/>workspace mounted at /workspaces/project,<br/>extra mounts at their guest paths,<br/>owned ext4 disk at /var/lib/docker,<br/>network policy with TLS interception when enforced,<br/>JAVA_TOOL_OPTIONS with the Java trust store with TLS interception)
        opt Image isn't cached
            loop While layers download (at most every 100 ms)
                MS-->>D: PullProgress events
                D-->>CLI: ImagePullProgress(image, downloaded_bytes, total_bytes)
                CLI-->>Dev: Pulling IMAGE [bar] 312 MiB / 845 MiB (37%)
            end
            D-->>CLI: ImagePullProgress(complete)
        end
        alt Image doesn't exist or its registry refuses it
            Note over D: Result: NOT_FOUND (image REF doesn't exist)
        else Registry can't be reached
            Note over D: Result: UNAVAILABLE (couldn't reach the registry)
        else init on and image has no /sbin/init
            D->>MS: Remove the half-created sandbox
            Note over D: Result: FAILED_PRECONDITION (set init: false)
        end
    end

    opt Sandbox was created or started, mise on, workspace has a mise config file
        D->>MS: mise trust <file> per config file at the workspace root
        D-->>CLI: MiseInstallProgress, once the first mise command starts
        D->>MS: mise install --yes in /workspaces/project
        loop While mise writes lines (at most every 100 ms)
            MS-->>D: stdout and stderr chunks
            D-->>CLI: MiseInstallProgress(line without control characters)
            CLI-->>Dev: ⠹ Installing mise tools (1m12s): LINE
        end
        opt mise install succeeded
            D-->>CLI: MiseInstallProgress(complete)
        end
        alt mise exits non-zero or times out
            Note over D: Result: FAILED_PRECONDITION (mise install failed), sandbox keeps running
        else Image has no mise
            D->>D: Log a warning
        end
    end

    opt StartSandbox left the sandbox running and it has a network
        D->>MS: As root: build /etc/ssl/certs/java/firebrick.p12 from<br/>/etc/firebrick/ca-certificates.crt with openssl pkcs12, chmod 644
        opt No openssl, OpenSSL older than 3.2 or no system bundle
            D->>D: Log a warning, keep the reason for java_trust_store_error
        end
    end

    D->>MS: List sandboxes
    D->>SSH: Write Host entries for all host names
    D->>Ed: Map all host names to linux in remote.SSH.remotePlatform
    D->>Zed: Write an ssh_connections entry per sandbox host
    opt StartSandbox succeeded
        opt Request has ports that differ from the firebrick.ports label
            D->>MS: Store firebrick.ports label (next_start, no restart)
        end
        D->>D: Close unlisted forwards, open new ones on localhost
    end
    D-->>CLI: SandboxStarted(forwards, failed_forwards) or the error status, ends the stream
    CLI-->>Dev: warning: couldn't forward localhost:port: reason (per failed forward)
    CLI->>D: GetSandbox(name)
    D-->>CLI: GetSandboxResponse(hostname, workspace_path)
    CLI-->>Dev: Forwarding localhost:8080 -> sandbox port 5173<br/>Connect with: ssh project.fbk<br/>Open in VS Code: code --folder-uri<br/>vscode-remote://ssh-remote+project.fbk/workspaces/project<br/>Open in Zed: zed ssh://project.fbk/workspaces/project
```

The editor settings are synced for VS Code, VS Code Insiders, Cursor and
VSCodium when their `User` settings directory exists. A sync that fails logs a
warning and doesn't fail the request. Zed's settings are synced when its `zed`
config directory exists; a failure there also only logs a warning and doesn't
stop the other syncs. The `Open in VS Code` and `Open in Zed` lines need both
the host name and the workspace path, so they're left out for a sandbox without
a workspace path.

`fbk run` and SSH connections start a sandbox the same way when it isn't
running, so `fbk start` is optional.

`fbk start <name>` starts the existing sandbox with that name, as listed by `fbk
ls`, from any directory. It doesn't read `.firebrick.yml`, and it never creates
a sandbox: creating one needs the image, resources and workspace from a spec.
When `GetSandbox` returns `NOT_FOUND`, the CLI fails with `sandbox <name>
doesn't exist; run fbk start in its project directory to create it` without
sending `StartSandbox`. Otherwise it handles the status like `fbk start`, and
sends `StartSandbox(name)` with an empty workspace and no ports for a running,
stopped or crashed sandbox; the daemon then falls back to the sandbox name when
the sandbox still needs a host name, and opens the stored forwards.

### Forwarding a port

`fbk port forward` and `fbk port rm` change the forwards of the working
directory's sandbox without `fbk start`, and record the change in
`.firebrick.yml`, so the file stays the record of the sandbox's ports:

```sh
fbk port forward 3000          # host localhost:3000 -> sandbox port 3000
fbk port forward 8080:5173     # host localhost:8080 -> sandbox port 5173
fbk port rm 8080               # closes the forward on host port 8080
```

The daemon is the source of truth for what's open, so fbk writes the file only
after the daemon accepted the change. It edits the `ports` block as text with
`firebrick_spec::add_port` or `remove_port`, which keeps comments and other
fields, writes `3000` when host and guest port match and `"8080:5173"`
otherwise, and checks that the result still parses. Forwarding a host port that
is already listed replaces its guest port in both the daemon and the file.

- The sandbox is stopped: fbkd only updates the `firebrick.ports` label, and fbk
  prints `Sandbox <name> isn't running; the port applies when it starts.`
- The sandbox doesn't exist yet: fbk skips the RPC, updates the file and prints
  `Sandbox <name> doesn't exist yet; the port applies when it's created.`
- There's no `.firebrick.yml`: fbk creates one with the resolved sandbox name
  and the port.
- The argument isn't `<port>` or `<host>:<guest>` with ports from 1 to 65535:
  clap rejects it before fbk contacts the daemon.
- The host port is in use by another process or another sandbox's forward:
  `ForwardPort` reopens the old forwards and fails with `FAILED_PRECONDITION`,
  and fbk prints `couldn't forward localhost:<port>: <reason>`. Neither the
  label nor the file changes.
- `fbk port rm` with a host port that isn't forwarded: `RemovePort` fails with
  `NOT_FOUND` (or, for a sandbox that doesn't exist, the file doesn't list it),
  and fbk prints `port <port> isn't forwarded for sandbox <name>`.
- `.firebrick.yml` is invalid: fbk prints the diagnostic like `fbk validate` and
  changes nothing.

```mermaid
sequenceDiagram
    actor Dev as Developer
    participant CLI as fbk
    participant F as .firebrick.yml
    participant D as fbkd
    participant MS as microsandbox

    Dev->>CLI: fbk port forward 8080:5173
    CLI->>F: Read and parse (or resolve the default name)
    alt Invalid spec
        CLI-->>Dev: .firebrick.yml:line:column: error: message
    end
    CLI->>CLI: Edit the ports block in the text and parse the result
    CLI->>D: GetSandbox(name)
    alt NOT_FOUND
        CLI->>F: Write the edited text
        CLI-->>Dev: Sandbox <name> doesn't exist yet; the port applies when it's created.
    else Sandbox exists
        CLI->>D: ForwardPort(name, 8080 -> 5173)
        D->>MS: records::get(name), read firebrick.ports
        opt Sandbox runs
            D->>D: Reconcile forwards with the new list
            alt Host port can't be listened on
                D->>D: Reconcile forwards with the old list
                D-->>CLI: FAILED_PRECONDITION(reason)
                CLI-->>Dev: couldn't forward localhost:8080: reason
            end
        end
        D->>MS: Store firebrick.ports label (next_start, no restart)
        D-->>CLI: ForwardPortResponse(running)
        CLI->>F: Write the edited text
        CLI-->>Dev: Forwarding localhost:8080 -> sandbox port 5173<br/>or: Sandbox <name> isn't running; the port applies when it starts.
    end
```

`fbk port rm` follows the same steps with `RemovePort`, which closes the forward
of a running sandbox.

### Listing ports

`fbk port ls` shows the forwards of the working directory's sandbox next to the
TCP ports listening in it at that moment, so the user can see which ports to
forward
([ADR 0061](decisions/0061-read-the-listening-ports-of-a-sandbox-on-demand.md)).
It only reads: it changes neither `.firebrick.yml` nor the sandbox, and nothing
in `fbkd` watches the guest between calls.

```text
┌──────┬───────┬─────────────┬────────────┬───────────────┐
│ HOST │ GUEST │ ADDRESS     │ PROCESS    │ STATUS        │
├──────┼───────┼─────────────┼────────────┼───────────────┤
│ 3000 │ 3000  │ 127.0.0.1   │ node (412) │ forwarded     │
│ -    │ 5173  │ 0.0.0.0, :: │ vite (530) │ listening     │
│ 8080 │ 8081  │ -           │ -          │ not listening │
└──────┴───────┴─────────────┴────────────┴───────────────┘
```

fbk resolves the sandbox like `fbk network log` and sends `ListPorts(name)`.
fbkd reads the stored forwards from the `firebrick.ports` label and, when the
sandbox runs, connects to it and runs the listener script of `listeners` as
root. fbk makes one row per forward, with what listens on its guest port, and
one per listening port that no forward reaches.

- The sandbox doesn't exist: `ListPorts` fails with `NOT_FOUND`, and fbk prints
  `sandbox <name> doesn't exist` and exits with 1.
- The sandbox doesn't run: fbk lists its forwards with status `stopped` and
  prints `sandbox <name> isn't running; start it to see its listening ports` to
  stderr.
- The script fails, times out after 5 seconds or prints no socket table: fbkd
  logs a warning and sets `listeners_error`, and fbk lists the forwards with
  status `unknown`, prints `warning: couldn't read the listening ports of
  sandbox <name>: <reason>` to stderr and exits with 0.
- The guest printed more than 1 MiB or listens on more than 1024 ports: fbkd
  sets `listeners_truncated`, and fbk lists what it got and prints `warning:
  sandbox <name> reported more than fbk reads; the list may miss listening ports
  or their processes` to stderr.
- Nothing is forwarded or listening: fbk prints `Sandbox <name> has no forwards
  or listening ports.`

```mermaid
sequenceDiagram
    actor Dev as Developer
    participant CLI as fbk
    participant D as fbkd
    participant MS as microsandbox
    participant G as Guest

    Dev->>CLI: fbk port ls
    CLI->>D: ListPorts(name)
    D->>MS: records::get(name), read firebrick.ports
    alt NOT_FOUND
        CLI-->>Dev: sandbox <name> doesn't exist
    else Sandbox runs
        D->>G: sh -c <listener script> as root
        G-->>D: /proc/net/tcp, /proc/net/tcp6, fd links (at most 1 MiB, 5 s)
        D->>D: Parse LISTEN sockets, join inodes to pids
        D-->>CLI: ListPortsResponse(running, forwards, listeners)
        CLI-->>Dev: Table of forwards and listening ports
    else Sandbox stopped
        D-->>CLI: ListPortsResponse(forwards)
        CLI-->>Dev: Forwards with status stopped
    end
```

## Trusting the localhost CA

When fbkd starts, it loads its localhost CA from `tls/` in its data directory or
creates it, with a name constraint to `localhost`, `127.0.0.0/8` and `::1`, and
issues the server certificate that forwarded ports serve HTTPS with. It replaces
a CA whose file is missing or doesn't parse, or whose certificate doesn't match
its key, and logs `replaced the localhost certificate authority in <dir> because
<reason>; run fbk cert trust again`. Other errors, such as a clock before 1970,
stop fbkd with the reason and keep the CA.

`fbk cert trust` connects to fbkd, starting it when needed, so the CA exists,
and adds `tls/ca.crt` to the host's trust stores. It first removes the earlier
firebrick CAs by their common name, so a replaced CA doesn't stay trusted:

| Platform | Store                           | Commands                                                                                                                                              |
| -------- | ------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------- |
| Linux    | System store                    | `sudo install -m 644` into the first anchor directory that exists, then `update-ca-trust extract`, `update-ca-certificates` or `trust extract-compat` |
| Linux    | NSS databases (Chrome, Firefox) | `certutil -L`/`-D` for earlier copies, then `certutil -A -t C,,`, when `certutil` is installed                                                        |
| macOS    | Login keychain                  | `security find-certificate`/`delete-certificate -t`, then `security add-trusted-cert -r trustRoot`                                                    |
| Windows  | User root store                 | `certutil -user -store`/`-delstore Root`, then `certutil -user -addstore Root`                                                                        |

It prints `Trusted the firebrick localhost CA in <store>.` for each store and
`Restart your browser to pick it up.` at the end. `fbk cert clean` runs the
removals without the daemon and prints `Removed the firebrick localhost CA from
<store>.`; on Linux it only touches the system store when the CA's file is in
it.

- A command fails, for example when `sudo` is refused: `fbk` still changes the
  other stores, then fails with `couldn't trust the certificate in <store>:
  <command> failed: <output>`, listing every store that failed, and exits with
  code 1.
- A store's lookup fails with anything but its tool's not-found message (`Could
  not find cert`, `could not be found` or `CRYPT_E_NOT_FOUND`), for example a
  locked keychain: that store fails the same way, so `fbk cert clean` never
  reports a removal that didn't happen.
- There's no known system store, NSS databases exist but `certutil` doesn't, or
  a directory of Firefox profiles can't be read: `fbk` changes the other stores
  and prints a `note:` that says what to do.
- fbkd hasn't created the CA, for example because an fbkd from before this
  feature still runs or its data directory differs: `fbkd hasn't created the
  localhost certificate authority in <path>; stop the running fbkd so fbk starts
  one that creates it, and check that fbk and fbkd see the same XDG_DATA_HOME`.

## Setting a secret

`fbk secret set <name> <value>` stores a secret that sandboxes use without
seeing its value. With `--from-stdin`, the CLI reads the value from stdin
instead. Without `--scope`, or with `--scope global`, the secret is global.

```mermaid
sequenceDiagram
    actor Dev as Developer
    participant CLI as fbk
    participant D as fbkd
    participant F as secrets.yml
    participant MS as microsandbox

    Dev->>CLI: fbk secret set GH_TOKEN --from-stdin
    CLI->>CLI: Read value from stdin
    CLI->>D: SetSecret(name, value, allowed_hosts)
    D->>D: Validate name, value and hosts,<br/>use default hosts when none are given
    alt Invalid
        D-->>CLI: INVALID_ARGUMENT
        CLI-->>Dev: Error
    end
    D->>F: Replace secret (mode 0600)
    D->>MS: List sandboxes
    loop For each sandbox with a firebrick.hostname label
        D->>MS: modify().secret(name, value, hosts).next_start()
    end
    D-->>CLI: SetSecretResponse(failed_sandboxes)
    CLI-->>Dev: Secret set, warnings for failed sandboxes
```

The loop skips the sandboxes that have a sandbox-scoped secret with the same
name, because that one wins in its sandbox (see
[Secret scopes](08-crosscutting-concepts.md#secret-scopes)).

With `--scope sandbox`, the CLI first resolves the working directory's sandbox
like `fbk stop` does without a name, and sends its name in `SetSecret`. `fbkd`
returns `NOT_FOUND` with `sandbox <name> doesn't exist` when the sandbox doesn't
exist, before it changes `secrets.yml`. Otherwise it stores the secret with the
sandbox's name and adds it to that sandbox only, replacing the global value
there.

When `fbkd` creates or recreates a sandbox, it adds the global secrets from
`secrets.yml`, with the sandbox's own sandbox-scoped secrets in place of the
global ones with the same name. A brand-new sandbox has none of those, because
they can only be set for a sandbox that exists, but a sandbox whose scoped
secrets were left behind, or one that `fbk network` recreates, keeps its own.
microsandbox enables TLS interception for the sandbox and sets each secret's
environment variable to a placeholder such as `$MSB_GH_TOKEN`. Its TLS proxy
replaces the placeholder with the real value in HTTP headers of requests to the
allowed hosts, and blocks requests that carry the placeholder to other hosts. A
running sandbox gets a new or changed secret the next time it starts.

`fbk secret rm <name>` works the same way with `RemoveSecret`. `fbkd` returns
`NOT_FOUND` when the secret isn't in `secrets.yml`. Otherwise it removes the
secret from each sandbox with `modify().remove_secret(name).next_start()`, and
then from `secrets.yml`. When a sandbox fails, it keeps the secret in
`secrets.yml` and returns the failed sandboxes, so running `fbk secret rm` again
retries them. microsandbox can't change the secrets of a running sandbox, so a
running sandbox keeps the placeholder, and its proxy keeps putting in the real
value, until it restarts.

`fbk secret rm <name>` removes the global secret only and skips the sandboxes
with a sandbox-scoped secret with that name. `fbk secret rm <name> --scope
sandbox` removes the working directory's sandbox-scoped secret: `fbkd` returns
`NOT_FOUND` when the sandbox doesn't exist or has no such secret. When a global
secret with that name exists, it adds that one to the sandbox instead of
removing the secret, so the sandbox falls back to the global value after its
next start.

`fbk rm` removes the sandbox's scoped secrets from `secrets.yml` after
microsandbox removed the sandbox. When that fails, `RemoveSandbox` returns
`INTERNAL` with `removed sandbox <name>, but failed to remove its secrets`.

## Git over HTTPS with a secret

The `firebrick-base` image registers `firebrick-git-credential` as the git
credential helper for `https://github.com` in `/etc/gitconfig`. git asks it for
credentials when GitHub answers a clone, fetch or push with 401.

```mermaid
sequenceDiagram
    participant G as git
    participant H as firebrick-git-credential
    participant P as microsandbox TLS proxy
    participant GH as github.com

    G->>GH: GET info/refs (through the proxy)
    GH-->>G: 401
    G->>H: get (protocol=https, host=github.com)
    H-->>G: username=x-access-token,<br/>password=$MSB_GH_TOKEN
    G->>P: Authorization: Basic base64(x-access-token:$MSB_GH_TOKEN)
    P->>P: Decode, replace the placeholder, encode
    P->>GH: Authorization: Basic base64(x-access-token:<token>)
    GH-->>G: 200
```

The helper prints the value of `GH_TOKEN`, or of `GITHUB_TOKEN` when `GH_TOKEN`
is unset or empty, which in a sandbox is the secret's placeholder. When neither
is set it prints nothing, and git tries the helpers in the user's `~/.gitconfig`
or prompts. git runs the system helper first, so a helper the user configured,
for example with `gh auth setup-git`, only answers when the system one has no
token. When the secret's allowed hosts don't include `github.com`, the proxy
doesn't put in the token and git fails to authenticate. See
[ADR 0033](decisions/0033-configure-a-system-git-credential-helper-for-github-tokens.md).

## Updating the network rules

`fbk network allow <rule>...`, `fbk network deny <rule>...`, `fbk network policy
enable|disable` and `fbk network enable|disable` change the network section of
`.firebrick.yml` and apply it to the sandbox of the working directory. The file
is written first, so it always holds the settings the sandbox gets. microsandbox
fixes the network device and policy when it creates a sandbox, so `fbkd`
recreates the sandbox from a disk snapshot. `fbk network disable` sets `enabled:
false` and prints `disabled the network of my-project`, `fbk network enable`
sets `enabled: true` and prints `enabled the network of my-project`; when the
switch is already set, they print `the network is already disabled` or `the
network is already enabled`, and for a sandbox that doesn't exist yet `updated
.firebrick.yml; the change applies when my-project starts`.

`fbk network presets apply <preset>...` is `fbk network allow` with the rules of
the named presets, so it goes through the same steps below. The presets are
compiled into `fbk`; `fbk network presets show` prints them without reading
`.firebrick.yml` or contacting `fbkd`, and `all` selects every preset. A rule
that two named presets share is added once, and once applied the rules are
ordinary `allow` rules: the file doesn't record which presets were applied, so
the user removes or narrows them like any other rule. clap rejects an unknown
preset name before anything is written and lists the valid names (see
[ADR 0040](decisions/0040-compile-the-network-presets-into-fbk.md)).

```mermaid
sequenceDiagram
    actor Dev as Developer
    participant CLI as fbk
    participant F as .firebrick.yml
    participant D as fbkd
    participant MS as microsandbox

    Dev->>CLI: fbk network allow example.org
    CLI->>CLI: Validate the rules
    alt Invalid rule or invalid .firebrick.yml
        CLI-->>Dev: Error, nothing changes
    end
    CLI->>F: Read, or start from default_spec without a file
    CLI->>CLI: Add to allow, remove from deny
    opt Changed or new
        CLI->>F: Write the spec
    end
    CLI->>D: UpdateNetwork(name, network)
    D->>D: Lock the sandbox
    D->>MS: Read cpus, memory, labels, workspace, mounts, init
    alt firebrick.network label matches the rules
        D-->>CLI: updated: false
        CLI-->>Dev: network rules are already up to date
    else Paused
        D-->>CLI: FAILED_PRECONDITION
        CLI-->>Dev: Error
    end
    opt Running
        D->>MS: Stop (kill after 30s)
        D->>D: Close its port forwards
    end
    D->>MS: Disk snapshot of the sandbox
    D->>MS: Remove the sandbox
    alt Snapshot or remove fails
        D->>MS: Start it again when it was running
        D-->>CLI: INTERNAL, keeps its old rules
        CLI-->>Dev: Error
    end
    D->>MS: Create it from the snapshot with the same settings,<br/>its secrets, the new rules and their label
    alt Recreate fails
        D->>MS: Remove what was created
        D-->>CLI: INTERNAL, names the kept snapshot
        CLI-->>Dev: Error
    end
    D->>MS: Delete the snapshot
    opt Was stopped
        D->>MS: Stop the recreated sandbox
    end
    D->>D: Sync SSH config and editor settings
    opt Runs now
        D->>D: Open the forwards from firebrick.ports
    end
    D-->>CLI: updated: true
    CLI-->>Dev: updated the network rules of my-project
    opt enforce is off after allow or deny
        CLI-->>Dev: Warning: the rules aren't enforced
    end
```

The snapshot holds the root disk's writable layer and the Docker disk, so files
outside the workspace, installed packages and Docker images survive. Running
processes don't: the sandbox cold-boots, like after `fbk stop` and `fbk start`.
The new sandbox gets the same name, labels (and so the same SSH host name and
mise setting and the stored ports), workspace mount, extra mounts, resources and
`init` setting. It also gets the vsock route of its network log, also when the
original sandbox was created before network logging and had none, and `fbkd`
listens on its socket before it recreates it. When the sandbox doesn't exist,
`fbkd` returns `NOT_FOUND` and the CLI reports that the rules or the change
apply when the sandbox starts. The CLI calls the daemon even when the file
didn't change, so running the command again applies rules that an earlier,
failed update or a hand edit left in the file only. The `firebrick.network`
label makes that cheap: a sandbox that already has the rules isn't recreated,
and neither is one whose rules aren't enforced, because they don't change it,
nor one without a network device whose rules change, because it ignores them.

microsandbox refuses to delete a snapshot while another operation reads it, for
example a snapshot listing by `msb` or another sandbox's update, and doesn't
wait for that reader. `fbkd` tries the delete again every 100 ms for up to 10
seconds, then logs a warning and leaves the snapshot behind; a leftover snapshot
only takes up disk space, so it doesn't fail the update.

Between removing and creating the sandbox, it briefly doesn't exist, so an SSH
connection to its host name fails during that time. Other requests for the
sandbox wait for the lock.

`fbkd` runs the update in a task of its own, so when the client disconnects, for
example because the developer presses Ctrl-C, the recreate still finishes and
deletes its snapshot. The client then doesn't learn the outcome; running the
same `fbk network` command again reports whether the sandbox has the rules.

## Upgrading a sandbox

`fbk upgrade` recreates the sandbox of the working directory, or `fbk upgrade
<name>` the named one, from the latest version of its image. The image is the
`image` in the `.firebrick.yml` of the sandbox's workspace: the working
directory without a name, which must be the sandbox's workspace, and the
workspace the daemon reports with a name. Without a spec file or an `image` in
it, the CLI sends an empty image, and `fbkd` uses its own default image. The
upgrade only applies the image; changed mounts, network, resources, volumes,
`init` or `mise` in the spec stay as the sandbox had them, so it asks for no
approval.

```mermaid
sequenceDiagram
    actor Dev as Developer
    participant CLI as fbk
    participant D as fbkd
    participant MS as microsandbox

    Dev->>CLI: fbk upgrade
    CLI->>CLI: Resolve the spec like fbk stop
    alt Invalid .firebrick.yml, sandbox of another directory or missing
        CLI-->>Dev: Error, nothing changes
    end
    CLI->>D: UpgradeSandbox(name, image)
    alt Paused
        D-->>CLI: FAILED_PRECONDITION
        CLI-->>Dev: Error
    end
    D->>MS: Create a probe sandbox from the image,<br/>pull policy Always, no network
    MS-->>D: Pull progress
    D-->>CLI: ImagePullProgress
    D->>MS: Read the probe's manifest digest, remove the probe
    alt Pull fails
        D-->>CLI: NOT_FOUND, UNAVAILABLE or INTERNAL
        CLI-->>Dev: Error, the sandbox is left alone
    end
    D->>D: Lock the sandbox, check it isn't paused
    alt Its own digest can't be read
        D-->>CLI: INTERNAL
        CLI-->>Dev: Error, the sandbox is left alone
    else Digest matches the sandbox's
        D-->>CLI: upgraded: false
        CLI-->>Dev: Sandbox my-project is already up to date (image)
    end
    D->>MS: Read cpus, memory, labels, workspace, mounts, init
    opt Running
        D->>MS: Stop (kill after 30s)
        D->>D: Close its port forwards
    end
    D->>MS: Disk snapshot of the sandbox, then remove it
    alt Snapshot or remove fails
        D->>MS: Start it again when it was running
        D-->>CLI: INTERNAL, keeps its old image
        CLI-->>Dev: Error
    end
    D->>MS: Create it from the new image with the same settings,<br/>its secrets, the rules from its label and a fresh Docker disk
    alt Create fails
        D->>MS: Remove what was created
        D-->>CLI: INTERNAL, names the kept snapshot
        CLI-->>Dev: Error
    end
    D->>MS: Delete the snapshot
    opt mise enabled
        D->>MS: Trust and install the workspace's mise tools
    end
    opt Was stopped
        D->>MS: Stop the upgraded sandbox
    end
    D->>D: Sync SSH config and editor settings
    opt Runs now
        D->>D: Open the forwards from firebrick.ports
    end
    D-->>CLI: upgraded: true, old and new image
    CLI-->>Dev: Upgraded sandbox my-project from old to new image,<br/>and the connect instructions when it runs
```

microsandbox only pulls an image while it creates a sandbox, so `fbkd` creates a
probe sandbox named `fbk-upgrade-<pid>-<nonce>` to pull it, without network and
without `init`, with a `firebrick.upgrade-probe` label that names the sandbox.
The pull policy `Always` asks the registry for the manifest again, so a moving
tag such as `node:22` that points to a new digest is upgraded. The pull runs
before `fbkd` takes the sandbox's lock, so other requests for the sandbox don't
wait for a long download. The digest of the sandbox's own image is in the config
microsandbox stores for it; when it can't be read, `fbkd` refuses the upgrade
instead of recreating a sandbox that may be up to date. When `fbkd` starts, it
removes the probes of earlier daemon processes, for example of one that was
killed during a pull.

The upgraded sandbox keeps its name, labels (and so its SSH host name, mise
setting, stored ports and `firebrick.network` rules), workspace mount, extra
mounts, resources, Docker disk size, workspace write quota, `init` setting and
secrets. Its root filesystem and Docker disk are new, the root disk with the old
size or the default when that is larger: installed packages, files outside the
workspace and Docker images don't survive, because a snapshot can't move to
another image (see
[ADR 0041](decisions/0041-upgrade-sandboxes-to-a-fresh-root-filesystem-and-docker-disk.md)).
The snapshot is only kept when the create fails, so the user can recover the old
sandbox from it.

Like `UpdateNetwork`, `fbkd` runs the upgrade in a task of its own, so a client
that disconnects can't stop it halfway, and other requests for the sandbox wait
for its lock while it recreates the sandbox. When `fbkd` shuts down, it waits up
to 60 seconds for the updates and upgrades that are still running, so it doesn't
stop between removing a sandbox and creating it again.

## Connecting via SSH

`ssh <leaf>.fbk`, `scp` and IDEs reach a sandbox through the SSH config the
daemon generates. It sets `fbk ssh-proxy <host>` as `ProxyCommand`, so the SSH
protocol runs over the `SshTunnel` gRPC stream instead of a network port. The
daemon serves each connection with microsandbox's SSH server over an in-memory
pipe.

VS Code's Remote-SSH extension uses the same OpenSSH config. The daemon maps
every sandbox host to `"linux"` in `remote.SSH.remotePlatform` of the user
settings, so the extension doesn't ask for the platform, and the `code
--folder-uri vscode-remote://ssh-remote+<host>/workspaces/<leaf>` command that
`fbk start` prints opens the mounted workspace directly.

Zed's remote development shells out to the system `ssh`, so it uses the same
config too. The daemon keeps one entry per sandbox in the `ssh_connections` of
Zed's user settings, with the host name, the sandbox name as nickname and the
workspace path as its project, so the sandbox shows up in Zed's Remote Projects.
The `zed ssh://<host>/workspaces/<leaf>` command that `fbk start` prints opens
the mounted workspace directly.

```mermaid
sequenceDiagram
    actor Dev as Developer
    participant SSHC as OpenSSH client
    participant CLI as fbk ssh-proxy
    participant D as fbkd
    participant MS as microsandbox
    participant VM as Sandbox VM

    Dev->>SSHC: ssh project.fbk
    SSHC->>SSHC: Read ~/.ssh/config and the included firebrick config
    SSHC->>CLI: Spawn ProxyCommand: fbk ssh-proxy project.fbk
    CLI->>D: SshTunnel: hostname
    D->>MS: List sandboxes with label firebrick.hostname=project.fbk
    alt No sandbox has that host name
        D-->>CLI: NOT_FOUND
        CLI-->>SSHC: Exit with error
    end
    D->>MS: connect_or_start_detached()
    MS->>VM: Boot when not running
    D->>D: Open the stored port forwards
    D->>MS: Prepare SSH server (host key, authorized client key)
    D->>D: Serve SSH over an in-memory duplex pipe

    par Client to sandbox
        loop Until stdin closes
            SSHC->>CLI: SSH bytes on stdin
            CLI->>D: SshTunnelRequest(data)
            D->>VM: Write to SSH server
        end
    and Sandbox to client
        loop Until the SSH server closes
            VM-->>D: SSH bytes from SSH server
            D-->>CLI: SshTunnelResponse(data)
            CLI-->>SSHC: SSH bytes on stdout
        end
    end

    SSHC->>CLI: Close stdin
    CLI->>D: End request stream
    D->>D: Shut down pipe, wait for SSH server
    D-->>CLI: End response stream
    CLI-->>SSHC: Exit 0
```

microsandbox's SSH server runs each session with the sandbox's shell, which
`fbkd` sets to the `firebrick-login` script at `/.msb/scripts/firebrick-login`.
The script looks up the session user's login shell in `/etc/passwd`, exports it
as `SHELL` and execs it, with `-c <command>` for a command or `-l` for an
interactive session, as `sshd` would
([ADR 0054](decisions/0054-run-ssh-sessions-in-the-users-login-shell.md)).
Clients such as the Codex desktop app require `SHELL`.

The SSH client sends its own `TERM` when it requests a PTY, and microsandbox
sets it in the guest, so the daemon can't choose it. The `firebrick-base` image
handles this in `/etc/bash.bashrc` instead: interactive shells switch to
`xterm-256color` when the guest has no terminfo entry for the client's `TERM`.

The client authenticates with the client key the daemon created, and checks the
sandbox against the host key pinned for `*.fbk` in the `known_hosts` file. The
sandbox keeps running after the connection closes.

## Opening a URL on the host

Coding agents and CLIs call `xdg-open` or `$BROWSER` to show a page or start a
login flow, such as `gh auth login --web`. The guest has no browser, so the
`firebrick-base` image points both at `firebrick-open`, which hands the URL to
`fbkd` through a FIFO. `fbkd` reads that FIFO with a relay process it starts in
the sandbox as an exec stream, because microsandbox has no guest-to-host channel
that can be added to an existing sandbox (see
[ADR 0026](decisions/0026-relay-urls-to-the-host-through-an-exec-stream.md)).
This works the same for `fbk run`, `ssh <leaf>.fbk` and IDEs over SSH.

```mermaid
sequenceDiagram
    participant D as fbkd
    participant MS as microsandbox
    participant R as Relay (sh -c)
    participant A as Agent or CLI
    participant O as firebrick-open
    participant B as Host browser

    Note over D: StartSandbox, Attach or SshTunnel
    alt The sandbox has no relay yet
        D->>MS: exec_stream_with("sh", -c relay script)
        MS->>R: Start as the image's user
        R->>R: Create /tmp/.firebrick (0700) and open.fifo when missing
        R->>R: Open the FIFO and wait for lines
    end

    A->>O: xdg-open https://github.com/login/device
    alt Not one http(s) URL without whitespace or control characters
        O-->>A: Exit 2
    end
    O->>R: Write the URL and a newline to the FIFO (5 second timeout)
    alt No FIFO, or no relay reads it in time
        O-->>A: Print the URL, exit 1
    end
    O-->>A: Exit 0
    R-->>D: Echo the line on stdout
    D->>D: Validate the URL again, plus the 8 KiB limit, and parse it
    alt Invalid, local host without a forwardable port, host the egress rules deny, or over the rate limit
        D->>D: Log a warning with the reason, without the URL
    else Allowed
        opt Loopback host or loopback redirect_uri with a port
            alt The sandbox's configured ports forward port:port
                D->>D: Use the configured forward
            else The relay forwards the port already
                D->>D: Reuse the forward, reset its idle timer
            else
                D->>D: Listen on 127.0.0.1:port and [::1]:port
            end
            alt The port is busy and it's the URL's own host
                D->>D: Log a warning, don't open the URL
            end
        end
        D->>B: xdg-open <url> (Linux) or open <url> (macOS)
    end
    B->>D: GET http://localhost:port/callback
    D->>MS: direct-tcpip to 127.0.0.1:port over the SSH server
    MS->>A: Connection to the callback server
```

OAuth logins, such as `gh auth login --web` or Claude Code's login, start a
callback server on the guest's `localhost:<port>` and open a URL whose
`redirect_uri` is `http://localhost:<port>/...`. The browser runs on the host,
so `fbkd` forwards the host's `localhost:<port>` into the sandbox before it
opens such a URL, and the same for a URL whose own host is `localhost`,
`127.0.0.1` or `[::1]` with a port, such as a dev server
([ADR 0030](decisions/0030-forward-oauth-callback-ports-when-opening-a-url.md)).
It listens on `127.0.0.1:<port>`, and on `[::1]:<port>` when the host has IPv6
loopback, and forwards each connection to `127.0.0.1:<port>` in the sandbox
through a `direct-tcpip` channel of microsandbox's SSH server, like the ports in
`.firebrick.yml`
([ADR 0019](decisions/0019-forward-ports-through-the-ssh-servers-direct-tcpip.md)).
The listener is bound before the browser opens, so the callback can't arrive
first.

```sh
# inside the sandbox
agent@sandbox:~$ gh auth login --web    # callback server on localhost:43117
# fbkd: forwarding localhost:43117 to port 43117 of sandbox my-project
# the browser opens https://github.com/login/oauth/authorize?...&redirect_uri=http%3A%2F%2Flocalhost%3A43117%2Fcallback
```

A second URL for a port the sandbox forwards already reuses the forward and
resets its idle timer. A port that the sandbox's `.firebrick.yml` already
forwards to the same guest port, such as `3000:3000`, uses that forward instead.
While a callback forward holds a host port, adding that port to the sandbox's
ports fails with the port in use until the callback forward closes. A forward
closes after 10 minutes without open or new connections, when the sandbox stops
or is removed, which ends its relay, and when `fbkd` exits. When the host port
is in use by another process, another sandbox's forward, or needs privileges,
`fbkd` logs `couldn't forward localhost:<port> for sandbox <name>: <error>` and
still opens a URL with that `redirect_uri`, with a warning that the callback
goes to whatever listens on the host's port, but not a URL whose own host is
that port, because the browser would reach the host's own service. A port of
`0`, a missing port, or a `redirect_uri` that doesn't parse forwards nothing. A
connection that arrives while nothing listens on the guest port is closed and
logged at `debug`; the listener stays up.

Apart from these forwarded loopback ports, `fbkd` doesn't open URLs whose host
is `localhost` or an address of the host's local network, so a sandbox can't
make the browser send requests to services on the host or the LAN. When the
sandbox enforces egress rules, the host must also be one the rules allow, so the
browser can't carry data to a host the sandbox itself can't reach. A sandbox
with its network disabled opens only its forwarded loopback URLs, which reach
the sandbox itself. At most 5 URLs per sandbox open within 10 seconds.

The relay keeps running after the session or SSH connection that started it
closes, and a sandbox never has more than one. `UpdateNetwork` recreates a
running sandbox, so `fbkd` starts a new relay for it that checks URLs against
the new rules. When the sandbox stops, its exec stream ends and `fbkd` forgets
the relay; the next `StartSandbox`, `Attach` or `SshTunnel` starts a new one. A
sandbox that keeps running while `fbkd` restarts gets its relay back on the next
such call. When the relay can't start, for example in an image without `sh`, or
when the host has no `xdg-open`, `fbkd` logs a warning and the request still
succeeds.

## Recording network activity

`fbkd` records the domains and IP addresses each sandbox contacts, so the user
can see which `fbk network allow` rules a task needs, or spot an agent that
contacts hosts it shouldn't. microsandbox doesn't report this, so a logger in
the `firebrick-base` image watches the guest's network interface and reports to
`fbkd` over a vsock route
([ADR 0038](decisions/0038-record-network-activity-with-a-guest-logger-on-vsock.md)).

```mermaid
sequenceDiagram
    participant A as Agent
    participant L as firebrick-netlog (guest)
    participant MS as microsandbox
    participant D as fbkd
    participant R as network/<sandbox>.json

    D->>D: Bind netlog/<sandbox>.sock
    D->>MS: Create the sandbox with a vsock route<br/>from port 52000 to the socket
    MS->>L: /sbin/init starts the logger
    A->>A: curl https://example.com
    L->>L: tcpdump sees the A? query, its answer and the SYN
    L->>MS: Connect to vsock CID 2, port 52000
    MS->>D: Connect to netlog/<sandbox>.sock
    L->>D: {"kind":"dns","name":"example.com","addresses":[...]}
    L->>D: {"kind":"connect","protocol":"tcp","ip":...,"port":443}
    D->>D: Check each line, aggregate per destination
    D->>R: Write the record, at most once a second
```

`fbkd` binds the socket before it creates, starts or recreates a sandbox, and
when it starts, for every sandbox that has the route, running or not, so a
sandbox that kept running while `fbkd` restarted is recorded again. microsandbox
connects to the host socket each time the guest connects, so the socket doesn't
have to exist when the VM boots, and the logger reconnects within 5 seconds
after `fbkd` comes back. Events the logger sends while `fbkd` can't be reached
are lost. When `fbkd` shuts down, it writes every record a last time. A record
looks like this:

```json
{
  "dns": [{
    "name": "example.com",
    "addresses": ["104.20.23.154", "172.66.147.243"],
    "count": 1,
    "first_seen": "2026-10-11T17:26:50.918856600Z",
    "last_seen": "2026-10-11T17:26:50.918856600Z"
  }],
  "connections": [{
    "ip": "172.66.147.243",
    "protocol": "tcp",
    "ports": [443],
    "count": 1,
    "first_seen": "2026-10-11T17:26:50.919385254Z",
    "last_seen": "2026-10-11T17:26:50.919385254Z"
  }]
}
```

The logger captures packets as they leave the guest, so connection attempts the
enforced network policy denies are recorded too, and so are the guest's queries
to microsandbox's DNS server and the traffic of Docker containers in the
sandbox. Network logging never stops a sandbox from starting: when the socket
can't be bound, `fbkd` logs an error and the sandbox runs without a record.
Sandboxes created before network logging have no route; `fbk network` commands
that recreate them add it. Images without the logger, such as images with `init:
false`, get the route but write nothing.

## Showing network activity

`fbk network log` shows the record of the working directory's sandbox. It only
reads: it doesn't change `.firebrick.yml`, doesn't ask for approval and doesn't
need `--yes`.

```mermaid
sequenceDiagram
    participant Dev as Developer
    participant CLI as fbk
    participant D as fbkd
    participant R as network/<sandbox>.json

    Dev->>CLI: fbk network log
    CLI->>CLI: Resolve the sandbox of the working directory
    CLI->>D: ListNetworkActivity(name)
    D->>D: Check the sandbox has the network log route
    D->>R: Read the record, unless fbkd listens for it
    D->>D: Evaluate the current rules per entry,<br/>sort by last seen, newest first
    D-->>CLI: entries
    CLI->>Dev: Table in the local time zone
```

```text
$ fbk network log
┌──────────────────┬──────┬───────┬───────┬─────────────────────┬─────────┐
│ DESTINATION      │ KIND │ PORTS │ COUNT │ LAST SEEN           │ POLICY  │
├──────────────────┼──────┼───────┼───────┼─────────────────────┼─────────┤
│ evil.example.com │ dns  │       │ 1     │ 2026-10-11 14:03:40 │ denied  │
│ api.github.com   │ dns  │       │ 12    │ 2026-10-11 14:02:11 │ allowed │
│ 140.82.112.6     │ tcp  │ 443   │ 12    │ 2026-10-11 14:02:11 │ allowed │
└──────────────────┴──────┴───────┴───────┴─────────────────────┴─────────┘
```

`fbkd` returns the live record while it listens for the sandbox, so the latest
events show up before they're written to the file. `POLICY` is `fbkd`'s
evaluation of the sandbox's current rules, from its `firebrick.network` label,
with `network::allows_host`: domain rules for DNS entries and IP and CIDR rules
for connections, so a connection to the address of an allowed domain shows as
`denied` unless an IP rule allows it. With rules that aren't enforced, every
entry is `allowed`. It doesn't claim to be microsandbox's own decision, and
rules that changed since the activity apply to old entries too. `fbk` removes
control characters from the destinations before it prints them, because the
logger runs inside the sandbox and an agent can send false events.

An empty record prints `No network activity recorded for <sandbox> yet.` A
sandbox created before network logging has no route, and `ListNetworkActivity`
returns `FAILED_PRECONDITION`; `fbk` then explains that removing and starting
the sandbox again, or changing its network settings, turns logging on. A `fbk
network` command that leaves the settings as they are doesn't recreate the
sandbox, so it doesn't add the route. When the record file of a sandbox that
`fbkd` doesn't listen for can't be read or is corrupt, `ListNetworkActivity`
returns `INTERNAL` instead of an empty record, so the user doesn't mistake it
for a sandbox that contacted nothing. A sandbox that doesn't exist gets `sandbox
<name> doesn't exist`.

## Pasting from the host clipboard

A sandbox created with `clipboard: true` in `.firebrick.yml` can read the host
clipboard through `fbkd`, so tools that paste by running `wl-paste` or `xclip`,
such as Claude Code's image paste, work in the guest
([ADR 0048](decisions/0048-share-the-host-clipboard-over-a-vsock-route-with-host-tools.md)).
The same setting lets the sandbox copy to the host clipboard (see
[Copying to the host clipboard](#copying-to-the-host-clipboard)). It needs
approval like `mounts`: `fbk start` lists `+ clipboard: shared with the host,
both ways` before it creates the sandbox (see
[Approving spec changes](08-crosscutting-concepts.md#approving-spec-changes)).

```mermaid
sequenceDiagram
    participant A as Agent
    participant P as wl-paste (guest stand-in)
    participant MS as microsandbox
    participant D as fbkd
    participant H as wl-paste / xclip / pbpaste (host)

    D->>D: Bind clipboard/<sandbox>.sock
    D->>MS: Create the sandbox with the firebrick.clipboard label,<br/>a vsock route from port 52001 to the socket<br/>and the firebrick-clipboard marker script
    A->>P: wl-paste --type image/png
    P->>P: Check /.msb/scripts/firebrick-clipboard exists
    P->>MS: Connect to vsock CID 2, port 52001
    MS->>D: Connect to clipboard/<sandbox>.sock
    P->>D: png
    D->>H: List the types on the clipboard
    D->>H: Read image/png, at most 10 MiB
    D-->>P: ok <length> and the PNG
    P-->>A: The PNG on stdout
```

```text
agent@sandbox:~$ wl-paste --list-types
text/plain;charset=utf-8
image/png
agent@sandbox:~$ wl-paste --no-newline
hello from the host
agent@sandbox:~$ xclip -selection clipboard -t TARGETS -o
TARGETS
UTF8_STRING
image/png
```

`fbkd` binds the socket before it creates or recreates a sandbox with the label,
before it starts one with the route, and for every sandbox with the route when
it starts. It reads the host clipboard only when a stand-in asks, with
`wl-paste` when `WAYLAND_DISPLAY` is set, otherwise with `xclip` when `DISPLAY`
is, and with `osascript` and `pbpaste` on macOS. It inherits the display from
the `fbk` that started it. A sandbox without the label has no route and no
marker, so nothing in its guest, not even root, reaches `fbkd`'s clipboard
sockets. `fbk network` and `fbk upgrade` recreate the sandbox with its labels,
so it keeps the setting. When `fbkd` can't listen for a new sandbox's clipboard,
for example because `XDG_RUNTIME_DIR` isn't set to a private directory, `fbk
start` fails with `can't share the host clipboard with sandbox <name>: ...`
before the sandbox is created. A sandbox with the label whose route doesn't
match its socket anymore, because `XDG_RUNTIME_DIR` changed, is logged at `warn`
when `fbkd` starts or starts the sandbox.

| Situation                                          | Exit status | Message on stderr                                                                                                            |
| -------------------------------------------------- | ----------- | ---------------------------------------------------------------------------------------------------------------------------- |
| The sandbox was created without `clipboard: true`  | 1           | `wl-paste: clipboard sharing is off for this sandbox; set clipboard: true in .firebrick.yml and recreate the sandbox`        |
| `fbkd` doesn't answer within 5 seconds             | 1           | `wl-paste: couldn't reach the host clipboard`                                                                                |
| The host clipboard can't be read                   | 1           | `wl-paste: the host clipboard isn't available`, with a hint when `fbkd` has no display or no tool; `fbkd` logs why at `warn` |
| The clipboard is empty or lacks the requested type | 1           | `wl-paste: the clipboard holds no <type>`                                                                                    |
| Text over 1 MiB or a PNG over 10 MiB               | 1           | `wl-paste: the clipboard content is larger than <limit>`                                                                     |
| Another type or `-selection primary`               | 2           | A usage line naming the supported forms                                                                                      |

`xclip` prints its messages with an `xclip:` prefix. `fbkd` closes the
connections of a sandbox beyond 4 at a time, and never sends more than the
limits.

## Copying to the host clipboard

The `wl-copy` stand-in, and `xclip` without `-o`, write the host clipboard
through the same route, so agents and CLIs that copy a result, a URL or a code
work in a sandbox created with `clipboard: true`. Copying is how data can leave
the sandbox without the network, which is why the setting is off by default and
needs approval.

```mermaid
sequenceDiagram
    participant A as Agent
    participant C as wl-copy (guest stand-in)
    participant D as fbkd
    participant H as wl-copy / xclip / osascript (host)

    A->>C: echo "copied in the sandbox" | wl-copy
    C->>C: Check the marker, read stdin up to 1 MiB
    C->>D: copy text <length> and the text
    D->>D: Check the copy label, the rate limit,<br/>the length and that the text is UTF-8
    D->>H: Set the clipboard to the text
    D-->>C: ok 0
```

```text
agent@sandbox:~$ echo "copied in the sandbox" | wl-copy
agent@sandbox:~$ wl-copy "argument text"
agent@sandbox:~$ wl-copy --type image/png < chart.png
agent@sandbox:~$ xclip -selection clipboard -i < notes.txt
```

The stand-ins support `wl-copy [--type|-t <text/plain|text/plain;charset=utf-8|
image/png>] [text...]`, which copies its arguments joined by spaces or else its
stdin, and `xclip -selection clipboard|c [-i] [-t <UTF8_STRING|STRING|
text/plain|image/png>]`. They return once `fbkd` has set the host clipboard,
instead of forking to serve it like the real tools. `fbkd` reads at most the
length the request names, which may be no more than the limit, sets text as
UTF-8 text and PNG data only when it starts with the PNG signature, and sets the
clipboard with `wl-copy` on Wayland, `xclip -i` on X11 and an AppleScript fed to
`osascript` on macOS. It doesn't wait for the child that `wl-copy` and `xclip`
leave behind to serve the clipboard.

Only sandboxes with the `firebrick.clipboard.copy=true` label can copy. `fbkd`
adds it next to `firebrick.clipboard` to sandboxes created with the setting, so
a sandbox created before copying existed, whose user approved pasting only,
stays paste-only until it's recreated; `fbk network` and `fbk upgrade` keep its
labels. `fbkd` takes at most 10 copies per sandbox within 10 seconds, so a loop
in the guest can't keep overwriting the user's clipboard.

| Situation                                                          | Exit status | Message on stderr                                                                                                           |
| ------------------------------------------------------------------ | ----------- | --------------------------------------------------------------------------------------------------------------------------- |
| The sandbox was created without `clipboard: true`                  | 1           | `wl-copy: clipboard sharing is off for this sandbox; set clipboard: true in .firebrick.yml and recreate the sandbox`        |
| The sandbox was created before copying existed                     | 1           | `wl-copy: this sandbox was created before copying to the host clipboard was supported; recreate the sandbox to copy`        |
| `fbkd` doesn't answer within 5 seconds                             | 1           | `wl-copy: couldn't reach the host clipboard`                                                                                |
| The host clipboard can't be written                                | 1           | `wl-copy: the host clipboard isn't available`, with a hint when `fbkd` has no display or no tool; `fbkd` logs why at `warn` |
| Text over 1 MiB or a PNG over 10 MiB                               | 1           | `wl-copy: the content is larger than <limit>`                                                                               |
| Text that isn't UTF-8, or `image/png` without the PNG signature    | 1           | `wl-copy: the content isn't valid <UTF-8 text\|image/png>`                                                                  |
| More than 10 copies within 10 seconds                              | 1           | `wl-copy: too many copies; try again later`                                                                                 |
| Another type, `-selection primary`, or another flag like `--clear` | 2           | A usage line naming the supported forms                                                                                     |

In each case the host clipboard is unchanged.
