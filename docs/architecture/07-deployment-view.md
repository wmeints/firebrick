# Deployment view

## Release artifacts

A release starts with a pull request that bumps the workspace version in
`Cargo.toml` and adds the release notes to `CHANGELOG.md`; the `create-release`
skill prepares it. When it merges, `.github/workflows/tag-release.yaml` tags the
merge commit with the new version, such as `v0.4.0`, and calls
`.github/workflows/release.yaml` with the tag. A push to main that changes
`Cargo.toml` without changing the version releases nothing, because its tag
exists already. Pushing a tag by hand runs `release.yaml` as well.
`release.yaml` publishes:

- A `firebrick-<tag>-<target>.tar.gz` archive per target, a `.zip` for Windows,
  with a `.sha256` checksum, attached to a GitHub release. The release notes are
  the tag's section of `CHANGELOG.md`, followed by GitHub's generated list of
  pull requests. Each archive holds one directory with the `fbk` and `fbkd`
  binaries side by side, because the CLI starts the daemon from its own
  directory.
- The `ghcr.io/wmeints/firebrick-base:<tag>` image, built from the `Dockerfile`
  for `linux/amd64` and `linux/arm64`. The image is pushed only after every
  archive has built. GHCR makes a package private when it's first published, so
  make `firebrick-base` public once in its package settings before sandboxes can
  pull it without logging in.
- The five workspace crates on crates.io, at the tag's version, so users can run
  `cargo install firebrick-cli firebrick-daemon`. The `publish` job publishes
  them once the archives and the image succeed, and `cargo publish` orders them
  by their dependencies: `firebrick-proto`, `firebrick-spec`, `firebrick-utils`,
  then `firebrick-cli` and `firebrick-daemon`. It skips the crates whose version
  is on crates.io already, so rerunning the job after a partial publish
  publishes only the rest.
