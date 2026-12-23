#!/usr/bin/env bash
set -euo pipefail
root="$(cd "$(dirname "$0")/../.." && pwd -P)"
# The prefix lives outside target/ so `cargo clean` does not destroy the tools.
source "$root/tools/gate/dev-tools-prefix.sh"
prefix="$(plak_dev_tools_prefix "$root")"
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

# A prefix binary already at the pin stays: cargo install refuses to replace a
# binary it did not install, such as the release archive `.agents/setup` unpacks.
install_crate() {
  local crate="$1" version="$2" binary="${3:-$1}" installed
  installed="$("$prefix/bin/$binary" --version 2>/dev/null)" || true
  read -r _ installed _ <<<"$installed"
  if [[ "$installed" == "$version" ]]; then
    printf '%s %s is already installed.\n' "$crate" "$version"
    return
  fi
  CARGO_TARGET_DIR="$prefix/build" cargo install --locked --root "$prefix" --version "$version" "$crate"
}

# ring compiles C for wasm32. Apple's ar can succeed but discard the object.
require_wasm_clang() (
  source "$root/tools/gate/wasm-clang.sh"
  plak_wasm_clang
  local cc=${CC_wasm32_unknown_unknown:-clang}
  local object=/dev/null scratch ar
  command -v "$cc" >/dev/null 2>&1 \
    || fail "a Clang with the wasm32 target is required for plakd-cloudflare; set CC_wasm32_unknown_unknown"
  if [[ $OSTYPE == darwin* ]]; then
    scratch=$(mktemp -d)
    trap 'rm -rf "$scratch"' EXIT
    object="$scratch/probe.o"
  fi
  printf 'int plak_wasm_probe;\n' | "$cc" --target=wasm32-unknown-unknown -x c -c -o "$object" - 2>/dev/null \
    || fail "$cc cannot target wasm32-unknown-unknown; install LLVM Clang and set CC_wasm32_unknown_unknown"
  if [[ $OSTYPE == darwin* ]]; then
    ar=${AR_wasm32_unknown_unknown:-$(rustc --print target-libdir)/../bin/llvm-ar}
    command -v "$ar" >/dev/null 2>&1 \
      || fail "wasm32 archiver $ar is unavailable; run just dev-tools install or set AR_wasm32_unknown_unknown to llvm-ar"
    "$ar" crs "$scratch/probe.a" "$object" && "$ar" p "$scratch/probe.a" probe.o | cmp -s "$object" - \
      || fail "$ar cannot archive wasm32 objects; unset AR_wasm32_unknown_unknown and run just dev-tools install"
    # The macOS build scripts pass the checked path to cc-rs.
    printf '%s\n' "$ar"
  fi
)

case "${1:-check}" in
  check)
    [[ $# -le 1 ]] || fail 'usage: dev-tools.sh check|check-nextest|install|deny'
    require_python
    require_version cargo-nextest "$nextest_version" cargo nextest --version
    require_exact_version ruff "$ruff_version" ruff --version
    require_jj
    printf 'Development prerequisites are available.\n'
    ;;
  check-nextest)
    [[ $# -eq 1 ]] || fail 'usage: dev-tools.sh check|check-nextest|install|deny'
    require_version cargo-nextest "$nextest_version" cargo nextest --version
    printf 'cargo-nextest %s or newer is available.\n' "$nextest_version"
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
    rustup target list --installed | grep -qx wasm32-unknown-unknown \
      || fail 'wasm32-unknown-unknown is required; run just dev-tools install'
    ;;
  deny)
    [[ $# -eq 1 ]] || fail 'usage: dev-tools.sh check|check-nextest|install|deny'
    require_version cargo-deny "$deny_version" cargo deny --version
    cd "$root"
    exec cargo deny check --config "$root/.config/deny.toml" advisories bans licenses sources
    ;;
  install)
    [[ $# -eq 1 ]] || fail 'usage: dev-tools.sh check|check-nextest|install|deny'
    cd "$root"
    require_python
    command -v cargo >/dev/null 2>&1 || fail 'Cargo is required; install the repository-pinned Rust toolchain'
    mkdir -p "$prefix" "$prefix/build"
    install_crate cargo-nextest "$nextest_version"
    install_crate cargo-deny "$deny_version"
    install_crate ruff "$ruff_version"
    python3 tools/gate/check_public_compile.py --fetch
    [[ -n "$bindgen_version" ]] || fail 'tools/gate/dev-tools.pins does not pin wasm-bindgen-cli'
    install_crate wasm-bindgen-cli "$bindgen_version" wasm-bindgen
    python3 tools/gate/install_cloudflare_tools.py "$prefix"
    python3 tools/dev/jj-tools.py install "$prefix"
    command -v rustup >/dev/null 2>&1 || fail 'rustup is required to install the wasm32-unknown-unknown target; install the repository-pinned Rust toolchain'
    rustup target add wasm32-unknown-unknown
    if [[ $OSTYPE == darwin* ]]; then
      rustup component add llvm-tools
      require_wasm_clang >/dev/null
    fi
    printf 'Installed verification tools in %s/bin and the rustc target wasm32-unknown-unknown; the gates and just dev-tools deny use this prefix.\n' "$prefix"
    ;;
  -h|--help)
    printf 'usage: dev-tools.sh check|check-nextest|install|deny (or check-cloudflare, check-wasm-clang)\n'
    printf 'Install pins: cargo-nextest %s, cargo-deny %s, ruff %s, wasm-bindgen-cli %s. Installation is explicit and repository-local.\n' "$nextest_version" "$deny_version" "$ruff_version" "$bindgen_version"
    ;;
  *) fail 'usage: dev-tools.sh check|check-nextest|install|deny' ;;
esac
