#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Woflo Labs
# SPDX-License-Identifier: GPL-3.0-or-later
# Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

set -euo pipefail
repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo"
package_id="$(cargo pkgid -p neuron-cli --locked)"
[[ "$package_id" =~ \#([0-9]+\.[0-9]+\.[0-9]+)$ ]] || {
    echo 'could not read the workspace version from cargo' >&2
    exit 2
}
workspace_version="${BASH_REMATCH[1]}"
version="${1:-v$workspace_version}"
[[ "$version" =~ ^v[0-9]+\.[0-9]+\.[0-9]+(-[A-Za-z0-9.-]+)?$ ]] || {
    echo 'version must look like v1.2.3 or v1.2.3-rc1' >&2
    exit 2
}
package_version="${version#v}"
package_version="${package_version%%-*}"
[[ "$package_version" == "$workspace_version" ]] || {
    echo "package version $version does not match workspace v$workspace_version" >&2
    exit 2
}
head="$(git rev-parse HEAD)"
dirty=clean
if [[ -n "$(git status --porcelain)" ]]; then
    dirty=modified
    [[ "${NEURON_ALLOW_DIRTY:-0}" == 1 ]] || {
        echo 'commit the source before packaging a release' >&2
        exit 2
    }
fi

export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$repo/target-lane-release-linux}"
build_line='local Linux release'
if [[ "${NEURON_SKIP_BUILD:-0}" != 1 ]]; then
    # Marks the binaries as a packaged release, which is what lets the in-app updater run.
    NEURON_RELEASE_BUILD=1 cargo build --release -p neuron-app -p neuron-cli --locked
else
    # Prebuilt binaries carry NEURON_RELEASE_BUILD only if they were built with it; nothing
    # in the binary proves it from outside. Say so in the package instead of implying a
    # verified release build.
    build_line='local Linux release (PREBUILT binaries — release marking NOT verified; rebuild without NEURON_SKIP_BUILD=1 to be sure the in-app updater is enabled)'
    echo 'warning: NEURON_SKIP_BUILD=1 — packaging prebuilt binaries without verifying release marking' >&2
fi
cli="$CARGO_TARGET_DIR/release/neuron"
app="$CARGO_TARGET_DIR/release/neuron-app"
for bin in "$cli" "$app"; do
    [[ -x "$bin" ]] || { echo "release binary missing: $bin" >&2; exit 2; }
done
[[ "$("$cli" --version)" == "neuron $workspace_version" ]] || {
    echo "release CLI version does not match package $version" >&2
    exit 2
}
floor="$(readelf -W --version-info "$cli" "$app" | grep -oE 'GLIBC_[0-9]+\.[0-9]+' | sort -Vu | tail -1 || true)"
[[ -n "$floor" ]] || { echo 'could not determine glibc requirement' >&2; exit 2; }

name="neuron-$version-linux-x86_64"
stage="$repo/dist/$name"
mkdir -p "$repo/dist"
case "$stage" in "$repo/dist/"*) ;; *) echo 'stage escaped dist' >&2; exit 2 ;; esac
[[ ! -L "$repo/dist" && ! -L "$stage" ]] || {
    echo 'refusing to package through a symlinked dist path' >&2
    exit 2
}
rm -rf -- "$stage"
mkdir -p "$stage"
cp "$cli" "$app" "$stage/"
cp README.md LICENSE.md THIRD-PARTY-NOTICES.md SECURITY.md "$stage/"
cp -R LICENSES "$stage/"
git ls-files -z -- skills ':(exclude)skills/neuron-promo/**' | while IFS= read -r -d '' asset; do
    mkdir -p "$stage/$(dirname "$asset")"
    cp "$asset" "$stage/$asset"
done
cp packaging/linux/70-neuron.rules "$stage/"
# The GNOME bridge ships with the package: the focus file is what app-aware profiles read, and
# the window/screenshot API is the only route mutter leaves open to anything outside the shell.
# Its README explains each part and how to enable it.
cp -R packaging/linux/gnome-shell "$stage/"
# A __pycache__ here would be a stale .pyc of the bridge's client shipped as part of a release.
rm -rf "$stage"/gnome-shell/__pycache__
printf 'portable\n' > "$stage/portable.flag"
cat > "$stage/SOURCE.txt" <<EOF
Neuron $version — Linux x86_64 app and CLI
Repository: https://github.com/worflor/neuron
Commit: $head
Build: $build_line
Working tree at packaging: $dirty
ELF glibc symbol floor: $floor

Run ./neuron-app for the GUI or ./neuron for the CLI.

Runtime needs, as Fedora 44 / GNOME 50 names them:
  GTK 3, pactl and parec (PipeWire's pulse shim), xclip (clipboard fallback)
  uinput, for synthesized input — a kernel module, not a userspace daemon
  an AppIndicator tray implementation where the desktop has no built-in one
    (GNOME: gnome-shell-extension-appindicator)
  gdbus, busctl, gnome-extensions, python3-gi (for the GNOME Desktop Bridge)

OPTIONAL, on the compositors that support wlr-layer-shell (sway, Hyprland, KDE, wlroots):
  gtk-layer-shell — dlopen'd, so its absence is the overlay falling back to a plain
  window, never a failure to start. Do not make it a hard package dependency.

Elsewhere the names differ: Debian/Ubuntu ship libxkbcommon-x11 as libxkbcommon-x11-0 and
pactl and parec in pulseaudio-utils. Tray chords bind over the X11 protocol itself (no helper
binary); on an Xorg session the tray chord hotkeys need no extension.

For non-root Razer hidraw/evdev access and uinput output, from this directory run:
  sudo modprobe uinput
  sudo install -m 0644 70-neuron.rules /etc/udev/rules.d/70-neuron.rules
  sudo udevadm control --reload-rules && sudo udevadm trigger
Reconnect the device after installing the rule. Persist uinput loading with your
distribution's modules-load mechanism if it is not loaded at boot.

This build has no GitHub Actions provenance attestation. Check SHA256SUMS.txt
against the downloaded archive and review the source commit above. The matching
source and license terms are in the repository.
EOF
tar -czf "$repo/dist/$name.tar.gz" -C "$repo/dist" "$name"
(cd "$repo/dist" && sha256sum "$name.tar.gz" > SHA256SUMS.txt)
echo "Packaged $repo/dist/$name.tar.gz and $repo/dist/SHA256SUMS.txt ($floor)"
