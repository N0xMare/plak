#!/usr/bin/env bash
# Build the shipping executables, plak, plak-gateway, plak-runner and plak-host,
# for this host's release target: x86_64-unknown-linux-musl on Linux (the native
# musl toolchain of tools/musl/musl-toolchain.sh), the native target on Apple
# Silicon. Prints the directory of verified, stripped executables and their
# manifest.json on stdout; reports go to stderr.
#
# Each executable builds in its own Cargo run, so its features resolve as in
# a standalone build. The tree must be clean; physical build paths are
# remapped and refused in the stripped files.
#   --offline   pass Cargo --offline
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P)"
cd "$repo_root"
executables=(plak plak-gateway plak-runner plak-host)
offline=()
case "${1:-}" in
  "") ;;
  --offline) offline=(--offline) ;;
  *) echo "usage: $0 [--offline]" >&2; exit 2 ;;
esac

clean_revision() {
  local revision status
  revision="$(git rev-parse HEAD)" || return 2
  status="$(git status --porcelain --untracked-files=all --ignore-submodules=none)" || return 2
  if [[ -n "$status" ]]; then
    echo "shipping-artifacts: the working tree is not clean; commit or remove changes before building shipping artifacts" >&2
    return 2
  fi
  printf '%s\n' "$revision"
}

if [[ "${RUSTFLAGS+x}" ]]; then
  echo "shipping-artifacts: pass extra rustc flags in CARGO_ENCODED_RUSTFLAGS, not RUSTFLAGS" >&2
  exit 2
fi
PLAK_SOURCE_REVISION="$(clean_revision)"
export PLAK_SOURCE_REVISION
if [[ "$(uname -s)" == Linux ]]; then
  if [[ "${CARGO_BUILD_TARGET:-x86_64-unknown-linux-musl}" != x86_64-unknown-linux-musl ]]; then
    echo "shipping-artifacts: Linux shipping builds require x86_64-unknown-linux-musl" >&2
    exit 2
  fi
  export CARGO_BUILD_TARGET=x86_64-unknown-linux-musl
  source tools/musl/musl-toolchain.sh
fi
# An explicit target applies Rust flags to shipping code, not host build
# scripts and proc macros. Keep Cargo's native target when not overridden.
triple="${CARGO_BUILD_TARGET:-$(rustc -vV | sed -n 's/^host: //p')}"
export CARGO_BUILD_TARGET="${triple:?could not determine Rust target}"
# Linkage proof needs raw symbols; strip only the staged shipping copies.
export CARGO_PROFILE_RELEASE_STRIP=debuginfo
target_dir="${CARGO_TARGET_DIR:-$repo_root/target}"
[[ "$target_dir" == /* ]] || target_dir="$repo_root/$target_dir"
cargo_home="${CARGO_HOME:-$HOME/.cargo}"
mkdir -p "$cargo_home" "$target_dir"
cargo_home="$(cd "$cargo_home" && pwd -P)"
target_dir="$(cd "$target_dir" && pwd -P)"
export CARGO_HOME="$cargo_home" CARGO_TARGET_DIR="$target_dir"
c_flags_var="CFLAGS_${triple//-/_}"
cxx_flags_var="CXXFLAGS_${triple//-/_}"
for path in "$cargo_home" "$repo_root" "$target_dir"; do
  case "$path" in *"="*|*$'\n'*)
    echo "shipping-artifacts: paths containing '=' or a newline cannot be remapped" >&2
    exit 2 ;;
  esac
done
# Order by length so overlapping prefixes get the most specific match last.
# Bash's %q and cc's shlex keep a prefix containing spaces one C argument.
maps="$(python3 -c 'import sys; print(*sorted(sys.argv[1:], key=lambda mapping: len(mapping.split("=")[0])), sep="\n")' \
  "$cargo_home=/cargo" "$repo_root=/plak" "$target_dir=/target")"
while IFS= read -r map; do
  CARGO_ENCODED_RUSTFLAGS="${CARGO_ENCODED_RUSTFLAGS:+$CARGO_ENCODED_RUSTFLAGS$'\x1f'}--remap-path-prefix=$map"
  printf -v escaped '%q' "-ffile-prefix-map=$map"
  printf -v "$c_flags_var" '%s' "${!c_flags_var:+${!c_flags_var} }$escaped"
  printf -v "$cxx_flags_var" '%s' "${!cxx_flags_var:+${!cxx_flags_var} }$escaped"
done <<<"$maps"
export CARGO_ENCODED_RUSTFLAGS CC_SHELL_ESCAPED_FLAGS=1 "${c_flags_var?}" "${cxx_flags_var?}"

for name in "${executables[@]}"; do
  cargo build --locked ${offline[@]+"${offline[@]}"} -p "$name" --profile release >&2
done
built="$target_dir/$triple/release"
for name in "${executables[@]}"; do
  if [[ ! -x "$built/$name" ]]; then
    echo "shipping-artifacts: cargo did not write $built/$name" >&2
    exit 2
  fi
done
python3 tools/build/check-artifact-linkage.py "$built" --target "$triple" >&2

output_dir="$built/stripped"
mkdir -p "$output_dir"
rm -f "$output_dir/manifest.json"
for name in "${executables[@]}"; do
  cp "$built/$name" "$output_dir/$name"
  strip "$output_dir/$name"
done
revision="$(clean_revision)"
if [[ "$revision" != "$PLAK_SOURCE_REVISION" ]]; then
  echo "shipping-artifacts: HEAD changed during the shipping build" >&2
  exit 2
fi
python3 tools/build/artifact_manifest.py emit "$output_dir" "$triple" "$revision" "$cargo_home" "$target_dir"
printf '%s\n' "$output_dir"
