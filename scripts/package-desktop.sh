#!/usr/bin/env bash
# Package a release build and both host binaries. The installer and CI use the same layout.
set -euo pipefail
out=${1:?pass an empty output folder}
mkdir -p "$out"
out=$(cd "$out" && pwd -P)
cd "$(dirname "$0")/.."
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$PWD/target}
release=$CARGO_TARGET_DIR/release

case $(uname -s) in
  Darwin)
    (cd crates/app && npm exec --yes --package=@tauri-apps/cli@2.13.0 -- tauri bundle --bundles app --no-sign --no-binary-patching)
    app=$out/Cyberspace.app
    mv "$release/bundle/macos/Cyberspace.app" "$app"
    bin=$app/Contents/MacOS
    resources=$app/Contents/Resources
    cp "$release/deck" "$bin/deck"
    # The app looks beside its executable. Keep Linux files outside the Mac code directory.
    ln -s ../Resources/host-bin "$bin/host-bin"
    ;;
  Linux)
    bin=$out/cyberspace
    resources=$bin
    mkdir "$bin"
    cp "$release/cyberspace" crates/app/icons/icon.png "$bin/"
    ;;
  *) echo 'Only macOS and Linux are supported.' >&2; exit 1 ;;
esac

mkdir "$resources/host-bin" "$resources/notices"
cp host-bin/deck-linux-{x86_64,aarch64}{,.sha256} "$resources/host-bin/"
cp LICENSE "$resources/notices/"
cp web/vendor/xterm/LICENSE "$resources/notices/xterm.txt"
if [[ -f notices/crates.txt ]]; then cp notices/crates.txt "$resources/notices/"; fi

if [[ $(uname -s) == Darwin ]]; then
  codesign --force --sign - "$bin/deck"
  codesign --force --sign - --entitlements crates/app/entitlements.plist "$app"
else
  # A same-CPU VPS gets the laptop's deck. Use musl so it also runs on Alpine.
  native="$bin/host-bin/deck-linux-$(uname -m)"
  chmod 755 "$native"
  ln "$native" "$bin/deck"
fi
