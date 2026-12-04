#!/usr/bin/env bash
# Installed-app smoke for the Linux and macOS desktop builds (desktop.yml).
#
#   desktop_smoke_unix.sh linux <bundle/deb dir> <product name> [wait seconds]
#   desktop_smoke_unix.sh macos <bundle/macos dir> <product name> [wait seconds]
#
# Installs the bundle `cargo tauri build` produced, launches the installed shell with no
# TEKVRA_BIN so it must resolve the `tekvra` sidecar beside itself, and asserts the shell
# stays up, owns a window (Linux, through xwininfo), has webview processes, and spawned the
# sidecar within the launch window (the explicit window theme keeps tao off the blocking
# portal lookup, so a launch must never take the 25 s D-Bus timeout). Run the Linux smoke
# under `xvfb-run`. Exit code 1 on the first failed assertion.
set -euo pipefail

platform="${1:?usage: desktop_smoke_unix.sh linux|macos <bundle-dir> <product-name> [wait-seconds]}"
bundle_dir="${2:?bundle dir}"
product="${3:?product name}"
wait_seconds="${4:-40}"
max_launch_seconds=20

fail() {
  echo "smoke: $*" >&2
  exit 1
}

if [[ "$platform" == linux ]]; then
  deb="$(find "$bundle_dir" -maxdepth 1 -name '*.deb' | head -n 1)"
  [[ -n "$deb" ]] || fail "no .deb under $bundle_dir"
  package="$(dpkg-deb -f "$deb" Package)"
  # The installer file names carry spaces (`Tekvra Desktop_...deb`); apt splits its
  # arguments on whitespace and cannot take the file as one selector, so install a
  # space-free copy from an absolute path.
  staged="/tmp/tekvra-desktop-smoke.deb"
  cp "$deb" "$staged"
  echo "installing $deb ($package)"
  sudo apt-get install -y --no-install-recommends "$staged" >/dev/null
  app="$(dpkg -L "$package" | grep -E '/tekvra-desktop$' | head -n 1)"
  [[ -n "$app" ]] || fail "installed shell not found in package $package"
  sidecar_path="$(dpkg -L "$package" | grep -E '/tekvra$' | head -n 1)"
  [[ -n "$sidecar_path" ]] || fail "sidecar not shipped in package $package"
  webview_pattern='WebKit(Web|Network)Process'
  # Headless Xvfb has no GPU: keep WebKitGTK on its software compositor.
  export WEBKIT_DISABLE_COMPOSITING_MODE=1
elif [[ "$platform" == macos ]]; then
  # The macOS bundler ships only the dmg (the intermediate .app is cleaned after the dmg
  # is written), so attach the image and run the app from the mounted volume.
  dmg="$(find "$bundle_dir" -maxdepth 1 -name '*.dmg' | head -n 1)"
  [[ -n "$dmg" ]] || fail "no .dmg under $bundle_dir"
  mount_dir="$(mktemp -d)"
  hdiutil attach "$dmg" -mountpoint "$mount_dir" -nobrowse -quiet
  app_bundle="$(find "$mount_dir" -maxdepth 1 -name '*.app' | head -n 1)"
  [[ -n "$app_bundle" ]] || fail "no .app inside $dmg"
  app="$app_bundle/Contents/MacOS/tekvra-desktop"
  sidecar_path="$app_bundle/Contents/MacOS/tekvra"
  [[ -x "$app" ]] || fail "installed shell missing: $app"
  [[ -x "$sidecar_path" ]] || fail "sidecar missing: $sidecar_path"
  webview_pattern='com.apple.WebKit'
else
  fail "unknown platform '$platform'"
fi
echo "installed files:"
ls -la "$(dirname "$app")"

unset TEKVRA_BIN
start="$(date +%s)"
"$app" > /tmp/tekvra-desktop-smoke.log 2>&1 &
shell=$!
sidecar_pid=""
deadline=$((start + wait_seconds))
while (( $(date +%s) < deadline )); do
  if ! kill -0 "$shell" 2>/dev/null; then
    cat /tmp/tekvra-desktop-smoke.log
    fail "the installed shell exited early"
  fi
  sidecar_pid="$(pgrep -P "$shell" -x tekvra 2>/dev/null | head -n 1 || true)"
  [[ -n "$sidecar_pid" ]] && break
  sleep 0.5
done
elapsed=$(( $(date +%s) - start ))
echo "sidecar appeared after ${elapsed}s (pid ${sidecar_pid:-none})"

cleanup() {
  if [[ -n "${mount_dir:-}" ]]; then
    hdiutil detach "$mount_dir" -force -quiet || true
    rmdir "$mount_dir" 2>/dev/null || true
  fi
  kill "$shell" 2>/dev/null || true
  for _ in 1 2 3 4 5 6 7 8 9 10; do
    kill -0 "$shell" 2>/dev/null || break
    sleep 0.5
  done
  kill -9 "$shell" 2>/dev/null || true
  wait "$shell" 2>/dev/null || true
  cat /tmp/tekvra-desktop-smoke.log
}
trap cleanup EXIT

[[ -n "$sidecar_pid" ]] || fail "the sidecar backend was not launched: resolve_binary missed it"
if (( elapsed > max_launch_seconds )); then
  fail "the sidecar took ${elapsed}s to appear (limit ${max_launch_seconds}s): the window build blocked"
fi

if [[ "$platform" == linux ]]; then
  # The window exists once the shell maps it on the X server; its title is the configured one.
  window=""
  for _ in $(seq 1 40); do
    window="$(xwininfo -root -tree 2>/dev/null | grep -E '"Tekvra"' | head -n 1 || true)"
    [[ -n "$window" ]] && break
    sleep 0.5
  done
  echo "window: ${window:-none}"
  [[ -n "$window" ]] || fail "the installed shell maps no window titled Tekvra"
fi

webviews="$(pgrep -f "$webview_pattern" 2>/dev/null | wc -l | tr -d ' ')"
echo "webview processes: $webviews"
(( webviews >= 1 )) || fail "no webview process matched $webview_pattern"

echo "smoke: ok"
