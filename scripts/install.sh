#!/usr/bin/env bash
# Install Cyberspace on your laptop, not on the VPS.
# On macOS, installation requires write access to /Applications.
# Start with Bash, curl, tar with gzip, and either sha256sum or shasum.
#
# Laptop dependencies (both modes by default):
#   Always: Git, plus WebKitGTK 4.1 on Linux.
#   --local: tmux 3.2 or newer to run agents on this laptop.
#   --vps: OpenSSH (ssh and scp) and Mutagen for remote access and file sync.
#
# Run bash scripts/install.sh --deps to install missing dependencies. Without
# --deps, the installer reports missing tools so you can install them yourself.
# It uses Homebrew on macOS or sudo with apt-get, dnf, pacman or zypper on Linux.
# On Linux, --deps installs Mutagen separately in ~/.local/bin.
#
# Only source builds (--source or no matching release) need build tools:
#   macOS: install Apple's command line tools with xcode-select --install.
#   Linux: C/C++, make, xz, pkg-config, and WebKitGTK 4.1 and librsvg headers.
#   Both: Node.js (22.18 through 22.x or 24+), npm, Rust 1.86+ with rustup,
#   Zig and cargo-zigbuild. With --deps, scripts/source-tools.sh installs missing
#   build tools and adds both Linux musl targets (x86_64 and aarch64) for deck.
#
# Keep the entry point last: a truncated curl download must not start an install.
set -euo pipefail

usage() {
  cat <<'EOF'
Usage: install.sh [--deps] [--local | --vps] [--source] | --uninstall
  --deps       Install missing dependencies. Without it, show what is missing.
  --local      Only check dependencies for running agents on this laptop.
  --vps        Only check laptop dependencies for running agents on a VPS.
  --source     Clone main and build instead of downloading a release.
  --uninstall  Remove the desktop install, not settings, agents or dependencies.
EOF
}

fail() { printf 'Cyberspace: %s\n' "$*" >&2; exit 1; }
have() { command -v "$1" >/dev/null 2>&1; }
exists() { [[ -e $1 || -L $1 ]]; }

# Never let curl read a local config or follow a redirect to plain HTTP.
fetch() {
  curl -q -sSL --proto '=https' --proto-redir '=https' --connect-timeout 20 "$@"
}

verify() {
  local got
  got=$("${hash[@]}" < "$1")
  [[ $2 =~ ^[a-f0-9]{64}$ && ${got%% *} == "$2" ]] || fail "SHA-256 mismatch for ${1##*/}."
}

# A genuine missing release or asset is the only automatic route to a source build.
release() {
  local status tag base expected
  status=$(fetch -o "$work/latest.json" -w '%{http_code}' "https://api.github.com/repos/$repo/releases/latest")
  case $status in
    404) source_build=1; return ;;
    200) ;;
    *) fail "GitHub release lookup returned HTTP $status. Retry later or use --source." ;;
  esac
  tag=$(sed -n 's/^.*"tag_name":[[:space:]]*"\([^"]*\)".*/\1/p' "$work/latest.json")
  [[ $tag =~ ^v[0-9][a-zA-Z0-9.+_-]*$ ]] || fail 'Invalid release tag from GitHub.'
  base="https://github.com/$repo/releases/download/$tag"
  printf 'Downloading %s for %s...\n' "$tag" "$target"
  status=$(fetch -o "$work/$asset" -w '%{http_code}' "$base/$asset")
  case $status in
    404) source_build=1; return ;;
    200) ;;
    *) fail "Download returned HTTP $status." ;;
  esac
  fetch -f -o "$work/SHA256SUMS" "$base/SHA256SUMS"
  expected=$(awk -v file="$asset" '$2 == file { n++; if (NF == 2) sum=$1 } END { if (n != 1) exit 1; print sum }' "$work/SHA256SUMS") ||
    fail "Expected one checksum for $asset."
  verify "$work/$asset" "$expected"
}

has_webkit() {
  local ld
  if have pkg-config && pkg-config --exists webkit2gtk-4.1; then return 0; fi
  for ld in /sbin/ldconfig /usr/sbin/ldconfig; do
    if [[ -x $ld ]] && "$ld" -p | grep 'libwebkit2gtk-4\.1\.so' >/dev/null; then return 0; fi
  done
  compgen -G '/usr/lib*/libwebkit2gtk-4.1.so*' >/dev/null || compgen -G '/usr/lib/*/libwebkit2gtk-4.1.so*' >/dev/null
}

