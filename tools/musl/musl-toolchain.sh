# Sourced by tools/musl/musl-native.sh and tools/build/shipping-artifacts.sh:
# checks the pinned Rust 1.100.0 native Linux x86_64 musl prerequisites and exports the compiler,
# linker and CARGO_BUILD_TARGET for x86_64-unknown-linux-musl.
if [[ "$(uname -s)" != Linux || "$(uname -m)" != x86_64 ]]; then
  echo "native musl build requires a Linux x86_64 host" >&2
  exit 2
fi
plak_has_musl_target() {
  local root installed
  root=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P) || return 1
  if [[ -f $root/tools/gate/dev-tools.sh ]]; then
    bash "$root/tools/gate/dev-tools.sh" check-rust-target x86_64-unknown-linux-musl
  else
    # Standalone shipping script copies may not include the development gates.
    installed=$(rustup target list --installed 2>/dev/null) || return 1
    grep -Fxq x86_64-unknown-linux-musl <<<"$installed"
  fi
}
if ! plak_has_musl_target; then
  echo "missing Rust musl target: use nix develop or run rustup target add x86_64-unknown-linux-musl" >&2
  exit 2
fi
export CC_x86_64_unknown_linux_musl="${CC_x86_64_unknown_linux_musl-musl-gcc}"
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER="${CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER-rust-lld}"
for name in CC_x86_64_unknown_linux_musl CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER; do
  # Rustc adds its own linker-tools directory to PATH when resolving rust-lld.
  if [[ "$name" == CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER && "${!name}" == rust-lld ]]; then
    continue
  fi
  if ! command -v "${!name}" >/dev/null; then
    echo "missing musl compiler/linker: $name=${!name} (set $name to an executable)" >&2
    exit 2
  fi
done
# Nix musl-gcc injects a dynamic loader for static PIE; rust-lld links it natively.
export CARGO_BUILD_TARGET=x86_64-unknown-linux-musl
