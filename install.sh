#!/bin/sh
# Install a Plak release from GitHub Releases into ~/.local without sudo: the
# plak command line and the standalone plak-gateway and plak-runner
# executables. Use the script from the release tag, not from main, for
# released versions. PLAK_VERSION selects a release (default: latest). Each
# release unpacks into ~/.local/lib/plak/release/<version>-<triple>, with
# plak, plak-gateway and plak-runner links in ~/.local/bin. PLAK_RELEASE_BASE
# replaces https://github.com/<repo> (mirrors, tests). When `gh` is installed
# and signed in, the tarball's GitHub build attestation is verified too;
# PLAK_SKIP_ATTESTATION=1 skips that check.
set -eu
umask 022
repo=N0xMare/plak
base="${PLAK_RELEASE_BASE:-https://github.com/$repo}"
source_doc="https://github.com/$repo/blob/main/docs/user-guide/getting-started.md"
executables="plak plak-gateway plak-runner"

die() { echo "plak install: $*" >&2; exit 1; }
say() { echo "plak install: $*" >&2; }
usage() {
  die "usage: sh install.sh [install | uninstall [--dry-run]]"
}

# "<uid> <mode>", with the sticky bit when $2 is "sticky". GNU `stat -f`
# reports the file system instead; that output is discarded.
owner_mode() {
  bsd='%Lp'; [ "${2:-}" != sticky ] || bsd='%Mp%Lp'
  facts="$(stat -f "%u $bsd" "$1" 2>/dev/null)" || facts="$(stat -c '%u %a' "$1")"
  echo "$facts"
}
# Physical installation ancestors are user/root-owned and not writable by
# others, except root-owned sticky roots.
safe_dir() (
  [ -d "$1" ] && [ ! -L "$1" ] || die "unsafe or symlinked directory refused: $1"
  dir="$(cd "$1" && pwd -P)"
  while :; do
    facts="$(owner_mode "$dir" sticky)"; owner="${facts% *}"; mode="${facts#* }"
    if [ "$owner" = 0 ] && [ $((0$mode & 01000)) -ne 0 ]; then :
    elif [ "$owner" != 0 ] && [ "$owner" != "$(id -u)" ]; then die "foreign installation ancestor refused: $dir"
    elif [ $((0$mode & 022)) -ne 0 ]; then die "writable installation ancestor refused: $dir"
    fi
    [ "$dir" != / ] || break
    dir="$(dirname "$dir")"
  done
)

uninstall_link() {
  link=$1
  [ -L "$link" ] || return 0
  target="$(readlink "$link")"
  case "$target" in /*) ;; *) target="$(dirname "$link")/$target" ;; esac
  # Resolve the parent, not the executable: stale executable links still belong
  # to an existing snapshot, and HOME may contain a platform symlink like /tmp.
  if physical_parent="$(cd "$(dirname "$target")" 2>/dev/null && pwd -P)"; then
    target="$physical_parent/$(basename "$target")"
    case "$target" in
      "$lib/release/"*|"$lib/maintainer/"*|"$lib/sidecars/"*)
        if [ "$dry_run" = 1 ]; then say "would remove link $link"
        else say "removing link $link"; rm "$link"; fi
        return 0 ;;
    esac
  fi
  say "retained unrelated link: $link"
}

case "${1:-}" in
  uninstall)
    shift
    dry_run=0
    if [ "${1:-}" = --dry-run ]; then dry_run=1; shift; fi
    [ "$#" -eq 0 ] || die "usage: sh install.sh uninstall [--dry-run] (product home is always retained)"
    case "${HOME:-}" in /*) [ "$HOME" != / ] || die "HOME must not be /" ;; *) die "HOME must be absolute" ;; esac
    lib="$HOME/.local/lib/plak"
    if [ -e "$lib" ] || [ -L "$lib" ]; then
      safe_dir "$lib"
      lib="$(cd "$lib" && pwd -P)"
    fi
    bindir="$HOME/.local/bin"
    if [ -e "$bindir" ] || [ -L "$bindir" ]; then safe_dir "$bindir"; fi
    cargo_bindir="${CARGO_HOME:-$HOME/.cargo}/bin"
    if [ -e "$cargo_bindir" ] || [ -L "$cargo_bindir" ]; then safe_dir "$cargo_bindir"; fi
    # Older installs also linked the retired executables below and published
    # them under $lib/sidecars.
    retired="monty plakous-js-host plakous-py-host"
    # Validate all removal roots before changing links or snapshots.
    for name in release maintainer sidecars; do
      if [ -e "$lib/$name" ] || [ -L "$lib/$name" ]; then safe_dir "$lib/$name"; fi
    done
    for name in $executables plakd $retired; do
      uninstall_link "$bindir/$name"
      uninstall_link "$cargo_bindir/$name"
    done
    for name in release maintainer sidecars; do
      if [ -d "$lib/$name" ]; then
        if [ "$dry_run" = 1 ]; then say "would remove root $lib/$name"
        else say "removing $lib/$name"; rm -rf "$lib/$name"; fi
      fi
    done
    if [ "$dry_run" = 1 ]; then say "dry run; nothing removed; product home and credentials retained"
    else say "uninstalled; product home and credentials retained"; fi
    exit 0 ;;
  ''|install) [ "$#" -le 1 ] || usage ;;
  *) usage ;;
esac

case "$(uname -s) $(uname -m)" in
  "Darwin arm64") triple=aarch64-apple-darwin ;;
  # An x86_64 shell under Rosetta still runs on Apple Silicon.
  "Darwin x86_64")
    [ "$(sysctl -n hw.optional.arm64 2>/dev/null || echo 0)" = 1 ] \
      || die "Intel macOS is not supported; build from source: $source_doc"
    triple=aarch64-apple-darwin ;;
  "Linux x86_64") triple=x86_64-unknown-linux-musl ;;
  *) die "no release for $(uname -s) $(uname -m); build from source: $source_doc" ;;
esac
case "${HOME:-}" in /*) [ "$HOME" != / ] || die "HOME must not be /" ;; *) die "HOME must be absolute" ;; esac
command -v curl >/dev/null || die "curl is required"
command -v tar >/dev/null || die "tar is required"
fetch() {
  if [ -n "${PLAK_RELEASE_BASE:-}" ]; then curl -fsSL "$@"
  else curl -fsSL --proto =https --tlsv1.2 "$@"; fi
}

sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then checksum="$(sha256sum <"$1")" || return 1
  else checksum="$(shasum -a 256 <"$1")" || return 1; fi
  printf '%s\n' "${checksum%% *}"
}

if [ -n "${PLAK_VERSION:-}" ]; then
  version="${PLAK_VERSION#v}"
else
  # releases/latest redirects to releases/tag/v<version>.
  latest="$(fetch -o /dev/null -w '%{url_effective}' "$base/releases/latest")" \
    || die "could not resolve the latest release"
  version="${latest##*/tag/v}"
  [ "$version" != "$latest" ] || die "could not resolve the latest release from $latest"
