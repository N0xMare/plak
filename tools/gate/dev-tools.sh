#!/usr/bin/env bash
set -euo pipefail
root="$(cd "$(dirname "$0")/../.." && pwd -P)"
# The prefix lives outside target/ so `cargo clean` does not destroy the tools.
source "$root/tools/gate/dev-tools-prefix.sh"
# Only readers may borrow the launch checkout's tools.
if [[ ${1:-} == install ]]; then
  prefix=${PLAK_DEV_TOOLS:-$root/.dev-tools}
else
  prefix=$(plak_dev_tools_prefix "$root")
fi
export PATH="$prefix/bin:$PATH"

fail() {
  printf 'error: %s\n' "$*" >&2
  exit 2
}

pin_version() {
  local tool version rest
  while read -r tool version rest; do
    if [[ "$tool" == "$1" ]]; then
      printf '%s\n' "$version"
      return
    fi
  done <"$root/tools/gate/dev-tools.pins"
}
nextest_version="$(pin_version cargo-nextest)"
deny_version="$(pin_version cargo-deny)"
ruff_version="$(pin_version ruff)"
bindgen_version="$(pin_version wasm-bindgen-cli)"
worker_version="$(pin_version workerd)"
wasm_opt_version="$(pin_version wasm-opt)"
[[ -n "$nextest_version" && -n "$deny_version" && -n "$ruff_version" ]] \
  || fail 'tools/gate/dev-tools.pins does not pin cargo-nextest, cargo-deny and ruff'

require_python() {
  command -v python3 >/dev/null 2>&1 || fail 'Python 3.11+ is required; put a working python3 on PATH'
  python3 -c 'import sys; raise SystemExit(sys.version_info < (3, 11))' >/dev/null 2>&1 || fail 'python3 is unusable or older than 3.11; put a working Python 3.11+ on PATH'
}

require_version() {
  local label="$1" minimum="$2" output major minor patch min_major min_minor min_patch
  shift 2
  output="$("$@" 2>/dev/null)" || fail "$label is unavailable; run just dev-tools install"
  [[ "$output" =~ ([0-9]+)\.([0-9]+)\.([0-9]+) ]] || fail "$label returned an unrecognized version; run just dev-tools install"
  major="${BASH_REMATCH[1]}"; minor="${BASH_REMATCH[2]}"; patch="${BASH_REMATCH[3]}"
  IFS=. read -r min_major min_minor min_patch <<< "$minimum"
  if (( 10#$major < 10#$min_major || (10#$major == 10#$min_major && 10#$minor < 10#$min_minor) || (10#$major == 10#$min_major && 10#$minor == 10#$min_minor && 10#$patch < 10#$min_patch) )); then
    fail "$label $minimum or newer is required; run just dev-tools install"
  fi
}

# Ruff is exact: a newer formatter can rewrite the tree the pin does not.
require_exact_version() {
  local label="$1" expected="$2" output
  shift 2
  output="$("$@" 2>/dev/null)" || fail "$label is unavailable; run just dev-tools install"
  [[ "$output" =~ ([0-9]+)\.([0-9]+)\.([0-9]+) ]] || fail "$label returned an unrecognized version; run just dev-tools install"
  if [[ "${BASH_REMATCH[1]}.${BASH_REMATCH[2]}.${BASH_REMATCH[3]}" != "$expected" ]]; then
    fail "$label $expected is required exactly; run just dev-tools install"
  fi
}

# Without jj the jj tests return early and pass, so its absence fails here.
require_jj() {
  "$(plak_test_jj "$root")" --version >/dev/null 2>&1 \
    || fail 'jj is unavailable, so jj tests would pass without running; put jj on PATH, set PLAK_TEST_JJ or run just dev-tools install'
}

# Keep matching pins regardless of whether Cargo or install-archive.py installed them.
install_crate() {
  local crate="$1" version="$2" binary="${3:-$1}" installed
  installed="$("$prefix/bin/$binary" --version 2>/dev/null)" || true
  read -r _ installed _ <<<"$installed"
  if [[ "$installed" == "$version" ]]; then
    printf '%s %s is already installed.\n' "$crate" "$version"
    return
  fi
  local target='' archive
  case "$(uname -s)-$(uname -m)" in
    Linux-x86_64) target=x86_64-unknown-linux-musl ;;
    Darwin-arm64) target=aarch64-apple-darwin ;;
  esac
  archive=$(awk -v tool="$crate" -v v="$version" -v t="$target" \
    'NF == 5 && $1 == tool && $2 == v && $3 == t {print $4, $5; exit}' tools/gate/dev-tools.pins)
  if [[ -n $archive ]]; then
    local digest url
    read -r digest url <<<"$archive"
    if python3 tools/dev/install-archive.py "$prefix/bin/$binary" "$digest" "$url"; then
      return
    elif [[ $? != 75 ]]; then
      fail "invalid release archive for $crate"
    fi
    # Cargo refuses to replace an older binary installed outside its registry.
    rm -f "$prefix/bin/$binary"
    echo "Download unavailable; building $crate from source." >&2
  fi
  CARGO_TARGET_DIR="$build_dir" cargo install --locked --root "$prefix" --version "$version" "$crate"
}

