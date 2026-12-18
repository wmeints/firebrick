# Instructions for working on Firebrick

## Purpose of this project

This project builds a sandbox for coding agents. The goal is to keep the agent
safe inside a microVM-based sandbox.

## Technology stack

- Use [Microsandbox](https://docs.microsandbox.dev/getting-started/introduction)
  as the basis for the sandbox.
- Use [Clap](https://docs.rs/clap/latest/clap/) for the CLI implementation.
- Use [Tokio](https://tokio.rs/) for the async runtime
- Use [Tonic](https://github.com/grpc/grpc-rust) for the gRPC implementation.
- Use [Serde_Yaml](https://docs.rs/serde_yaml/latest/serde_yaml/) for parsing
  the yaml configuration.
- Use [Tracing](https://github.com/tokio-rs/tracing) for OpenTelemtry tracing
  data.
- Build the website in `website/` with [Astro](https://docs.astro.build/),
  [Starlight](https://starlight.astro.build/) for the docs and
  [Tailwind CSS](https://tailwindcss.com/) for styling. Use
  [pnpm](https://pnpm.io/) to manage its dependencies, never `npm` or
  `corepack`.

## Important commands

- `cargo build` - compiles all crates into the required executables.
- `cargo test --workspace` - runs the unit tests.
- `cargo test -p firebrick-daemon --features vm-tests` - runs the integration
  tests that boot real microsandbox VMs. Run them with `mise run
  integration-tests` instead: the test of the guest kernel needs `fbkd` built
  with Firebrick's kernel (`mise run kernel`, then `MSB_EMBED_ARTIFACTS_DIR`
  pointing at `target/firebrick-runtime`; ADR 0070).
- `cargo clippy --workspace --all-targets --all-features -- -D warnings` - runs
  the linter, including the `vm-tests` integration tests.
- `cargo fmt --all` - formats the code; `cargo fmt --all --check` verifies it.
- `dprint fmt` - formats the Markdown files to 80 columns with aligned tables;
  `dprint check` verifies them.

For the website, run these from the repository root:

- `pnpm --dir website install --frozen-lockfile` - installs the dependencies.
  Dependencies may not run install scripts unless `allowBuilds` in
  `website/pnpm-workspace.yaml` approves them.
- `pnpm --dir website run dev` - previews the site on `http://localhost:4321/`.
- `pnpm --dir website run build` - builds the static site into `website/dist`
  and fails on broken links in the docs.
- `pnpm --dir website run format` - formats the code with Prettier;
  `format:check` verifies it. dprint formats the Markdown.
- `pnpm --dir website run lint` - runs ESLint, including accessibility rules for
  `.astro` files.
- `pnpm --dir website run check` - type-checks the `.astro` and TypeScript files
  with `astro check`.
- `pnpm --dir website run test` - runs the Vitest unit tests.
- `pnpm --dir website run test:e2e` - runs the Playwright end-to-end tests
  against the built site; run `build` first, and `pnpm --dir website exec
  playwright install chromium` once.

On Windows, run the `vm-tests` with `mise run integration-tests`: cargo's job
object keeps microsandbox from starting VMs, so the task runs the test binaries
itself (ADR 0050).

`mise.toml` defines tasks for the common commands: `mise run lint`, `mise run
unit-tests` and `mise run integration-tests`; `mise run registry` starts the
local image registry on `127.0.0.1:5500`, and `mise run install-dev` installs
`fbk` and `fbkd` into `~/.cargo/bin` and pushes the `firebrick-base` image to
that registry as `localhost:5500/firebrick-base:dev`. Don't confuse
`install-dev` with `mise install`, which installs the toolchain. `mise run
kernel` builds microsandbox's runtime with the guest kernel options in
`kernel/firebrick.config` into `target/firebrick-runtime`, in a Docker
container, and skips the kernel when it is current; `integration-tests` and
`install-dev` run it and embed that runtime in `fbkd` through
`MSB_EMBED_ARTIFACTS_DIR`. A plain `cargo build` embeds microsandbox's own
kernel.

## Coding guidelines

Prefer deep modules with narrow interfaces for structuring the code. Each module
should have tests focusing the public interface.

Before implementing anything make sure you understand the problem. Perform a
root cause analysis for bugs and ensure you have a thorough spec for new
features.

Follow the implementation ladder to prevent over-engineering:

1. Does it have to be built. No? Don't do it.
2. Does it already exist in the codebase? Reuse it.
3. Does the standard library do it? Use it.
4. Does a project dependency provide it? Use the dependency.
5. Can this be done with one line? Write the one-liner.
6. Only then, implement the minimum amount of logic required.

Clippy runs with `-D warnings`, so every warning fails the build. Write code
that fits from the start:

- Keep functions small and shallow. Split logic into small functions early
  instead of nesting `if`/`match` blocks deeply.
- Let `rustfmt` decide the layout; don't format code by hand.
- Document every public item and every crate with `///` and `//!` comments.
- Use `thiserror` for error types in library code and `anyhow` in binaries.
  Propagate errors with `?` and add context instead of discarding the source.
- Don't `unwrap()` or `expect()` outside tests unless the invariant is
  documented next to the call. Bound integer conversions with `try_from` instead
  of `as`.
- Don't suppress lints with `#[allow(...)]` or `#[expect(...)]`; fix the code.
  If a finding is a false positive, ask the user, and add the attribute only
  with a `// HUMAN-APPROVED: <reason>` comment directly above it. A long reason
  may wrap onto more `//` lines, as long as the comment ends on the line
  directly above the code.
- Don't write `unsafe` code without the same `// HUMAN-APPROVED: <reason>`
  comment directly above it.

The website follows the same rules where they apply:

- ESLint and `astro check` fail on warnings. Don't suppress them with
  `eslint-disable`, `@ts-ignore`, `@ts-expect-error` or `prettier-ignore`
  without a `// HUMAN-APPROVED: <reason>` comment directly above (`<!--
  HUMAN-APPROVED: <reason> -->` in HTML markup).
- The site is static and served at the root of `https://firebrick-sandbox.dev`.
  Build links and asset paths in `.astro` files from `import.meta.env.BASE_URL`,
  so they keep working if the site moves under a `base` path again.
- Make no third-party requests: self-host fonts and assets.
- Ship no client JavaScript where HTML and CSS do the job.
- Customize Starlight through `customCss` and component overrides; don't copy
  its source.

## Testing

- Unit tests live next to the code in a `#[cfg(test)] mod tests` block at the
  bottom of the module and test its public interface.
- Tests that boot real microsandbox VMs live in the crate's `tests/` directory
  and are registered in `Cargo.toml` as a `[[test]]` with `required-features =
  ["vm-tests"]`, so `cargo test` skips them by default. Tests that spawn host
  processes go in a `tests/` binary of their own without that feature, such as
  `crates/daemon/tests/host_tools.rs`: in the unit tests a forked child can
  briefly hold a port that another test just freed.
- Use `#[tokio::test]` for async tests, and give temporary files, sockets and
  sandboxes unique names (for example with `tempfile` or the process id) so
  tests can run in parallel.
- Fix a bug by first writing a test that reproduces it.
- The website's unit tests live in `website/tests/unit/` and render components
  with Astro's container API. Its end-to-end tests live in `website/tests/e2e/`
  and drive the built site with Playwright, served at the root as in production;
  they check that every internal link and asset resolves and that no page
  scrolls horizontally at 375px.

## Definition of done

A change is done when:

1. `cargo fmt --all --check`, `dprint check`, `cargo clippy --workspace
   --all-targets --all-features -- -D warnings` and `cargo test --workspace`
   pass.
2. When `website/` changed, its `format:check`, `lint`, `check`, `test`, `build`
   and `test:e2e` scripts pass.
3. `cargo test -p firebrick-daemon --features vm-tests`, run with `mise run
   integration-tests`, passes when a crate other than `crates/cli`,
   `crates/proto`, a `Cargo.toml`, `Cargo.lock`, `.cargo/config.toml`,
   `kernel/firebrick.config` or `scripts/kernel.sh` changed.
4. The [Architecture Docs](docs/architecture/01-introduction-and-goals.md)
   describe the new behavior, and a decision record exists in
   `docs/architecture/decisions/` for new dependencies or architectural choices.

## Workflows

- Use the `create-issue` skill to file work on GitHub as an issue an agent can
  implement without further questions.
- Use the `fix-bug` skill for bugs: reproduce, find the root cause, write a
  failing test, then fix.
- Use the `smoke-test` skill to run `fbk` and `fbkd` against real VMs, for
  example to reproduce a bug or try a change by hand. It isolates the daemon,
  microsandbox state and SSH config from the user's own.
- Use the `implement-feature` skill for new behavior: agree on a spec first,
  then test, implement and document.
- Use the `code-scan` skill to scan the code with `foxguard .` and triage the
  findings: fix the real problems, mark false positives with a `foxguard:
  ignore[<rule>]` comment below a comment giving the reason, and ask about the
  ones in doubt.
- Use the `prune-tests` skill to reduce the overhead of the tests: it proposes
  tests to delete, merge, move or fix, applies the ones the user approves, and
  checks with `cargo-mutants` that the pruned suite still catches the same
  mutants.
- Use the `sandbox-reference` skill before relying on how the `microsandbox`
  crate behaves. It shows where to find the source of the locked version and
  lists the behavior and limits we already know.
- Use the `create-release` skill to release a new version. It opens a version
  bump PR with the release notes in `CHANGELOG.md` and merges it once the checks
  pass; `.github/workflows/tag-release.yaml` then tags the version and calls the
  release workflow.
- Use the `submit-pr` skill to open a PR. It runs the checks and the
  `review-branch` skill, so don't run the review agents before each commit.
- Use the `review-branch` skill for a full review of the branch. It runs the
  `implementation-reviewer` agent once per category, the `website-reviewer`
  agent and the `test-reviewer` agent in parallel, and the `reviewer` agent
  merges their findings with its own review into one summary.

## Automated checks

These checks enforce the rules above, so don't try to bypass them:

- `mise install` provides the Rust toolchain, Node, pnpm, `buf`, `protoc`,
  `dprint`, `actionlint`, `shellcheck` (which actionlint runs on workflow
  scripts), `cargo-audit`, `lefthook`, the GitHub CLI (`gh`) and Claude Code.
  `mise.lock` records their checksums and CI installs with `--locked`, so run
  `mise lock` after changing a version in `mise.toml`.
- Workflows pin every action to a full commit SHA with the version in a comment
  (`actions/checkout@<sha> # v7.0.1`), never a tag; Dependabot updates the pins
  (ADR 0043).
- The `Dockerfile` pins `ubuntu:26.04` to the digest of its multi-platform index
  and fails the build when the mise or Docker apt signing key doesn't have the
  fingerprint in its `ARG`; Dependabot proposes new digests (ADR 0049).
- `.cargo/config.toml` sets `MSB_HOME=/tmp/firebrick-msb` for every cargo
  command, so builds and the `vm-tests` use their own microsandbox runtime,
  database and images instead of `~/.microsandbox`. A `msb` that migrated the
  user's database can't break the tests. Concurrent test runs, for example from
  two worktrees, can share the home: each run names its sandboxes
  `fbk-it-<pid>-<test>` and first removes the leftovers of killed runs. The
  tests replace a runtime that differs from the one they embed, so `mise run
  integration-tests` uses `/tmp/firebrick-msb-kernel`, where it embeds
  Firebrick's guest kernel, and a plain `cargo test` keeps the stock one. Don't
  point the tests at `~/.microsandbox`; if the isolated home is broken, remove
  `/tmp/firebrick-msb` and run the tests again. It also sets
  `MSB_SECRET_STORE=file`, so microsandbox keeps the tests' sandbox secrets in
  `$MSB_HOME/secrets/` instead of the OS credential store, which CI runners
  don't have.
- Claude Code hooks in `.claude/settings.json` run `cargo fmt` on Rust files
  (`.claude/hooks/format-rust.sh`), `dprint fmt` on Markdown files
  (`.claude/hooks/format-markdown.sh`) and Prettier on the other website files
  (`.claude/hooks/format-website.sh`) after each edit. No hook runs the
  `vm-tests` or the website's end-to-end tests, so run them by hand when the
  definition of done requires them.
- Before each commit, Lefthook runs the checks for the staged files: the format
  checks for Rust and Markdown, `actionlint` for the GitHub workflows, clippy
  and the unit tests for the Rust inputs (`*.rs`, `*.proto`, `Cargo.toml`,
  `Cargo.lock`, `.cargo/config.toml`, `clippy.toml`, `mise.toml`, `mise.lock`),
  and for `website/`, `mise.toml` or `mise.lock` the website's install, format
  check, lint, type check, unit tests and build.
- Each GitHub Actions workflow runs on pull requests and pushes to `main` only
  when the files it checks, or the workflow itself, changed (ADR 0036):
  `.github/workflows/ci.yaml` runs the Rust format check, clippy, the unit
  tests, the guest kernel build (the reusable `kernel.yaml`) and the `vm-tests`
  integration tests, with that kernel, for changes to `crates/`, the `Cargo`
  files, `.cargo/`, `clippy.toml`, `mise.toml`, `mise.lock`, `kernel/` or
  `scripts/kernel.sh`, and its `windows` job runs the format check, clippy and
  the unit tests on `windows-latest`, without the `vm-tests`, because the runner
  has no WHP; `markdown.yaml` runs `dprint check` for Markdown, `dprint.json`,
  `mise.toml` or `mise.lock` changes; `actionlint.yaml` runs `actionlint` for
  workflow, `mise.toml` or `mise.lock` changes. A website-only or docs-only pull
  request runs no `CI` jobs.
- `.github/workflows/website.yaml` runs the website's install, format check,
  lint, type check, unit tests, build and end-to-end tests on pull requests and
  pushes to `main` that change `website/`, `mise.toml`, `mise.lock` or the
  workflow. It deploys to GitHub Pages only when `release.yaml` calls it with
  the release tag, so a website change goes online with the next release (ADR
  0067).
- `.github/workflows/image.yaml` builds the `firebrick-base` image for both
  platforms, without pushing it, on pull requests and pushes to `main` that
  change the `Dockerfile` or the files it copies from `image/`.
- `.github/workflows/audit.yaml` runs `cargo audit` against `Cargo.lock` daily,
  on manual runs, and on pull requests and pushes to `main` that change the
  workflow. A RustSec vulnerability fails it; unmaintained, unsound and yanked
  warnings don't. Ignore an advisory that doesn't apply in `.cargo/audit.toml`
  with a comment giving the reason (ADR 0046).
