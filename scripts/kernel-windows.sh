#!/usr/bin/env bash
# Builds the microsandbox runtime with Firebrick's guest kernel for Windows into
# target/firebrick-runtime, in the Ubuntu container that scripts/kernel.ps1
# starts with the checkout in /work (ADR 0070). Skips the kernel when it is
# current.
set -euo pipefail

out=/work/target/firebrick-runtime

apt_install() {
  DEBIAN_FRONTEND=noninteractive apt-get install -y -qq "$@" >/dev/null
}

apt-get update -qq
apt_install git curl ca-certificates
if ! bash /work/scripts/kernel.sh current "$out" windows; then
  apt_install make gcc bc bison flex libelf-dev python3-pyelftools dwarves \
    patch cpio xz-utils gcc-mingw-w64-x86-64
  bash /work/scripts/kernel.sh libkrunfw "$out" windows
fi
bash /work/scripts/kernel.sh runtime "$out" windows
