# Building block view

## Level 1 - Building blocks

```mermaid
C4Container
    Person(user, "Developer")
    Container(fbk, "fbk", "Rust, Clap", "CLI")
    Container(fbkd, "fbkd", "Rust, Tonic", "User daemon")
    System_Ext(ssh, "OpenSSH client", "ssh, scp, IDEs")
    System_Ext(microsandbox, "microsandbox", "MicroVM runtime")

    Rel(user, fbk, "Runs commands")
    Rel(user, ssh, "Connects to <leaf>.fbk")
    Rel(ssh, fbk, "ProxyCommand", "fbk ssh-proxy")
    Rel(fbk, fbkd, "gRPC", "Unix socket")
    Rel(fbkd, microsandbox, "Manages sandboxes")
```

- `fbk` - CLI that sends commands to the daemon, attaches the terminal to
  sandbox sessions and tunnels SSH connections to sandboxes. It starts the
  daemon when the daemon isn't running.
- `fbkd` - Daemon that manages the lifecycle of the sandboxes and sessions,
  provisions the SSH keys and writes the SSH config for the sandboxes.

The CLI and daemon speak gRPC (`crates/proto/proto/daemon.v1.proto`) over the
unix socket `$XDG_RUNTIME_DIR/fbkd.sock`, or on Windows over the named pipe
`\\.\pipe\firebrick-<SID>-fbkd`, through `firebrick_utils::ipc` (see
[ADR 0050](decisions/0050-talk-over-named-pipes-on-windows.md)). The workspace
is a Cargo workspace with five crates: `firebrick-cli`, `firebrick-daemon`,
`firebrick-proto`, `firebrick-spec` and `firebrick-utils`. The `firebrick-proto`
crate generates the gRPC client and server code from the proto file, and the CLI
and daemon both depend on it.

## Level 2 - CLI

```mermaid
C4Component
    Container_Boundary(cli, "fbk (crates/cli)") {
        Component(main, "main", "Clap", "Commands")
        Component(client, "client", "Tonic client", "Daemon client")
        Component(sandbox, "sandbox", "Rust", "Sandbox lifecycle, host git identity")
        Component(specfile, "spec_file", "serde_yaml", "Spec file, validation, default spec")
        Component(network, "network", "Rust", "Network rules, activity log, presets")
        Component(port, "port", "Rust", "Port forwards")
        Component(cert, "cert", "Rust", "Host trust stores")
        Component(secret, "secret", "Rust", "Secrets")
        Component(approval, "approval", "serde_yaml", "Approved spec settings")
        Component(remote, "remote", "crossterm", "Terminal sessions, SSH proxy")
        Component(ui, "ui", "ratatui, indicatif", "Tables and progress")
    }
    Component_Ext(spec, "firebrick-spec", "serde_yaml", "Sandbox spec")
    Component_Ext(utils, "firebrick-utils", "Rust", "File locations, names, text")
    Container_Ext(fbkd, "fbkd")

    Rel(main, client, "Connects")
    Rel(main, sandbox, "Uses")
    Rel(main, specfile, "Validates and writes the spec")
    Rel(main, network, "Uses")
    Rel(main, port, "Uses")
    Rel(main, cert, "Trusts or removes the localhost CA")
    Rel(main, secret, "Uses")
    Rel(main, remote, "Uses")
    Rel(sandbox, specfile, "Loads .firebrick.yml, names a sandbox")
    Rel(sandbox, approval, "Approves new sandbox settings")
    Rel(sandbox, ui, "Renders sandboxes, shows image pull and mise install")
    Rel(network, specfile, "Loads and reports .firebrick.yml")
    Rel(network, sandbox, "Resolves the working directory's sandbox")
    Rel(network, approval, "Approves network section")
    Rel(network, spec, "Edits .firebrick.yml")
    Rel(network, ui, "Renders activity and presets")
    Rel(port, sandbox, "Resolves sandbox name")
    Rel(port, spec, "Edits ports in .firebrick.yml")
    Rel(secret, sandbox, "Resolves sandbox scope")
    Rel(secret, ui, "Renders secrets")
    Rel(remote, sandbox, "Ensures running")
    Rel(specfile, spec, "Loads, migrates and writes .firebrick.yml")
    Rel(specfile, utils, "Sanitizes name")
    Rel(approval, utils, "Finds approved.yml")
    Rel(client, utils, "Finds socket")
    Rel(client, fbkd, "gRPC")
```

- `main` - Parses the `start`, `stop`, `ls`, `rm`, `run`, `validate`, `init`,
  `secret set`, `secret ls`, `secret rm`, `network allow`, `network deny`,
  `network policy enable`, `network policy disable`, `network enable`, `network
  disable`, `network log`, `network presets show`, `network presets apply`,
  `port forward`, `port rm`, `port ls`, `cert trust` and `cert clean` commands,
  and the hidden `ssh-proxy` command. The argument of `port forward` is parsed
  with `PortMapping`'s parser, and that of `port rm` as a port from 1 to 65535.
  `validate`, `network presets show`, `cert clean` and `--version`, which prints
  `firebrick_utils::version`, run without the daemon. `init` connects only after
  it checked that it may write `.firebrick.yml`. `cert trust` connects first, so
  the daemon has created the localhost CA, and fails when `tls/ca.crt` isn't in
  the data directory. `network presets apply` takes one or more preset names,
  which clap checks against `presets::names`, and becomes a `network` allow
  change with the rules of those presets. `start`, `run` and every `network`
  subcommand that changes the network settings take `--yes`, which approves
  changed mounts and network settings without asking; `network log` and `network
  presets show` change nothing and don't take it. `run` takes the command and
  its arguments as one trailing list, so options after the command, such as
  `--yes`, go to the command.
- `client` - Connects to the daemon socket. When nobody listens, it removes a
  stale socket, spawns `fbkd` from next to the `fbk` binary (or from `PATH`) and
  waits at most 5 seconds for the socket. It then compares the daemon's
  `GetVersion` with its own version and restarts a daemon of another version
  with `Shutdown` (ADR 0055).