tmux_ok() {
  local version
  version=$(tmux -V 2>/dev/null) || return 1
  [[ $version =~ ([0-9]+)\.([0-9]+) ]] || return 1
  (( BASH_REMATCH[1] > 3 || (BASH_REMATCH[1] == 3 && BASH_REMATCH[2] >= 2) ))
}

# On Linux, download the official distribution separately. It is not part of the app.
install_mutagen() {
  local file sum
  case $target in
    linux-x86_64) file=mutagen_linux_amd64_v0.18.1.tar.gz; sum=7735286c778cc438418209f24d03a64f3a0151c8065ef0fe079cfaf093af6f8f ;;
    linux-aarch64) file=mutagen_linux_arm64_v0.18.1.tar.gz; sum=bcba735aebf8cbc11da9b3742118a665599ac697fa06bc5751cac8dcd540db8a ;;
  esac
  if exists "$links/mutagen" || exists "$links/mutagen-agents.tar.gz"; then
    fail "Existing Mutagen files in $links. Add it to PATH or install Mutagen yourself."
  fi
  fetch -f -o "$work/$file" "https://github.com/mutagen-io/mutagen/releases/download/v0.18.1/$file"
  verify "$work/$file" "$sum"
  mkdir -p "$links"
  tar -xzf "$work/$file" -C "$work" mutagen mutagen-agents.tar.gz
  install -m 600 "$work/mutagen-agents.tar.gz" "$links/"
  install -m 700 "$work/mutagen" "$links/"
  if ! have mutagen; then
    printf 'For VPS sync, add %s to your login PATH and restart Cyberspace.\n' "$links"
    export PATH="$links:$PATH"
  fi
}

dependencies() {
  local pm='' p missing=0 need_mutagen=0
  local -a packages=() command=()
  if [[ $os == Darwin ]]; then
    pm=brew
  else
    for p in apt-get dnf pacman zypper; do
      if have "$p"; then pm=$p; break; fi
    done
  fi
  if ! git --version >/dev/null 2>&1; then packages+=(git); fi
  if [[ $mode != vps ]] && ! tmux_ok; then
    if [[ $pm == brew ]] && have tmux; then
      if (( deps )); then brew upgrade tmux </dev/null; else fail 'Run brew upgrade tmux or pass --deps.'; fi
    else
      packages+=(tmux)
    fi
  fi
  if [[ $mode != local ]]; then
    if ! have mutagen && [[ -x $links/mutagen ]]; then
      printf 'For VPS sync, add %s to your login PATH.\\n' "$links"
      export PATH="$links:$PATH"
    fi
    if ! have ssh || ! have scp; then
      case $pm in
        apt-get) packages+=(openssh-client) ;;
        dnf) packages+=(openssh-clients) ;;
        *) packages+=(openssh) ;;
      esac
    fi
    if ! have mutagen; then
      if [[ $os == Darwin ]]; then packages+=(mutagen-io/mutagen/mutagen); else need_mutagen=1; fi
    fi
  fi
  if [[ $os == Linux ]]; then
    if (( source_build )) && ! (have cc && have c++ && have make && have xz && have pkg-config && pkg-config --exists webkit2gtk-4.1 librsvg-2.0); then
      case $pm in
        apt-get) packages+=(build-essential pkg-config libwebkit2gtk-4.1-dev libxdo-dev librsvg2-dev xz-utils) ;;
        dnf) packages+=(gcc gcc-c++ make pkgconf-pkg-config webkit2gtk4.1-devel librsvg2-devel xz) ;;
        pacman) packages+=(base-devel webkit2gtk-4.1 librsvg xz) ;;
        zypper) packages+=(gcc gcc-c++ make pkg-config webkit2gtk3-devel librsvg-devel xz) ;;
        *) fail 'Install a C/C++ toolchain, make, xz, pkg-config and development files for WebKitGTK 4.1 and librsvg.' ;;
      esac
    elif ! has_webkit; then
      case $pm in
        apt-get) packages+=(libwebkit2gtk-4.1-0) ;;
        dnf) packages+=(webkit2gtk4.1) ;;
        pacman) packages+=(webkit2gtk-4.1) ;;
        zypper) packages+=(libwebkit2gtk-4_1-0) ;;
        *) fail 'Install the WebKitGTK 4.1 runtime.' ;;
      esac
    fi
  fi
  if (( ${#packages[@]} )); then
    case $pm in
      brew) command=(brew install) ;;
      apt-get|dnf) command=(sudo "$pm" install -y) ;;
      pacman) command=(sudo pacman -S --needed --noconfirm) ;;
      zypper) command=(sudo zypper --non-interactive install) ;;
      *) fail "Install missing packages: ${packages[*]}" ;;
    esac
    printf 'Missing packages: %s %s\n' "${command[*]}" "${packages[*]}"
    if (( deps )); then
      have "$pm" || fail 'Install Homebrew from https://brew.sh or install the packages yourself.'
      "${command[@]}" "${packages[@]}" </dev/null
    else
      missing=1
    fi
  fi
  if (( need_mutagen )); then
    echo 'VPS sync needs Mutagen 0.18: https://mutagen.io/documentation/introduction/installation/'
    if (( deps )); then install_mutagen; else missing=1; fi
  fi
  (( ! missing )) || fail 'Install the missing tools or pass --deps. Use --local or --vps to check just one mode.'
  git --version >/dev/null || fail 'Git is required.'
  [[ $mode == vps ]] || tmux_ok || fail 'Local agents need tmux 3.2 or newer.'
  [[ $mode == local ]] || { have ssh && have scp && have mutagen; } || fail 'VPS mode needs ssh, scp and Mutagen on PATH.'
  [[ $os == Darwin ]] || has_webkit || fail 'The window needs WebKitGTK 4.1.'
}

