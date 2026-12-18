# Changelog

The notable changes of each firebrick release, newest first. The
`create-release` skill adds a section for each release in its version bump pull
request, and the release workflow copies the section into the GitHub release,
above the generated list of pull requests. Each section starts with a `##
vX.Y.Z - YYYY-MM-DD` heading.

## v0.18.0 - 2026-12-18

This release moves to microsandbox 0.8.5, makes the workspace and root disk
sizes in `.firebrick.yml` take effect, and fixes DNS on hosts with only an IPv6
link-local DNS server and a crash in `fbkd` under many open files.

### Features

- The `mise` network preset now allows `tuf-repo-cdn.sigstore.dev`, so `mise
  use` can verify a tool's GitHub attestations in a sandbox with
  `network.enforce` and the `mise` and `github` presets applied. Apply the
  preset again to add the host to an existing sandbox. (#364)

### Fixes

- Long agent sessions no longer run out of space in the workspace with `ENOSPC`
  while the host disk has room: the new `volumes.workspace` setting in
  `.firebrick.yml` raises the workspace's write quota, which stays at 4 GiB by
  default. It applies when the sandbox is created. (#355)
- Raising `volumes.root` in `.firebrick.yml` and running `fbk start` now grows
  the root disk of an existing sandbox; before, it kept its old size without a
  notice. `fbk start <name>` no longer grows a smaller root disk to 16 GiB.
  (#354)
- Names resolve in a sandbox on a host whose only DNS server is a link-local
  IPv6 address, such as a router's `fe80::…%en0` on macOS. (#360, #361)
- `fbkd` no longer aborts with `stack smashing detected` when it looks up a
  secret in the keyring while it holds more than 1024 open files. Builds from
  the release archives get the fix; `cargo install firebrick-daemon` doesn't
  yet. (#365)

## v0.17.0 - 2026-12-06

This release ships a guest kernel that can run kind with Cilium on every host,
and makes sandboxes trust your host's root certificates, so they work behind a
corporate TLS-inspecting proxy.

### Features

- Sandboxes now boot Firebrick's own build of microsandbox's guest kernel on
  Linux, macOS and Windows, with XFRM netlink, BTF, `net_cls` and the iptables
  `statistic` match. kind clusters with Cilium, and kube-proxy with several
  replicas behind a Service, now work in a sandbox. `fbkd` replaces an installed
  runtime that differs from the one it embeds when it starts. (#327, #335, #338)
- Every sandbox with a network now trusts your host's root certificates, from
  the Keychain on macOS, the Windows certificate store or the Linux system
  bundle. Behind a TLS-inspecting proxy such as Zscaler, Netskope or Cloudflare
  Warp, HTTPS in the sandbox works with or without `network.enforce`. curl,
  Python, Node, Java and Docker containers use Firebrick's bundle
  `/etc/firebrick/ca-certificates.crt` through `SSL_CERT_FILE`,
  `REQUESTS_CA_BUNDLE`, `CURL_CA_BUNDLE`, `NODE_EXTRA_CA_CERTS` and
  `JAVA_TOOL_OPTIONS`, so every JVM now prints `Picked up JAVA_TOOL_OPTIONS`. An
  existing sandbox gets the host's roots when it's recreated, for example with
  `fbk upgrade` or `fbk rm --force && fbk start`. (#323)
- kind nodes, the images their containerd pulls and the pods they run now trust
  the sandbox's certificate authorities, and Go programs in containers trust
  them without the certificate variables. (#326)

### Fixes

- `mise install` and other HTTPS requests in a sandbox with TLS interception no
  longer fail with `peer closed connection without sending TLS close_notify`
  when `fbkd` was started from a shell that sets `SSL_CERT_FILE` or
  `SSL_CERT_DIR`. `fbkd` now ignores both variables, so install a corporate
  certificate authority in the system trust store instead. (#322)
- Claude Code in a sandbox on a Windows host no longer warns on every start
  about a certificate in `NODE_EXTRA_CA_CERTS`: roots whose self-signature can't
  be verified, such as VeriSign's MD2-signed root, are left out of the bundle.
  (#336)
- `/etc/firebrick/ca-certificates.crt` now exists even when checking the
  certificates times out, and the daemon log names any certificate it couldn't
  check. (#340)

## v0.16.0 - 2026-11-24

This release lets Docker containers in a sandbox trust the TLS interception CA,
and lets the `vscode` network preset download the VS Code server.

### Features

- Containers that Docker or Testcontainers starts in a sandbox, and `docker
  build` steps, now trust the CA that firebrick uses to intercept HTTPS when the
  network policy is enforced or secrets are set. Upstream images reach allowed
  hosts over HTTPS without `self-signed certificate` or `PKIX path building
  failed` errors, with TLS verification and the allowlist still on. Run `fbk
  upgrade` to get the new base image in an existing sandbox; it drops the
  sandbox's Docker data. (#310)

### Fixes

- `fbk network presets apply vscode` now also allows
  `vscode.download.prss.microsoft.com`, so VS Code Remote-SSH can download its
  server into a sandbox with `network.enforce: true`. (#311)

## v0.15.0 - 2026-11-20

This release serves trusted HTTPS on forwarded ports, adds network presets for
VS Code and JetBrains IDEs, and fixes DNS in running sandboxes after a Mac wakes
from sleep.

### Features

- Forwarded ports now serve HTTPS dev servers in a sandbox, such as the Aspire
  dashboard, with a certificate the host browser trusts. `fbkd` keeps a
  localhost CA that can only vouch for `localhost` and loopback addresses, and
  bridges TLS clients to the guest. Run `fbk cert trust` once to add the CA to
  the host's trust stores, and `fbk cert clean` to remove it. TLS clients of a
  forward now get the localhost certificate instead of the guest's own. (#296)
- `fbk network presets apply vscode` and `fbk network presets apply jetbrains`
  allow the hosts that VS Code and JetBrains IDEs connected over SSH need to
  install extensions and plugins with `network.enforce: true`. (#297)

### Fixes

- DNS in a running sandbox keeps working after the host wakes from sleep, joins
  a VPN or changes networks: `fbkd` points new sandboxes at the host's current
  DNS servers and keeps them up to date. Recreate existing sandboxes to get the
  fix. (#298)
- `fbk init` in a workspace that already has a sandbox, for example after `fbk
  start` without a `.firebrick.yml`, names the spec after that sandbox instead
  of the directory, so the next `fbk start` no longer creates a second sandbox.
  (#301)

## v0.14.0 - 2026-11-16

This release lists the ports listening in a sandbox, makes firebrick installable
with Homebrew, and fixes HTTPS requests from sandboxes with an enforced network
policy on Windows hosts.

### Features

- `fbk port ls` lists a sandbox's port forwards next to the TCP ports listening
  inside it, with the owning process and a status (`forwarded`, `listening`,
  `not listening`, `stopped` or `unknown`), as a table or with `--format json`.
  It works on running sandboxes without recreating them, and warns when the
  listing is truncated or can't be read. (#273)
- Install `fbk` and `fbkd` on macOS (Apple Silicon) and Linux with `brew install
  wmeints/tap/firebrick`, and upgrade with `brew upgrade firebrick`. Each
  release updates the formula in the `wmeints/homebrew-tap` tap. (#280)

### Fixes

- On Windows hosts, HTTPS requests from a sandbox with `network.enforce: true`
  or a secret no longer fail with `unexpected eof` when the site's root CA isn't
  installed in the Windows certificate store yet. `fbkd` now also trusts the
  Mozilla root certificates for upstream TLS. (#272)
- The dependencies are updated to their latest compatible versions. (#285)

## v0.13.1 - 2026-11-12

This release lets Java make HTTPS requests in sandboxes that intercept TLS, and
updates the dependencies, including microsandbox 0.7.15.

### Fixes

- Java programs in a sandbox with an enforced network policy or a secret can
  make HTTPS requests instead of failing with `PKIX path building failed`. On
  every start, `fbkd` builds a trust store from the sandbox's CA bundle and
  points every JVM at it with `JAVA_TOOL_OPTIONS`, so a JDK you install later
  with mise works too. `fbk` warns you when the store can't be built. (#269)
- The dependencies are updated, including microsandbox 0.7.15, and the
  `firebrick-base` image is built on the latest `ubuntu:26.04`. (#262, #270,
  #274)

## v0.13.0 - 2026-11-10

This release gives sandboxes a larger, configurable root disk, cuts the host CPU
an idle sandbox uses, and adds docs pages on usage scenarios and the sandbox
lifecycle.

### Features

- Set `volumes.root` in `.firebrick.yml` to size a sandbox's root disk. It
  defaults to `16 GiB`, up from microsandbox's 4 GiB, and must be at least `4
  GiB`. `fbk start` grows the disk of a stopped sandbox before it boots and
  keeps its files, so existing sandboxes grow to 16 GiB on their next start.
  When the disk can't get the size, `fbk start` says why: stop and start a
  running sandbox to grow it, or run `fbk rm --force && fbk start` for a smaller
  disk. (#258)
- The docs have a "Usage scenarios" page that walks through the Azure DevOps MCP
  server, an agent that needs your dotfiles, and an IDE connected over SSH
  (#257), and a "Sandbox lifecycle" page that lists what `fbk stop`, `fbk rm`
  and `fbk upgrade` keep (#259).

### Fixes

- An idle sandbox no longer uses about 10% of a host core on macOS: `fbkd` turns
  off microsandbox's metrics sampler. Sandboxes created by an older `fbkd` keep
  the sampler until `fbk upgrade` or `fbk network` recreates them. (#260)
- `fbkd` tells you to stop a paused sandbox before an upgrade or a network
  change, instead of resuming it, which `fbk` can't do. (#256)
- The editor support docs list the Windows settings paths for VS Code, Cursor,
  VSCodium and Zed. (#254)

## v0.12.0 - 2026-11-09

This release lets sandboxes reach the internet through a proxy on the host's
network, and moves the runtime to microsandbox 0.7.14.

### Features

- Set `network.proxy` in `.firebrick.yml` to send a sandbox's outbound
  connections through an HTTP CONNECT, SOCKS4 or SOCKS5 proxy, such as
  `http://proxy.example.com:3128`, without `HTTP_PROXY` variables in the
  sandbox. `fbkd` resolves the proxy's hostname on the host when it creates the
  sandbox and fails instead of connecting directly when it can't. Set
  `network.enforce: false` to leave the destination filtering to the proxy.
  Proxy authentication isn't supported yet. (#250)
- The docs have a troubleshooting page for common failures, such as a missing
  KVM, a host port that's already in use or a paused sandbox. (#251)

### Fixes

- `fbkd` embeds and installs microsandbox 0.7.14, up from 0.7.11. (#249, #252)
- The docs no longer tell you to resume a paused sandbox, which `fbk` can't do:
  stop it with `fbk stop` first. (#245)

## v0.11.0 - 2026-10-30

This release brings your own shell, git and agent setup into every sandbox
through mise dotfiles, and moves the runtime to microsandbox 0.7.11.

### Features

- Set `mise.config` in `.firebrick.yml` to a host directory managed with mise
  dotfiles, such as `~/dotfiles`, and `fbkd` applies it with `mise dot apply` on
  every start, before it installs the mise tools. The directory is mounted
  read-only at `/opt/firebrick/dotfiles` after you approve it, and the agent can
  read every file in it, so keep secrets out of it. `mise` is now a map with
  `enabled` and `config`: `fbk` rewrites an old `mise: true` or `mise: false`
  line to `mise.enabled` in place, after which earlier versions of `fbk` can't
  read the file. (#232)

### Fixes

- Blocked requests get firebrick's deny message again, with the `fbk network
  allow` hint, instead of microsandbox's JSON error after the update to
  microsandbox 0.7.11. (#233)
- On macOS, `fbkd` no longer rejects a client that closed its connection before
  the daemon accepted it. (#234)
- `~` in a mount's `host` path or in `mise.config` fails when the home directory
  isn't an absolute path, instead of mounting a directory relative to the
  current one. (#238)
- `fbkd` keeps running and logs a warning when it can't register its SIGTERM or
  Ctrl-C handler, instead of panicking or shutting down. (#238)

## v0.10.0 - 2026-10-23

This release makes sandboxes feel more like a regular machine: commits get the
host's author identity, SSH sessions run in the user's login shell, and `fbk`
replaces a daemon left over from an earlier install.

### Features

- `fbk start` and `fbk run` copy the host's git `user.name` and `user.email` for
  the workspace into the sandbox, so an agent can commit without configuring git
  first. A changed identity reaches the sandbox on the next start. (#225)
- `fbk` checks the daemon's version on every command and restarts a `fbkd` of
  another version when it's idle. When sessions are still open, it asks you to
  close them and try again. A daemon of 0.9.0 or earlier can't be restarted this
  way: stop it by hand once after upgrading. (#228)
- `fbkd --version` prints the version of the daemon. (#227)

### Fixes

- SSH sessions now run in the user's login shell with `SHELL` set, as `sshd`
  does. The Codex desktop app no longer rejects firebrick hosts, and `ssh
  <leaf>.fbk` opens `bash` instead of `sh` in `firebrick-base`. Sandboxes
  created by 0.9 or earlier keep `/bin/sh` until you recreate them with `fbk rm
  --force` and `fbk start`. (#223)

## v0.9.0 - 2026-10-21

This release sets plain environment variables in the sandbox from
`.firebrick.yml`, for configuration that doesn't need to be kept secret.

### Features

- An `env` map in `.firebrick.yml` sets environment variables, such as
  `NODE_ENV` or `RUST_LOG`, verbatim in every process in the sandbox, including
  `fbk run` and SSH shells. Unlike `fbk secret`, the agent sees the real value
  instead of a placeholder. Changes apply the next time a stopped sandbox
  starts; for a running sandbox, `fbk` tells you to run `fbk stop && fbk start`.
  A variable can't share its name with a secret the sandbox gets. (#219)

## v0.8.0 - 2026-10-15

This release runs `fbk` and `fbkd` natively on Windows, shares the host
clipboard with a sandbox when you opt in, and adds `fbk upgrade` and network
presets to keep sandboxes current and enforced networks easy to set up. It also
closes several paths where a workspace or guest output could reach the host.

> **Windows support is experimental for now.** It builds on microsandbox's
> preview support for the Windows Hypervisor Platform, and the Windows
> integration tests don't run in CI, so expect rough edges. You can still run
> the Linux release in WSL 2.

### Breaking changes

- `fbk init` no longer pins `image` in the new `.firebrick.yml`, so new
  sandboxes follow the release's `firebrick-base` image. Existing specs keep
  their `image`; remove it or point it at the new version to pick up updates.
  (#174)

### Features

- `fbk` and `fbkd` run natively on Windows 11 x64 through the Windows Hypervisor
  Platform (experimental, see above). The daemon keeps its data in
  `%LOCALAPPDATA%\firebrick`, and the generated SSH config works with Windows'
  OpenSSH. (#211)
- The release has an `x86_64-pc-windows-msvc` zip archive with `fbk.exe` and
  `fbkd.exe`, so Windows users no longer build from source. The binaries run
  without the Visual C++ Redistributable. (#215)
- `clipboard: true` in `.firebrick.yml` shares the host clipboard with the
  sandbox, both ways: programs can paste text and PNG images with `wl-paste` or
  `xclip`, and copy with `wl-copy` or `xclip -i`. It's off by default and needs
  your approval like `mounts` and `network`. (#193, #195)
- `fbk upgrade [NAME]` recreates a sandbox from the latest version of its image
  and keeps its name, workspace, mounts, ports, network rules and secrets.
  Docker data in the sandbox isn't carried over. (#172)
- `fbk start`, `fbk run`, `fbk network` and `fbk port` warn when a sandbox runs
  an older `firebrick-base` image, and point to `fbk upgrade`. (#174)
- `fbk network presets show` and `fbk network presets apply` add grouped allow
  rules for coding agents and toolchains, such as `claude`, `copilot`, `github`,
  `node`, `python` and `rust`, to an enforced network. (#173)
- `fbk start` shows the progress of `mise install` instead of staying silent
  while the tools install. (#171)

### Fixes

- Ctrl+C in a sandbox terminal now stops forked processes, such as the JVM of
  `mvn quarkus:dev`, and `exit` ends the session. (#167)
- `fbk ls` no longer shows a paused sandbox as running on a busy host, and `fbk
  network` and `fbk upgrade` no longer recreate a paused sandbox. A sandbox
  whose runtime doesn't answer is listed as `Unknown`. (#209)
- Escape sequences from guest output and from `.firebrick.yml` diagnostics are
  removed whole, so they can't change the host terminal or clipboard, and `fbkd`
  rejects invalid image references in the spec. (#182, #208)
- `fbkd` rejects sandbox names that aren't a single path component before it
  uses them in host paths. (#207)
- `fbk` refuses a `.firebrick.yml` that is a symlink or not a regular file
  instead of reading or writing through it. (#205)
- `fbkd` writes `~/.ssh/config` atomically, so an interrupted write can't leave
  it truncated. (#204)
- On macOS, `fbkd` keeps its network log sockets in a private directory. (#183)
- The bundled `rustls` is updated to fix RUSTSEC-2026-0346 to 0349. (#210)

## v0.7.0 - 2026-10-11

This release shows which domains and IP addresses an agent contacts, so you can
see which `fbk network allow` rules a task needs and spot hosts it shouldn't
reach.

### Features

- `fbkd` records the domains and IP addresses each sandbox contacts, including
  attempts the network rules deny. A logger in the `firebrick-base` image
  reports each DNS lookup and outgoing TCP and UDP destination. Sandboxes
  created by an older version have no record until you remove and start them
  again; custom images need to run the logger. (#156)
- `fbk network log` shows the record of the project's sandbox, newest first,
  with whether its current rules allow each destination. (#157)

## v0.6.0 - 2026-10-11

This release makes .NET tools such as the Aspire CLI work in a sandbox out of
the box, and the docs now explain how to run firebrick on Windows through WSL 2.

### Features

- The `firebrick-base` image includes the ICU library (`libicu78`), so the
  Aspire CLI and other .NET apps run in a sandbox without installing it first.
  (#151)
- The documentation explains how to run firebrick on Windows through WSL 2,
  including where `fbkd` writes the SSH config. (#145)

## v0.5.0 - 2026-10-11

This release hardens firebrick against an agent that edits its own workspace:
`fbk` asks before it applies mounts or network changes from `.firebrick.yml`,
and several paths that trusted agent-controlled input are closed. Browser logins
from inside a sandbox now complete, git can push to GitHub with a `GH_TOKEN`
secret, and the crates are published to crates.io.

### Breaking changes

- `fbk start`, `fbk run` and `fbk network` ask before they apply `mounts` or
  `network` settings from `.firebrick.yml` that you haven't approved, and show
  the changes. Approvals are stored per workspace in
  `~/.config/firebrick/approved.yml`. Without a terminal the command fails; pass
  `--yes` (`fbk run --yes <command>`) in scripts to approve without asking.
  (#140)
- `fbkd` no longer falls back to `/tmp/firebrick` for its secrets, SSH keys and
  logs. When `HOME` and the XDG variables aren't absolute paths it refuses to
  start, and `fbk` reports why. (#139)
- `fbk secret set --allow-host` rejects single-label wildcards such as `*.com`,
  following the same rules as the network rules in `.firebrick.yml`. (#141)

### Features

- OAuth browser logins in a sandbox, such as `gh auth login --web` or Claude
  Code, complete: `fbkd` forwards the callback port into the sandbox before it
  opens the URL in the host browser. (#118)
- The `firebrick-base` image configures a git credential helper, so `git clone`,
  `pull` and `push` over HTTPS to github.com work once `fbk secret set GH_TOKEN`
  is set. (#123)
- Install firebrick from crates.io with `cargo install firebrick-cli
  firebrick-daemon`. (#120)
- The user documentation moved to https://firebrick-sandbox.dev. (#122, #123)

### Fixes

- `fbk` only talks to a daemon socket served by your own user or root, so
  another local user can't intercept requests such as `fbk secret set`. (#139)
- `fbk stop`, `fbk rm`, `fbk network`, `fbk port` and `fbk secret --scope
  sandbox` without a name refuse to act on a sandbox that belongs to another
  workspace, like `fbk start` already did. (#138)
- Terminal control characters in guest output, for example from mise when a
  sandbox starts, are stripped before they reach your terminal or the daemon
  log. (#137)

## v0.4.0 - 2026-10-10

This release gives you control over what a sandbox can reach and see: network
allow/deny rules, extra mounts, port forwards and per-sandbox secrets, all
configurable from `.firebrick.yml` or the new `fbk` subcommands. Sandboxes also
come up ready to work, with Docker and the project's mise tools installed.

### Breaking changes

- `fbkd` keeps its microsandbox runtime, images, database and sandboxes in
  `$XDG_STATE_HOME/firebrick/msb` (`~/.local/state/firebrick/msb`) instead of
  `~/.microsandbox`, so a separately installed `msb` can no longer break it.
  Sandboxes created by earlier versions stay in `~/.microsandbox` and no longer
  show up in `fbk ls`; recreate them after upgrading. Images are pulled again on
  first start. A non-empty `MSB_HOME` still takes precedence. (#101)

### Features

- `fbk init` writes a default `.firebrick.yml` for the current directory. (#89)
- Restrict a sandbox's outgoing traffic with a `network` section in
  `.firebrick.yml`: with `enforce: true`, only hosts, domains, IPs and CIDR
  ranges in `allow` are reachable, and `deny` rules win. Blocked HTTP and HTTPS
  requests get a page that names the host. (#92)
- `fbk network allow`, `fbk network deny` and `fbk network policy
  enable|disable` change the rules of an existing sandbox and update
  `.firebrick.yml`. (#97)
- `fbk network disable` removes a sandbox's network device entirely; `fbk
  network enable` restores it. (#103)
- Mount extra host directories into the sandbox with a `mounts` section in
  `.firebrick.yml`, optionally read-only. Host paths may start with `~` or
  `~user`. (#95)
- Forward host ports to servers in the sandbox with a `ports` section in
  `.firebrick.yml`, or live with `fbk port forward <host>:<guest>` and `fbk port
  rm`. (#96, #99)
- Secrets can be scoped to one sandbox with `fbk secret set --scope sandbox`; a
  sandbox-scoped secret overrides the global one with the same name in that
  sandbox only. (#100)
- `xdg-open` and `$BROWSER` inside the sandbox open http and https URLs in the
  host browser, for example for device login flows. Local addresses are refused,
  and enforced network rules apply. (#104)
- `fbk` shows a progress bar while it pulls the sandbox image. (#102)
- The `firebrick-base` image includes Docker, and every sandbox gets a dedicated
  disk for `/var/lib/docker`, sized with `volumes.docker` in `.firebrick.yml`.
  (#83, #84)
- `fbkd` trusts the workspace's mise config and runs `mise install` when a
  sandbox starts, so the project's tools are ready. Set `mise: false` in
  `.firebrick.yml` to turn it off. (#85)

### Fixes

- `fbk start` and `fbk run` refuse to reuse a sandbox that mounts a different
  working directory, instead of silently giving the agent access to another
  project's files when two directories hash to the same name. (#87)
