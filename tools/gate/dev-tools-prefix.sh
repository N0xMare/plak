#!/usr/bin/env bash
# Sourced by gates and tool installation; copies reuse their launch's pins.
plak_dev_tools_prefix() {
  local root=$1 part=${2:-bin} launch common primary
  if [[ -n ${PLAK_DEV_TOOLS:-} ]]; then
    printf '%s\n' "$PLAK_DEV_TOOLS"
    return
  fi
  if [[ -d "$root/.dev-tools/$part" ]]; then
    printf '%s\n' "$root/.dev-tools"
    return
  fi
  # A linked worktree has a .git file; don't search enclosing repositories.
  if [[ -f "$root/.git" ]] &&
      common=$(env -u GIT_DIR -u GIT_COMMON_DIR -u GIT_WORK_TREE \
        git -C "$root" rev-parse --path-format=absolute --git-common-dir 2>/dev/null) &&
      [[ $common == */.git ]]; then
    primary=${common%/*}/.dev-tools
    if [[ -d $primary/$part && ! -L $primary && ! -L $primary/$part ]]; then
      printf '%s\n' "$primary"
      return
    fi
  fi
  case "$root" in
    */.plak/worktrees/*) launch=${root%%/.plak/worktrees/*} ;;
    */.plak/workspaces/*) launch=${root%%/.plak/workspaces/*} ;;
    *) launch=$root ;;
  esac
  printf '%s\n' "$launch/.dev-tools"
}

# The jj the tests run: PLAK_TEST_JJ when set, even empty; else jj on PATH;
# else the newest pinned jj that `just dev-tools install` unpacked under the
# prefix; else jj, which then fails as missing.
plak_test_jj() {
  local root=$1 prefix tool version major minor patch key best=-1 newest=''
  if [[ -n "${PLAK_TEST_JJ+set}" ]]; then
    printf '%s\n' "$PLAK_TEST_JJ"
    return
  fi
  if ! command -v jj >/dev/null 2>&1; then
    prefix="$(plak_dev_tools_prefix "$root" jj)"
    while read -r tool version _; do
      [[ "$tool" == jj && -x "$prefix/jj/$version/jj" ]] || continue
      IFS=. read -r major minor patch <<<"$version"
      key=$((10#$major * 1000000 + 10#$minor * 1000 + 10#$patch))
      if ((key > best)); then
        best=$key
        newest="$prefix/jj/$version/jj"
      fi
    done <"$root/tools/gate/dev-tools.pins"
  fi
  printf '%s\n' "${newest:-jj}"
}