build_source() {
  echo 'Building Cyberspace from main, including both Linux VPS binaries.'
  if [[ $os == Darwin ]] && ! xcode-select -p >/dev/null 2>&1; then
    fail 'Install the Apple command line tools with xcode-select --install, then retry.'
  fi
  # Do not let a calling checkout supply a git directory, work tree or hooks.
  for key in "${!GIT_@}"; do unset "$key"; done
  export GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null
  GIT_TERMINAL_PROMPT=0 git -c core.fsmonitor=false -c safe.bareRepository=explicit -c core.hooksPath=/dev/null \
    --no-optional-locks --no-pager clone --depth 1 --branch main --single-branch -- "https://github.com/$repo.git" "$work/src"
  cd "$work/src"
  # The build helper comes from the same checkout as the package scripts.
  source ./scripts/source-tools.sh
  source_tools "$target" "$work" "$deps"
  export CARGO_TARGET_DIR="$work/src/target"
  npm --prefix web ci
  npm --prefix web run build
  sh scripts/build-host-deck.sh
  cargo build --release --locked -p cyberspace --features tauri/custom-protocol
  if [[ $os == Darwin ]]; then cargo build --release --locked -p deck; fi
  bash scripts/package-desktop.sh "$stage"
}

# Treat an install as a unit. Do not replace it if somebody added or changed files.
manifest() (
  cd "$1"
  find . -type f -exec "${hash[@]}" {} + | LC_ALL=C sort
  find . -type l -print | LC_ALL=C sort | while IFS= read -r link; do
    printf '%s -> ' "$link"
    readlink "$link"
  done
)

check_owned() {
  if exists "$app"; then
    [[ -d $app && -O $app && ! -L $app && -f $receipt && ! -L $receipt ]] || fail "Not installed by this script: $app"
    manifest "$app" > "$work/installed"
    cmp -s "$work/installed" "$receipt" || fail "Files changed in $app. Move it aside before continuing."
  fi
}

link_file() {
  if [[ -L $2 && $(readlink "$2") == "$1" ]]; then
    if (( uninstall )); then rm "$2"; fi
  elif (( ! uninstall )); then
    if exists "$2"; then printf 'Keeping unrelated file: %s\n' "$2"; else ln -s "$1" "$2"; fi
  fi
}

shortcuts() {
  if (( ! uninstall )); then mkdir -p "$links"; fi
  link_file "$app$bin/cyberspace" "$links/cyberspace"
  link_file "$app$bin/deck" "$links/deck"
  if [[ $os == Linux ]]; then
    if (( ! uninstall )); then mkdir -p "$data/applications"; fi
    link_file "$app/cyberspace.desktop" "$data/applications/dev.cyberspace.app.desktop"
  fi
}

