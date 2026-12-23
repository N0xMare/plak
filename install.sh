#!/bin/sh
# Install a Plak release from GitHub Releases into ~/.local without sudo: the
# plak command line and the standalone plak-gateway and plak-runner
# executables. Pass --with-host (or PLAK_WITH_HOST=1) to also install the
# standalone native plak-host executable from its separate archive. Use the
# script from the release tag, not from main, for released versions.
# PLAK_VERSION selects a release (default: latest). Each release unpacks into
# ~/.local/lib/plak/release/<version>-<triple>, with executable links in
# ~/.local/bin. PLAK_RELEASE_BASE replaces https://github.com/<repo> (mirrors,
# tests). When `gh` is installed and signed in, each tarball's GitHub build
# attestation is verified too; PLAK_SKIP_ATTESTATION=1 skips that check.
set -eu
umask 022
repo=N0xMare/plak
base="${PLAK_RELEASE_BASE:-https://github.com/$repo}"
source_doc="https://github.com/$repo/blob/main/docs/user-guide/getting-started.md"
executables="plak plak-gateway plak-runner"
host_executable="plak-host"

die() { echo "plak install: $*" >&2; exit 1; }
say() { echo "plak install: $*" >&2; }
usage() {
  die "usage: sh install.sh [install [--with-host] | --with-host | uninstall [--dry-run]]"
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

with_host=0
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
    for name in $executables $host_executable plakd $retired; do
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
  install)
    shift
    if [ "${1:-}" = --with-host ]; then with_host=1; shift; fi
    [ "$#" -eq 0 ] || usage ;;
  --with-host)
    with_host=1
    shift
    [ "$#" -eq 0 ] || usage ;;
  '')
    [ "$#" -eq 0 ] || usage ;;
  *) usage ;;
esac
case "${PLAK_WITH_HOST:-}" in
  ''|0) ;;
  1) with_host=1 ;;
  *) die "PLAK_WITH_HOST must be 0 or 1" ;;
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

