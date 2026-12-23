#!/usr/bin/env bash
# Developer gate: batch (default), fast iteration, Mac batch, install, full.
# Usage: tools/gate/dev-check.sh [--qual-container] [--fast [--rdeps] [PACKAGE...] |
#                            --batch | --batch-mac | --install | --install-checks | --full | --soak |
#                            --steps GROUP[,GROUP...]]
# --steps selects named groups in order; PLAK_BATCH_BASE enables batch scoping.
# --qual-container is passed only by tools/musl/musl-check.sh.
set -euo pipefail
root="$(cd "$(dirname "$0")/../.." && pwd -P)"
cd "$root"

# Canonical group order, including replay of overlapped groups.
all_groups=(static builds rustdoc rustdoc-alone standalone contracts tooling tests-parallel tests-durability tests-serial tests-install cloudflare)
batch_groups=static,standalone,contracts,tooling,tests-parallel,tests-durability,tests-serial

tier=batch
selection=$batch_groups
packages=()
fast_test_match=package
# The musl qualification image lacks the wasm target; only that container may
# skip the wasm check.
qual_container=false
dropped_checks=''
if [[ "${1:-}" == --qual-container ]]; then qual_container=true; shift; fi
case "${1:-}" in
  --fast)
    tier=fast; selection=static,tests-parallel; shift
    if [[ "${1:-}" == --rdeps ]]; then fast_test_match=rdeps; shift; fi
    packages=("$@"); set -- ;;
  --batch) shift ;;
  --batch-mac) tier=batch-mac; selection=static,tests-parallel,tests-durability,tests-serial; shift ;;
  --install) tier=install; selection=builds,rustdoc,tooling,tests-parallel,tests-install; shift ;;
  --install-checks) tier=install-checks; selection=tests-parallel,tests-durability,tests-serial,tests-install; shift ;;
  --full)
    tier=full; selection="$(IFS=,; echo "${all_groups[*]}")"; shift
    # The native-only musl qualification image does not contain hosted tools.
    if [[ "$qual_container" == true ]]; then
      selection=${selection%,cloudflare}
      dropped_checks=$'cloudflare group (native-only qualification image)\n'
    fi ;;
  --soak) tier=soak; selection=tests-serial; shift ;;
  --steps)
    tier=steps; selection="${2:-}"; shift
    if [[ $# -gt 0 ]]; then shift; fi ;;
  -h|--help) sed -n '2,7p' "$0"; exit 0 ;;
esac
if [[ $# -gt 0 ]]; then echo "unknown argument: $1" >&2; exit 2; fi
if [[ -z "$selection" || "$selection" == ,* || "$selection" == *, || "$selection" == *,,* ]]; then
  echo "expected non-empty comma-separated step groups" >&2; exit 2
fi
IFS=, read -r -a requested <<<"$selection"
for group in "${requested[@]}"; do
  known=false
  for candidate in "${all_groups[@]}"; do
    if [[ "$group" == "$candidate" ]]; then known=true; break; fi
  done
  if [[ "$known" != true ]]; then echo "unknown step group: $group" >&2; exit 2; fi
done

nextest_partition=()
if [[ -n "${PLAK_NEXTEST_PARTITION:-}" ]]; then
  case "$tier:,$selection," in
    steps:*,tests-parallel,*|steps:*,tests-durability,*) ;;
    *) echo 'PLAK_NEXTEST_PARTITION requires --steps with tests-parallel or tests-durability' >&2; exit 2 ;;
  esac
  nextest_partition=(--partition "$PLAK_NEXTEST_PARTITION")
fi

source "$root/tools/gate/dev-tools-prefix.sh"
export PATH="$(plak_dev_tools_prefix "$root")/bin:$PATH"
bash tools/gate/dev-tools.sh check

# Linux budget tests need RAM-backed fsync under parallel gate load; macOS
# NOFOLLOW needs a physical path outside HOME. Placement changes, not deadlines.
# PLAK_HOME is applied only on nextest lanes: other cargo must not inherit it.
# Git in test fixtures must not read the operator's global or system config
# (a global commit.gpgsign made fixture commits spawn gpg). A test that needs
# an identity sets it on its own command or repository. Hand-run nextest is
# `just nextest`, which keeps PLAK_HOME exported.
# Assign first. `eval "$(test-env.sh)"` ignores a failing helper under set -e.
test_env="$(tools/gate/test-env.sh --fresh)"
eval "$test_env"
export TMPDIR GIT_CONFIG_GLOBAL GIT_CONFIG_NOSYSTEM
isolated_home=$PLAK_HOME
unset PLAK_HOME

# Supported libraries and the product (spec 06 §3) lint all targets standalone and have
# a separate default-resolution doc build at release.
supported_packages=(plakous plakous-agent plakous-model plakous-tools)

# Fast lints reverse dependencies but defaults to the changed packages' own
# tests. Keep the main test build shared with batch and the real fixtures.
scope=''
mac_scope=''
mac_serial_scope=''
tooling_args=(-v)
worker_clippy=()
worker_features=()
if [[ "$tier" == fast ]]; then
  if [[ ${#packages[@]} -eq 0 ]]; then
    package_file="$(mktemp "$TMPDIR/plakd-packages.XXXXXX")"
    if ! python3 tools/gate/changed_packages.py >"$package_file"; then
      rm -f "$package_file"; exit 2
    fi
    while IFS= read -r name; do packages+=("$name"); done <"$package_file"
    rm -f "$package_file"
  fi
  if [[ ${#packages[@]} -eq 0 ]]; then
    selection=static
  elif [[ "${packages[*]}" != --workspace ]]; then
    for name in "${packages[@]}"; do scope+="${scope:+ | }$fast_test_match(=$name)"; done
  fi
  echo "fast: ${packages[*]:-no Rust package touched}"
  if [[ "${packages[*]:-}" != --workspace ]]; then
    worker_clippy=(--packages)
    worker_features=(--library-packages)
    if [[ ${#packages[@]} -gt 0 ]]; then
      package_file="$(mktemp "$TMPDIR/plakd-rdeps.XXXXXX")"
      if ! python3 tools/gate/changed_packages.py --dependents "${packages[@]}" >"$package_file"; then
        rm -f "$package_file"; exit 2
      fi
      while IFS= read -r name; do
        [[ -n "$name" ]] || continue
        worker_clippy+=("$name")
        worker_features+=("$name")
      done <"$package_file"
      rm -f "$package_file"
    fi
  fi
fi

# The hosted wasm smoke needs wasm32 clang, so Mac batch never runs it.
if [[ "$tier" == batch ]]; then
  hosted_batch="$(python3 tools/gate/changed_packages.py --batch-cloudflare)"
  if [[ "$hosted_batch" == yes ]]; then selection+=",cloudflare"; fi
fi

# Explicit fan-out steps with a batch base share named batch policy.
batch_scoped=false
if [[ "$tier" == batch || ( "$tier" == steps && -n "${PLAK_BATCH_BASE:-}" ) ]]; then
  batch_scoped=true
  tooling_args+=(--batch)
fi
if [[ "$tier" == batch-mac || ( "$batch_scoped" == true && ",$selection," == *",tests-parallel,"* ) ]]; then
  scope="$(python3 tools/gate/changed_packages.py --batch-filter)"
  echo "batch test scope: $scope"
fi
if [[ "$tier" == batch-mac ]]; then
  mac_filter=''; mac_serial_filter=''; section=parallel
  while IFS= read -r line; do
    case "$line" in
      '# serial') section=serial ;;
      '#'*| '') ;;
      *)
        if [[ "$section" == parallel ]]; then
          mac_filter+="${mac_filter:+ | }$line"
        else
          mac_serial_filter+="${mac_serial_filter:+ | }$line"
        fi ;;
    esac
  done <tools/gate/mac-selection.filter
  [[ -n "$mac_filter" && -n "$mac_serial_filter" ]] || { echo 'missing macOS test filter' >&2; exit 2; }
  mac_scope="($mac_filter) & ($scope)"
  mac_serial_scope="($mac_serial_filter) & ($scope)"
fi

# Bash 3.2 nounset rejects quoted empty arrays; guard their expansions.
target_args=()
if [[ -n "${CARGO_BUILD_TARGET:-}" ]]; then target_args=(--target "$CARGO_BUILD_TARGET"); fi
target_dir="${CARGO_TARGET_DIR:-$PWD/target}"
case "$target_dir" in
  /*) ;;
  *) target_dir="$PWD/$target_dir" ;;
esac
jobs="${CARGO_BUILD_JOBS:-$(nproc 2>/dev/null || getconf _NPROCESSORS_ONLN)}"
if [[ ! "$jobs" =~ ^[1-9][0-9]*$ ]]; then jobs=1; fi
prepare_tests() {
  local fixture_manifest="$group_spool/test-build.json"
  if [[ -z "${PLAK_TEST_BINARY+x}" ]]; then
    # The fixtures come out of the test build itself. A `cargo build` would
    # leave dev-dependency features off and compile a second variant of the
    # graph; this way nextest finds everything built and the tests run these.
    cargo test --no-run --locked --workspace --all-features --message-format=json-render-diagnostics ${target_args[@]+"${target_args[@]}"} >"$fixture_manifest"
  else
    : >"$fixture_manifest"
  fi
  python3 tools/gate/test_artifacts.py <"$fixture_manifest" >"$group_spool/gateway"
}

run_build_denying_warnings() {
  python3 tools/gate/cargo_diagnostics.py "$@" --message-format=json
}

# One nextest lane: a profile from .config/nextest.toml plus extra arguments.
# Wall-clock lanes pass their reviewed thread counts explicitly so
# NEXTEST_TEST_THREADS cannot change their scheduling. Ignored soaks stay alone.
run_lane() {
  local profile=$1
  shift
  case "$profile" in
    offline|durability) set -- ${nextest_partition[@]+"${nextest_partition[@]}"} "$@" ;;
  esac
  PLAK_HOME="$isolated_home" python3 tools/gate/test-processes.py -- cargo nextest run --locked --workspace --all-features \
    --profile "$profile" ${target_args[@]+"${target_args[@]}"} "$@"
}

run_capped_lane() {
  local profile=$1 threads
  shift
  threads="$(python3 tools/gate/nextest_layout.py --profile "$profile")" || return
  echo "-- $profile pool: $threads slots --"
  run_lane "$profile" --test-threads="$threads" "$@"
}

# The rustc target for the portable-crate library check.
# Not inherited from CARGO_BUILD_TARGET: a musl lane must not redirect it.
wasm_portability_target=wasm32-unknown-unknown

wasm_target_installed() {
  local sysroot
  sysroot="$(rustc --print sysroot)" || return 1
  [[ -d "$sysroot/lib/rustlib/$1/lib" ]]
}

missing_wasm_target() {
  local triple="$wasm_portability_target" check=$1 record=$2
  if [[ "$qual_container" == true ]]; then
    echo "skip ${triple}: the preloaded musl qualification image does not include this rustc target (spec 06 section 7.5)"
    printf '%s\n' "${triple} ${check} (spec 06 §7.5)" >>"$record"
    return 0
  fi
  echo "error: rustc target ${triple} is not installed for the pinned toolchain; run \`just dev-tools install\`" >&2
  return 1
}

prepare_wasm_compiler() {
  source tools/gate/wasm-clang.sh
  plak_wasm_clang
  if [[ $OSTYPE == darwin* ]]; then
    local wasm_ar
    wasm_ar=$(bash tools/gate/dev-tools.sh check-wasm-clang) || return 1
    export AR_wasm32_unknown_unknown="$wasm_ar"
  fi
}

# Standalone already checks both libraries separately. For shorter gates,
# lint the hosted graph once alongside native clippy in its own target dir.
run_hosted_clippy() (
  local triple="$wasm_portability_target"
  if selected standalone; then return 0; fi
  if [[ "$tier" == fast && ${#worker_clippy[@]} -gt 0 ]]; then
    case " ${worker_clippy[*]} " in
      *' plakd-core '*|*' plakd-cloudflare '*) ;;
      *) return 0 ;;
    esac
  fi
  if ! wasm_target_installed "$triple"; then
    missing_wasm_target 'hosted clippy' "$group_spool/static.skips"
    return $?
  fi
  prepare_wasm_compiler || return 1
  echo "== clippy: plakd-core + plakd-cloudflare ($triple) =="
  CARGO_BUILD_TARGET="$triple" CARGO_TARGET_DIR="$target_dir/wasm-check" \
    nice -n 5 cargo clippy --locked -p plakd-core -p plakd-cloudflare --lib --target "$triple" -- -D warnings
)

run_wasm_portability_checks() {
  local triple="$wasm_portability_target" crates crate feature action
  local -a args
  if ! wasm_target_installed "$triple"; then
    missing_wasm_target 'portable check' "$skip_record"
    return $?
  fi
  prepare_wasm_compiler || return 1
  crates="$(python3 tools/gate/check_workspace.py --wasm-libraries)" || return 1
  if [[ -z "${crates//[[:space:]]/}" ]]; then
    echo "error: the portable crate set is empty" >&2
    return 1
  fi
  while read -r crate feature; do
    [[ -n "$crate" ]] || continue
    args=(--locked -p "$crate" --lib --target "$triple")
    if [[ -n "$feature" ]]; then args+=(--no-default-features --features "$feature"); fi
    action=check
    if [[ "$crate" == plakd-cloudflare ]]; then action=build; fi
    echo "== wasm: ${crate}${feature:+/${feature}} (${triple}) =="
    CARGO_BUILD_TARGET="$triple" run_build_denying_warnings \
      nice -n 5 cargo "$action" "${args[@]}" || return 1
    CARGO_BUILD_TARGET="$triple" nice -n 5 cargo clippy "${args[@]}" -- -D warnings || return 1
  done <<<"$crates"
}

feature_target="$target_dir/standalone"
standalone_started=false

run_static_tree_checks() {
  local failed=''
  echo "== fmt =="
  cargo fmt --all --check || failed=fmt
  # Ruff covers the maintainer Python trees.
  echo "== ruff =="
  ruff check tools tests/tooling deploy/cloudflare/host/*.py || failed="${failed:+$failed }ruff"
  ruff format --check tools tests/tooling deploy/cloudflare/host/*.py || failed="${failed:+$failed }ruff-format"
  echo "== structure: workspace =="
  python3 tools/gate/check_workspace.py || failed="${failed:+$failed }workspace"
  echo "== structure: Mac-sensitive paths =="
  if [[ "$qual_container" == true ]]; then
    echo "skip Mac-sensitive path inventory: source export checked before mounting"
  else
    python3 tools/gate/mac_sensitive.py --check || failed="${failed:+$failed }mac-sensitive"
  fi
  if [[ "$tier" != fast ]]; then
    echo "== structure: features (static) =="
    CARGO_TARGET_DIR="$feature_target" python3 tools/gate/check_features.py ${worker_features[@]+"${worker_features[@]}"} \
      || failed="${failed:+$failed }features"
  fi
  run_hosted_clippy || failed="${failed:+$failed }wasm-clippy"
  printf '%s %s\n' "$SECONDS" "$failed" >"$group_spool/static-tree.state"
}

run_static_structure() {
  run_static_tree_checks >"$group_spool/static-tree.log" 2>&1
  if [[ "$standalone_started" == true ]]; then
    buffer_group standalone
  fi
}

begin_static() {
  local clippy_jobs=$jobs
  static_started=$SECONDS
  : >"$group_spool/static.skips"
  if [[ "$tier" != batch-mac ]]; then
    # Populate the registry before checks launch Cargo in separate targets.
    echo "== dependencies: fetch locked (offline first) =="
    cargo fetch --locked --offline || cargo fetch --locked || static_preflight_failed=fetch
    structure_jobs=$((jobs / 4))
    if [[ "$batch_scoped" == true && "$test_build_needed" == true && "$jobs" -ge 4 ]] \
      && selected standalone && ! selected builds \
      && ! selected rustdoc && ! selected rustdoc-alone; then
      # Both check independent resolutions, not a shared feature graph.
      # Sequence them in one target so Cargo can reuse matching dependency
      # units, while the workspace Clippy and test build use their own target.
      standalone_started=true
      structure_jobs=$((jobs / 3))
    fi
    if [[ "$structure_jobs" -lt 1 ]]; then structure_jobs=1; fi
    if [[ "$jobs" -gt 1 ]]; then
      clippy_jobs=$((jobs - structure_jobs))
      CARGO_BUILD_JOBS=$structure_jobs run_static_structure &
      structure_pid=$!
    else
      run_static_structure
    fi
  fi
  # Clippy and the test build share the main target. Finish clippy first.
  if ! CARGO_BUILD_JOBS=$clippy_jobs tools/gate/clippy.sh --status-file "$group_spool/clippy.state" ${worker_clippy[@]+"${worker_clippy[@]}"}; then
    clippy_failed="$(cat "$group_spool/clippy.state" 2>/dev/null || true)"
    clippy_failed=${clippy_failed:-clippy}
  fi
  static_preflight_end=$SECONDS
}

finish_static() {
  local tree_end=0 tree_failed='' end failed status=0
  echo "== group: static =="
  cat "$group_spool/static.log"
  if [[ "$tier" != batch-mac ]]; then
    if [[ -n "$structure_pid" ]]; then wait "$structure_pid" || true; fi
    cat "$group_spool/static-tree.log"
    if ! read -r tree_end tree_failed <"$group_spool/static-tree.state"; then
      tree_end=$SECONDS tree_failed=structure
    fi
  fi
  failed="${static_preflight_failed}${tree_failed:+ ${tree_failed}}${clippy_failed:+ ${clippy_failed}}"
  if [[ -n "$failed" ]]; then
    echo "== failed static steps: ${failed# } =="
    status=1
  fi
  end=$((tree_end > static_preflight_end ? tree_end : static_preflight_end))
  echo "== time: static $((end - static_started)) s =="
  record_group_result static "$status" "$(cat "$group_spool/static.skips")"
}

run_group() {
  case "$1" in
    standalone)
      export CARGO_TARGET_DIR="$feature_target"
      local packages package targets standalone_failed=0
      packages="$(python3 tools/gate/check_workspace.py --standalone-packages)"
      [[ -n "$packages" ]] || { echo 'standalone: empty package list' >&2; return 1; }
      local budget=${CARGO_BUILD_JOBS:-$jobs} wasm_pid=''
      if ((budget > 1)); then
        CARGO_BUILD_JOBS=$((budget / 2)) CARGO_TARGET_DIR="$target_dir/wasm-check" run_wasm_portability_checks &
        wasm_pid=$!
        export CARGO_BUILD_JOBS=$((budget - budget / 2))
      fi
      while IFS= read -r package; do
        echo "== clippy: $package alone =="
        targets=(--lib --bins)
        if [[ "$package" == plak || "$package" == plak-gateway || "$package" == plak-host || "$package" == plak-runner ]]; then
          targets=(--bins)
        elif [[ "$package" == plakd-core || "$package" == plakd-native || " ${supported_packages[*]} " == *" $package "* ]]; then
          targets=(--all-targets)
        fi
        nice -n 5 cargo clippy --locked -p "$package" "${targets[@]}" ${target_args[@]+"${target_args[@]}"} -- -D warnings \
          || standalone_failed=1
      done <<<"$packages"
      if [[ -n "$wasm_pid" ]]; then
        wait "$wasm_pid" || standalone_failed=1
      else
        CARGO_TARGET_DIR="$target_dir/wasm-check" run_wasm_portability_checks || standalone_failed=1
      fi
      return "$standalone_failed" ;;
    builds)
      echo "== release resolution (default plak, gateway and runner features) =="
      run_build_denying_warnings cargo build --locked -p plak -p plak-gateway -p plak-runner --bins ${target_args[@]+"${target_args[@]}"}
      # Keep the host's Code Mode features out of the other binaries.
      run_build_denying_warnings cargo build --locked -p plak-host --bins ${target_args[@]+"${target_args[@]}"}
      python3 tools/build/check-artifact-linkage.py "$target_dir/${CARGO_BUILD_TARGET:+$CARGO_BUILD_TARGET/}debug" ;;
    rustdoc)
      echo "== rustdoc =="
      RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --all-features --locked ${target_args[@]+"${target_args[@]}"} ;;
    rustdoc-alone)
      export CARGO_TARGET_DIR="$target_dir/rustdoc-alone"
      for package in "${supported_packages[@]}"; do
        echo "== rustdoc: $package alone =="
        RUSTDOCFLAGS="-D warnings" cargo doc -p "$package" --no-deps --locked ${target_args[@]+"${target_args[@]}"}
      done ;;
    tests-parallel)
      echo "-- nextest: parallel lane (profile offline) --"
      if [[ -n "${mac_scope:-$scope}" ]]; then
        run_lane offline --no-tests=pass -E "${mac_scope:-$scope}"
      else
        run_lane offline
      fi ;;
    tests-serial)
      local serial_status=0 serial_threads=1
      if [[ "$tier" != soak ]]; then
        if [[ "$(uname -s)" == Linux ]]; then serial_threads=4; fi
        echo "-- nextest: serial lane (profile serial, wall-clock budgets, $serial_threads threads) --"
        local filter=()
        if [[ -n "$mac_serial_scope" ]]; then filter=(--no-tests=pass -E "$mac_serial_scope"); fi
        run_lane serial --test-threads="$serial_threads" ${filter[@]+"${filter[@]}"} || serial_status=$?
      fi
      if [[ "$tier" == full || "$tier" == soak ]]; then
        echo "-- nextest: long-turn retirement soak (ignored evidence, one thread) --"
        run_lane serial --test-threads=1 --run-ignored only \
          -E 'test(ledger_retirement_5000_)' || serial_status=$?
      fi
      return "$serial_status" ;;
    tests-durability)
      echo "-- nextest: durability lane (profile durability, host-capped crash matrices) --"
      local filter=()
      if [[ -n "$mac_scope" ]]; then filter=(--no-tests=pass -E "$mac_scope"); fi
      run_capped_lane durability ${filter[@]+"${filter[@]}"} ;;
    tests-install)
      run_capped_lane install ;;
    contracts)
      echo "== crates.io cohort packaging rehearsal =="
      nice -n 5 python3 tools/release/crates_registry.py
      echo "== public compile contracts =="
      nice -n 5 python3 tools/gate/check_public_compile.py ;;
    tooling)
      local tooling_status=0 binding_status=0
      echo "== structure: checker tests =="
      PLAK_GATE_INVENTORY=1 \
        python3 tools/gate/run_tooling_tests.py "${tooling_args[@]}" || tooling_status=$?
      python3 -m unittest discover -s deploy/cloudflare/host -p test_deploy.py || tooling_status=$?
      PLAK_TEST_BINARY="$plak_host" sh deploy/cloudflare/host/tests/offline.sh || binding_status=$?
      return "$((tooling_status ? tooling_status : binding_status))" ;;
    cloudflare)
      PLAK_WASM_SKIP_RECORD="$skip_record" nice -n 5 sh deploy/cloudflare/host/tests/smoke.sh ;;
    test-build)
      prepare_tests ;;
    *) echo "unimplemented step group: $1" >&2; exit 2 ;;
  esac
}

failed_groups=""
gate_status=0
# A group appends one line per skipped check to skip_record; the run keeps
# them in skipped_checks for the summary.
skip_record=''
skipped_checks="$dropped_checks"
group_spool="$(mktemp -d "$TMPDIR/plakd-groups.XXXXXX")"
trap 'rm -rf -- "$group_spool"' EXIT
record_group_result() {
  local group=$1 status=$2 skips=${3:-}
  if [[ -n "$skips" ]]; then skipped_checks+="$skips"$'\n'; fi
  if [[ "$status" -ne 0 ]]; then
    failed_groups="${failed_groups:+$failed_groups }$group"
    if [[ "$gate_status" -eq 0 ]]; then gate_status=$status; fi
  fi
}
run_timed() {
  local group=$1 state=${2:-} started status skips
  echo "== group: $group =="
  started=$SECONDS
  skip_record="$(mktemp)"
  set +e
  (
    set -Ee
    run_group "$group"
  )
  status=$?
  set -e
  skips="$(cat "$skip_record")"
  rm -f "$skip_record"
  echo "== time: $group $((SECONDS - started)) s =="
  if [[ -n "$state" ]]; then
    printf '%s\n%s' "$status" "$skips" >"$state"
  else
    record_group_result "$group" "$status" "$skips"
  fi
}

buffer_group() {
  run_timed "$1" "$group_spool/$1.state" >"$group_spool/$1.log" 2>&1
}

start_group() {
  CARGO_BUILD_JOBS=${2:-$jobs} buffer_group "$1" &
  group_pid=$!
}

replay_group() {
  local group=$1 pid=${2:-} status skips
  if [[ -n "$pid" ]]; then wait "$pid" || true; fi
  cat "$group_spool/$group.log"
  status="$(sed -n '1p' "$group_spool/$group.state" 2>/dev/null || true)"
  skips="$(sed -n '2,$p' "$group_spool/$group.state" 2>/dev/null || true)"
  record_group_result "$group" "${status:-1}" "$skips"
}

selected() { [[ ",$selection," == *",$1,"* ]]; }

test_build_needed=false
if [[ ",$selection," == *",tests-"* ]] || selected tooling; then test_build_needed=true; fi

test_jobs=$jobs
defer_static=false
if selected static; then
  static_preflight_failed='' clippy_failed='' structure_pid=''
  begin_static >"$group_spool/static.log" 2>&1
  if [[ "$batch_scoped" == true && "$test_build_needed" == true && -n "$structure_pid" ]] \
    && ! selected builds && ! selected rustdoc && ! selected rustdoc-alone; then
    defer_static=true
    test_jobs=$((test_jobs - structure_jobs))
  else
    finish_static
  fi
fi

# Nice compile-only jobs run beside the one shared test build, never beside
# a test lane or tooling. Even under an explicit Cargo jobs cap the children
# collectively get no more slots than that cap.
compile_only=()
if selected standalone && [[ "$standalone_started" != true ]]; then
  compile_only+=(standalone)
fi
if selected contracts; then compile_only+=(contracts); fi

# Install/RC link and doc commands use the main target before test preparation.
# In particular a later build must not overwrite the selected host binary.
for group in builds rustdoc rustdoc-alone; do
  if selected "$group"; then run_timed "$group"; fi
done

background=()
compile_count=${#compile_only[@]}
if [[ "$compile_count" -gt 0 && "$test_jobs" -gt "$compile_count" ]]; then
  compile_jobs=$((test_jobs / 8))
  if [[ "$test_build_needed" == false ]]; then
    compile_jobs=$((jobs / compile_count))
  elif [[ "$standalone_started" == true && "$test_jobs" -ge 5 ]]; then
    # The standalone chain has its own budget. Give the contracts more
    # than one slot without cutting the parallelism of the test build.
    compile_jobs=$((test_jobs / 4))
    if [[ "$compile_jobs" -lt 2 ]]; then compile_jobs=2; fi
  fi
  if [[ "$compile_jobs" -lt 1 ]]; then compile_jobs=1; fi
  for group in ${compile_only[@]+"${compile_only[@]}"}; do
    group_jobs=$compile_jobs
    test_jobs=$((test_jobs - group_jobs))
    start_group "$group" "$group_jobs"
    background+=("$group_pid")
  done
fi

test_build_ok=true
if [[ "$test_build_needed" == true ]]; then
  if [[ "$defer_static" == true ]]; then
    CARGO_BUILD_JOBS=$test_jobs buffer_group test-build
    finish_static
    replay_group test-build
  else
    CARGO_BUILD_JOBS=$test_jobs run_timed test-build
  fi
  if [[ -s "$group_spool/gateway" ]]; then
    plak_host="$(cat "$group_spool/gateway")"
  else
    test_build_ok=false
  fi
fi

if [[ "$standalone_started" == true ]]; then replay_group standalone; fi
if [[ ${#background[@]} -gt 0 ]]; then
  for index in ${!background[@]}; do
    replay_group "${compile_only[index]}" "${background[index]}"
  done
else
  for group in ${compile_only[@]+"${compile_only[@]}"}; do
    run_timed "$group"
  done
fi

parallel_handled=false
# The reference client has a private host fixture and nextest has its own
# process-guard root. Join tooling before the wall-clock and whole-pool lanes.
if [[ "$batch_scoped" == true && "$test_build_ok" == true && "$jobs" -gt 1 ]] \
  && selected tooling && selected tests-parallel; then
  start_group tooling
  tooling_pid=$group_pid
  buffer_group tests-parallel
  replay_group tooling "$tooling_pid"
  replay_group tests-parallel
  parallel_handled=true
fi

for group in "${all_groups[@]}"; do
  if ! selected "$group"; then continue; fi
  if [[ "$parallel_handled" == true && ( "$group" == tooling || "$group" == tests-parallel ) ]]; then continue; fi
  case "$group" in
    cloudflare) run_timed "$group" ;;
    tooling|tests-*)
      if [[ "$test_build_ok" == true ]]; then
        run_timed "$group"
      else
        echo "== not run: $group (test build failed) =="
      fi ;;
  esac
done
while IFS= read -r skipped; do
  if [[ -n "$skipped" ]]; then echo "== skipped: $skipped =="; fi
done <<<"$skipped_checks"
if [[ "$gate_status" -ne 0 ]]; then
  echo "== failed groups: $failed_groups =="
  exit "$gate_status"
fi
echo "== ok: $tier gate passed =="