desktop_entry() {
  local path=${app//\\/\\\\} exe
  # Quote the Exec argument, then escape it as a desktop entry string.
  exe=${path//\"/\\\"}
  exe=${exe//\$/\\\$}
  exe=${exe//\`/\\\`}
  exe=${exe//\\/\\\\}
  exe=${exe//%/%%}
  printf '[Desktop Entry]\nType=Application\nName=Cyberspace\nExec="%s/cyberspace"\nIcon=%s/icon.png\nCategories=Development;\n' \
    "$exe" "$path" > "$stage/$name/cyberspace.desktop"
}

cleanup() {
  if [[ -n $stage ]]; then
    if [[ -d $stage/previous ]] && ! exists "$app"; then
      mv "$stage/previous" "$app" || return 1
    fi
    rm -rf "$stage"
  fi
  rm -rf "$work"
}

main() {
  local login_path=$PATH
  deps=0; source_build=0; uninstall=0; mode=both
  while (( $# )); do
    case $1 in
      --deps) deps=1 ;;
      --local|--vps) [[ $mode == both ]] || fail 'Choose either --local or --vps.'; mode=${1#--} ;;
      --source) source_build=1 ;;
      --uninstall) uninstall=1 ;;
      -h|--help) usage; return ;;
      *) usage >&2; fail "Unknown option: $1" ;;
    esac
    shift
  done
  umask 077
  export LC_ALL=C
  repo=brotherlymite/cyberspace
  os=$(uname -s)
  arch=$(uname -m)
  case $os-$arch in
    Darwin-arm64) target=macos-arm64 ;;
    Darwin-x86_64) target=macos-x86_64 ;;
    Linux-aarch64|Linux-arm64) target=linux-aarch64 ;;
    Linux-x86_64) target=linux-x86_64 ;;
    *) fail "Unsupported system: $os $arch. Use macOS or Linux on ARM64 or x86_64." ;;
  esac
  if have sha256sum; then hash=(sha256sum); elif have shasum; then hash=(shasum -a 256); else fail 'Install sha256sum or shasum.'; fi
  data=${XDG_DATA_HOME:-$HOME/.local/share}
  links=$HOME/.local/bin
  receipt=$data/cyberspace/installed.sha256
  [[ $HOME == /* && $HOME != / && $data == /* && $HOME != *[[:cntrl:]]* ]] || fail 'Expected an absolute home and data directory.'
  if [[ $os == Darwin ]]; then
    parent=/Applications; name=Cyberspace.app; bin=/Contents/MacOS
    [[ -d $parent && -w $parent && -x $parent ]] ||
      fail "Write access to $parent is required. Run the installer from a Mac administrator account."
  else
    parent=$HOME/.local/opt; name=cyberspace; bin=''
  fi
  app=$parent/$name
  stage=''
  work=$(mktemp -d "${TMPDIR:-/tmp}/cyberspace.XXXXXXXX")
  trap cleanup EXIT
  trap 'exit 1' HUP INT TERM
  check_owned
  if (( uninstall )); then
    [[ -f $receipt ]] || { echo 'No install by this script.'; return; }
    shortcuts
    rm -rf "$app"
    rm -f "$receipt"
    echo 'Removed Cyberspace. Settings, backups, dependencies and agents were kept.'
    return
  fi
  asset=cyberspace-$target.tar.gz
  if (( ! source_build )); then release; fi
  dependencies
  mkdir -p "$parent" "${receipt%/*}"
  stage=$(mktemp -d "$parent/.cyberspace.XXXXXXXX")
  if (( source_build )); then
    # Temporary toolchains and the checkout's working directory are for the build only.
    (build_source)
  else
    tar -tzf "$work/$asset" | awk -v root="$name" '
      { sub(/^\.\//, ""); if ($0 == "" || $0 == ".") next }
      $0 ~ /(^|\/)\.\.(\/|$)/ || index($0, root "/") != 1 { exit 1 }' || fail 'Unexpected archive layout.'
    tar -xzf "$work/$asset" -C "$stage"
  fi
  local programs=$stage/$name$bin cpu file
  [[ -f $programs/cyberspace && -x $programs/cyberspace && -f $programs/deck && -x $programs/deck && ! -L $stage/$name ]] ||
    fail 'Incomplete desktop package.'
  for cpu in x86_64 aarch64; do
    file=$programs/host-bin/deck-linux-$cpu
    verify "$file" "$(awk 'NR == 1 { print $1 }' "$file.sha256")"
  done
  if [[ $os == Darwin ]]; then
    # The private staging folder stays 0700. Other users need to read and run the shared app.
    chmod -R a+rX,go-w "$stage/$name"
    codesign --verify --strict --deep "$stage/$name"
  else
    [[ -s $programs/icon.png ]] || fail 'Missing desktop icon.'
    desktop_entry
  fi
  manifest "$stage/$name" > "$work/receipt"
  check_owned
  if exists "$app"; then mv "$app" "$stage/previous"; fi
  mv "$stage/$name" "$app"
  mv "$work/receipt" "$receipt"
  shortcuts
  printf 'Installed %s. Open Cyberspace from your applications or run cyberspace.\n' "$app"
  case :$login_path: in *:"$links":*) ;; *) printf 'For terminal commands, add %s to PATH.\n' "$links" ;; esac
}

main "$@"