plak_has_rust_target() {
  local target=$1 sysroot installed file
  [[ -n $target ]] || return 1
  # A host rustup may describe a different compiler than the active Nix toolchain.
  if sysroot=$(rustc --print sysroot 2>/dev/null) && [[ -n $sysroot && -d "$sysroot/lib/rustlib" ]]; then
    for file in "$sysroot/lib/rustlib/$target/lib"/libcore-*.rlib; do
      [[ -f $file ]] && return 0
    done
    return 1
  fi
  installed=$(rustup target list --installed 2>/dev/null) || return 1
  grep -Fxq -- "$target" <<<"$installed" || return 1
}

# ring compiles C for wasm32. Apple's ar can succeed but discard the object.
require_wasm_clang() (
  source "$root/tools/gate/wasm-clang.sh"
  plak_wasm_clang
  local cc=${CC_wasm32_unknown_unknown:-clang}
  local object scratch ar
  command -v "$cc" >/dev/null 2>&1 \
    || fail "a Clang with the wasm32 target is required for plakd-cloudflare; set CC_wasm32_unknown_unknown"
  scratch=$(mktemp -d)
  trap 'rm -rf "$scratch"' EXIT
  object="$scratch/probe.o"
  printf 'int plak_wasm_probe;\n' | "$cc" --target=wasm32-unknown-unknown -x c -c -o "$object" - 2>/dev/null \
    || fail "$cc cannot target wasm32-unknown-unknown; install LLVM Clang and set CC_wasm32_unknown_unknown"
  if [[ $OSTYPE == darwin* ]]; then
    ar=${AR_wasm32_unknown_unknown:-$(rustc --print target-libdir)/../bin/llvm-ar}
  else
    ar=${AR_wasm32_unknown_unknown:-ar}
  fi
  command -v "$ar" >/dev/null 2>&1 \
    || fail "wasm32 archiver $ar is unavailable; run just dev-tools install or set AR_wasm32_unknown_unknown to llvm-ar"
  if ! "$ar" crs "$scratch/probe.a" "$object" || ! "$ar" p "$scratch/probe.a" probe.o | cmp -s "$object" -; then
    fail "$ar cannot archive wasm32 objects; unset AR_wasm32_unknown_unknown and run just dev-tools install"
  fi
  if [[ $OSTYPE == darwin* ]]; then
    # The macOS build scripts pass the checked path to cc-rs.
    printf '%s\n' "$ar"
  fi
)

