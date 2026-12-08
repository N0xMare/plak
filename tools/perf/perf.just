# Offline performance and size. Not a gate. Runs from the repository root.
set shell := ["bash", "-eu", "-o", "pipefail", "-c"]
set working-directory := '../..'

[private]
default:
    @just --justfile "{{justfile()}}" --list perf

# Production LOC density report (informational, not in any gate tier).
density:
    tools/perf/check_prod_loc.py

[doc("run the checked-in performance workloads")]
check *ARGS:
    tools/perf/perf-check.sh {{ARGS}}
