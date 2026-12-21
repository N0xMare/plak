# Maintainer coverage, timing and opt-in sweeps. Runs from the repository root.
set shell := ["bash", "-eu", "-o", "pipefail", "-c"]
set working-directory := '../..'

[private]
default:
    @just --justfile "{{justfile()}}" --list dev

# Line/region/function coverage for the parallel and serial lanes, merged.
# Needs: rustup component add llvm-tools-preview && cargo install cargo-llvm-cov
[doc("line coverage for the parallel and serial lanes, in its own target dir")]
coverage:
    tools/dev/coverage.sh

# Slowest tests, per-binary and per-package totals and each lane's test span,
# from the JUnit reports the last nextest lanes wrote. Informational.
[doc("per-test timing from the last lanes' nextest JUnit reports")]
test-timing *ARGS:
    tools/perf/nextest_timing.py {{ARGS}}

[doc("trial serial and durability widths; overwrites their JUnit reports")]
weighted-lanes *ARGS:
    tools/dev/weighted-lanes.py {{ARGS}}

# Opt-in external jj writer compatibility; not part of a gate tier.
[doc("opt-in external jj writer compatibility; not a gate")]
jj-compat:
    tools/dev/jj-compat.sh
