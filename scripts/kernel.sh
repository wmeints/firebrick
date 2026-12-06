#!/usr/bin/env bash
# Builds the microsandbox runtime with Firebrick's guest kernel (ADR 0070).
#
# Usage:
#   scripts/kernel.sh pin
#       Prints the locked microsandbox version, the libkrunfw commit it pins
#       and the hash of the config fragment, as key=value lines for
#       $GITHUB_OUTPUT.
#   scripts/kernel.sh libkrunfw <dir> [linux|windows|darwin]
#       Builds libkrunfw for the OS with kernel/firebrick.config merged into
#       its config, and copies the library into <dir>. Fails when `make
#       olddefconfig` drops an option of the fragment. For macOS it copies the
#       kernel bundle libkrunfw.<ABI>.dylib.c instead, which `dylib` links.
#   scripts/kernel.sh dylib <dir>
#       Links the kernel bundle in <dir> into libkrunfw.<ABI>.dylib on macOS,
#       like microsandbox's release, and removes the bundle.
#   scripts/kernel.sh runtime <dir> [linux|windows|darwin]
#       Downloads the msb of the locked microsandbox version for the OS into
#       <dir>, after checking it against the release's checksums. <dir> then
#       holds the pair that MSB_EMBED_ARTIFACTS_DIR embeds in fbkd.
#   scripts/kernel.sh current <dir> [linux|windows|darwin]
#       Exits 0 when <dir> holds the library for the OS of the pinned libkrunfw
#       commit, built with the current fragment and script.
#
# The OS defaults to the host's. Only Linux hosts build the kernel: for their
# own architecture, with `windows` the x86_64 libkrunfw.dll, which MinGW
# cross-compiles, or on aarch64 with `darwin` the kernel bundle for Apple
# Silicon. The build needs make, gcc, bc, bison, flex, libelf,
# python3-pyelftools, pahole, curl and patch, and for Windows
# gcc-mingw-w64-x86-64. KERNEL_WORK_DIR (default target/kernel) holds the
# sources. `dylib`, `runtime` and `current` also run on macOS, with its bash 3.2.
set -euo pipefail
# Fail in command substitutions too, where the bash has the option.
shopt -s inherit_errexit 2>/dev/null || true

ROOT=$(cd "$(dirname "$0")/.." && pwd)
FRAGMENT="$ROOT/kernel/firebrick.config"
WORK_DIR=${KERNEL_WORK_DIR:-$ROOT/target/kernel}
MICROSANDBOX_REPO=https://github.com/superradcompany/microsandbox
LIBKRUNFW_REPO=https://github.com/superradcompany/libkrunfw

die() {
  echo "error: $*" >&2
  exit 1
}

# Prints the OS of the host: linux, windows (Git Bash) or another uname.
host_os() {
  case $(uname -s) in
    Linux) echo linux ;;
    MINGW* | MSYS* | CYGWIN*) echo windows ;;
    Darwin) echo darwin ;;
    *) uname -s | tr '[:upper:]' '[:lower:]' ;;
  esac
}

# Prints the file name of libkrunfw for <os>, as a glob for the Linux version.
library_name() {
  case $1 in
    linux) echo 'libkrunfw.so.*' ;;
    windows) echo libkrunfw.dll ;;
    darwin) echo 'libkrunfw.*.dylib' ;;
    *) die "no Firebrick kernel for $1" ;;
  esac
}

# Creates the directory <path> and prints its absolute path. macOS's realpath
# has no -m for a path that doesn't exist.
absolute_path() {
  # With CDPATH set, cd would print the directory too.
  mkdir -p "$1" && CDPATH='' cd -- "$1" && pwd
}

# Runs sha256sum, or shasum on macOS, which has no sha256sum.
sha256() {
  if command -v sha256sum >/dev/null; then
    sha256sum "$@"
  else
    shasum -a 256 "$@"
  fi
}

# Prints the version of the microsandbox crate in Cargo.lock.
microsandbox_version() {
  awk '/^name = "microsandbox"$/ { getline; gsub(/version = |"/, ""); print; exit }' \
    "$ROOT/Cargo.lock"
}