fi
case "$version" in *[!0-9A-Za-z.+-]*|'') die "invalid version: $version" ;; esac

work="$(mktemp -d "${TMPDIR:-/tmp}/plak-install.XXXXXX")"
trap 'rm -rf "$work"' EXIT
trap 'exit 1' HUP INT TERM
stem="plak-$version-$triple"
say "downloading $stem"
fetch -o "$work/SHA256SUMS" "$base/releases/download/v$version/SHA256SUMS" \
  || die "could not download SHA256SUMS"
expected="$(awk -v name="$stem.tar.gz" '$2 == name { print $1 }' "$work/SHA256SUMS")"
if [ -z "$expected" ]; then
  awk '$2 ~ /^plakd-/ { found=1 } END { exit !found }' "$work/SHA256SUMS" \
    && die "release v$version ships plakd, not plak, plak-gateway and plak-runner. Use https://raw.githubusercontent.com/$repo/v$version/install.sh for this release"
  die "SHA256SUMS has no entry for $stem.tar.gz"
fi
fetch -o "$work/$stem.tar.gz" "$base/releases/download/v$version/$stem.tar.gz" \
  || die "could not download $stem.tar.gz"
[ "$(sha256_of "$work/$stem.tar.gz")" = "$expected" ] || die "checksum mismatch for $stem.tar.gz"
if [ "${PLAK_SKIP_ATTESTATION:-}" = 1 ]; then
  say "attestation check skipped (PLAK_SKIP_ATTESTATION=1)"
elif command -v gh >/dev/null && gh auth status >/dev/null 2>&1; then
  gh attestation verify "$work/$stem.tar.gz" --repo "$repo" >/dev/null \
    || die "GitHub attestation verification failed for $stem.tar.gz"
  say "attestation verified"
else
  say "attestation not checked (needs a signed-in gh); checksum verified"
fi
members="$stem/manifest.json"
for name in $executables; do members="$members $stem/$name"; done
# shellcheck disable=SC2086 # members are fixed names without spaces
tar -xf "$work/$stem.tar.gz" -C "$work" -- $members \
  || die "cannot extract the release executables"
for name in $executables; do
  [ -f "$work/$stem/$name" ] && [ ! -L "$work/$stem/$name" ] && [ -x "$work/$stem/$name" ] \
    || die "release lacks the $name executable"
done

lib="$HOME/.local/lib/plak/release"
bindir="$HOME/.local/bin"
mkdir -p "$lib" "$bindir"
safe_dir "$lib"
safe_dir "$bindir"
lib="$(cd "$lib" && pwd -P)"
destination="$lib/$version-$triple"
# Replace a previous unpack of this release whole, never in place.
staged="$lib/.$version-$triple.$$"
rm -rf "$staged"
mkdir "$staged"
for name in $executables manifest.json; do cp "$work/$stem/$name" "$staged/$name"; done
rm -rf "$destination"
mv "$staged" "$destination"
for name in $executables; do
  ln -sfn "$destination/$name" "$bindir/$name"
  say "installed $name $version: $bindir/$name -> $destination/$name"
  found="$(command -v "$name" 2>/dev/null || true)"
  [ -z "$found" ] || [ "$found" = "$bindir/$name" ] || say "note: $name on PATH is $found"
done
case ":${PATH:-}:" in
  *":$bindir:"*) ;;
  *) say "add $bindir to PATH" ;;
esac
