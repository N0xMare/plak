#!/usr/bin/env bash
# Offline test environment: per-checkout TMPDIR, isolated PLAK_HOME, empty git config.
#
#   test_env="$(tools/gate/test-env.sh [--fresh])"; eval "$test_env"
#   tools/gate/test-env.sh [--fresh] -- command  # export, then replace this process
#   tools/gate/test-env.sh [--fresh] --json      # one JSON object for Python
#   tools/gate/test-env.sh --unset-names         # what the other forms unset, one per line
#
# --fresh empties the shared per-checkout directory first (the gate). PLAK_HOME is
# $TMPDIR/plak-isolated-home, mode 0700. GIT_CONFIG_GLOBAL is an empty file in
# TMPDIR, truncated on every call, and GIT_CONFIG_NOSYSTEM is 1. HOME is untouched.
# Tests also run jj by name, through the product's shims, so every form puts a
# directory holding only a jj link first on PATH. The link names the jj the tests
# use: PLAK_TEST_JJ when set, else, with no jj on PATH, the newest pinned jj
# `just dev-tools install` unpacked, when there is one. No other tool moves.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
source "$here/dev-tools-prefix.sh"
# Leaked overrides can change test behavior or rewrite fixtures. Exported
# provider keys would expose credentials to tests. The snippet unsets them in
# the caller; `-- command` unsets them before the command. --json keeps them:
# the live drivers need real keys, and the offline Python drivers that take
# --json drop the names --unset-names prints.
leaked=(PLAK_TEST_SESSION_LEASE_SECONDS PLAK_TEST_HOST_IDLE_EXIT_SECONDS
  PLAK_TEST_OWNER_LOCK
  PLAK_PRINT_PROMPT_PINS PLAK_UPDATE_GOLDENS PLAK_UPDATE_BINDING_CONTRACTS
  OPENAI_API_KEY XAI_API_KEY ANTHROPIC_API_KEY OPENROUTER_API_KEY AMP_PAT)
fresh=()
mode=shell
cmd=()
while [[ $# -gt 0 ]]; do
  case "$1" in
    --fresh) fresh=(--fresh); shift ;;
    --json) mode=json; shift ;;
    --unset-names) printf '%s\n' "${leaked[@]}"; exit 0 ;;
    --) shift; cmd=("$@"); break ;;
    *) echo "usage: test-env.sh [--fresh] [--json | -- command...] | --unset-names" >&2; exit 2 ;;
  esac
done

# Route every cache invocation through the same environment, including
# daemon auto-start after an idle timeout. Explicit Cargo wrapper overrides
# win; otherwise use Cargo's configured wrapper, if any.
wrapper="$(python3 - <<'PY_CONFIG'
import os
import shutil
import subprocess
import tomllib
from pathlib import Path

cwd = Path.cwd()
cargo_home = Path(os.environ.get("CARGO_HOME") or Path.home() / ".cargo")
configs = []
for directory in (*(path / ".cargo" for path in (cwd, *cwd.parents)), cargo_home):
    for name in ("config", "config.toml"):
        path = directory / name
        if not path.is_file():
            continue
        with path.open("rb") as source:
            configs.append((directory.parent, tomllib.load(source)))
        break

def configured(section, key):
    for base, config in configs:
        table = config
        for part in section:
            table = table.get(part, {})
        if key in table:
            value = table[key]
            if key != "target" and "/" in value:
                return str(base / value)
            return value
    return ""

wrapper = os.environ.get("RUSTC_WRAPPER", os.environ.get("CARGO_BUILD_RUSTC_WRAPPER",
                         configured(["build"], "rustc-wrapper")))
if wrapper and not shutil.which(wrapper):
    raise SystemExit(f"configured compiler wrapper {wrapper} is unavailable; install it or set RUSTC_WRAPPER='' explicitly")
print(wrapper)

# Check exact triples only. Cargo resolves cfg selectors and rustflags.
target = os.environ.get("CARGO_BUILD_TARGET") or configured(["build"], "target")
if not target and (any("target" in config for _, config in configs) or
                   any(key.startswith("CARGO_TARGET_") and key.endswith("_LINKER") for key in os.environ)):
    target = subprocess.check_output(["rustc", "--print", "host-tuple"], text=True).strip()
