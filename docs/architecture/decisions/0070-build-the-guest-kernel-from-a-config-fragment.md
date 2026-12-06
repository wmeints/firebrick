# 70. Build the guest kernel from a config fragment

## Status

Accepted. Extends [ADR 0002](0002-embed-the-microsandbox-runtime-in-anvild.md).

## Context

The guest kernel of a sandbox is part of `libkrunfw`, which microsandbox builds
from `superradcompany/libkrunfw` and ships in its runtime bundle. The kernel has
no module support, so a sandbox only has the features that are built in. A team
that builds and tests Kubernetes customizations with kind and Cilium can't run
them in a sandbox, because the kernel lacks:

- `CONFIG_XFRM_USER`: the Cilium agent opens a `NETLINK_XFRM` socket at startup
  and exits with `protocol not supported` (issue #316,
  superradcompany/libkrunfw#44).
- The iptables `statistic` match and nftables `numgen`: kube-proxy balances a
  Service over several endpoints with them, so Service DNS times out with two
  CoreDNS replicas (issue #320, superradcompany/libkrunfw#45).
- `CONFIG_CGROUP_NET_CLASSID`: Cilium requires `bpf_get_cgroup_classid()`.
- `CONFIG_DEBUG_INFO_BTF`: Cilium's datapath needs the kernel's BTF for its
  CO-RE relocations.

With these options and the others Cilium's system requirements list, kind with
Cilium (`kubeProxyReplacement=true`) and kind with kindnet and kube-proxy both
work in a sandbox on x86_64 Linux (issue #325). The upstream pull requests merge
slowly, and none of them contains the last two options.

microsandbox's build script embeds the `msb` and `libkrunfw` files from the
directory in `MSB_EMBED_ARTIFACTS_DIR` instead of the release bundle, and `fbkd`
already embeds the runtime with the `embed-binaries` feature, so `fbkd` can ship
another kernel without patching microsandbox.

## Decision

Firebrick ships its own build of `libkrunfw`, with the options in a config
fragment, to every user on Linux, Windows and macOS:

- `kernel/firebrick.config` holds the options, grouped with the reason and the
  upstream pull request. It is the whole fork: there is no fork of the
  `libkrunfw` repository. BTF is included, although it needs DWARF and `pahole`
  at build time and grows the library by about 6 MB.
- `scripts/kernel.sh` builds the library. It reads the microsandbox version from
  `Cargo.lock`, fetches `libkrunfw` at the commit that microsandbox's release
  tag pins in `vendor/libkrunfw`, lets its Makefile prepare the kernel sources,
  merges the fragment with the kernel's `scripts/kconfig/merge_config.sh`, runs
  `make olddefconfig`, and fails when an option of the fragment was dropped. It
  downloads `msb-linux-<arch>` of the same microsandbox release and checks it
  against the release's `checksums.sha256`.
- On Windows, `libkrunfw.dll` is built from the same commit with `libkrunfw`'s
  Windows config (`config-libkrunfw-windows_x86_64`, which adds Hyper-V guest
  support) and the same fragment and check. microsandbox's release builds the
  kernel bundle (`kernel.c`) on Linux with `make OS=Windows kernel.c` and links
  it on a Windows runner with MSVC, through `libkrunfw`'s
  `scripts/build-windows.ps1`, which embeds the kernel as a resource. Firebrick
  links the DLL with MinGW in the same Linux build instead (`make OS=Windows
  WINDOWS_TOOLCHAIN=mingw`), which `libkrunfw`'s Makefile supports: the kernel
  is then a 64 KiB-aligned `.krunfw` section, and `krunfw_get_kernel` returns a
  pointer into it. The script downloads `msb-windows-x86_64.exe` and checks it
  the same way.
- On macOS, `libkrunfw.5.dylib` embeds the same aarch64 Linux kernel. The kernel
  only builds on Linux and the dylib only links on macOS, so the build is split
  as in microsandbox's release, which builds the kernel bundle (`kernel.c`) with
  `make` on aarch64 Linux and links it on a macOS runner with `cc -shared
  -Wl,-headerpad_max_install_names`. The command `scripts/kernel.sh
  libkrunfw <dir> darwin` builds the bundle on aarch64 Linux, with the fragment
  and the check, and `scripts/kernel.sh dylib <dir>` links it on macOS, for
  macOS 14 and later like microsandbox's `msb`. The script downloads
  `msb-darwin-aarch64` and checks it the same way. Locally, `mise run kernel`
  builds the bundle in an aarch64 Docker container, with the sources in a Docker
  volume because macOS's file system is case-insensitive, and links the dylib on
  the host. Linking a Mach-O dylib on Linux would save the macOS job, but needs
  a cross linker and an SDK that microsandbox's build doesn't use.
- The reusable workflow `kernel.yaml` builds the pair for x86_64 and aarch64
  Linux, x86_64 Windows and Apple Silicon macOS, all on Linux runners, except
  for a job on a macOS runner that links the dylib. Runs on `main` cache the
  library on the target, the `libkrunfw` commit and the hash of the fragment and
  the script; pull requests and releases build it themselves, so a pull request
  can't plant a kernel in the cache that a release embeds. `ci.yaml`'s
  integration tests and `release.yaml`'s packages build `fbkd` with
  `MSB_EMBED_ARTIFACTS_DIR` pointing at it.
- `fbkd`'s runtime check compares the runtime in the microsandbox home with the
  embedded one byte for byte, not only by the version of `msb`, and reinstalls
  it on any difference. Upgrading thus replaces a stock `libkrunfw` of the same
  microsandbox version, and downgrading restores it.
- A `vm-test` boots a sandbox and checks for a kernel `NETLINK_XFRM` socket,
  `/sys/kernel/btf/vmlinux`, the `statistic` match and the `net_cls` cgroup
  controller, so a microsandbox upgrade that drops the kernel fails CI.
- There is no opt-in: every user gets the same kernel.

The Windows build was tested by hand: the kernel `vm-test` passes with it on
Windows 11 with WHP. The macOS build has to pass `mise run integration-tests` on
an Apple Silicon Mac before a release ships it, because GitHub's macOS runners
can't boot nested VMs; that run is still to be done.

## Consequences

- kind with Cilium, and kind with kube-proxy and several replicas behind a
  Service, work in a sandbox on Linux, Windows and macOS.
- A microsandbox upgrade needs no manual step: it changes the pinned `libkrunfw`
  commit, which misses the cache and rebuilds the kernel in CI. The first build
  of a new combination takes several minutes per architecture.
- When upstream `libkrunfw` enables an option, its line is removed from the
  fragment. Once the fragment is empty, the fragment, the script, the workflow
  and `MSB_EMBED_ARTIFACTS_DIR` go, and microsandbox's kernel is back.
- The guest kernel has more attack surface: BPF JIT, XFRM and traffic control.
  It is reachable only from inside the guest, so the VM boundary doesn't change.
- `libkrunfw` grows from about 22 MB to 28 MB, and so does `fbkd`.
- A plain `cargo build` still embeds microsandbox's kernel. Developers build the
  forked one with `mise run kernel`, which needs Docker; `mise run
  integration-tests` and `mise run install-dev` do it for them. On Windows the
  whole build runs in the container, with the kernel sources in a Docker volume,
  because the kernel tree needs a case-sensitive file system.
- `fbkd` extracts the embedded runtime into a temporary directory at every start
  to compare it, which takes a fraction of a second.
- aarch64 Linux is built but not booted in CI; only x86_64 runs the `vm-tests`.
  Windows isn't booted in CI either, because its runners have no WHP (ADR 0050),
  so a change to the kernel needs a run of `mise run integration-tests` on a
  Windows host. The same holds for macOS, whose runners can't boot nested VMs.
- Every run of `kernel.yaml`, also for a pull request, takes a macOS runner for
  the link and builds the aarch64 kernel a second time, for the bundle. CI's
  Linux integration tests wait for the whole workflow, so a slow or failing
  macOS job delays or skips them too.
- The Windows DLL is linked with another toolchain than microsandbox's, so a
  change in how `libkrun` loads it on Windows could break it without breaking
  microsandbox's. Linking with MSVC would need a second job on a Windows runner
  and Visual Studio on a developer's host, besides Docker.

## Alternatives considered

- **Wait for the upstream pull requests.** No maintenance, but the team stays
  blocked for an unknown time, and two of the options aren't proposed upstream
  yet.
- **Fork the `libkrunfw` repository.** Gives full control, but every
  microsandbox upgrade then means rebasing the fork by hand onto the commit
  microsandbox pins. The fragment applies to whatever commit is pinned.
- **Ship the forked kernel behind an opt-in.** Keeps the stock kernel's smaller
  attack surface for users who don't need it, but means building, testing and
  supporting two kernels.
