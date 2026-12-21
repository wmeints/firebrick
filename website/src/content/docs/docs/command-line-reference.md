---
title: Command-line reference
description: Every fbk command with its arguments, flags and defaults.
---

Firebrick has two binaries. You only run `fbk`. It starts the daemon, `fbkd`, on
demand from its own directory when it isn't running, so keep both in the same
directory. `fbkd` takes no arguments besides `--help` and `--version`, which
prints the daemon's version, for example `fbkd 0.9.0`.

Run the commands from your project directory: Firebrick derives the sandbox from
the working directory and its `.firebrick.yml`. `start`, `stop`, `rm` and
`upgrade` also take a sandbox name from `fbk ls` to manage another sandbox from
any directory.

`fbk --help` lists the commands, and `fbk <command> --help` describes one. `fbk
--version` prints the installed version.

## `fbk start`

```sh
fbk start [--yes] [NAME]
```

Starts the sandbox for the working directory, and creates it first when it
doesn't exist. Prints how to connect to it with SSH, VS Code and Zed, and the
ports it forwards. Before it creates a sandbox whose mounts, network or
clipboard settings you haven't approved, it shows them and asks
([Approving settings changes](/docs/configuration/#approving-settings-changes)).

| Argument      | Description                                                                        | Default                                |
| ------------- | ---------------------------------------------------------------------------------- | -------------------------------------- |
| `NAME`        | Name of an existing sandbox as listed by `fbk ls`, to start it from any directory. | The sandbox for the working directory. |
| `--yes`, `-y` | Approve changed mounts and network settings in `.firebrick.yml` without asking.    | Ask.                                   |

```sh
fbk start
fbk start firebrick-d9f287
```

## `fbk stop`

```sh
fbk stop [NAME]
```

Stops a running sandbox. Files on its disk are kept. A sandbox that doesn't shut
down within 30 seconds is killed.

| Argument | Description                                | Default                                |
| -------- | ------------------------------------------ | -------------------------------------- |
| `NAME`   | Name of the sandbox as listed by `fbk ls`. | The sandbox for the working directory. |

```sh
fbk stop
```

## `fbk ls`

```sh
fbk ls [--format <FORMAT>]
```

Lists all sandboxes with their name, status and SSH host name. The status is
`unknown` for a running sandbox whose VM didn't report within 10 seconds whether
it's paused, for example on a very busy host.

| Flag                | Description                                    | Default |
| ------------------- | ---------------------------------------------- | ------- |
| `--format <FORMAT>` | Output format: `table`, or `json` for scripts. | `table` |

```sh
$ fbk ls --format json
[
  {
    "name": "firebrick-d9f287",
    "status": "running",
    "hostname": "my-project.fbk"
  }
]
```

## `fbk rm`

```sh
fbk rm [--force] [NAME]
```

Removes a sandbox with its disks and its sandbox-scoped secrets. Your project
files stay on the host. Refuses to remove a running sandbox unless you pass
`--force`.

| Argument / flag | Description                                | Default                                |
| --------------- | ------------------------------------------ | -------------------------------------- |
| `NAME`          | Name of the sandbox as listed by `fbk ls`. | The sandbox for the working directory. |
| `--force`       | Stop the sandbox first when it's running.  | Off                                    |

```sh
fbk rm --force
```

## `fbk upgrade`

```sh
fbk upgrade [NAME]
```

Recreates a sandbox from the latest version of its image. The image is the
`image` in the `.firebrick.yml` of the sandbox's project directory, or the
default image of the installed Firebrick version when the file names none. A tag
that now points to a newer image, such as `node:22`, counts as a new version.
`fbk upgrade` pulls the image first, so a failed pull leaves the sandbox as it
was.

The sandbox keeps its name, SSH host name, project directory, extra mounts,
resources, ports, network rules and secrets, and ends up running or stopped like
before. It gets a fresh root filesystem and Docker disk from the new image, so
packages you installed, files outside the project directory, and Docker images,
containers and volumes are gone. When the sandbox already runs the latest
version, nothing changes. Other changes to `.firebrick.yml`, such as `mounts`,
need `fbk rm` and `fbk start`; changed `resources` apply with `fbk stop` and
`fbk start`.

| Argument | Description                                | Default                                |
| -------- | ------------------------------------------ | -------------------------------------- |
| `NAME`   | Name of the sandbox as listed by `fbk ls`. | The sandbox for the working directory. |

```sh
$ fbk upgrade
Upgraded sandbox myproject-3f2a1c from ghcr.io/wmeints/firebrick-base:v0.7.0 to ghcr.io/wmeints/firebrick-base:v0.8.0
Connect with: ssh myproject.fbk
Open in VS Code: code --folder-uri vscode-remote://ssh-remote+myproject.fbk/workspaces/myproject
Open in Zed: zed ssh://myproject.fbk/workspaces/myproject

$ fbk upgrade
Sandbox myproject-3f2a1c is already up to date (ghcr.io/wmeints/firebrick-base:v0.8.0)
```

A paused sandbox can't be upgraded. There's no resume command, so stop it with
`fbk stop` first. See also
[Troubleshooting](/docs/troubleshooting/#a-paused-sandbox-cant-be-started-or-upgraded).

When a sandbox still runs the `firebrick-base` image of an older Firebrick
release, `fbk start`, `fbk run`, every `fbk network` command that changes the
settings and `fbk port forward|rm` warn about it and point to `fbk upgrade`, or
to `fbk upgrade <name>` when you gave the command the sandbox's name. When
`.firebrick.yml` names the old image, the warning asks you to change or remove
`image` first, because `fbk upgrade` uses that image. The command still does its
job. Sandboxes with another image never get the warning.

```sh
$ fbk start
warning: sandbox myproject-3f2a1c runs ghcr.io/wmeints/firebrick-base:v0.7.0, but this firebrick release uses ghcr.io/wmeints/firebrick-base:v0.8.0. Run `fbk upgrade` to upgrade it.
Connect with: ssh myproject.fbk
```

## `fbk run`

```sh
fbk run [--yes] <COMMAND> [ARGS]...
```

Runs a command in the working directory's sandbox with your terminal attached,
and exits with the command's exit code. Starts the sandbox first when needed,
and creates it when it doesn't exist, asking first about mounts and network
settings you haven't approved, like `fbk start`. The sandbox keeps running after
the command exits.

| Argument      | Description                                                                                            |
| ------------- | ------------------------------------------------------------------------------------------------------ |
| `COMMAND`     | Command to run in the sandbox.                                                                         |
| `ARGS`        | Arguments for the command. Flags after `COMMAND`, including `--yes`, are passed on, not read by `fbk`. |
| `--yes`, `-y` | Approve changed mounts and network settings in `.firebrick.yml` without asking. Goes before `COMMAND`. |

```sh
fbk run bash
fbk run -- curl -sI https://github.com
```

## `fbk validate`

```sh
fbk validate
```

Checks the `.firebrick.yml` file in the working directory without starting the
daemon. Prints `.firebrick.yml is valid`, or each problem with its line and
column and exits with code 1. See [Configuration](/docs/configuration/).

## `fbk init`

```sh
fbk init [--force]
```

Writes a `.firebrick.yml` with the default settings to the working directory,
named after the directory. When the directory already has a sandbox, for example
because you ran `fbk start` without a `.firebrick.yml`, the file keeps that
sandbox's name, so `fbk start` goes on using it. `fbk init` starts the daemon to
look up that sandbox.

| Flag      | Description                             | Default |
| --------- | --------------------------------------- | ------- |
| `--force` | Overwrite an existing `.firebrick.yml`. | Off     |

```sh
fbk init
```

## `fbk secret`

Manages the secrets sandboxes use without seeing their values. See
[Secrets](/docs/secrets/).

### `fbk secret set`

```sh
fbk secret set <NAME> [VALUE] [--from-stdin] [--allow-host <HOST>]... [--scope <SCOPE>]
```

Sets a secret for all sandboxes, or for the working directory's sandbox only.

| Argument / flag       | Description                                                                                                       | Default                               |
| --------------------- | ----------------------------------------------------------------------------------------------------------------- | ------------------------------------- |
| `NAME`                | Environment variable that exposes the secret in sandboxes, such as `GH_TOKEN`.                                    | Required                              |
| `VALUE`               | Value of the secret. Prefer `--from-stdin` to keep it out of your shell history.                                  | Required unless `--from-stdin` is set |
| `--from-stdin`        | Read the value from stdin.                                                                                        | Off                                   |
| `--allow-host <HOST>` | Host that may receive the value, such as `api.example.com` or `*.example.com`. Repeat it for more hosts.          | The default hosts of well-known names |
| `--scope <SCOPE>`     | `global` for all sandboxes, or `sandbox` for the working directory's sandbox, where it overrides a global secret. | `global`                              |

```sh
gh auth token | fbk secret set GH_TOKEN --from-stdin
fbk secret set MY_TOKEN --from-stdin --allow-host api.example.com --scope sandbox
```

### `fbk secret ls`

```sh
fbk secret ls [--format <FORMAT>]
```

Lists the secrets of all scopes with their allowed hosts, without their values.

| Flag                | Description                       | Default |
| ------------------- | --------------------------------- | ------- |
| `--format <FORMAT>` | Output format: `table` or `json`. | `table` |

### `fbk secret rm`

```sh
fbk secret rm <NAME> [--scope <SCOPE>]
```

Removes a secret from all sandboxes, or from the working directory's sandbox
only.

| Argument / flag   | Description                                                                     | Default  |
| ----------------- | ------------------------------------------------------------------------------- | -------- |
| `NAME`            | Name of the secret, such as `GH_TOKEN`.                                         | Required |
| `--scope <SCOPE>` | `global` to remove the global secret, or `sandbox` for the working directory's. | `global` |

```sh
fbk secret rm GH_TOKEN
```

## `fbk network`

Changes the network settings in `.firebrick.yml` and applies them to the working
directory's sandbox, or shows the sandbox's network activity. See
[Networking](/docs/networking/).

| Command                                 | Description                                                                                |
| --------------------------------------- | ------------------------------------------------------------------------------------------ |
| `fbk network allow <RULE>...`           | Allow the sandbox to connect to the destinations, and stop denying them.                   |
| `fbk network deny <RULE>...`            | Deny the sandbox to connect to the destinations, and stop allowing them.                   |
| `fbk network policy enable`             | Deny outgoing traffic unless a rule allows it (`network.enforce: true`).                   |
| `fbk network policy disable`            | Allow all outgoing traffic; the rules are kept but not enforced.                           |
| `fbk network disable`                   | Remove the sandbox's network device, so it works fully offline (`network.enabled: false`). |
| `fbk network enable`                    | Give the sandbox a network device again (`network.enabled: true`).                         |
| `fbk network log`                       | Show the domains and IP addresses the sandbox contacted, newest first.                     |
| `fbk network presets show`              | List the built-in presets and their rules.                                                 |
| `fbk network presets apply <PRESET>...` | Allow the rules of the presets, like `fbk network allow` with those rules.                 |

A `RULE` is a host name, `*.` plus a domain, an IP address or a CIDR range, such
as `example.org`, `*.npmjs.org` or `10.0.0.0/8`. `allow` and `deny` need at
least one rule.

Before it sends the network section, every subcommand that changes it asks about
changes in it that you haven't approved and didn't make with the command.
`--yes` (`-y`) approves them without asking.

```sh
fbk network allow example.org "*.npmjs.org"
fbk network policy enable
```

`fbk network log` only reads: it doesn't change `.firebrick.yml`, never asks for
approval and doesn't take `--yes`. It prints a table with the destination, the
kind (`dns`, `tcp` or `udp`), the ports, how often the sandbox contacted it,
when it was last seen in your local time zone, and whether the sandbox's current
rules allow it. The record comes from a logger inside the sandbox, so an agent
can tamper with it; see
[Recording network activity](/docs/networking/#recording-network-activity).

`fbk network presets show` reads neither `.firebrick.yml` nor the daemon. `fbk
network presets apply` needs at least one `PRESET`: `claude`, `copilot`,
`github`, `codex`, `vscode`, `jetbrains`, `node`, `dotnet`, `java`, `rust`,
`go`, `python`, `mise`, `ruby`, or `all` for every preset. It fails on any other
name without changing `.firebrick.yml`. See
[Allowing coding agents and toolchains with presets](/docs/networking/#allowing-coding-agents-and-toolchains-with-presets).

```sh
fbk network presets apply claude rust github --yes
```

## `fbk port`

Forwards host ports to the working directory's sandbox and records them in the
`ports` list of `.firebrick.yml`, and lists the ports listening in it. See
[Networking](/docs/networking/#forwarding-ports).

| Command                              | Description                                                                                                                                                                        |
| ------------------------------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `fbk port forward <PORT>`            | Forward `localhost:<PORT>` to the same port in the sandbox, or `<HOST>:<GUEST>` to forward `localhost:<HOST>` to sandbox port `<GUEST>`. Applies right away when the sandbox runs. |
| `fbk port rm <PORT>`                 | Stop forwarding the host port `<PORT>`, from 1 to 65535.                                                                                                                           |
| `fbk port ls [--format table\|json]` | List the forwards and the TCP ports listening in the sandbox, with the process that owns each one. Doesn't change the file.                                                        |

```sh
fbk port forward 8080:5173
fbk port ls
fbk port rm 8080
```

## `fbk cert`

Trusts the certificate authority that forwarded ports serve HTTPS with, in the
trust stores of your host, or removes it. See
[HTTPS dev servers](/docs/networking/#https-dev-servers).

| Command          | Description                                                                                                                                                                     |
| ---------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `fbk cert trust` | Add the localhost CA to the system store and the Chrome and Firefox databases on Linux, the login keychain on macOS or the user's root store on Windows. Replaces earlier ones. |
| `fbk cert clean` | Remove the localhost CA from those stores.                                                                                                                                      |

```sh
fbk cert trust
fbk cert clean
```

## `fbk ssh-proxy`

A hidden command that the generated SSH config uses as the `ProxyCommand` of
each `.fbk` host. You don't run it yourself. See
[Editor support](/docs/editor-support/).