verify_archive() {
  archive=$1
  expected="$(awk -v name="$archive" '$2 == name { print $1 }' "$work/SHA256SUMS")"
  if [ -z "$expected" ]; then
    if [ "$archive" = "$stem.tar.gz" ]; then
      awk '$2 ~ /^plakd-/ { found=1 } END { exit !found }' "$work/SHA256SUMS" \
        && die "release v$version ships plakd, not plak, plak-gateway and plak-runner. Use https://raw.githubusercontent.com/$repo/v$version/install.sh for this release"
    fi
    die "SHA256SUMS has no entry for $archive"
  fi
  fetch -o "$work/$archive" "$base/releases/download/v$version/$archive" \
    || die "could not download $archive"
  [ "$(sha256_of "$work/$archive")" = "$expected" ] || die "checksum mismatch for $archive"
  if [ "${PLAK_SKIP_ATTESTATION:-}" = 1 ]; then
    say "attestation check skipped for $archive (PLAK_SKIP_ATTESTATION=1)"
  elif command -v gh >/dev/null && gh auth status </dev/null >/dev/null 2>&1; then
    gh attestation verify "$work/$archive" --repo "$repo" </dev/null >/dev/null \
      || die "GitHub attestation verification failed for $archive"
    say "attestation verified for $archive"
  else
    say "attestation not checked for $archive (needs a signed-in gh); checksum verified"
  fi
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
host_stem="plak-host-$version-$triple"
say "downloading $stem"
fetch -o "$work/SHA256SUMS" "$base/releases/download/v$version/SHA256SUMS" \
  || die "could not download SHA256SUMS"
if [ "$with_host" = 1 ]; then
  host_expected="$(awk -v name="$host_stem.tar.gz" '$2 == name { print $1 }' "$work/SHA256SUMS")"
  [ -n "$host_expected" ] || die "SHA256SUMS has no entry for $host_stem.tar.gz"
fi
verify_archive "$stem.tar.gz"
members="$stem/manifest.json"
for name in $executables; do members="$members $stem/$name"; done
# shellcheck disable=SC2086 # members are fixed names without spaces
tar -xf "$work/$stem.tar.gz" -C "$work" -- $members \
  || die "cannot extract the release executables"
for name in $executables; do
  [ -f "$work/$stem/$name" ] && [ ! -L "$work/$stem/$name" ] && [ -x "$work/$stem/$name" ] \
    || die "release lacks the $name executable"
done
[ -f "$work/$stem/manifest.json" ] && [ ! -L "$work/$stem/manifest.json" ] \
  || die "release lacks manifest.json"

installed="$executables"
if [ "$with_host" = 1 ]; then
  say "downloading $host_stem"
  verify_archive "$host_stem.tar.gz"
  tar -xf "$work/$host_stem.tar.gz" -C "$work" -- "$host_stem/manifest.json" "$host_stem/$host_executable" \
    || die "cannot extract the $host_executable executable"
  [ -f "$work/$host_stem/$host_executable" ] && [ ! -L "$work/$host_stem/$host_executable" ] && [ -x "$work/$host_stem/$host_executable" ] \
    || die "release lacks the $host_executable executable"
  [ -f "$work/$host_stem/manifest.json" ] && [ ! -L "$work/$host_stem/manifest.json" ] \
    || die "release lacks $host_executable manifest.json"
  [ "$(sha256_of "$work/$stem/manifest.json")" = "$(sha256_of "$work/$host_stem/manifest.json")" ] \
    || die "$host_executable manifest does not match release manifest"
  installed="$installed $host_executable"
fi

lib="$HOME/.local/lib/plak/release"
bindir="$HOME/.local/bin"
if [ "$with_host" = 1 ] && [ -e "$bindir/$host_executable" ] && [ ! -L "$bindir/$host_executable" ]; then
  die "refusing to overwrite non-symlink file: $bindir/$host_executable"
fi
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
preserved_host=0
if [ "$with_host" = 1 ]; then
  cp "$work/$host_stem/$host_executable" "$staged/$host_executable"
elif [ -e "$destination/$host_executable" ] || [ -L "$destination/$host_executable" ]; then
  if [ -f "$destination/$host_executable" ] && [ ! -L "$destination/$host_executable" ] \
    && [ -x "$destination/$host_executable" ] && [ -f "$destination/manifest.json" ] \
    && [ ! -L "$destination/manifest.json" ] \
    && [ "$(sha256_of "$destination/manifest.json")" = "$(sha256_of "$work/$stem/manifest.json")" ]; then
    cp "$destination/$host_executable" "$staged/$host_executable"
    preserved_host=1
  else
    rm -rf "$staged"
    die "rebuilt release $version replaces installed $host_executable; rerun with --with-host or PLAK_WITH_HOST=1"
  fi
fi
rm -rf "$destination"
mv "$staged" "$destination"
if [ "$preserved_host" = 1 ]; then
  say "preserved installed $host_executable $version"
fi
for name in $installed; do
  ln -sfn "$destination/$name" "$bindir/$name"
  say "installed $name $version: $bindir/$name -> $destination/$name"
  found="$(command -v "$name" 2>/dev/null || true)"
  [ -z "$found" ] || [ "$found" = "$bindir/$name" ] || say "note: $name on PATH is $found"
done
if [ "$with_host" = 0 ] && [ -L "$bindir/$host_executable" ]; then
  host_target="$(readlink "$bindir/$host_executable")"
  case "$host_target" in /*) ;; *) host_target="$bindir/$host_target" ;; esac
  if host_parent="$(cd "$(dirname "$host_target")" 2>/dev/null && pwd -P)"; then
    host_target="$host_parent/$(basename "$host_target")"
    case "$host_target" in
      "$destination/$host_executable") ;;
      "$lib/"*)
        say "note: $bindir/$host_executable still points to $host_target; rerun with --with-host or PLAK_WITH_HOST=1 to update $host_executable to $version" ;;
    esac
  fi
fi
case ":${PATH:-}:" in
  *":$bindir:"*) ;;
  *) say "add $bindir to PATH" ;;
esac
