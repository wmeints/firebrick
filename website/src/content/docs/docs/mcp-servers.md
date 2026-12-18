---
title: MCP servers
description: Run an MCP server in a sandbox, give it its credential, allow the hosts it needs, and find out why it fails.
---

An MCP server gives an agent extra tools, such as access to an issue tracker or
a database. Adding one to a sandbox comes down to four questions: where the
server runs, how its credential gets into the sandbox, which hosts it needs, and
what to do when it fails. This page answers them in general terms.
[Using the Azure DevOps MCP server](/docs/usage-scenarios/#using-the-azure-devops-mcp-server)
walks through one server from start to finish.

## Where the server runs

A `stdio` server runs in the sandbox, next to the agent, which starts it as a
child process. Install the runtime it needs with mise and pin it in the
project's `mise.toml`, so every sandbox of the project has it, also after `fbk
rm` (see
[Installing an agent for the project](/docs/agents/#installing-an-agent-for-the-project)):

| The server is published as | Pin in `mise.toml`                      | Start it with           |
| -------------------------- | --------------------------------------- | ----------------------- |
| An npm package             | `node = "22"`                           | `npx -y <package>`      |
| A Python package           | `uv = "latest"`                         | `uvx <package>`         |
| A binary on GitHub         | `"github:<owner>/<repo>" = "<version>"` | The binary, by its name |

Then add the server to the agent from the host with `fbk run --`, so it lands in
the agent's MCP config in the sandbox. For Claude Code:

```sh
fbk start
fbk run -- claude mcp add <name> -- npx -y <package>
```

The `--` after the server's name separates the agent's options from the command
that starts the server. Other agents have their own command or config file for
MCP servers; run it the same way with `fbk run --`.

By default, Claude Code keeps the server in `/home/agent/.claude.json`, on the
sandbox's disk, which `fbk rm` and `fbk upgrade` delete. Add the server again
after them, or add it with `--scope project`, which writes it to `.mcp.json` in
the workspace, so it stays with the project on the host. That file is part of
the project, so it applies to everyone working on it, and the agent can edit it.
When the server also needs a [mount](#a-token-stored-on-disk), add the mount
first: adding one means recreating the sandbox.

An HTTP server runs somewhere else, often hosted by the service itself. Add it
with its URL, such as `claude mcp add --transport http <name> <url>`. Only its
credential and its host matter to the sandbox.

## Credentials

How the credential gets into the sandbox depends on how the server sends it:

| The server authenticates with                     | Use                                                                                          |
| ------------------------------------------------- | -------------------------------------------------------------------------------------------- |
| A token from an environment variable, in a header | A [secret](/docs/secrets/): the sandbox only sees a placeholder                              |
| A token it stores in a file after a login         | A [mount](/docs/configuration/#extra-mounts) of the directory that holds the token           |
| An OAuth login in the browser                     | The [browser login](/docs/networking/#browser-logins); the token stays on the sandbox's disk |

Prefer a secret whenever the server accepts its token from an environment
variable: it's the only option that keeps the real value out of the sandbox.
Secrets replace the placeholder only in HTTP headers, and only on the hosts you
allow. A server that reads its token from a file, or sends it in a request body
or a query string, never gets the real value from a secret.

### A token stored on disk

Some servers, such as many Python `stdio` servers, have their own login command
that stores a token in a file. Log in on the host, and mount the directory that
holds the token in `.firebrick.yml`:

```yaml
mounts:
  - host: ~/.config/<server>
    guest: /home/agent/.config/<server>
    readonly: true
```

Keep in mind that:

- The real token is in the sandbox, where the agent can read it, with or without
  `readonly`.
- With `readonly: true`, the server can't write a refreshed token back. When the
  token expires, log in again on the host. Leave `readonly` out only when the
  server has to refresh the token itself, and only for a directory that holds
  nothing else: the agent can then change those files on your host.
- Mounts apply when the sandbox is created. After you add one, run `fbk rm
  --force` and `fbk start`, and approve the mount when `fbk start` asks. See
  [Applying changes](/docs/configuration/#applying-changes).

## Network

With the network policy enforced, the sandbox needs three groups of hosts:

1. **The hosts the server is installed from.** The presets cover the common
   ones: `mise` covers mise's version index, `github` the GitHub releases that
   most mise tools download from, `node` npm for `npx`, and `python` PyPI and
   Astral for `uvx`. mise also checks the GitHub attestations of tools such as
   `uv`, which needs `tuf-repo-cdn.sigstore.dev`.
2. **The server's API**, which you allow with `fbk network allow`. A secret's
   allowed hosts must be allowed by the network rules too.
3. **The login page**, for a server with an OAuth login. Firebrick only opens a
   login page in your browser when the rules allow its host.

For a Node.js server, that could be:

```sh
fbk network presets apply mise github node
fbk network allow api.example.com
```

The hosts a server needs depend on the tools you call, so find the rest by
trying: call a tool, run `fbk network log` on the host to see the hosts it was
denied, allow them with `fbk network allow`, and try again. Each attempt only
reaches the first blocked host, so repeat this until the tool works. See
[Presets](/docs/networking/#allowing-coding-agents-and-toolchains-with-presets)
and [Recording network activity](/docs/networking/#recording-network-activity).

## When it fails

- **The agent lists the server as failed.** Run the server's command yourself
  with `fbk run -- <command>` to see its error, such as a runtime that isn't
  installed or a login that's missing.
- **A tool call fails or hangs.** Check `fbk network log` for hosts it was
  denied.
- **The login page doesn't open.** Allow its host, and check the `fbkd` log for
  a login page Firebrick refused to open; see
  [File locations](/docs/configuration/#file-locations) for where it is.
- **Installing the server's runtime fails.** See
  [mise install fails in the sandbox](/docs/troubleshooting/#mise-install-fails-in-the-sandbox)
  and
  [mise can't verify the attestations of a tool](/docs/troubleshooting/#mise-cant-verify-the-attestations-of-a-tool).
