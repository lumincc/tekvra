#!/usr/bin/env bash
# Stages the backend built by `cargo build --profile <profile> --bin tekvra --target <triple>`
# as the Tauri sidecar `crates/tekvra-desktop/binaries/tekvra-<triple>[.exe]` that
# `bundle.externalBin` expects at build time (tauri-build refuses to run without it, so
# this precedes every `--features shell` build or test). The desktop workflow and
# `cargo tauri build` for local development both call it.
#
#   desktop_stage_sidecar.sh <target-triple> [profile=release-lto]
set -euo pipefail

target="${1:?usage: desktop_stage_sidecar.sh <target-triple> [profile]}"
profile="${2:-release-lto}"
ext=""
case "$target" in
  *windows*) ext=".exe" ;;
esac
src="target/$target/$profile/tekvra$ext"
if [[ ! -f "$src" && -f "target/$profile/tekvra$ext" ]]; then
  # A build without `--target` (the local `cargo build` layout) when the host is the target.
  src="target/$profile/tekvra$ext"
fi
if [[ ! -f "$src" ]]; then
  echo "sidecar missing: $src (build it first: cargo build --profile $profile --bin tekvra --target $target)" >&2
  exit 1
fi
mkdir -p crates/tekvra-desktop/binaries
cp "$src" "crates/tekvra-desktop/binaries/tekvra-$target$ext"
ls -la crates/tekvra-desktop/binaries/
