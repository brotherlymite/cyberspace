#!/bin/sh
# Build the static Linux `deck` binaries that the app copies to a remote
# host (SPEC 19, step 3): x86_64 and aarch64, linked with musl through
# cargo-zigbuild. Writes host-bin/deck-linux-<arch> and, next to each, a
# .sha256 file that the app checks before and after the copy.
#
# The app looks for host-bin next to its own program, or in the folder
# named by CYBERSPACE_HOST_BIN.
#
# This script installs nothing. It names the tools that are missing.
set -eu

cd "$(dirname "$0")/.."

missing=0
if ! command -v zig >/dev/null 2>&1; then
  echo "zig is missing. Install it with: brew install zig (macOS), or from https://ziglang.org/download/" >&2
  missing=1
fi
if ! command -v cargo-zigbuild >/dev/null 2>&1; then
  echo "cargo-zigbuild is missing. Install it with: cargo install --locked cargo-zigbuild --version 0.21.8 (the last release that builds on rustc 1.86)" >&2
  missing=1
fi
if command -v rustup >/dev/null 2>&1; then
  installed=$(rustup target list --installed)
  for target in x86_64-unknown-linux-musl aarch64-unknown-linux-musl; do
    if ! printf '%s\n' "$installed" | grep -qx "$target"; then
      echo "The Rust target $target is missing. Add it with: rustup target add $target" >&2
      missing=1
    fi
  done
fi
if command -v sha256sum >/dev/null 2>&1; then
  sum="sha256sum"
elif command -v shasum >/dev/null 2>&1; then
  sum="shasum -a 256"
else
  echo "Neither sha256sum nor shasum was found." >&2
  missing=1
fi
[ "$missing" = 0 ] || exit 1

target_dir=${CARGO_TARGET_DIR:-target}
mkdir -p host-bin
for arch in x86_64 aarch64; do
  target="$arch-unknown-linux-musl"
  cargo zigbuild --release --locked -p deck --target "$target"
  name="deck-linux-$arch"
  cp "$target_dir/$target/release/deck" "host-bin/$name"
  chmod 755 "host-bin/$name"
  (cd host-bin && $sum "$name" >"$name.sha256")
  echo "wrote host-bin/$name and host-bin/$name.sha256"
done