- `sandbox` - Resolves the sandbox spec for the working directory and starts,
  stops, lists, upgrades and removes sandboxes. Private submodules hold the
  start flow (`start`), the host paths of mounts and the mise config
  (`host_paths`), `upgrade`, `ls` (`list`) and the sandbox of the working
  directory, with its owner check and outdated image warning (`workspace`).
  `upgrade` sends the `image` from the spec of the sandbox's workspace to
  `UpgradeSandbox`, or an empty image for the daemon's default, and shows the
  pull progress. Without `.firebrick.yml`, it names the sandbox after the full
  working directory path. Before it creates a sandbox, it has `approval` check
  the resolved mounts, the network section and the clipboard setting. `ls`
  prints the name, status and host name of each sandbox as a table, or as a JSON
  array with `--format json`. Every start request it sends from a spec, also for
  an existing sandbox, carries the spec's `env`, and it prints `env changes in
  .firebrick.yml apply after the sandbox restarts: fbk stop && fbk start` when
  the daemon reports that a running sandbox keeps other variables. Every start
  request it sends for a workspace also carries the host's git identity for it
  from `git`; `fbk start <name>` sends none. `start`, `run`, the `network`
  changes and the `port` commands print the outdated image warning from
  `outdated_warning` (see
  [Outdated sandbox images](08-crosscutting-concepts.md#outdated-sandbox-images)).
  - `git` - Reads the host's `user.name` and `user.email` with `git -C
    <workspace> config --get`, so `includeIf` and repository-local identities
    apply, for the `git_identity` of a start request. It runs git without the
    `GIT_DIR`, `GIT_WORK_TREE`, `GIT_COMMON_DIR` and `GIT_INDEX_FILE` that git
    sets for its hooks, so `fbk` run from a hook still reads the workspace. A
    key that is unset (`git config` exits 1) or that can't be read because `git`
    is missing is left out silently. A key git fails to read otherwise, for
    example on a broken config file, or whose value isn't UTF-8 or has a newline
    or NUL is left out with a warning on stderr, the first with git's error.
- `spec_file` - Finds, migrates and loads `.firebrick.yml` in the working
  directory, turns its problems into `file:line:column: error: message`, and
  names the sandbox of a workspace without one: after the full working directory
  path, or the legacy name when a sandbox with it exists.
  - `validate` - Checks `.firebrick.yml` and reports problems as
    `file:line:column: error: message`.
  - `init` - Writes `firebrick_spec::default_spec` as YAML to `.firebrick.yml`
    in the working directory. It refuses to replace an existing file unless
    `--force` is passed, and checks that before it connects to the daemon. It
    then asks the daemon whether the workspace already has a sandbox: the one
    named in the spec being replaced, or the one `resolve_spec` names for a
    workspace without a spec (the hashed or legacy name). It reads only the
    `name` of the replaced spec from the YAML, so a spec this version rejects,
    for example over an unknown field, still keeps its sandbox. When that
    sandbox exists and `check_workspace_owner` passes, the spec keeps its name,
    so `fbk start` goes on using it instead of creating a second sandbox; a
    sandbox of another workspace fails the command without writing a file. A
    spec-less sandbox always has the defaults, so the default spec is its
    configuration; the spec leaves out `image` so `fbk upgrade` can still move
    it. Without such a sandbox, or when the replaced spec isn't YAML or has no
    string `name`, the spec is named after the working directory's leaf with
    `firebrick_utils::sanitize_label`, the rule that also makes the SSH host
    names, and cut to the 128 bytes a sandbox name may have. It fails without
    writing when the daemon can't be reached, except when the replaced spec
    names no sandbox: then it doesn't connect.
- `network` - Keeps the network settings in `.firebrick.yml` and the sandbox in
  sync. `update` changes them and `log` shows the recorded activity. It
  validates the rules, applies the change to the network section of the spec in
  the working directory and writes the file, before it sends the whole section
  to the daemon with `UpdateNetwork`. `allow` and `deny` add rules to one list
  and remove them from the other, without duplicates. `policy` sets `enforce`,
  which decides whether the rules are enforced. `enable` and `disable` set
  `enabled`, which decides whether the sandbox has a network device at all; a
  missing `enabled` counts as `true`. Without `.firebrick.yml`, it writes
  `default_spec` with the name `sandbox` would pick, including a legacy name,
  plus the change. An invalid file is reported like `validate` reports it, and
  nothing changes. When the network section didn't change, it leaves the file
  alone but still asks the daemon, so the sandbox catches up with the file.
  Before it sends the section, it has `approval` compare it with the approved
  section with the change applied, and asks about any other difference.
  `NOT_FOUND` from the daemon means the sandbox doesn't exist yet, so the file
  alone is enough. It warns when `allow` or `deny` leave `enforce` off. `log`
  only reads: it resolves the working directory's sandbox like `fbk stop`
  without a name, asks the daemon for its record with `ListNetworkActivity` and
  prints the entries in the daemon's order as a table with the destination, the
  kind (`dns`, `tcp` or `udp`, and `unknown` for a kind it doesn't know), the
  ports, the count, the last time it was seen in the local time zone and the
  policy (`allowed` or `denied`). It removes control characters from the
  destinations, because they come from inside the sandbox. It doesn't touch
  `.firebrick.yml` or `approval`. An empty record prints `No network activity
  recorded for <sandbox> yet.`, `NOT_FOUND` that the sandbox doesn't exist, and
  `FAILED_PRECONDITION` that the sandbox was created before network logging and
  how to turn it on.
  - `presets` - Holds the network presets: named groups of `allow` rules for
    coding agents (`claude`, `copilot`, `codex`), GitHub, the extension
    marketplaces and server downloads of IDEs (`vscode`, `jetbrains`) and the
    package registries and installers of toolchains (`node`, `dotnet`, `java`,
    `rust`, `go`, `python`, `mise`, `ruby`), compiled in as constants (see
    [ADR 0040](decisions/0040-compile-the-network-presets-into-fbk.md)). `names`
    lists `all` and every preset, `rules` returns the rules of the named
    presets, or of every preset for `all`, each rule once and in the order of
    the presets, and `show` renders every preset and its rules as a table. A
    unit test parses every rule as a `NetworkRule`, so an invalid constant can't
    ship.
- `port` - Forwards a host port to the working directory's sandbox with
  `ForwardPort`, or removes a forward with `RemovePort`, and records the change
  in `.firebrick.yml` with `firebrick_spec::add_port` and `remove_port`. It
  resolves the sandbox name like `fbk start`, prepares the edited file text
  before it contacts the daemon, and writes the file only after the daemon
  accepted the change; without a `.firebrick.yml` it creates one with the
  resolved name. When the sandbox doesn't exist yet, it skips the RPC and only
  writes the file. It reports an invalid spec like `validate`, a
  `FAILED_PRECONDITION` as `couldn't forward localhost:<port>: <reason>` and a
  `NOT_FOUND` as `port <port> isn't forwarded for sandbox <name>`. See
  [Forwarding a port](06-runtime-view.md#forwarding-a-port). `list` resolves the
  sandbox like `fbk network log`, without touching the file, sends `ListPorts`
  and merges the answer into one row per forward and one per listening port no
  forward reaches, sorted by guest port, as a table or with `--format json`. It
  removes control characters from the guest's process names. See
  [Listing ports](06-runtime-view.md#listing-ports).
- `cert` - Adds the daemon's localhost CA to the host's trust stores, or removes
  it
  ([ADR 0065](decisions/0065-serve-https-on-forwarded-ports-with-a-localhost-ca.md)).
  `Host::detect` finds the platform, on Linux the first system anchor directory
  that exists (Fedora, Debian, Arch, openSUSE), the NSS databases of Chrome and
  the Firefox profiles that hold a `cert9.db` (in `~/.mozilla/firefox`,
  `~/.config/mozilla/firefox`, the Snap and the Flatpak), the Firefox
  directories it can't read, and whether `certutil` is on `PATH`. `plan` turns
  that and the `Action` into the commands per store, and `execute` runs them on
  a blocking thread, printing each store it changed. A store whose command fails
  keeps the steps before it, the other stores are still changed, and the error
  lists every failed store with the command's output. Earlier copies are removed
  by the common name `Firebrick localhost CA` until the store's tool reports it
  can't find one, at most 16 times; any other failure of the lookup fails the
  store. A store it can't change, such as NSS without `certutil` or Firefox
  profiles it can't read, becomes a note instead of an error. A test binary of
  its own, `tests/cert_runner.rs`, runs plans of shell commands. See
  [Trusting the localhost CA](06-runtime-view.md#trusting-the-localhost-ca).
- `secret` - Sends a secret to the daemon with `SetSecret`. With `--from-stdin`,
  it reads the value from stdin and removes one trailing line ending. With
  `--scope sandbox`, `secret set` and `secret rm` send the name of the working
  directory's sandbox, resolved like `fbk stop` without a name; the default
  `--scope global` sends none. `secret ls` prints the names, scopes (`global` or
  the sandbox name) and allowed hosts from `ListSecrets` as a table or, with
  `--format json`, as a JSON array. `secret rm` removes a secret with
  `RemoveSecret`. It warns about sandboxes the daemon couldn't add the secret to
  or remove it from.
- `approval` - Keeps the `mounts`, `network` and `clipboard` settings the user
  approved per workspace in `approved.yml` in the config directory, prints the
  difference with the settings a command is about to apply and asks `Apply these
  changes? [y/N]` (see
  [Approving spec changes](08-crosscutting-concepts.md#approving-spec-changes)).
- `remote` - Connects the terminal to a running sandbox through the daemon.
  - `session` - Runs a command in the sandbox through the `Attach` stream. It
    makes sure the sandbox runs first, puts the terminal in raw mode and
    forwards input, output and window resizes.
  - `ssh` - Tunnels SSH protocol bytes between stdin/stdout and the `SshTunnel`
    stream. The generated SSH config uses it as `ProxyCommand`.
- `ui` - Output for people on the terminal.
  - `table` - Renders rows as a bordered table with `ratatui` into an in-memory
    buffer and returns it as plain text lines
    ([ADR 0003](decisions/0003-render-cli-tables-with-ratatui.md)).
  - `progress` - Shows the image pull and mise install progress from the
    `StartSandbox` stream on stderr. For the pull, a progress bar made with
    `indicatif` with the downloaded and total MiB and a percentage when stderr
    is a terminal, and otherwise `Pulling image <ref>...` and `Pulled image
    <ref>`. For the mise install, a spinner with the elapsed time and the latest
    line of mise, truncated to the terminal width and cleared when the install
    ends, and otherwise `Installing mise tools...` and `Installed mise tools`. A
    warning, such as dotfiles that couldn't be applied, is printed on a line of
    its own. It shows nothing for a step that sends no progress, and clears an
    unfinished bar or spinner when the start fails
    ([ADR 0024](decisions/0024-stream-image-pull-progress-from-startsandbox.md)).

## Level 2 - Daemon

Outbound proxies are configured in the shared spec as a validated,
credential-free `network.proxy` URL. The CLI includes it in network settings
review and the `NetworkPolicy` RPC message. The daemon validates RPC input again
and applies the proxy through microsandbox's `SandboxBuilder::proxy`,
independently of policy enforcement. The network label records the proxy
alongside the policy, so updates detect proxy changes and image upgrades
preserve it. See
[ADR 0058](decisions/0058-use-microsandbox-outbound-proxies.md).

Proxy endpoints may be numeric or ASCII DNS names. The daemon resolves names
asynchronously through the host resolver before handing a numeric address to
microsandbox. Resolution has a five-second timeout and errors never select a
direct transport. The original hostname remains in the label for subsequent
recreations; an already running sandbox keeps its selected IP address.

The daemon has nine top-level modules. Each one hides its submodules behind a
narrow interface, such as `SandboxManager` for `sandboxes` and `sync` for
`host_config`.

```mermaid
C4Component
    Container_Boundary(daemon, "fbkd (crates/daemon)") {
        Component(main, "main", "Rust", "Entrypoint")
        Component(server, "server", "Tonic server", "Control API adapter, attach sessions, SSH tunnels")
        Component(sandboxes, "sandboxes", "Rust", "Sandbox management and provisioning")
        Component(guest, "guest", "Rust", "URL relays, network logs, host clipboard, listening ports")
        Component(forward, "forward", "russh, rustls", "Port forwards and their TLS bridge")
        Component(certificate, "certificate", "rcgen", "Localhost CA and server certificate")
        Component(hostconfig, "host_config", "jsonc-parser", "SSH config and editor settings")
        Component(ssh, "ssh", "russh", "SSH keys and host names")
        Component(secrets, "secrets", "serde_yaml", "Secrets")
        Component(runtime, "runtime", "Rust", "Runtime installation")
    }
    Component_Ext(utils, "firebrick-utils", "Rust", "File locations, names, text")
    System_Ext(microsandbox, "microsandbox", "MicroVM runtime")
    System_Ext(sshconfig, "~/.ssh/config", "OpenSSH config")
    System_Ext(editors, "settings.json", "VS Code-family user settings")
    System_Ext(zedsettings, "zed/settings.json", "Zed user settings")
    System_Ext(browser, "xdg-open / open / rundll32", "Host browser")
    System_Ext(hostclip, "wl-paste / wl-copy / xclip / pbpaste / osascript / powershell", "Host clipboard")

    Rel(main, runtime, "Ensures runtime")
    Rel(main, ssh, "Ensures keys")
    Rel(main, certificate, "Ensures CA, issues certificate")
    Rel(certificate, utils, "Finds CA directory")
    Rel(main, secrets, "Protects microsandbox database")
    Rel(main, sandboxes, "Syncs SSH config")
    Rel(main, server, "Runs")
    Rel(server, sandboxes, "Manages sandboxes and secrets")
    Rel(server, ssh, "Finds SSH keys")
    Rel(server, utils, "Finds socket")
    Rel(server, microsandbox, "Runs processes with a TTY, serves SSH")
    Rel(sandboxes, secrets, "Loads, stores and applies secrets")
    Rel(sandboxes, forward, "Reconciles port forwards")
    Rel(sandboxes, guest, "Adds vsock routes, starts URL relays, reads listening ports")
    Rel(sandboxes, hostconfig, "Syncs SSH config and editor settings")
    Rel(sandboxes, ssh, "Picks host names")
    Rel(sandboxes, microsandbox, "Manages sandboxes, sets env, git identity and egress rules")
    Rel(forward, microsandbox, "Opens direct-tcpip channels")
    Rel(guest, forward, "Opens OAuth callback forwards")
    Rel(guest, microsandbox, "Runs the URL relay and the listener script as exec streams")
    Rel(guest, browser, "Opens URLs")
    Rel(guest, hostclip, "Reads and writes the clipboard")
    Rel(guest, utils, "Finds socket and record directories")
    Rel(hostconfig, sshconfig, "Adds Include")
    Rel(hostconfig, editors, "Maps hosts to linux")
    Rel(hostconfig, zedsettings, "Writes ssh_connections")
    Rel(ssh, utils, "Finds SSH directory")
    Rel(runtime, microsandbox, "Installs msb and libkrunfw")
```

- `main` - Handles `--version`, which prints `firebrick_utils::version`, and
  `--help` with clap and rejects any other argument. It then sets up logging to
  stdout and to a daily log file in `$XDG_STATE_HOME/firebrick`, exits when the
  socket is already in use, makes sure the microsandbox runtime and the SSH keys
  exist, makes the microsandbox `db` directory readable by the user only, syncs
  the SSH config and serves the API until `SIGINT` or `SIGTERM`, on Windows
  until Ctrl-C, Ctrl-Break, the console closing or Windows shutting down. A
  handler that can't be registered is logged as a warning and the daemon keeps
  waiting for the others. Before serving, `server` reopens the port forwards of
  the sandboxes that are running and removes the upgrade probes an earlier
  daemon left behind. When it stops, their listeners close, and it waits up to
  60 seconds for updates and upgrades of sandboxes that are still running.
- `server` - Adapts `SandboxManagementService` to the modules below: it converts
  each request into plain values, calls `sandboxes`, `attach` or `tunnel`, and
  converts the result into a response. The conversions live in `convert`, the
  endpoint and its connections in `transport`, and the signals that stop the
  daemon in `shutdown`. It converts requested resources and volumes to vCPUs and
  MiB, falling back to the defaults from `firebrick-spec` (for the Docker volume
  also when the request's `docker` size is empty), and rejects invalid values
  with `INVALID_ARGUMENT`, a root disk below 4 GiB too. A missing or empty
  `root` size stays unset: `sandboxes` gives a new sandbox the default and keeps
  the root disk of an existing one. It parses the network rules of a
  `StartSandbox` or `UpdateNetwork` request with `firebrick-spec` and rejects an
  invalid rule with `INVALID_ARGUMENT`, also when the sandbox already exists. It
  rejects a port outside 1 to 65535 or a host port that is listed twice, and an
  `UpgradeSandbox` request without a sandbox name, with `INVALID_ARGUMENT`.
  Every request that names a sandbox, including the scope of a secret, has its
  name checked with `firebrick_spec::validate_sandbox_name` first (see
  [Validating sandbox names](08-crosscutting-concepts.md#validating-sandbox-names)).
  A `StartSandbox` or `UpgradeSandbox` request with an image that isn't an OCI
  reference fails with `INVALID_ARGUMENT` (see
  [Keeping spec text off the terminal](08-crosscutting-concepts.md#keeping-spec-text-off-the-terminal)).
  It checks the names of a `StartSandbox` request's `env` with
  `firebrick_spec::validate_env_name` and rejects an invalid or `MSB_` name, or
  a value with a NUL character, with `INVALID_ARGUMENT`. `ListNetworkActivity`
  turns a sandbox's record into one entry per DNS name and per connection
  address and protocol, sorted by last seen, newest first, and evaluates the
  sandbox's current rules for each with `network::allows_host`: domain rules for
  a DNS entry, IP and CIDR rules for a connection, and `allowed` for every entry
  when the rules aren't enforced. This is `fbkd`'s evaluation, not
  microsandbox's own decision. `StartSandbox` is a server-streaming RPC:
  `server` runs the start in a task of its own, so it finishes when the client
  disconnects, streams the image pull and mise install progress and ends the
  stream with the open and failed forwards, or with the error status. It maps
  the `SandboxError` of `sandboxes` to gRPC status codes in one place. It
  refuses to start when the socket already exists, binds it with
  `ipc::Listener`, which gives a socket mode `0600` and a pipe an access list
  for the user and `LocalSystem` only, and removes it on shutdown. It only hands
  a connection to tonic when the peer runs as the daemon's own user or root,
  `LocalSystem` on Windows (see
  [Securing the daemon socket](08-crosscutting-concepts.md#securing-the-daemon-socket)).
  - `attach` - Runs an `Attach` session: rejects invalid window sizes with
    `INVALID_ARGUMENT`, starts the command with a TTY in a running sandbox and
    forwards input, resizes, output and the exit code between the gRPC stream
    and the process until either side ends.
  - `tunnel` - Serves an `SshTunnel` connection with microsandbox's SSH server
    over an in-memory pipe, copying bytes in both directions until the SSH
    session closes. `sandboxes` boots the sandbox when needed.
- `records` - Looks sandboxes up as microsandbox `SandboxRecord`s, which neither
  boot a stopped sandbox nor read its status and config again on every call
  ([ADR 0071](decisions/0071-look-up-sandboxes-as-microsandbox-records.md)).
- `sandboxes` - Manages sandboxes on top of microsandbox, without knowing about
  gRPC. `SandboxManager` is its interface; private submodules hold its errors
  (`error`), the status and listing of sandboxes (`status`), the settings a
  sandbox is created with (`settings`), its port forwards (`ports`), its secrets
  (`secret_updates`) and recreating it for `UpdateNetwork` and `UpgradeSandbox`
  (`recreate`). The `provision` submodules apply the parts of a spec to a
  sandbox. It creates sandboxes from the requested image (or the default image)
  with the requested vCPUs and memory, mounts the workspace read/write at
  `/workspaces/<leaf>` with the requested write quota (see
  [ADR 0072](decisions/0072-make-the-workspace-write-quota-configurable.md)),
  bind mounts the extra `mounts` of the request the same way (owner `1000:1000`,
  host permissions mirrored, read-only when asked) after rejecting a relative
  host path, an invalid guest path, or one that equals the workspace path or
  `/var/lib/docker` with `INVALID_ARGUMENT`, attaches a sandbox-owned ext4 disk
  of the requested size at `/var/lib/docker` (see
  [ADR 0015](decisions/0015-give-each-sandbox-a-docker-data-disk.md)), gives the
  root filesystem a root disk of the requested size, applies the egress rules
  with the `network` module and adds the global secrets, with the sandbox's own
  sandbox-scoped secrets in their place. It turns microsandbox's metrics sampler
  off, because nothing reads the metrics (see
  [ADR 0060](decisions/0060-turn-off-microsandbox-metrics-sampling.md)). The
  disk survives stops and restarts, and microsandbox deletes it when the sandbox
  is removed. With `init` on, it hands PID 1 to the image's `/sbin/init`. When
  that fails because the image has no init, it removes the half-created sandbox
  and returns `FAILED_PRECONDITION` with a hint to set `init: false`. A pull of
  an image that doesn't exist returns `NOT_FOUND`, and one whose registry can't
  be reached `UNAVAILABLE`, both naming the image. Invalid values are rejected
  before it creates anything. When it creates or starts a sandbox, it uses the
  `mise` module to trust the dotfiles' `mise.toml` in `/opt/firebrick/dotfiles`
  and the mise config files at the workspace root, run `mise dot apply` for the
  dotfiles and then `mise install`, unless the sandbox's `firebrick.mise` label,
  stored at create time, turns mise off. The `mise` module streams mise's output
  and reports the latest line without control characters, at most one every 100
  ms, as start progress (see
  [Starting a sandbox](06-runtime-view.md#starting-a-sandbox)). It starts,
  stops, gets, lists and removes sandboxes, gives each sandbox a unique SSH host
  name, regenerates the SSH config, the editor settings and Zed's remote
  projects through `host_config` after every start and remove and when the
  daemon starts, and connects to a sandbox by name or host name. `GetSandbox`
  returns the sandbox's working directory, which is the workspace mount path, as
  `workspace_path`, and the host directory bind-mounted there, canonicalized, as
  `workspace_host_path`. Both are empty for a sandbox without a workspace. The
  CLI compares `workspace_host_path` with the working directory before it uses
  an existing sandbox. A failed sync only logs a warning. `SetSecret` stores a
  secret and adds it to the sandboxes in its scope: a global secret to the
  existing sandboxes firebrick created, except the ones with a sandbox-scoped
  secret with that name, and a sandbox-scoped secret to its sandbox only, which
  must exist. It refuses a secret whose name one of those sandboxes got as an
  `env` variable from its spec with `FAILED_PRECONDITION` (see
  [Setting environment variables](06-runtime-view.md#setting-environment-variables)).
  `ListSecrets` returns the names, scopes and allowed hosts, sorted by name and
  then scope with the global secret first, never the values. `RemoveSecret`
  removes a secret from the same sandboxes and then from the store, keeps it in
  the store when a sandbox fails so the removal can be retried, and returns
  `NOT_FOUND` for an unknown name or sandbox. A sandbox that loses its
  sandbox-scoped secret gets the global one with that name back. Removing a
  sandbox removes its sandbox-scoped secrets from the store (see
  [Secret scopes](08-crosscutting-concepts.md#secret-scopes)). A lock around the
  secret store makes sure a sandbox that is being created can't miss a secret
  that is being set. It stores a sandbox's port mappings in the
  `firebrick.ports` label (`3000:3000,8080:5173`), updates it from each
  `StartSandbox` that carries ports, also for a running sandbox (as a
  `next_start` change, so the VM keeps running), and keeps it when a request
  carries none. Once a sandbox runs after `StartSandbox`, or after `SshTunnel`
  started it, it hands the stored ports to `forward`; `StopSandbox` and
  `RemoveSandbox` close the sandbox's forwards. `UpdateNetwork` replaces the
  network settings of an existing sandbox, the network switch and the egress
  rules, by recreating it from a disk snapshot, with the settings it reads from
  the sandbox's stored config (see
  [Updating the network rules](06-runtime-view.md#updating-the-network-rules)
  and
  [ADR 0021](decisions/0021-recreate-sandboxes-from-a-disk-snapshot-to-change-their-network-rules.md)).
  `UpgradeSandbox` recreates a sandbox the same way from a new image instead of
  the snapshot, with a fresh Docker disk, after it pulled the image through a
  probe sandbox and found another digest than the sandbox's (see
  [Upgrading a sandbox](06-runtime-view.md#upgrading-a-sandbox) and
  [ADR 0041](decisions/0041-upgrade-sandboxes-to-a-fresh-root-filesystem-and-docker-disk.md)).
  It skips a sandbox whose `firebrick.network` label already records the
  settings (`disabled` for a sandbox without a network device, whatever its
  rules) and refuses a paused one. microsandbox doesn't store the pause state:
  it asks the sandbox's runtime and reports `Running` when the runtime doesn't
  answer within 250 ms, as on a busy host. So for a sandbox microsandbox reports
  as running, `ListSandboxes`, `GetSandbox`, `UpdateNetwork` and
  `UpgradeSandbox` ask the runtime again through `SandboxRecord::pause_state`,
  retrying failed requests for up to 10 seconds with a freshly read sandbox.
  When the runtime still doesn't answer, `ListSandboxes` reports the sandbox as
  `UNKNOWN` and the other calls fail with `INTERNAL`, instead of guessing. A
  runtime without a control endpoint can't be paused, so it counts as running. A
  recreate closes the forwards while it stops the sandbox and reopens them when
  the sandbox runs afterwards. The recreated sandbox keeps its extra mounts and
  its labels, including `firebrick.ports`. Creating and recreating a sandbox
  share one builder chain, which also sets the `firebrick.network` label. A new
  sandbox records the image reference it was created from in the
  `firebrick.image` label, and `UpgradeSandbox` sets it to the new image.
  `GetSandbox` returns that image and, for an outdated `firebrick-base` image,
  the daemon's default image as `upgrade_image`. A lock per sandbox name, held
  by start, stop, remove, connect, `ForwardPort`, `RemovePort`, `UpdateNetwork`
  and `UpgradeSandbox`, keeps those operations from interleaving with a
  recreate; a lock is dropped when no task holds or waits for it. `ForwardPort`
  adds one mapping to the stored ports, replacing the one with the same host
  port, and `RemovePort` removes the mapping of a host port, or returns
  `NOT_FOUND` when it isn't stored. For a running sandbox, both first reconcile
  its forwards with the new list; when the requested forward can't be opened,
  also when it was stored already, they reopen the old forwards and return
  `FAILED_PRECONDITION` with the reason, without changing the label. For a
  stopped sandbox they only update the label, and the forward opens on the next
  start. Both return whether the sandbox runs. They hold the sandbox's lock, so
  they can't interleave with a recreate by `UpdateNetwork`, and the ports lock
  while they read, reconcile and store the ports. `StartSandbox`, `Attach`,
  `SshTunnel` and an `UpdateNetwork` of a running sandbox make sure the
  sandbox's URL relay runs, through `open`; `StopSandbox`, `RemoveSandbox` and
  recreating the sandbox forget it. The shared builder chain also adds the vsock
  route of the sandbox's network log through `netlog`, so created and recreated
  sandboxes get it, also when the original had none. Before it creates a
  sandbox, starts one that has the route (also through `SshTunnel`) or recreates
  one, it makes `netlog` listen on the sandbox's socket; `fbkd` does the same
  for every sandbox with the route when it starts. `RemoveSandbox` deletes the
  socket and the record. A `StartSandbox` that creates a sandbox with
  `clipboard` set listens for its clipboard first, and fails with
  `FAILED_PRECONDITION` naming `XDG_RUNTIME_DIR` when it can't, so an approved
  setting never silently does nothing. It gives the sandbox the
  `firebrick.clipboard=true` label, and the `firebrick.clipboard.copy=true`
  label that lets it copy, and the shared builder chain adds the vsock route and
  marker of `clipboard` to every sandbox with the first label, so the setting
  survives `UpdateNetwork` and `UpgradeSandbox`. A sandbox without the label
  gets neither. `sandboxes` makes `clipboard` listen for such a sandbox the same
  way as for its network log, and `RemoveSandbox` deletes its clipboard socket.
  `SandboxManager::network_activity` returns a sandbox's record from `netlog`
  with its rules from the `firebrick.network` label (`network::rules_of`),
  `FAILED_PRECONDITION` when the sandbox has no network log route, or `INTERNAL`
  when its record can't be read.
  - `env` - Gives a sandbox the plain environment variables of its spec. It sets
    them with `SandboxBuilder::envs` on the shared builder chain, so created,
    recreated and upgraded sandboxes get them, and records their names in the
    `firebrick.env` label (`NODE_ENV,PORT`). microsandbox merges the image's
    variables into the same list, so the label tells the spec's variables apart.
    `sync` compares the requested variables with the stored ones and, when they
    differ, sets the new and changed ones, removes the ones that left the spec
    and updates the label as one `next_start` change; it never touches a
    variable the label doesn't name. A spec variable with the name of an image
    variable replaces it, and removing it from the spec removes the variable
    altogether. The values are passed on as they are, without secret
    substitution.
  - `git` - Gives a running sandbox the host's git identity from a start
    request. For each of `user.name` and `user.email` the request has a value
    for, it runs `git config --global <key> <value>` as the image's default
    user, without a shell, so the value is stored literally in that user's
    `~/.gitconfig`, with a timeout of 5 seconds. A key without a value keeps its
    value in the sandbox. When the image has no `git`, or the command fails, it
    logs a warning naming the sandbox and the start still succeeds.
  - `pull` - Turns microsandbox's `PullProgress` events into pull updates: it
    adds up the downloaded bytes per layer, takes the total from the manifest,
    and reports at most one update every 100 ms, one for each layer that
    finishes and a final one when the pull completes. A pull without layer
    downloads, because the image is cached, reports nothing. Its `Throttle` also
    limits the mise install progress to one message every 100 ms.
  - `network` - Turns the `network` section of a spec into the network settings
    of a sandbox that is being created. With `enabled: false`, it calls
    microsandbox's `disable_network()`, which removes the network device and
    sets a deny-all policy, and ignores `enforce`, `allow` and `deny`: there is
    no traffic to intercept, so it sets up no TLS interception or deny page.
    Stored secrets are still added; they don't bring the device back. `fbk run`,
    the SSH tunnel and port forwards keep working, because they go through
    microsandbox's agent channel instead of the guest network. Without
    `enforce`, it leaves the sandbox with microsandbox's default policy. With
    `enforce`, it builds a policy of all deny rules, then all allow rules, then
    microsandbox's DNS rule, with deny as the default for egress. Host names map
    to a `Domain`, `*.domain` to a `DomainSuffix`, and IP addresses and CIDR
    ranges to a `Cidr`. It also turns on TLS interception for port 443 and
    microsandbox's HTTP deny response in its text format, whose body names the
    host and `fbk network allow <host>`; the default JSON format ignores the
    message
    ([ADR 0018](decisions/0018-enforce-egress-with-microsandboxs-network-policy.md)).
    On Windows hosts, it first has `upstream_roots` write the Mozilla roots to
    `tls/upstream-roots.pem` in the microsandbox home and adds the file to the
    roots that TLS interception trusts for upstream servers, with interception
    off when the policy isn't enforced, because Windows installs most roots only
    on demand
    ([ADR 0062](decisions/0062-trust-the-mozilla-roots-upstream-on-windows-hosts.md)).
- `certificate` - Keeps the localhost CA in `tls/ca.crt` and `tls/ca.key` in the
  data directory, private to the user, and issues the server certificate that
  forwarded ports serve HTTPS with
  ([ADR 0065](decisions/0065-serve-https-on-forwarded-ports-with-a-localhost-ca.md)).
  `ensure` loads the CA, or creates it with a name constraint to `localhost`,
  `127.0.0.0/8` and `::1`, and replaces it when a file is missing or doesn't
  parse, or a client that trusts the CA rejects the certificate it issues. It
  logs a warning with the reason to run `fbk cert trust` again then. Other
  errors, such as a clock before 1970 or a file it can't write, fail with the
  path instead of replacing the CA. The CA is valid for 20 years; the server
  certificate, for `localhost`, `*.dev.localhost`, `127.0.0.1` and `::1`, for
  825 days from each start, and lives in memory only.
- `forward` - Forwards host loopback ports to a sandbox's loopback
  ([ADR 0019](decisions/0019-forward-ports-through-the-ssh-servers-direct-tcpip.md)).
  Its submodules hold the loopback listeners that both kinds of forwards share
  (`listener`), `CallbackForwards` (`callback`) and `SshConnector` (`ssh`).
  `Forwards::apply` reconciles a sandbox's open forwards with a list of
  mappings: it closes the ones that aren't listed, then opens the new ones, and
  leaves unchanged ones and their connections alone. Each forward listens on
  `127.0.0.1:<host>` and, when the host has IPv6 loopback, on `[::1]:<host>`;
  never on other addresses. Before it listens, it checks that no socket listens
  on the port at the wildcard address, because on macOS a loopback bind succeeds
  next to such a listener. A host port that is in use, by another process or
  another sandbox's forward, or that needs privileges is logged as a warning and
  reported, and the next `apply` tries it again. `Forwards::close` closes the
  listeners and their connections and returns once the ports are free. Each
  accepted connection goes through a `Connector`; `SshConnector` opens a
  `direct-tcpip` channel to `127.0.0.1:<guest>` over one SSH session per
  sandbox, which it opens on first use and reopens when it has closed; opening a
  session to one sandbox doesn't hold up connections to the others. The session
  runs microsandbox's SSH server over an in-memory pipe with keys generated for
  that session and no inactivity timeout, so forwards stay open while the
  sandbox runs. When nothing listens on the guest port, the host connection is
  closed and logged at `debug`. `Forwards::with_tls` gives the configured
  forwards an optional `TlsBridge` (`tls`), which `main` creates from the server
  certificate: per connection it waits for the first bytes of either side, and
  when the client's first byte starts a TLS handshake record, it accepts the
  handshake with the localhost certificate, connects to the guest with TLS,
  offering the client's ALPN protocols and server name and accepting any guest
  certificate, and finishes the client's handshake with only the protocol the
  guest chose. Other connections, including those where the guest speaks first,
  are relayed as they are. A failed guest handshake is logged at `info`, because
  the browser only sees a closed connection
  ([ADR 0065](decisions/0065-serve-https-on-forwarded-ports-with-a-localhost-ca.md)).
  `CallbackForwards` holds the on-demand forwards of one sandbox that `open`
  uses for OAuth callback ports (see
  [ADR 0030](decisions/0030-forward-oauth-callback-ports-when-opening-a-url.md)):
  `CallbackForwards::ensure(port)` forwards `localhost:<port>` to the same port
  in the sandbox through the same listeners and `Connector`, or reuses the open
  forward of the port and resets its idle timer. A port that the sandbox's
  configured `Forwards` already map to the same guest port needs no forward of
  its own; `SandboxManager` shares its `Forwards` with `Relays` for this check.
  A forward closes after 10 minutes without open or new connections, and
  dropping `CallbackForwards` closes them all. A host port it can't listen on is
  logged as `couldn't forward localhost:<port> for sandbox <name>: <error>` and
  fails `ensure`.
- `guest` - The channels a sandbox uses to make `fbkd` act on the host. Each
  sandbox gets its own endpoint per channel, and `rate_limit` keeps a loop in
  the guest from flooding the user. `listeners` reads the guest's listening
  ports on request.
  - `open` - Opens http and https URLs from a sandbox in the browser on the host
    (see
    [ADR 0026](decisions/0026-relay-urls-to-the-host-through-an-exec-stream.md)
    and
    [Opening a URL on the host](06-runtime-view.md#opening-a-url-on-the-host)).
    `Relays::ensure` starts the relay of a connected, running sandbox unless it
    already has one: an inline `sh -c` script, run with `exec_stream_with` as
    the image's user, that creates `/tmp/.firebrick` (mode `0700`) and the FIFO
    `/tmp/.firebrick/open.fifo` when they're missing, keeps the FIFO open itself
    and echoes each line written to it. A registry keyed by sandbox name holds
    at most one relay per sandbox; an entry goes away when its exec stream ends
    or when `Relays::forget` is called because the sandbox stopped or is being
    recreated, so the next `StartSandbox`, `Attach`, `SshTunnel` or
    `UpdateNetwork` of a running sandbox starts a new relay. `fbkd` splits the
    relay's output into lines and checks each one: it must start with `http://`
    or `https://` in any case, have no whitespace or control characters, be at
    most 8 KiB and parse with the `url` crate, which reads the host the way a
    browser does (`http://2130706433/` is `127.0.0.1`). It rejects `localhost`,
    `*.localhost` and loopback, private, shared, link-local, unique local and
    unspecified IP addresses. When the sandbox enforces egress rules, read from
    its `firebrick.network` label with `network::rules_of`, the host must also
    pass `network::allows_host`, which matches the rules the way microsandbox
    does: deny rules first, then allow rules, else deny. Domain rules only match
    host names and IP rules only IP addresses, because `fbkd` doesn't resolve
    names. A sandbox whose label can't be read, or one with a network policy
    that predates the label, opens only forwarded loopback URLs. At most 5 URLs
    per sandbox open within 10 seconds. `fbkd` opens the URL as the `url` crate
    serializes it through an `Opener`; `HostOpener` runs `xdg-open <url>` on
    Linux, `open <url>` on macOS and `rundll32 url.dll,FileProtocolHandler
    <url>` on Windows with `tokio::process`, without a shell, and doesn't wait
    for it; tests pass an opener that records the URLs. A rejected line is
    logged at `warn` without the URL, with the reason. A relay that can't start
    or exits with an error is logged as a warning with its stderr, and an opener
    that fails is logged as a warning; neither fails the request. Before it
    opens a URL, `fbkd` forwards its loopback ports into the sandbox with the
    relay's own `CallbackForwards`, which use a `SshConnector` of their own: the
    port of the URL's own host when that is `localhost`, `127.0.0.1` or `[::1]`
    with an explicit, non-zero port, and the same for the port of a
    percent-decoded `http` `redirect_uri` query parameter. Such a loopback URL
    skips the local host and egress checks, because it reaches the sandbox, and
    opens only when its forward is open; a busy `redirect_uri` port is logged as
    `opening a URL from sandbox <name> without forwarding its callback port
    <port>` and the URL still opens. The forwards close when the relay ends,
    when `Relays::forget` stops the relay task, or after they're idle.
  - `netlog` - Records the domains and IP addresses a sandbox contacts, as the
    logger in the `firebrick-base` image reports them (see
    [ADR 0038](decisions/0038-record-network-activity-with-a-guest-logger-on-vsock.md)
    and
    [Recording network activity](06-runtime-view.md#recording-network-activity)).
    `parse` reads and checks the logger's lines, and `record` aggregates them
    and reads and writes the record files. `NetLogs::add_route` adds a stream
    route from guest vsock port `52000` to
    `$XDG_RUNTIME_DIR/firebrick/netlog/<sandbox>.sock`, or on macOS without
    `XDG_RUNTIME_DIR` to `/private/tmp/fbk-<uid>/<sandbox>.sock`
    ([ADR 0042](decisions/0042-put-the-network-log-sockets-in-a-checked-tmp-directory-on-macos.md)),
    and on Windows to the pipe `\\.\pipe\firebrick-<SID>-netlog-<sandbox>`,
    which needs no directory
    ([ADR 0050](decisions/0050-talk-over-named-pipes-on-windows.md)). On Linux
    without an absolute `XDG_RUNTIME_DIR` there are no sockets: unlike the
    daemon socket, they never fall back to the shared temp directory, where
    another user could create the directory first and take them over. `fbkd`
    logs that once when it starts. `NetLogs::from_env` also creates the
    directory with mode `0700` through `firebrick_utils::create_private_dir`,
    which refuses a symlink and a directory owned by another user or with group
    or other access; a refused directory gives no sandbox a route, with a
    warning naming it. When the path doesn't fit in a unix socket address (104
    bytes on macOS, 108 on Linux), it adds no route either and logs a warning,
    because microsandbox would refuse to boot the sandbox. `NetLogs::listen`
    binds the socket unless `fbkd` already listens on it, replacing a listener
    that stopped, for example because it panicked: it checks the directory again
    the same way, leaves a socket that another process answers on alone, and
    removes a stale socket file first. A socket that can't be bound is logged as
    an error and the sandbox starts without a record. File reads and writes run
    off the async runtime. Each line the guest writes is untrusted: a line
    longer than 4 KiB, invalid JSON, an unknown `kind`, a name that isn't a
    valid DNS name, an invalid IPv4 address or port 0 is dropped, and the
    connection stays open. A sandbox gets at most 4 connections at a time;
    further ones are closed. Warnings about the guest's input and about failures
    on the host, such as a record that can't be written, are each logged at most
    once a minute per sandbox, so the guest can't hide host failures. A
    panicking connection or listener is logged as an error. The valid events are
    aggregated per destination: a DNS entry per name (lowercase, without a
    trailing dot) with its resolved IPv4 addresses, and a connection entry per
    address and protocol with its ports, each with a count and the first and
    last time `fbkd` received it (the guest's own timestamp is ignored). A
    record holds at most 10,000 destinations, after which new ones are dropped
    with one warning while known ones keep updating, and at most 64 addresses or
    ports per entry. The record is written to
    `$XDG_STATE_HOME/firebrick/network/<sandbox>.json` (falling back to
    `~/.local/state/firebrick/network`) with `write_private`, at most once a
    second while it changes, and a last time when `fbkd` shuts down
    (`NetLogs::close`). A corrupt record file is logged as a warning and
    replaced by a new, empty record. `NetLogs::record` returns a sandbox's
    entries, and fails with a `RecordError` when the record file of a sandbox it
    doesn't listen for can't be read or is corrupt. `NetLogs::remove` stops the
    listener, waits until it can't write anymore, and then deletes the socket
    and the record, so a removed sandbox's record can't come back.
  - `clipboard` - Answers the `wl-paste`, `wl-copy` and `xclip` stand-ins of a
    sandbox created with `clipboard: true` with the host clipboard, and sets it
    to what they copy (see
    [ADR 0048](decisions/0048-share-the-host-clipboard-over-a-vsock-route-with-host-tools.md),
    [Pasting from the host clipboard](06-runtime-view.md#pasting-from-the-host-clipboard)
    and
    [Copying to the host clipboard](06-runtime-view.md#copying-to-the-host-clipboard)).
    `protocol` answers the stand-ins' requests, and `host_tools` runs the host's
    clipboard tools. `Clipboards::add_route` adds a stream route from guest
    vsock port `52001` to `$XDG_RUNTIME_DIR/firebrick/clipboard/<sandbox>.sock`,
    or on macOS without `XDG_RUNTIME_DIR` to
    `/private/tmp/fbkc-<uid>/<sandbox>.sock`, or on Windows to the pipe
    `\\.\pipe\firebrick-<SID>-clipboard-<sandbox>`, and the
    `firebrick-clipboard` script, which microsandbox mounts at
    `/.msb/scripts/firebrick-clipboard`, so the stand-ins can tell a sandbox
    without the setting from an `fbkd` that doesn't answer. The socket directory
    gets the same checks as the network log's, through `vsock`. Each connection
    carries one request line, `types`, `text`, `png`, or `copy text <length>` or
    `copy png <length>` followed by the content, of at most 32 bytes, sent
    within 5 seconds, and gets `ok <length>` with the content, or `empty`,
    `too-large`, `unavailable <cause>`, `invalid`, `bad-content`, `busy` or
    `denied`. A copy is `denied` unless `listen` was told the sandbox has the
    copy label, `busy` past 10 copies within 10 seconds (the `RateLimit` of
    `rate_limit`, which `open` shares), `too-large` when its length is over the
    limit, before `fbkd` reads the content, and `bad-content` when text isn't
    UTF-8 or a PNG lacks the PNG signature; `fbkd` waits at most 5 seconds for
    the content and sets nothing when it doesn't all arrive. The cause is
    `no-display`, `no-tool` or `failed`, so the stand-ins can give a hint; the
    reason itself stays in `fbkd`'s log. A sandbox gets at most 4 connections at
    a time; further ones are closed. `fbkd` sends at most 1 MiB of text and 10
    MiB of PNG, also when the `HostClipboard` returns more. `HostTools`, the
    `HostClipboard` of `fbkd`, lists the clipboard's types and then reads the
    requested one with `wl-paste` when `WAYLAND_DISPLAY` is set, otherwise with
    `xclip` when `DISPLAY` is, and with `osascript` and `pbpaste` on macOS
    (`HostTools::from_env`). On Windows it runs `powershell.exe -NoProfile`
    scripts that use the .NET clipboard and write the content to stdout as raw
    bytes, without a console window (see
    [ADR 0051](decisions/0051-follow-windows-conventions-for-host-paths-and-tools.md)).
    It writes it by feeding the content to `wl-copy --type <type>`, `xclip
    -selection clipboard -t <target> -i`, on macOS an AppleScript with the
    content as hex data to `osascript -`, or on Windows the raw bytes to a
    PowerShell script. Their stdout goes nowhere, and `fbkd` reads their stderr,
    for at most 500 milliseconds, only when they fail, because `wl-copy` and
    `xclip` leave a child behind that serves the clipboard and holds the pipes
    open; the log line of a failed copy names the exit status and the tool's
    message. It runs the tools with `tokio::process`, without a shell, stops
    reading past the limit, and kills them after 4 seconds. A tool that reports
    an empty clipboard means `empty`; no display, a missing tool and any other
    failure mean `unavailable` with their cause, logged at `warn` with the
    reason, at most once a minute per sandbox. `Clipboards::listen` fails when
    the sandbox has no socket path or the socket can't be bound, and `sandboxes`
    then refuses to create a sandbox with the setting. The unit tests pass a
    fake `HostClipboard`; `tests/host_tools.rs` runs `HostTools::new` against
    stub tools on a `PATH` of its own, in a test binary of its own, because a
    process spawned in the unit tests can briefly hold the port of a listener
    that a `forward` test just closed. Its stubs are shell scripts, so it runs
    on Unix only; `tests/host_tools_windows.rs` runs the same scenarios on
    Windows against a stub `powershell.exe` that Windows PowerShell compiles
    from C# once per run. The Unix scenarios of a missing tool or display, a
    copy tool that leaves a child behind, and `osascript` have no Windows
    counterpart, because PowerShell is part of Windows, which always has a
    desktop, and PowerShell doesn't fork.
  - `vsock` - The listeners behind the vsock routes of `netlog` and `clipboard`.
    `Listeners<S>` keeps one listener per sandbox for a channel, with the state
    `S` it shares with the channel, such as the network record. It knows the
    socket path of a sandbox, which is `None` when it doesn't fit in a unix
    socket address or the name isn't a single path component (`sandbox_file`,
    which `netlog` also uses for its record files), adds the route to a builder
    and checks whether a sandbox's spec has it. `Listeners::private` checks the
    socket directory with `firebrick_utils::create_private_dir`.
    `Listeners::listen` checks it again, leaves a socket that another process
    answers on alone, removes a stale one, binds it and runs the channel's
    listener, replacing one that stopped; it returns the error when it can't.
    `remove` stops a sandbox's listener and deletes its socket, `close` stops
    them all, and dropping the registry aborts them. `Connections` runs a task
    per accepted connection and closes the ones beyond 4 per sandbox.
  - `listeners` - Reads the TCP ports listening in a running sandbox for
    `ListPorts`
    ([ADR 0061](decisions/0061-read-the-listening-ports-of-a-sandbox-on-demand.md)).
    `listeners::read` runs a `sh -c` script with `exec_stream_with` as root that
    prints `/proc/net/tcp`, `/proc/net/tcp6` and, per process, a `pid <pid>
    <name>` line and the `ls -l` output of its `fd` directory, using only `cat`
    and `ls`. `fbkd` parses all of it: it keeps the sockets in the LISTEN state
    (`0A`) on a nonzero port, decodes their little-endian hex addresses, joins
    their inodes to the `socket:[<inode>]` descriptors and groups them by port,
    with the lowest pid that holds one of them. The agent has root, so the
    output is untrusted: `fbkd` reads at most 1 MiB and then kills the script,
    gives it 5 seconds, skips lines that don't parse, keeps at most 1024 ports
    and 64 characters of a process name, and fails when the output has no socket
    table. A reading that hit the output or port limit is marked truncated. A
    failed script's error carries the first 1 KiB of its stderr.
    `SandboxManager::list_ports` returns the sandbox's stored forwards, sorted
    by host port, and the listeners when it runs, or the reason they couldn't be
    read without control characters, and logs a warning for a failed or
    truncated reading. It doesn't take the sandbox's lock.
- `host_config` - Keeps the host's own config files that list the sandboxes in
  sync with them. Its one function, `sync`, takes the sandboxes that have an SSH
  host name and rewrites the SSH config, the editors' Remote-SSH settings and
  Zed's remote projects, logging a warning for each one that fails. `sandboxes`
  runs it on a blocking thread, so a slow home directory doesn't stall the
  runtime.
  - `ssh_config` - Writes the generated SSH config that `~/.ssh/config`
    includes, with a host block per sandbox that tunnels through `fbk ssh-proxy`
    with the keys of `ssh`. It prepends the `Include` line to `~/.ssh/config`
    through `firebrick_utils::write_atomic`, so a failed write leaves the config
    as it was and a symlinked config stays a symlink; a symlink to a missing
    file is left unchanged. An existing config keeps its mode and a new one gets
    `0600`.
  - `vscode` - Keeps `remote.SSH.remotePlatform` in the user `settings.json` of
    VS Code, VS Code Insiders, Cursor and VSCodium in sync with the sandbox host
    names, so Remote-SSH doesn't ask for the platform. Every host maps to
    `"linux"` and stale `*.fbk` keys are removed; other keys, comments and
    trailing commas stay as they are
    ([ADR 0010](decisions/0010-edit-vs-code-settings-with-jsonc-parser.md)). The
    settings live under `$XDG_CONFIG_HOME` (default `~/.config`) on Linux and
    `~/Library/Application Support` on macOS; `FIREBRICK_EDITOR_CONFIG_ROOT`
    overrides both, which the `vm-tests` use to stay away from the developer's
    own settings. An editor whose `User` directory doesn't exist is skipped, and
    a missing `settings.json` is created. A file is left unchanged with a
    warning when it isn't JSON with comments and trailing commas (what VS Code
    accepts), when `remote.SSH.remotePlatform` isn't an object or appears more
    than once, or when it's a symlink to a missing file. Writes go to a
    temporary file that is renamed onto the file a symlink points to, so a
    symlinked settings file stays a symlink. The reading, writing and parse
    options live in `settings_file`, which `zed` shares; the atomic write itself
    is `firebrick_utils::write_atomic`, which `ssh_config` shares.
  - `zed` - Keeps the `ssh_connections` array in Zed's user `settings.json` in
    sync with the sandboxes, so they show up in Zed's Remote Projects. Each
    sandbox with a host name gets an entry with `host`, the sandbox name as
    `nickname`, and one project whose `paths` hold the workspace path (no
    projects for a sandbox without one). The daemon owns the entries whose
    `host` ends in `.fbk`: it adds missing ones, rewrites the ones whose value
    differs and removes stale and duplicate ones; other entries, keys, comments
    and trailing commas stay as they are
    ([ADR 0011](decisions/0011-own-the-anvil-entries-in-zeds-ssh-connections.md)).
    The file is `zed/settings.json` under `$XDG_CONFIG_HOME` (default
    `~/.config`) on Linux and under `~/.config` on macOS, the same as Zed's own
    config directory; `FIREBRICK_EDITOR_CONFIG_ROOT` overrides both. When the
    `zed` directory doesn't exist, Zed is skipped; a missing `settings.json` is
    created. The file is left unchanged with a warning when it can't be parsed,
    when `ssh_connections` isn't an array, appears more than once or has an
    entry that isn't an object, or when it can't be read or written.
- `ssh` - Creates the ed25519 client and host keys, pins the host key for
  `*.fbk` in a `known_hosts` file, picks a unique `<leaf>.fbk` host name per
  sandbox (stored in the `firebrick.hostname` label, with the leaf sanitized by
  `firebrick_utils::sanitize_label`). It also sets the `firebrick-login` script
  (`src/firebrick-login.sh`, embedded in `fbkd`) as the shell of every new
  sandbox, so SSH sessions run in the user's login shell with `SHELL` set
  ([ADR 0054](decisions/0054-run-ssh-sessions-in-the-users-login-shell.md)).
- `secrets` - Validates secrets, keeps them in `secrets.yml` (mode `0600`) and
  adds them to sandboxes through microsandbox's secrets feature: the guest sees
  a placeholder such as `$MSB_GH_TOKEN`, and microsandbox's TLS proxy puts the
  real value in requests to the secret's allowed hosts. It knows the default
  allowed hosts for well-known names such as `GH_TOKEN` and `ANTHROPIC_API_KEY`
  ([ADR 0004](decisions/0004-store-secrets-in-a-private-file.md)). Each secret
  is global or belongs to one sandbox, and a name is unique within a scope
  ([ADR 0022](decisions/0022-scope-secrets-per-sandbox.md)).
- `runtime` - Makes sure the microsandbox runtime (`msb` and `libkrunfw`)
  matches the runtime archive embedded in `fbkd` at build time, so it never
  needs network access. It extracts the archive when no runtime is installed,
  and replaces a runtime in the microsandbox home whose `msb` has another
  version. An explicitly configured runtime with another version, or a partial
  installation, is an error.

## Shared crates

- `firebrick-proto` (`crates/proto`) - The gRPC client and server code that
  `tonic-prost-build` generates from `crates/proto/proto/daemon.v1.proto`. The
  CLI and daemon re-export it as their `api` module. It also converts a `Mount`
  into a `firebrick_spec::MountSpec`, so the CLI approves the mounts the way the
  daemon creates them.
- `firebrick-spec` (`crates/spec`) - Parses `.firebrick.yml` into a
  `SandboxSpec` with a `name`, an optional `image`, optional `init` and
  `clipboard` flags, an optional `mise` map (`enabled`, default `true`, and
  `config`, a host directory with the user's mise dotfiles, resolved like a
  mount's `host`), optional `resources` (`cpu`, `memory`), `volumes` (`root`,
  the size of the root disk, and `docker`, the size of the Docker data disk), an
  optional `network` section (`enabled`, default `true`, `enforce`, default
  `false`, and the `allow` and `deny` rules), an optional `ports` list and
  optional `mounts` (`host`, `guest` and `readonly`, default `false`), rejects
  unknown fields and reports the line and column of a problem. A `PortMapping`
  in `ports` is written like Docker Compose: `3000` forwards host port 3000 to
  guest port 3000, and `"8080:5173"` host port 8080 to guest port 5173. Ports
  outside 1 to 65535, other forms and a host port that appears twice are
  reported at the entry. `add_port` and `remove_port` add, replace or remove one
  entry in the text of a spec file: they edit only the lines of the top-level
  `ports` block, so comments and formatting elsewhere stay, append a `ports` key
  when there is none, write `ports: []` when the last entry goes, and rewrite a
  flow list such as `[3000]` as a block list. They parse the result before
  returning it. `with_port` replaces or adds a mapping by host port; the daemon
  uses it for the stored ports too. The optional `env` map holds variable names
  with string, number or boolean values, which it keeps as text (`3000` becomes
  `"3000"`) without expanding `$VAR`. A list, map or null value, a name that
  doesn't match `[A-Za-z_][A-Za-z0-9_]*` (`validate_env_name`), a name with the
  reserved `MSB_` prefix and a name that appears twice are reported at the
  entry. `guest_mount_path` checks a mount's `guest` the way microsandbox does:
  an absolute path other than `/`, without `..`, `:`, `;` or `,`. It normalizes
  the path (no `.` parts or trailing slash), and each normalized path may appear
  only once. The daemon uses the same check. The CLI resolves each mount's
  `host` against the spec file's directory, expanding `~` to `$HOME` and `~user`
  to that user's home directory
  ([ADR 0020](decisions/0020-look-up-user-home-directories-with-nix.md)) and
  refusing a home directory that isn't absolute, to the canonical path of an
  existing directory before it sends `StartSandbox`. `NetworkRule` parses a
  rule: a host name, `*.` plus a domain of at least two labels, an IPv4 or IPv6
  address or a CIDR range. `*` alone, other wildcards, URLs, ports and paths are
  invalid. It owns the defaults (`ghcr.io/wmeints/firebrick-base:v<version>` as
  `DEFAULT_IMAGE`, which `default_spec` leaves out of the spec so it follows the
  release, `init: true`, `mise.enabled: true`, no shared clipboard, 2 vCPUs, `4
  GiB` of memory, a `16 GiB` root disk, a `20 GiB` Docker volume and a `4 GiB`
  workspace write quota in `VolumesSpec::default()`), `parse_size_mib`, which
  reads memory and volume sizes in `Mi`/`MiB` or `Gi`/`GiB`, and
  `parse_root_disk_mib`, which also rejects a root disk below
  `MIN_ROOT_DISK_MIB` (4 GiB). The CLI and daemon both use them.
  `NetworkSpec::allow` and `NetworkSpec::deny` move rules between the lists,
  `NetworkSpec::is_enabled` reads `enabled` with its default, and `to_file`
  writes a spec back as YAML, leaving out unset fields. A boolean `mise`, the
  form before it became a map, is reported at the value with a message naming
  `mise.enabled`; `migrate_mise` rewrites the top-level `mise: <bool>` line in
  the text of a spec to `mise:` with `enabled: <bool>`, keeping the rest of the
  text. `MountSpec::mise_dotfiles` returns the read-only mount at
  `/opt/firebrick/dotfiles`, which the CLI approves and the daemon creates. The
  crate root holds `SandboxSpec` and its defaults, and re-exports the rest from
  private modules: `network`, `ports`, `env`, `mounts` and `names` for the
  fields, `error`, `file` for reading and writing without following symlinks,
  and `edit` for the line-based edits of the text.
- `firebrick-utils` (`crates/utils`) - Well-known paths: the daemon socket
  (`$XDG_RUNTIME_DIR/fbkd.sock`), the log directory
  (`$XDG_STATE_HOME/firebrick`), the SSH directory
  (`$XDG_DATA_HOME/firebrick/ssh`) and the secrets file
  (`$XDG_DATA_HOME/firebrick/secrets.yml`), each falling back to `HOME`, or on
  Windows to `%LOCALAPPDATA%\firebrick` (see
  [ADR 0051](decisions/0051-follow-windows-conventions-for-host-paths-and-tools.md)).
  Its `ipc` module is the transport between `fbk`, `fbkd` and microsandbox: unix
  sockets, or named pipes on Windows, with a check of the user at the other end
  on both sides. `make_private_dir` and `write_private` give directories and
  files mode `0700` and `0600`, or on Windows a protected access list for the
  user, `LocalSystem` and the administrators, and `keep_stdio_from_children`
  stops the daemon `fbk` starts from inheriting its stdio handles on Windows.
  `write_atomic` replaces a file through a synced temporary file next to it, so
  readers see the old or the new content; callers serialize writes of the same
  file. Its `win32` module holds the Win32 calls behind these and the pipes, the
  only `unsafe` code in the workspace besides `fbkd`'s `set_var`.
  `netlog_socket_dir` and `clipboard_socket_dir` return the directories of the
  sockets behind the vsock routes, which never fall back to the temp directory.
  `version` is the version `fbk` and `fbkd` report and compare: the package
  version, followed by `-<commit>` when the build set `FIREBRICK_DEV_COMMIT`, as
  `mise run install-dev` does with `git describe --always --dirty`, such as
  `0.16.0-5683786c-dirty`. So a dev `fbk` also restarts a dev `fbkd` built from
  another commit. The log, SSH and secrets paths are `None` when neither
  variable is an absolute path, never the temp dir, and `missing_dir` returns
  the error the daemon would exit with. `ipc` also holds the rule that only the
  same user and root may be on the other end of the daemon socket on Unix.
  `sanitize_label` turns a directory's leaf into a lowercase DNS label (or
  `sandbox` when nothing is left), so the SSH host names and the name `fbk init`
  writes match, and `strip_control` removes terminal control characters from
  guest output before the daemon puts it in an error message or a log line. The
  crate root re-exports these from private modules: `atomic_file`, `paths`,
  `private_fs`, `process` for the daemon lock and stdio handles, `text` and
  `version`.

The image, init, mise setting, network rules, mounts and clipboard setting apply
when a sandbox is created. Changing them in `.firebrick.yml` doesn't change an
existing sandbox; remove it with `fbk rm` and start it again. There are four
exceptions: `fbk start` and `fbk run` send `ports` to existing and running
sandboxes too, so a changed list applies without a restart, they send
`resources`, which a stopped sandbox gets before it boots and a running one
after a restart
([ADR 0075](decisions/0075-apply-changed-resources-when-a-sandbox-starts.md)),
`fbk network` changes the network switch or rules in `.firebrick.yml` and has
`fbkd` recreate the sandbox from a disk snapshot, which keeps its disks, and
`fbk upgrade` recreates the sandbox from the latest version of the spec's image,
with a fresh root filesystem and Docker disk.

## Base image

The `Dockerfile` in the repository root describes a base image for sandbox
images. It builds on `ubuntu:26.04`, pinned to the digest of the tag's
multi-platform index, and checks the fingerprints of the mise and Docker apt
signing keys before it trusts them; a key with another fingerprint fails the
build. Dependabot proposes new digests. See
[ADR 0049](decisions/0049-pin-the-base-image-digest-and-apt-signing-keys.md). It
adds:

- Base tooling - `build-essential`, `ca-certificates`, `curl`, `git`, `gpg`,
  `libicu78`, `libssl-dev`, `pkg-config`, `procps`, `python3`, `sudo`, `tcpdump`
  and `tini`. `python3` and `tcpdump` run the network logger. The build
  toolchain and OpenSSL headers let native npm and pip extensions, Rust crates
  with C build scripts such as `openssl-sys`, and runtimes that mise builds from
  source compile without installing anything first. `libicu78` is there for .NET
  globalization, so .NET apps and tools such as the Aspire CLI run without
  installing ICU first.
- `mise` - installed from the mise apt repository. It's activated in `.bashrc`
  for interactive shells, and its shims are on `PATH` for everything else.
- Docker - `docker-ce`, `docker-ce-cli`, `containerd.io`, `docker-buildx-plugin`
  and `docker-compose-plugin` from Docker's apt repository. `dockerd` runs
  directly on the sandbox VM and keeps its data on the ext4 disk that `fbkd`
  attaches at `/var/lib/docker`. See
  [ADR 0016](decisions/0016-run-docker-in-the-sandbox-vm.md).
- `agent` - an unprivileged user (UID/GID `1000`, home `/home/agent`) with
  passwordless `sudo`, in the `docker` group so it can run `docker` without
  `sudo`. The image runs as this user and starts `/bin/bash` by default. The
  `ubuntu` user that the base image ships with UID 1000 is removed.
- `/sbin/init` - a script that disables guest IPv6 with the settings in
  `/etc/sysctl.d/99-disable-ipv6.conf`, remounts `/dev/pts` so new session
  terminals belong to the `agent` group with mode `0660` (see
  [ADR 0039](decisions/0039-give-guest-terminals-to-the-agent-group.md)),
  removes Docker's runtime state from the previous boot, which survives in
  `/run` because it sits on the persistent root, starts `dockerd` in the
  background with its output in `/var/log/dockerd.log`, starts the network
  logger in a loop that restarts it 5 seconds after it exits, with its output in
  `/var/log/firebrick-netlog.log`, and then hands PID 1 to `tini`, which reaps
  zombie processes. It doesn't wait for `dockerd` to be ready, and the sandbox
  boots even when `dockerd` fails. `fbkd` runs it as PID 1 unless the spec sets
  `init: false`; then nothing starts `dockerd`, and the agent can start it in
  the background with `sudo sh -c 'dockerd >/var/log/dockerd.log 2>&1 &'`. See
  [ADR 0007](decisions/0007-disable-guest-ipv6-in-the-base-image.md).
- `/usr/local/bin/firebrick-open` - a stand-in for a browser, symlinked as
  `/usr/local/bin/xdg-open` and set as `BROWSER`, so `gh auth login --web`,
  Python's `webbrowser` and Node's `open` package hand their URLs to it. It
  takes exactly one http or https URL without whitespace or control characters
  and writes it to `/tmp/.firebrick/open.fifo`, where the relay of `fbkd` reads
  it and opens it in the browser on the host. Anything else exits 2 with
  `firebrick-open: only http and https URLs can be opened on the host`. When the
  FIFO is missing or no relay reads it within 5 seconds, it exits 1 and prints
  `firebrick-open: couldn't reach the host; open this URL yourself: <url>`. See
  [Opening a URL on the host](06-runtime-view.md#opening-a-url-on-the-host).
- `/usr/local/bin/firebrick-clipboard` - a stand-in for `wl-paste`, `wl-copy`
  and `xclip`, symlinked under all three names, from
  `image/firebrick-clipboard`. It's a Python script that reads and writes the
  host clipboard's text and PNG content through `fbkd` over vsock port `52001`
  in sandboxes created with `clipboard: true`, and behaves like the tool it's
  called as: `wl-paste [--no-newline|-n] [--type|-t <type>]`, `wl-paste
  --list-types|-l`, `xclip -selection clipboard|c -o [-t <target>]`, `wl-copy
  [--type|-t <type>] [text...]` and `xclip -selection clipboard|c [-i] [-t
  <target>]`, for `text/plain`, `UTF8_STRING`, `STRING`, `image/png` and, when
  pasting, `TARGETS`. The copy forms read at most the limit plus one byte of
  stdin, so they can refuse larger content themselves, and return once `fbkd`
  has set the clipboard. Other forms exit 2 with a usage line. Without the
  `/.msb/scripts/firebrick-clipboard` marker it exits 1 and says that sharing is
  off; when `fbkd` doesn't answer within 5 seconds, it exits 1 with `couldn't
  reach the host clipboard`. See
  [Pasting from the host clipboard](06-runtime-view.md#pasting-from-the-host-clipboard)
  and
  [Copying to the host clipboard](06-runtime-view.md#copying-to-the-host-clipboard).
- `/usr/local/sbin/firebrick-runc` and `/etc/docker/daemon.json` - a wrapper
  around `/usr/bin/runc`, from `image/firebrick-runc`, that `daemon.json` makes
  Docker's default runtime and that's linked as `/usr/local/sbin/runc` for the
  BuildKit builder's `docker build` steps. It's a Python script that, in a
  sandbox with the host's root CAs or TLS interception, mounts a CA bundle with
  those CAs and the Java trust store into each container it creates, adds the
  CAs as a file to the image's certificate directory for Go programs, adds the
  CAs to bundles the container's CA variables name, and points the other CA
  variables and `JAVA_TOOL_OPTIONS` at them. In a kind node it installs itself
  as the node's runc, so the pods get the same. See
  [Trusting the host's root CAs and the interception CA in Docker containers](06-runtime-view.md#trusting-the-hosts-root-cas-and-the-interception-ca-in-docker-containers),
  [ADR 0068](decisions/0068-trust-the-interception-ca-in-docker-containers-through-a-runc-wrapper.md)
  and [ADR 0069](decisions/0069-trust-the-hosts-root-cas-in-every-sandbox.md).
- `/usr/local/sbin/firebrick-netlog` - the network logger, a Python script that
  runs as root. It runs two `tcpdump`s on the interface of the default route:
  one for outgoing UDP datagrams and TCP SYNs, and one for the answers of DNS
  servers. It pairs each `A?` query with its answer by port and query id and
  reports `{"kind":"dns","name":...,"addresses":[...],"at":...}`, and it reports
  every TCP SYN and the first UDP datagram to each new destination as
  `{"kind":"connect","protocol":"tcp"|"udp","ip":...,"port":...,"at":...}`.
  Attempts the network policy denies leave the interface too, so they're
  reported. It writes one event per line to vsock port `52000` of the host (CID
  2) without blocking. While `fbkd` can't be reached or its 64 KiB buffer is
  full, it drops events, and it reconnects with a backoff that doubles up to 5
  seconds. The agent can stop it or send false events, see
  [ADR 0038](decisions/0038-record-network-activity-with-a-guest-logger-on-vsock.md).
- `/usr/local/bin/firebrick-git-credential` - a git credential helper,
  registered in `/etc/gitconfig` as `credential.https://github.com.helper`. On
  `get` it prints `username=x-access-token` and `GH_TOKEN`, or `GITHUB_TOKEN`
  when `GH_TOKEN` is unset or empty, as the password; without either it prints
  nothing, and on `store` and `erase` it does nothing. See
  [Git over HTTPS with a secret](06-runtime-view.md#git-over-https-with-a-secret)
  and
  [ADR 0033](decisions/0033-configure-a-system-git-credential-helper-for-github-tokens.md).

The release workflow publishes the image as
`ghcr.io/wmeints/firebrick-base:<tag>` (see
[Deployment view](07-deployment-view.md)), and firebrick uses it as the default
image. The default tag is the workspace version with a `v` prefix, so each
release of `fbk` and `fbkd` runs the image from the same release. Builds of a
version that has no release yet, such as a development build, can't pull the
default image; set `image` in `.firebrick.yml` to use them.

Every sandbox image must provide an `agent` user with UID and GID `1000` and run
as it. The generated SSH config logs in as `agent`, `fbk run` runs commands as
the image's user, and the workspace is mounted with owner `1000:1000`. See
[ADR 0006](decisions/0006-run-sandboxes-as-the-agent-user.md).