for triple in target if isinstance(target, list) else [target]:
    key = "CARGO_TARGET_" + triple.upper().replace("-", "_") + "_LINKER"
    linker = os.environ.get(key, configured(["target", triple], "linker"))
    # rustc also searches its own host tools for the musl gate's rust-lld.
    if linker == "rust-lld" and not shutil.which(linker):
        libdir = subprocess.check_output(["rustc", "--print", "target-libdir"], text=True).strip()
        linker = str(Path(libdir).parent / "bin" / linker)
    if linker and not shutil.which(linker):
        raise SystemExit(f"configured linker {linker} is unavailable; install it or set {key} explicitly")
PY_CONFIG
)"
sccache=''
if [[ "${wrapper##*/}" == sccache ]]; then
  sccache="$(command -v -- "$wrapper")"
  [[ "$sccache" == /* ]] || sccache="$PWD/$sccache"
  export PLAK_GATE_SCCACHE="$sccache"
  export RUSTC_WRAPPER="$here/sccache-wrapper.sh"
fi

# bash, not a direct exec: callers copy the selector without its executable bit.
if [[ ${#fresh[@]} -gt 0 && -f "$here/test-processes.py" ]]; then
  # Check before --fresh erases the homes and lock files needed for diagnosis.
  previous_tmp="$(bash "$here/test-tmpdir.sh")"
  TMPDIR="$previous_tmp" python3 "$here/test-processes.py" --check
fi
TMPDIR="$(bash "$here/test-tmpdir.sh" ${fresh[@]+"${fresh[@]}"})"
export TMPDIR
isolated="$TMPDIR/plak-isolated-home"
mkdir -p "$isolated"
chmod 700 "$isolated"
: >"$TMPDIR/gitconfig"
export PLAK_HOME="$isolated"
export GIT_CONFIG_GLOBAL="$TMPDIR/gitconfig"
export GIT_CONFIG_NOSYSTEM=1
jj_dir=''
if [[ -n "${PLAK_TEST_JJ+set}" ]] || ! command -v jj >/dev/null 2>&1; then
  jj="$(command -v -- "$(plak_test_jj "$(cd "$here/../.." && pwd -P)")" || true)"
  if [[ "$jj" == */* && -f "$jj" && -x "$jj" ]]; then
    [[ "$jj" == /* ]] || jj="$PWD/$jj"
    jj_dir="$TMPDIR/plak-test-jj"
    mkdir -p "$jj_dir"
    # A nested call finds this link as the jj on PATH; relinking would loop it.
    [[ "$jj" -ef "$jj_dir/jj" ]] || ln -sfn "$jj" "$jj_dir/jj"
    export PATH="$jj_dir:$PATH"
  fi
fi

if [[ ${#cmd[@]} -gt 0 ]]; then
  unset "${leaked[@]}"
  exec "${cmd[@]}"
fi
if [[ "$mode" == json ]]; then
  python3 -c 'import json, os, sys; print(json.dumps({k: os.environ[k] for k in sys.argv[1:]}))' \
    TMPDIR PLAK_HOME GIT_CONFIG_GLOBAL GIT_CONFIG_NOSYSTEM ${jj_dir:+PATH} ${sccache:+RUSTC_WRAPPER PLAK_GATE_SCCACHE}
  exit 0
fi
printf 'unset %s\n' "${leaked[*]}"
printf 'TMPDIR=%q\nPLAK_HOME=%q\nGIT_CONFIG_GLOBAL=%q\nGIT_CONFIG_NOSYSTEM=%q\n' \
  "$TMPDIR" "$PLAK_HOME" "$GIT_CONFIG_GLOBAL" "$GIT_CONFIG_NOSYSTEM"
if [[ -n "$jj_dir" ]]; then
  printf 'export PATH=%q\n' "$PATH"
fi
if [[ -n "$sccache" ]]; then
  printf 'export RUSTC_WRAPPER=%q PLAK_GATE_SCCACHE=%q\n' "$RUSTC_WRAPPER" "$PLAK_GATE_SCCACHE"
fi