# Prints the libkrunfw commit that microsandbox <version> pins in vendor/libkrunfw.
libkrunfw_commit() {
  local version=$1 repo
  repo=$(mktemp -d)
  git -C "$repo" init -q
  git -C "$repo" fetch -q --depth 1 --filter=blob:none "$MICROSANDBOX_REPO" "refs/tags/v$version"
  git -C "$repo" ls-tree FETCH_HEAD vendor/libkrunfw | awk '$2 == "commit" { print $3 }'
  rm -rf "$repo"
}

# Prints the hash of the config fragment and this script, which decide the build.
fragment_hash() {
  cat "$FRAGMENT" "$ROOT/scripts/kernel.sh" | sha256 | cut -c1-16
}

# Prints the stamp that identifies a kernel build of <commit> for <os>.
stamp() {
  echo "libkrunfw=$1 os=$2 fragment=$(fragment_hash)"
}

cmd_pin() {
  local version commit
  version=$(microsandbox_version)
  [ -n "$version" ] || die "Cargo.lock has no microsandbox package"
  commit=$(libkrunfw_commit "$version")
  [ -n "$commit" ] || die "microsandbox v$version pins no vendor/libkrunfw commit"
  echo "microsandbox=$version"
  echo "libkrunfw=$commit"
  echo "fragment=$(fragment_hash)"
}