usage='usage: dev-tools.sh check|check-nextest|install|deny|check-cloudflare|check-wasm-clang|check-rust-target TARGET'
case "${1:-check}" in
  check|check-shared)
    [[ $# -le 1 ]] || fail "$usage"
    require_python
    if [[ ${1:-} == check-shared ]]; then
      require_exact_version cargo-nextest "$nextest_version" cargo nextest --version
      require_exact_version cargo-deny "$deny_version" cargo deny --version
    else
      require_version cargo-nextest "$nextest_version" cargo nextest --version
    fi
    require_exact_version ruff "$ruff_version" ruff --version
    require_jj
    printf 'Development prerequisites are available.\n'
    ;;
  check-nextest)
    [[ $# -eq 1 ]] || fail "$usage"
    require_version cargo-nextest "$nextest_version" cargo nextest --version
    printf 'cargo-nextest %s or newer is available.\n' "$nextest_version"
    ;;
  check-rust-target)
    [[ $# -eq 2 ]] || fail 'usage: dev-tools.sh check-rust-target TARGET'
    plak_has_rust_target "$2"
    ;;
  check-wasm-clang)
    [[ $# -eq 1 ]] || fail 'usage: dev-tools.sh check-wasm-clang'
    require_wasm_clang
    ;;
  check-cloudflare)
    [[ $# -eq 1 ]] || fail 'usage: dev-tools.sh check-cloudflare'
    require_wasm_clang >/dev/null
    [[ -n "$worker_version" && "$(workerd --version 2>/dev/null)" == "workerd $worker_version" ]] \
      || fail "workerd $worker_version is required; run just dev-tools install"
    [[ -n "$wasm_opt_version" && "$(wasm-opt --version 2>/dev/null)" == "wasm-opt version $wasm_opt_version (version_$wasm_opt_version)" ]] \
      || fail "wasm-opt $wasm_opt_version is required; run just dev-tools install"
    [[ -n "$bindgen_version" && "$(wasm-bindgen --version 2>/dev/null)" == "wasm-bindgen $bindgen_version" ]] \
      || fail "wasm-bindgen $bindgen_version is required; run just dev-tools install"
    plak_has_rust_target wasm32-unknown-unknown \
      || fail 'wasm32-unknown-unknown is required; run just dev-tools install'
    ;;
  deny)
    [[ $# -eq 1 ]] || fail "$usage"
    require_version cargo-deny "$deny_version" cargo deny --version
    cd "$root"
    exec cargo deny check --config "$root/.config/deny.toml" advisories bans licenses sources
    ;;
  bootstrap-just)
    [[ $# -eq 1 ]] || fail 'usage: dev-tools.sh bootstrap-just'
    cd "$root"
    require_python
    build_dir=$(mktemp -d)
    trap 'rm -rf "$build_dir"' EXIT
    prefix="$HOME/.local"
    install_crate just "$(pin_version just)"
    ;;
  install)
    [[ $# -eq 1 ]] || fail "$usage"
    cd "$root"
    require_python
    command -v cargo >/dev/null 2>&1 || fail 'Cargo is required; install the repository-pinned Rust toolchain'
    if [[ -z ${PLAK_DEV_TOOLS:-} && ( -L $prefix || -L $prefix/bin || -L $prefix/jj ) ]]; then
      fail 'refusing to install through a symlink; set PLAK_DEV_TOOLS explicitly'
    fi
    build_dir="$prefix/build"
    mkdir -p "$build_dir"
    install_crate cargo-nextest "$nextest_version"
    install_crate cargo-deny "$deny_version"
    install_crate ruff "$ruff_version"
    python3 tools/gate/check_public_compile.py --fetch
    [[ -n "$bindgen_version" ]] || fail 'tools/gate/dev-tools.pins does not pin wasm-bindgen-cli'
    install_crate wasm-bindgen-cli "$bindgen_version" wasm-bindgen
    python3 tools/gate/install_cloudflare_tools.py "$prefix"
    python3 tools/dev/jj-tools.py install "$prefix"
    if ! plak_has_rust_target wasm32-unknown-unknown; then
      command -v rustup >/dev/null 2>&1 || fail 'use nix develop or install wasm32-unknown-unknown in your Rust toolchain'
      rustup target add wasm32-unknown-unknown
      plak_has_rust_target wasm32-unknown-unknown \
        || fail 'active rustc still lacks wasm32-unknown-unknown; use nix develop or install the target in the active toolchain'
    fi
    if [[ $OSTYPE == darwin* ]] && ! require_wasm_clang >/dev/null 2>&1; then
      if command -v rustup >/dev/null 2>&1; then rustup component add llvm-tools; fi
      require_wasm_clang >/dev/null
    fi
    printf 'Installed verification tools in %s/bin and the rustc target wasm32-unknown-unknown; the gates and just dev-tools deny use this prefix.\n' "$prefix"
    ;;
  -h|--help)
    printf '%s\n' "$usage"
    printf 'Install pins: cargo-nextest %s, cargo-deny %s, ruff %s, wasm-bindgen-cli %s. Installation is explicit and repository-local.\n' "$nextest_version" "$deny_version" "$ruff_version" "$bindgen_version"
    ;;
  *) fail "$usage" ;;
esac
