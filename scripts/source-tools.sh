# shellcheck shell=bash
# Sourced by install.sh in a fresh checkout. Tool downloads stay in the temporary
# build folder. Do not change the user's default compiler or shell startup files.

get_node() {
  local platform sum
  case $target in
    macos-arm64) platform=darwin-arm64; sum=a1a54f46a750d2523d628d924aab61758a51c9dad3e0238beb14141be9615dd3 ;;
    macos-x86_64) platform=darwin-x64; sum=f2879eb810e25993a0578e5d878930266fd2eafcffe9f2839b3d8db354d4879e ;;
    linux-aarch64) platform=linux-arm64; sum=f44740cd218de8127f1c44c41510a3a740fa5c9c8d1cdce1c3bedada79f3cde7 ;;
    linux-x86_64) platform=linux-x64; sum=dbf5b8665dec15e59e6359a517fefb47b23fdb9152d8def975b9bca3dfc6d355 ;;
  esac
  local node_dir=node-v24.14.0-$platform
  fetch -f -o "$work/node.tar.gz" "https://nodejs.org/dist/v24.14.0/$node_dir.tar.gz"
  verify "$work/node.tar.gz" "$sum"
  tar -xzf "$work/node.tar.gz" -C "$work"
  export PATH="$work/$node_dir/bin:$PATH"
}

get_zig() {
  local platform sum
  case $target in
    macos-arm64) platform=aarch64-macos; sum=39f3dc5e79c22088ce878edc821dedb4ca5a1cd9f5ef915e9b3cc3053e8faefa ;;
    macos-x86_64) platform=x86_64-macos; sum=b0f8bdfb9035783db58dd6c19d7dea89892acc3814421853e5752fe4573e5f43 ;;
    linux-aarch64) platform=aarch64-linux; sum=f7a654acc967864f7a050ddacfaa778c7504a0eca8d2b678839c21eea47c992b ;;
    linux-x86_64) platform=x86_64-linux; sum=24aeeec8af16c381934a6cd7d95c807a8cb2cf7df9fa40d359aa884195c4716c ;;
  esac
  local zig_dir=zig-$platform-0.14.1
  fetch -f -o "$work/zig.tar.xz" "https://ziglang.org/download/0.14.1/$zig_dir.tar.xz"
  verify "$work/zig.tar.xz" "$sum"
  tar -xJf "$work/zig.tar.xz" -C "$work"
  export PATH="$work/$zig_dir:$PATH"
}

get_rust() {
  local host url
  case $target in
    macos-arm64) host=aarch64-apple-darwin ;;
    macos-x86_64) host=x86_64-apple-darwin ;;
    linux-aarch64) host=aarch64-unknown-linux-gnu ;;
    linux-x86_64) host=x86_64-unknown-linux-gnu ;;
  esac
  url=https://static.rust-lang.org/rustup/dist/$host/rustup-init
  fetch -f -o "$work/rustup-init.sha256" "$url.sha256"
  fetch -f -o "$work/rustup-init" "$url"
  verify "$work/rustup-init" "$(awk 'NR == 1 {print $1}' "$work/rustup-init.sha256")"
  chmod 700 "$work/rustup-init"
  export CARGO_HOME="$work/cargo" RUSTUP_HOME="$work/rustup" RUSTUP_TOOLCHAIN=1.86.0
  "$work/rustup-init" -y --profile minimal --no-modify-path --default-toolchain 1.86.0
  export PATH="$CARGO_HOME/bin:$PATH"
}

source_tools() {
  local target=$1 work=$2 deps=$3
  if ! have npm || ! have node || ! node -e 'const [major, minor] = process.versions.node.split(".").map(Number); process.exit(major >= 24 || (major === 22 && minor >= 18) ? 0 : 1)'; then
    (( deps )) || fail 'Building needs Node.js 24 with npm. Install it or pass --deps.'
    get_node
  fi
  if ! have zig; then
    (( deps )) || fail 'Building VPS binaries needs Zig. Install it or pass --deps.'
    get_zig
  fi
  if ! have rustup || ! have cargo || ! rustc --version | awk -F '[ .]' '$2 == 1 && $3 >= 86 {ok=1} END {exit !ok}'; then
    (( deps )) || fail 'Building needs Rust 1.86+ with rustup. Install it or pass --deps.'
    get_rust
  fi
  local installed cpu
  installed=$(rustup target list --installed)
  for cpu in x86_64 aarch64; do
    if ! grep -qxF "$cpu-unknown-linux-musl" <<< "$installed"; then
      (( deps )) || fail "Run rustup target add $cpu-unknown-linux-musl or pass --deps."
      rustup target add "$cpu-unknown-linux-musl"
    fi
  done
  if ! have cargo-zigbuild; then
    (( deps )) || fail 'Run cargo install --locked cargo-zigbuild --version 0.21.8 or pass --deps.'
    cargo install --locked cargo-zigbuild --version 0.21.8 --root "$work/build-tools"
    export PATH="$work/build-tools/bin:$PATH"
  fi
}
