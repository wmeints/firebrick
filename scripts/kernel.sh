#!/usr/bin/env bash
# Builds the microsandbox runtime with Firebrick's guest kernel (ADR 0070).
#
# Usage:
#   scripts/kernel.sh pin
#       Prints the locked microsandbox version, the libkrunfw commit it pins
#       and the hash of the config fragment, as key=value lines for
#       $GITHUB_OUTPUT.
#   scripts/kernel.sh libkrunfw <dir>
#       Builds libkrunfw with kernel/firebrick.config merged into its config,
#       and copies the library into <dir>. Fails when `make olddefconfig`
#       drops an option of the fragment.
#   scripts/kernel.sh runtime <dir>
#       Downloads the msb of the locked microsandbox version into <dir>, after
#       checking it against the release's checksums. <dir> then holds the pair
#       that MSB_EMBED_ARTIFACTS_DIR embeds in fbkd.
#   scripts/kernel.sh current <dir>
#       Exits 0 when <dir> holds the library of the pinned libkrunfw commit,
#       built with the current fragment and script.
#
# Only Linux hosts build the kernel, for their own architecture. The build
# needs make, gcc, bc, bison, flex, libelf, python3-pyelftools, pahole, curl
# and patch. KERNEL_WORK_DIR (default target/kernel) holds the sources.
set -euo pipefail
# Fail in command substitutions too.
shopt -s inherit_errexit

ROOT=$(cd "$(dirname "$0")/.." && pwd)
FRAGMENT="$ROOT/kernel/firebrick.config"
WORK_DIR=${KERNEL_WORK_DIR:-$ROOT/target/kernel}
MICROSANDBOX_REPO=https://github.com/superradcompany/microsandbox
LIBKRUNFW_REPO=https://github.com/superradcompany/libkrunfw

die() {
  echo "error: $*" >&2
  exit 1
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
  cat "$FRAGMENT" "$ROOT/scripts/kernel.sh" | sha256sum | cut -c1-16
}

# Prints the stamp that identifies a kernel build.
stamp() {
  echo "libkrunfw=$1 fragment=$(fragment_hash)"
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

# Builds libkrunfw at <commit> in <source> and copies the library into <out>.
build_libkrunfw() {
  local commit=$1 source=$2 out=$3 kernel library
  # Keeps the downloaded kernel tarball of an earlier build.
  mkdir -p "$source"
  find "$source" -mindepth 1 -maxdepth 1 ! -name tarballs -exec rm -rf {} +
  # A build in a container runs as another user than the one owning the checkout.
  local git=(git -c "safe.directory=$source" -C "$source")
  "${git[@]}" init -q
  "${git[@]}" fetch -q --depth 1 "$LIBKRUNFW_REPO" "$commit"
  "${git[@]}" checkout -q FETCH_HEAD
  kernel=$(awk '/^KERNEL_VERSION *=/ { print $3; exit }' "$source/Makefile")
  library=libkrunfw.so.$(awk '/^FULL_VERSION *=/ { print $3; exit }' "$source/Makefile")
  # Downloads and patches the kernel and applies libkrunfw's config. libkrunfw's
  # Makefile passes $(MAKEFLAGS) on as arguments, so it runs without -C.
  (cd "$source" && make "$kernel")
  (cd "$source/$kernel" && ./scripts/kconfig/merge_config.sh -m .config "$FRAGMENT")
  make -C "$source/$kernel" olddefconfig
  check_config "$source/$kernel/.config"
  (cd "$source" && make -j"$(nproc)")
  mkdir -p "$out"
  rm -f "$out"/libkrunfw.so.*
  cp "$source/$library" "$out/"
}

cmd_libkrunfw() {
  local out=$1 commit
  [ "$(uname -s)" = Linux ] || die "the kernel builds only on Linux"
  commit=$(libkrunfw_commit "$(microsandbox_version)")
  [ -n "$commit" ] || die "microsandbox pins no vendor/libkrunfw commit"
  build_libkrunfw "$commit" "$WORK_DIR/libkrunfw" "$out"
  stamp "$commit" >"$out/.kernel-stamp"
}

cmd_runtime() {
  local out=$1 version arch base work
  version=$(microsandbox_version)
  arch=$(uname -m)
  base="$MICROSANDBOX_REPO/releases/download/v$version"
  work=$(mktemp -d)
  curl -fsSL --retry 3 -o "$work/checksums.sha256" "$base/checksums.sha256"
  grep -E "[ *]msb-linux-$arch\$" "$work/checksums.sha256" >"$work/msb.sha256" ||
    die "the checksums of microsandbox v$version have no msb-linux-$arch"
  if [ -f "$out/msb" ]; then
    cp "$out/msb" "$work/msb-linux-$arch"
  fi
  if ! (cd "$work" && sha256sum --status -c msb.sha256 2>/dev/null); then
    curl -fsSL --retry 3 -o "$work/msb-linux-$arch" "$base/msb-linux-$arch"
    (cd "$work" && sha256sum -c msb.sha256 >&2)
  fi
  mkdir -p "$out"
  install -m 755 "$work/msb-linux-$arch" "$out/msb"
  rm -rf "$work"
}

cmd_current() {
  local out=$1 commit
  commit=$(libkrunfw_commit "$(microsandbox_version)")
  [ -f "$out/.kernel-stamp" ] && [ "$(cat "$out/.kernel-stamp")" = "$(stamp "$commit")" ]
}

case ${1:-} in
  pin) cmd_pin ;;
  libkrunfw | runtime | current)
    [ $# -eq 2 ] || die "usage: $0 $1 <dir>"
    "cmd_$1" "$(realpath -m "$2")"
    ;;
  *) die "usage: $0 pin | libkrunfw <dir> | runtime <dir> | current <dir>" ;;
esac