# Fails unless every value of the fragment is in the kernel config <config>.
check_config() {
  local config=$1 line option missing=()
  while IFS= read -r line; do
    case $line in
      CONFIG_*=*)
        grep -qxF "$line" "$config" || missing+=("$line")
        ;;
      "# CONFIG_"*" is not set")
        option=${line#\# }
        option=${option%% *}
        if grep -q "^$option=" "$config"; then missing+=("$line"); fi
        ;;
    esac
  done <"$FRAGMENT"
  if [ ${#missing[@]} -gt 0 ]; then
    printf 'error: make olddefconfig dropped %s\n' "${missing[@]}" >&2
    exit 1
  fi
}

# Builds libkrunfw at <commit> for <os> in <source> and copies the library into <out>.
build_libkrunfw() {
  local commit=$1 os=$2 source=$3 out=$4 kernel built library target=all make_args=()
  # Keeps the downloaded kernel tarball of an earlier build.
  mkdir -p "$source"
  find "$source" -mindepth 1 -maxdepth 1 ! -name tarballs -exec rm -rf {} +
  # A build in a container runs as another user than the one owning the checkout.
  local git=(git -c "safe.directory=$source" -C "$source")
  "${git[@]}" init -q
  "${git[@]}" fetch -q --depth 1 "$LIBKRUNFW_REPO" "$commit"
  "${git[@]}" checkout -q FETCH_HEAD
  kernel=$(awk '/^KERNEL_VERSION *=/ { print $3; exit }' "$source/Makefile")
  if [ "$os" = windows ]; then
    # libkrunfw's Windows config, linked into a DLL by MinGW instead of MSVC.
    make_args=(OS=Windows WINDOWS_TOOLCHAIN=mingw)
    built=libkrunfw-windows.dll
    library=libkrunfw.dll
  elif [ "$os" = darwin ]; then
    # microsandbox's release links the dylib on macOS from the kernel bundle of
    # its aarch64 Linux build, which is this build up to kernel.c.
    target=kernel.c
    built=kernel.c
    library=libkrunfw.$(awk '/^ABI_VERSION *=/ { print $3; exit }' "$source/Makefile").dylib.c
  else
    built=libkrunfw.so.$(awk '/^FULL_VERSION *=/ { print $3; exit }' "$source/Makefile")
    library=$built
  fi
  # Downloads and patches the kernel and applies libkrunfw's config. libkrunfw's
  # Makefile passes $(MAKEFLAGS) on as arguments, so it runs without -C.
  (cd "$source" && make "${make_args[@]}" "$kernel")
  (cd "$source/$kernel" && ./scripts/kconfig/merge_config.sh -m .config "$FRAGMENT")
  make -C "$source/$kernel" olddefconfig
  check_config "$source/$kernel/.config"
  (cd "$source" && make -j"$(nproc)" "${make_args[@]}" "$target")
  mkdir -p "$out"
  rm -f "$out"/libkrunfw.so.* "$out/libkrunfw.dll" "$out"/libkrunfw.*.dylib "$out"/libkrunfw.*.dylib.c
  cp "$source/$built" "$out/$library"
}

cmd_libkrunfw() {
  local out=$1 os=$2 commit
  [ "$(host_os)" = linux ] || die "the kernel builds only on Linux"
  library_name "$os" >/dev/null
  if [ "$os" = windows ] && [ "$(uname -m)" != x86_64 ]; then
    die "the Windows kernel builds only on x86_64"
  fi
  if [ "$os" = darwin ] && [ "$(uname -m)" != aarch64 ]; then
    die "the macOS kernel builds only on aarch64"
  fi
  commit=$(libkrunfw_commit "$(microsandbox_version)")
  [ -n "$commit" ] || die "microsandbox pins no vendor/libkrunfw commit"
  build_libkrunfw "$commit" "$os" "$WORK_DIR/libkrunfw" "$out"
  stamp "$commit" "$os" >"$out/.kernel-stamp"
}

cmd_dylib() {
  local out=$1 bundles bundle abi
  [ "$(host_os)" = darwin ] || die "the dylib links only on macOS"
  # Without a match the glob stays as it is, which is no file.
  bundles=("$out"/libkrunfw.*.dylib.c)
  [ -f "${bundles[0]}" ] || die "$out has no kernel bundle; run $0 libkrunfw <dir> darwin on Linux"
  [ ${#bundles[@]} -eq 1 ] || die "$out has more than one kernel bundle"
  bundle=${bundles[0]}
  # The ABI version is in the bundle's name. The headerpad leaves room for
  # Homebrew to rewrite the dylib's ID, and the msb of microsandbox's release
  # needs macOS 14 too.
  abi=${bundle##*/libkrunfw.}
  abi=${abi%.dylib.c}
  cc -fPIC -DABI_VERSION="$abi" -shared -mmacosx-version-min=14.0 \
    -Wl,-headerpad_max_install_names -o "${bundle%.c}" "$bundle"
  rm -f "$bundle"
}

cmd_runtime() {
  local out=$1 os=$2 version asset msb base work
  version=$(microsandbox_version)
  case $os in
    linux) asset=msb-linux-$(uname -m) msb=msb ;;
    windows) asset=msb-windows-$(uname -m).exe msb=msb.exe ;;
    # microsandbox only supports Apple Silicon on macOS.
    darwin) asset=msb-darwin-aarch64 msb=msb ;;
    *) die "no Firebrick kernel for $os" ;;
  esac
  base="$MICROSANDBOX_REPO/releases/download/v$version"
  work=$(mktemp -d)
  curl -fsSL --retry 3 -o "$work/checksums.sha256" "$base/checksums.sha256"
  grep -E "[ *]$asset\$" "$work/checksums.sha256" >"$work/msb.sha256" ||
    die "the checksums of microsandbox v$version have no $asset"
  if [ -f "$out/$msb" ]; then
    cp "$out/$msb" "$work/$asset"
  fi
  if ! (cd "$work" && sha256 --status -c msb.sha256 2>/dev/null); then
    curl -fsSL --retry 3 -o "$work/$asset" "$base/$asset"
    (cd "$work" && sha256 -c msb.sha256 >&2)
  fi
  mkdir -p "$out"
  install -m 755 "$work/$asset" "$out/$msb"
  rm -rf "$work"
}

cmd_current() {
  local out=$1 os=$2 commit library
  library=$(library_name "$os")
  commit=$(libkrunfw_commit "$(microsandbox_version)")
  # compgen expands the glob in the name of the Linux library.
  compgen -G "$out/$library" >/dev/null &&
    [ -f "$out/.kernel-stamp" ] && [ "$(cat "$out/.kernel-stamp")" = "$(stamp "$commit" "$os")" ]
}

case ${1:-} in
  pin) cmd_pin ;;
  dylib)
    [ $# -eq 2 ] || die "usage: $0 dylib <dir>"
    cmd_dylib "$(absolute_path "$2")"
    ;;
  libkrunfw | runtime | current)
    [ $# -eq 2 ] || [ $# -eq 3 ] || die "usage: $0 $1 <dir> [linux|windows|darwin]"
    "cmd_$1" "$(absolute_path "$2")" "${3:-$(host_os)}"
    ;;
  *) die "usage: $0 pin | dylib <dir> | libkrunfw|runtime|current <dir> [linux|windows|darwin]" ;;
esac
