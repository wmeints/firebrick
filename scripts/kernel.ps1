# Builds the microsandbox runtime with Firebrick's guest kernel into
# target/firebrick-runtime on Windows: `mise run kernel` runs this script there
# instead of its bash script (ADR 0070).
#
# scripts/kernel-windows.sh runs in a Linux container, so the host needs only
# Docker: it cross-compiles libkrunfw.dll with MinGW and downloads msb.exe, and
# skips the kernel when it is current. The kernel sources live in the Docker
# volume firebrick-kernel, because the kernel tree needs a case-sensitive file
# system.

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot

docker run --rm -v "${root}:/work" -v firebrick-kernel:/kernel -e KERNEL_WORK_DIR=/kernel `
    ubuntu:24.04@sha256:168a88cc61bdd95c8f871e3903d4e0a525e340c2b28a70dadd6d1503ecc7c391 `
    bash /work/scripts/kernel-windows.sh
exit $LASTEXITCODE