- The Homebrew formula `Formula/firebrick.rb` in
  [`wmeints/homebrew-tap`](https://github.com/wmeints/homebrew-tap), so users on
  macOS (Apple Silicon) and Linux can run `brew install wmeints/tap/firebrick`.
  The formula downloads the release archive for the machine, pinned to its
  checksum, and installs `fbk` and `fbkd` into the same `bin` directory. On an
  Intel Mac Homebrew refuses it, because it depends on `arch: :arm64` on macOS.
  `.github/scripts/homebrew-formula.sh <tag> <dir>` renders the formula from the
  `.sha256` files of the three targets and prints it, so it can be checked
  locally against a published release. It fails when a `.sha256` file is missing
  or the tag isn't `v<major>.<minor>.<patch>`. The `homebrew` job commits the
  formula to the tap's `main` branch as `firebrick <version>`, and commits
  nothing when the tap has the same formula already, so rerunning the job after
  a failed push updates the tap. It leaves a tap that has a newer version alone,
  so rerunning an older release's failed job doesn't roll the tap back. Only the
  push step gets the token; the tap is checked out without it. See
  [ADR 0063](decisions/0063-publish-a-homebrew-formula-in-a-custom-tap.md).

The jobs run in this order: `package` for each target, then `image`, then
`publish`, then `release`, which creates the GitHub release, then `homebrew` and
`website`, which publishes the docs to GitHub Pages. A failed job stops the jobs
after it, so the GitHub release only appears once crates.io has the version, and
the tap only points at a published release. A failed `homebrew` or `website` job
leaves the GitHub release and the crates as they are; re-run it to update the
tap or publish the docs.

The `image`, `publish` and `homebrew` jobs run in the `release` environment,
which waits for a required reviewer to approve each deployment in the Actions
UI, under "Review deployments" on the run. `publish` needs `image`, so a release
takes three approvals: one for `image` once every `package` job succeeds, one
for `publish` once the image is pushed, and one for `homebrew` once the GitHub
release exists. A deployment nobody approves within 30 days fails the run.
Re-run its failed jobs with "Re-run failed jobs" in the Actions UI or `gh run
rerun <run-id> --failed`: a release from a version bump runs inside the `Tag
release` run, and a new run of `tag-release.yaml` finds the tag and releases
nothing. Only a tag pushed by hand has a `Release` run. The `package` and
`release` jobs only build and create the GitHub release, so they run without
approval. See
[ADR 0045](decisions/0045-approve-publishing-in-a-release-environment.md).

The `publish` job authenticates with crates.io
[Trusted Publishing](https://crates.io/docs/trusted-publishing): it exchanges
the workflow's OIDC token for a short-lived crates.io token, so the release
needs no stored secret. It needs the `id-token: write` permission, and
`tag-release.yaml` grants it to the job that calls `release.yaml`, because a
called workflow gets no more permissions than its caller. crates.io matches the
workflow file configured for each crate against the token's `workflow_ref`
claim, which names the top-level workflow. A release from a merged version bump
therefore authenticates as `tag-release.yaml`, and a tag pushed by hand as
`release.yaml`. Each crate's Trusted Publishing configuration on crates.io must
list a workflow for a release to publish through it. Both configurations require
the `release` environment, so crates.io only accepts a token minted by a job in
that environment, after a reviewer approved it. A token from any other job fails
to authenticate and publishes nothing.

The `homebrew` job pushes to the tap with the `HOMEBREW_TAP_TOKEN` secret of the
`release` environment: a fine-grained token with only `contents: write` on
`wmeints/homebrew-tap`. The workflow's own `GITHUB_TOKEN` stays at `contents:
read` in that job. A called workflow gets an environment secret only when the
caller passes it, even in a job that declares the environment; otherwise it is
an empty string. So `tag-release.yaml` passes `HOMEBREW_TAP_TOKEN` by name, and
`release.yaml` declares it as a required `workflow_call` secret. Before the
first release with this job, create the public `wmeints/homebrew-tap` repository
with a `main` branch and add the secret to the `release` environment.

Tags with a suffix, such as `v0.2.0-rc.1`, publish a pre-release, on GitHub and
on crates.io. The `homebrew` job skips them, so the tap keeps the latest
release. `cargo install` skips pre-releases unless asked for one with
`--version`.

| Target                      | Runner             |
| --------------------------- | ------------------ |
| `x86_64-unknown-linux-gnu`  | `ubuntu-22.04`     |
| `aarch64-unknown-linux-gnu` | `ubuntu-22.04-arm` |
| `aarch64-apple-darwin`      | `macos-latest`     |
| `x86_64-pc-windows-msvc`    | `windows-latest`   |

The Linux binaries are built on Ubuntu 22.04, so they need glibc 2.35 or newer.

`fbk` and `fbkd` run natively on Windows 11 x64, where they talk over named
pipes ([ADR 0050](decisions/0050-talk-over-named-pipes-on-windows.md)). The
Windows build links the C runtime statically, so it runs without the Microsoft
Visual C++ Redistributable, and its archive is a `.zip`
([ADR 0053](decisions/0053-release-a-windows-zip-archive.md)). The standard
runner builds and packages it, but can't boot VMs, so no release check runs the
Windows binaries against a sandbox. Windows users can also still run the Linux
release in WSL 2 with nested virtualization, which exposes `/dev/kvm` to the
distribution.

## Host requirements

`fbkd` runs sandboxes through the microsandbox runtime (`msb` and `libkrunfw`),
which needs KVM on Linux, Apple Silicon on macOS, or the Windows Hypervisor
Platform (WHP) on Windows 11, where microsandbox's support is a preview. On
Windows the runtime is `msb.exe` and `libkrunfw.dll`. `fbkd` embeds the runtime
that matches the `microsandbox` crate it's built with (currently `0.8.5`). On
startup it extracts that runtime when none is installed, and replaces an
installed runtime that differs from it. See
[ADR 0002](decisions/0002-embed-the-microsandbox-runtime-in-anvild.md).

The guest kernel is part of `libkrunfw`. Every release embeds Firebrick's own
build of it: microsandbox's kernel with the options in `kernel/firebrick.config`
that kind with Cilium or kube-proxy needs, such as `CONFIG_XFRM_USER`, the
iptables `statistic` match, `CONFIG_CGROUP_NET_CLASSID` and BTF. The kernel has
no module support, so a sandbox only has what is built in. See
[ADR 0070](decisions/0070-build-the-guest-kernel-from-a-config-fragment.md).

`scripts/kernel.sh` builds the runtime with that kernel:

- `pin` prints the `microsandbox` version in `Cargo.lock`, the `libkrunfw`
  commit that microsandbox's release tag pins in `vendor/libkrunfw`, and the
  hash of the fragment and the script.
- `libkrunfw <dir> [linux|windows|darwin]` fetches `libkrunfw` at that commit,
  lets its Makefile prepare the kernel sources, merges the fragment with the
  kernel's `scripts/kconfig/merge_config.sh`, runs `make olddefconfig`, fails
  when an option of the fragment was dropped, and builds the library into
  `<dir>`. It runs only on Linux: for `windows` it builds the x86_64 kernel with
  `libkrunfw`'s Windows config and links `libkrunfw.dll` with MinGW. For
  `darwin` it runs on aarch64 and stops at the kernel bundle, the C source
  `kernel.c` that embeds the kernel, which it copies into `<dir>` as
  `libkrunfw.<ABI>.dylib.c`.
- `dylib <dir>` links that bundle into `libkrunfw.<ABI>.dylib` with the macOS
  compiler, as microsandbox's release does, and removes the bundle. It runs only
  on macOS.
- `runtime <dir> [linux|windows|darwin]` downloads `msb-linux-<arch>`,
  `msb-windows-<arch>.exe` or `msb-darwin-aarch64` of the locked microsandbox
  release into `<dir>`, as `msb` or `msb.exe`, and checks it against the
  release's `checksums.sha256`.
- `current <dir> [linux|windows|darwin]` tells whether `<dir>` holds a library
  for the OS of the pinned commit and the current fragment.

The OS defaults to the host's.

The directory then holds the pair that microsandbox's build script embeds when
`MSB_EMBED_ARTIFACTS_DIR` points at it, instead of the release bundle. A plain
`cargo build` keeps microsandbox's kernel. `mise run kernel` builds the pair
into `target/firebrick-runtime` in an `ubuntu:24.04` Docker container, and skips
the kernel when it is current. On Windows, `scripts/kernel.ps1` runs
`scripts/kernel-windows.sh` in that container, which keeps the kernel sources in
a Docker volume per checkout, `firebrick-kernel-<hash>`, because the kernel tree
needs a case-sensitive file system; it stays until `docker volume rm` removes
it. On macOS the container builds the kernel bundle in such a volume too, since
macOS's file system is case-insensitive, and the host links the dylib. `mise run
integration-tests` and `mise run install-dev` run it and set
`MSB_EMBED_ARTIFACTS_DIR`. `install-dev` also sets `FIREBRICK_DEV_COMMIT` to the
commit, so the installed binaries report a version such as
`0.16.0-5683786c-dirty` instead of a release's. The integration tests then use
the microsandbox home `/tmp/firebrick-msb-kernel`: `fbkd` replaces a runtime
that differs from its own, so a concurrent `cargo test` with microsandbox's
kernel in `/tmp/firebrick-msb` would otherwise swap the kernel under them.

- The runtime, microsandbox's database (`db/msb.db`), its `config.json`, the
  images and the sandboxes live in firebrick's own microsandbox home,
  `$XDG_STATE_HOME/firebrick/msb` (by default `~/.local/state/firebrick/msb`).
  `fbkd` never reads or writes `~/.microsandbox`, so a separately installed
  `msb` keeps its own runtime and database. See
  [ADR 0023](decisions/0023-keep-a-firebrick-microsandbox-home-in-the-xdg-state-directory.md).
- `fbkd` ignores an empty or relative `XDG_STATE_HOME` or `HOME`, as the XDG
  spec requires, and refuses to start when neither is an absolute path and
  `MSB_HOME` isn't set. The home holds the `msb` binary `fbkd` runs, so it must
  not land in the current directory or a shared temp directory. `fbkd` creates
  it with mode `0700`.
- On Windows the home falls back to `%LOCALAPPDATA%\firebrick\state\msb`
  instead, and `HOME` doesn't count, because Git Bash sets it. Instead of mode
  `0700`, `fbkd` gives the directory a protected access list for the user,
  `LocalSystem` and the administrators only. The data and config directories
  follow the same rules
  ([ADR 0051](decisions/0051-follow-windows-conventions-for-host-paths-and-tools.md)).
- On Windows the daemon's endpoint is the pipe `\\.\pipe\firebrick-<SID>-fbkd`.
  A `FIREBRICK_PIPE_PREFIX` naming another local pipe replaces
  `\\.\pipe\firebrick-<SID>`, which isolates test daemons like `XDG_RUNTIME_DIR`
  does on Unix. Any other value is an error, so a typo never reaches the user's
  own daemon, and so is a SID that can't be read: `fbk` and `fbkd` never fall
  back to a pipe name that every user shares.
- A non-empty `MSB_HOME` environment variable overrides the home. The cargo
  commands in the repository and the `smoke-test` skill use it to isolate
  development builds. `MSB_PATH` and `MSB_LIBKRUNFW_PATH` point `fbkd` at a
  runtime elsewhere.
- microsandbox keeps the secret values of new sandboxes in a host secret store.
  When `MSB_SECRET_STORE` is unset or empty, `fbkd` sets it to `file`, so they
  go to `secrets/` in the microsandbox home instead of the macOS keychain, the
  Linux kernel keyring or the Windows Credential Manager. The cargo `[env]` and
  `scripts/vm-tests.ps1` do the same for the tests. The variable ranks above
  `secrets.store` in the home's `config.json`, and a sandbox only finds its
  secrets in the store that is active when it starts, so keep the store the same
  for a home. `fbkd` logs the store it uses at startup. See
  [ADR 0073](decisions/0073-move-to-microsandbox-0-8-5-and-keep-its-secrets-in-its-file-store.md).
- Sandboxes that an earlier `fbkd` created in `~/.microsandbox` stay there.
  `fbkd` doesn't move or list them; remove them with `msb` if you want to.
- `fbkd` compares the runtime in the microsandbox home with the embedded one
  byte for byte: it extracts the embedded archive into a temporary directory in
  the home and compares both files. On any difference it reinstalls the embedded
  runtime, so an upgrade replaces a stock `libkrunfw` of the same microsandbox
  version, and a downgrade restores it.
- A runtime that `MSB_PATH` or `paths.msb` points to is never replaced, and only
  its version is checked. `fbkd` reads the version from the `msb` binary without
  running it, and refuses to start when it differs from the embedded one or
  can't be read.
- A partial runtime (one of the two files missing) stops `fbkd` from starting.
  Remove both files to let `fbkd` reinstall the runtime.

The macOS binaries aren't signed. When the archive is downloaded through a
browser, macOS quarantines them; remove the quarantine with `xattr -d
com.apple.quarantine fbk fbkd`.

## Website

`website/` builds the product website, a landing page and the user docs, into
static files in `website/dist`. The docs are Markdown pages in
`website/src/content/docs/docs/`, served under `/docs/`. Its `site` setting
points at the custom domain `https://firebrick-sandbox.dev`, which serves the
site at the root, so it has no `base`. The end-to-end tests serve the build at
the root too. See
[ADR 0027](decisions/0027-build-the-website-with-astro-starlight-and-tailwind.md)
and [ADR 0034](decisions/0034-serve-the-website-from-firebrick-sandbox-dev.md).

The landing page at `/` (`website/src/pages/index.astro`) is built from the
sections in `website/src/components/landing/`. The landing page and the docs
share the design tokens and self-hosted fonts in
`website/src/styles/global.css`, and the docs are themed through the Starlight
overrides in `website/src/components/starlight/`. The landing page links to docs
pages through `docsPage` in `website/src/site.ts`, which fails the build for a
page that doesn't exist. See
[ADR 0035](decisions/0035-theme-the-website-with-shared-tokens-and-self-hosted-fonts.md).

Link previews of every page show the social card in
`website/public/social-card.png`, a 1200×630 PNG. The landing page sets its own
Open Graph and Twitter tags; the docs pages get theirs from Starlight, and the
`head` setting in `website/astro.config.mjs` adds the image. Open Graph needs an
absolute image URL, so both build it from the `site` setting.

`.github/workflows/website.yaml` checks the site on pull requests, pushes to
`main` and manual runs, and publishes it to GitHub Pages only when the `website`
job of `release.yaml` calls it with the release tag, so the docs match the
latest release. It then checks out the tag, its `check` job uploads
`website/dist` as a Pages artifact once the checks and end-to-end tests pass,
and its `deploy` job deploys it with `actions/deploy-pages`. Pre-releases don't
deploy the site. A release from a tag pushed by hand runs on the tag's ref, so
the `github-pages` environment must allow `v*` tags besides `main` for it to
deploy. See [ADR 0067](decisions/0067-publish-the-website-with-each-release.md).
The repository's Pages source must be set to "GitHub Actions" and its custom
domain to `firebrick-sandbox.dev` before the first deployment. See
[ADR 0032](decisions/0032-publish-the-website-on-github-pages.md).

## Continuous integration

Each workflow runs on pull requests and pushes to `main` only when the files it
checks, or the workflow file itself, changed. `workflow_dispatch` runs a
workflow by hand. See
[ADR 0036](decisions/0036-run-each-ci-workflow-only-for-the-changes-it-checks.md).

| Change                                                                                                                                    | Workflow          | Checks                                                                 |
| ----------------------------------------------------------------------------------------------------------------------------------------- | ----------------- | ---------------------------------------------------------------------- |
| `crates/**`, `Cargo.toml`, `Cargo.lock`, `.cargo/**`, `clippy.toml`, `mise.*`, `kernel/**`, `scripts/kernel.sh`, `ci.yaml`, `kernel.yaml` | `ci.yaml`         | `cargo fmt`, clippy, unit tests, the guest kernel, then the `vm-tests` |
| `website/**`, `mise.*`, `website.yaml`                                                                                                    | `website.yaml`    | The website's checks, build and end-to-end tests                       |
| `**/*.md`, `dprint.json`, `mise.*`, `markdown.yaml`                                                                                       | `markdown.yaml`   | `dprint check`                                                         |
| `.github/workflows/**`, `mise.*`                                                                                                          | `actionlint.yaml` | `actionlint`, with `shellcheck` on the `run` steps                     |
| `Dockerfile`, `image.yaml`                                                                                                                | `image.yaml`      | Builds the `firebrick-base` image                                      |
| `audit.yaml`, and daily                                                                                                                   | `audit.yaml`      | `cargo audit` against `Cargo.lock`                                     |

`mise.toml` pins the Rust toolchain, Node, pnpm, dprint, actionlint, shellcheck
and cargo-audit, and `mise.lock` records their checksums, so `mise.*` stands for
both files and runs every workflow except `image.yaml` and `audit.yaml`. The
audit runs daily anyway, so a change to cargo-audit's pin surfaces the next day.
A pull request that changes only the website or the docs runs no `CI` jobs.
`main` has no required status checks, so a workflow that its filter skipped
doesn't block a merge.

The `check` job of `ci.yaml` runs clippy and then the unit tests; there's no
separate build step, because both compile every target. The `integration` job
restores the dependencies the `check` job cached (`Swatinem/rust-cache` with a
shared key) and compiles only `firebrick-daemon` again, for its `vm-tests`
feature.

The `kernel` job of `ci.yaml` calls the reusable workflow `kernel.yaml`, which
builds the guest kernel from `kernel/firebrick.config` with `scripts/kernel.sh`
for x86_64 and aarch64 Linux, each on a native runner, and uploads `msb` and
`libkrunfw` as the artifact `msb-runtime-<target>`. On `main` it caches the
library on the target, the pinned `libkrunfw` commit and the hash of the
fragment and the script, so the kernel only builds again after a microsandbox
upgrade or a change to the fragment. Pull requests and releases neither read nor
write that cache and build the kernel themselves, so a pull request can't plant
a library that a release embeds. The `integration` job waits for it, downloads
the x86_64 pair, and sets `MSB_EMBED_ARTIFACTS_DIR`, so the `vm-tests` boot the
kernel that `fbkd` ships. The aarch64 kernel is built but not booted in CI.
`release.yaml` calls the same workflow for the release tag and embeds the pair
in the Linux packages. See
[ADR 0070](decisions/0070-build-the-guest-kernel-from-a-config-fragment.md).

The `check` job restores the microsandbox runtime in `/tmp/firebrick-msb/bin`
and `/tmp/firebrick-msb/lib` from an `actions/cache` entry keyed on
`Cargo.lock`, and dates its files back before the first cargo command. The
`microsandbox` build script installs the runtime into `MSB_HOME` and reruns when
the runtime's files change. Cargo dates a build script run to when the run
started, so a runtime the script installed looks changed to the next cargo
command, which recompiles `microsandbox` and every crate that depends on it.
Without the cached runtime, every step of a job recompiled them. The
`integration` job restores no runtime: its `MSB_EMBED_ARTIFACTS_DIR` reruns the
build script anyway, which installs the pair into the empty `MSB_HOME`, and it
runs a single cargo command.

The `windows` job of `ci.yaml` checks the format, runs clippy and runs the unit
tests on `windows-latest`, with a cache of its own and without the cached
runtime. GitHub's Windows runners have no Windows Hypervisor Platform, so the
`vm-tests` run on Windows only on a developer's machine, with `mise run
integration-tests`. It runs `scripts/vm-tests.ps1`, which builds the tests with
cargo and runs their binaries itself, because cargo's job object keeps
microsandbox from starting VMs
([ADR 0050](decisions/0050-talk-over-named-pipes-on-windows.md)).

### Supply chain

The workflows pin every action to a full commit SHA, with the matching release
in a comment, so a moved or hijacked tag doesn't change what they run.
Dependabot proposes new SHAs weekly, seven days after a release at the earliest.
`jdx/mise-action` pins mise to the version that generated `mise.lock` and
installs the tools with `--locked`, so each download must match the checksum in
`mise.lock`; run `mise lock` after changing a version in `mise.toml`. The
release jobs install only `rust` and `protoc`. See
[ADR 0043](decisions/0043-pin-github-actions-and-ci-tools-to-checksums.md).

The `Dockerfile` pins `ubuntu:26.04` to the digest of its multi-platform index,
and Dependabot proposes a new digest weekly, seven days after a new image at the
earliest. Before it adds the mise and Docker apt repositories, the build checks
that each downloaded signing key has the fingerprint the project publishes in
its documentation, and fails with the repository and the expected fingerprint
otherwise. See
[ADR 0049](decisions/0049-pin-the-base-image-digest-and-apt-signing-keys.md).

`.github/workflows/audit.yaml` runs `cargo audit` against `Cargo.lock` with the
latest RustSec advisory database every day, on manual runs, and on pull requests
and pushes to `main` that change the workflow. A vulnerability advisory fails
the job, and GitHub notifies about the failed scheduled run; unmaintained,
unsound and yanked crates only print warnings. A database that can't be fetched
also fails the job. When an advisory doesn't apply to firebrick and no upgrade
fixes it, a maintainer adds its ID to `[advisories] ignore` in
`.cargo/audit.toml`, with a comment that gives the reason. See
[ADR 0046](decisions/0046-audit-dependencies-with-cargo-audit-daily.md).

GitHub enforces the pins: the repository requires actions pinned to a full
commit SHA, so a workflow that references an action by tag fails at startup. `gh
api repos/wmeints/firebrick/actions/permissions --jq .sha_pinning_required`
prints `true` when the setting is on.

The release gate and the pinning are repository settings, outside the code. A
maintainer with admin access applies them in this order:

1. Repository → Settings → Environments: create `release` with `wmeints` as a
   required reviewer, and limit deployment branches and tags to the `main`
   branch and `v*.*.*` tags. This comes before the next release: a job that
   names a missing environment creates it without reviewers and runs without
   approval.
2. crates.io: for each crate (`firebrick-spec`, `firebrick-utils`,
   `firebrick-proto`, `firebrick-cli`, `firebrick-daemon`), set the environment
   `release` on both Trusted Publishing configurations, `tag-release.yaml` and
   `release.yaml`.
3. Repository → Settings → Actions → General: enable "Require actions to be
   pinned to a full-length commit SHA".
4. Repository → Settings → Rules: set the "Protect main branch" ruleset, which
   blocks deleting and force pushing the default branch, to Active.
5. GitHub: create the public `wmeints/homebrew-tap` repository with a `main`
   branch. Create a fine-grained token with only `contents: write` on that
   repository, and add it to the `release` environment of this repository as the
   `HOMEBREW_TAP_TOKEN` secret. Renew it before it expires; an expired token
   fails the `homebrew` job.
6. Repository → Settings → Environments → `github-pages`: add `v*.*.*` tags to
   the deployment branches and tags besides `main`, so a release from a tag
   pushed by hand can deploy the website.

The environment allows `main` because a release from `tag-release.yaml` runs on
`main`, and `v*.*.*` tags because a tag pushed by hand runs on the tag. It
doesn't require protected tags: whoever can push a tag can merge to `main`, and
each deployment still needs approval. See
[ADR 0045](decisions/0045-approve-publishing-in-a-release-environment.md).
