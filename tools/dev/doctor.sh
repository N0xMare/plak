#!/usr/bin/env bash
set -eu
cd "$(dirname "$0")/../.."
source tools/gate/dev-tools-prefix.sh
prefix=$(plak_dev_tools_prefix "$PWD")
export PATH="$prefix/bin:$PATH" RUSTUP_AUTO_INSTALL=0
failed=0
pass() { printf 'PASS  %s\n' "$*"; }
fail() { printf 'FAIL  %s -> %s\n' "$1" "$2"; failed=1; }
warn() { printf 'WARN  %s -> %s\n' "$1" "$2"; }

channel=$(awk -F'"' '/^channel =/ {print $2}' rust-toolchain.toml)
fix="rustup toolchain install $channel --component clippy,rustfmt"
if version=$(rustc --version 2>/dev/null) && [[ "$version " == "rustc $channel "* ]]; then
  pass "$version"
else
  fail "rustc (need $channel)" "$fix"
fi
for tool in cargo clippy-driver rustfmt; do
  if version=$("$tool" --version 2>/dev/null); then pass "$version"; else fail "$tool" "$fix"; fi
done
required=(wasm32-unknown-unknown)
if [[ $(uname -s)-$(uname -m) == Linux-x86_64 ]]; then required+=(x86_64-unknown-linux-musl); fi
for target in "${required[@]}"; do
  if bash tools/gate/dev-tools.sh check-rust-target "$target"; then
    pass "$target"
  elif command -v rustup >/dev/null 2>&1; then
    fail "$target" "rustup target add $target"
  else
    fail "$target" "use nix develop or install $target in your Rust toolchain"
  fi
done
if ar=$(bash tools/gate/dev-tools.sh check-wasm-clang 2>&1); then
  pass "wasm32 C compiler + archiver ${ar:-${AR_wasm32_unknown_unknown:-ar}}"
elif [[ $OSTYPE == darwin* ]]; then
  fail "$ar" 'brew install llvm && export CC_wasm32_unknown_unknown="$(brew --prefix llvm)/bin/clang" AR_wasm32_unknown_unknown="$(brew --prefix llvm)/bin/llvm-ar"'
else
  fail "$ar" '.agents/setup'
fi

for name in cargo-nextest cargo-deny ruff wasm-bindgen-cli wasm-opt workerd jj; do
  pin=$(awk -v n="$name" '$1 == n {v=$2} END {print v}' tools/gate/dev-tools.pins)
  tool=${name%-cli}
  hint='just dev-tools install'
  if [[ $name == jj ]]; then
    tool=$(plak_test_jj "$PWD")
    pinned_jj="$(plak_dev_tools_prefix "$PWD" jj)/jj/$pin/jj"
    if [[ -x $pinned_jj ]]; then
      printf -v hint 'export PLAK_TEST_JJ=%q' "$pinned_jj"
    else
      printf -v hint 'just dev-tools install && export PLAK_TEST_JJ=%q' "${PLAK_DEV_TOOLS:-$PWD/.dev-tools}/jj/$pin/jj"
    fi
  fi
  path=$(command -v "$tool" || true)
  if [[ -z $path ]] || ! output=$("$path" --version 2>/dev/null); then
    fail "$name ${path:-missing} (pin $pin)" "$hint"
    continue
  fi
  read -r _ actual rest <<<"$output"
  case $name in
    wasm-opt) actual=${rest%% *} ;;
    jj) actual=${actual%%-*} ;;
  esac
  if [[ $actual == "$pin" ]]; then
    pass "$name $actual $path"
  elif [[ $name == jj ]]; then
    warn "$name $actual $path (latest pin $pin)" "$hint"
  else
    fail "$name $actual $path (pin $pin)" 'just dev-tools install'
  fi
done
install_hint() {
  if [[ $OSTYPE == darwin* ]]; then
    echo "brew install $1"
  elif command -v nix >/dev/null; then
    echo "nix shell nixpkgs#${2:-$1}"
  elif command -v apt-get >/dev/null; then
    echo "sudo apt-get install ${2:-$1}"
  elif command -v dnf >/dev/null; then
    echo "sudo dnf install ${2:-$1}"
  elif command -v pacman >/dev/null; then
    echo "sudo pacman -S ${2:-$1}"
  else
    echo "install ${2:-$1} with your system package manager"
  fi
}
for tool in sccache node; do
  if version=$("$tool" --version 2>/dev/null); then
    pass "$tool: $version"
  else
    warn "$tool optional" "$(install_hint "$tool" "${tool/node/nodejs}")"
  fi
done
if python3 -c 'import sys; sys.exit(sys.version_info < (3,11))' 2>/dev/null; then
  pass "$(python3 --version)"
else
  fail 'python3 >= 3.11 (needed for gates)' "$(install_hint python python3)"
fi
exit "$failed"
