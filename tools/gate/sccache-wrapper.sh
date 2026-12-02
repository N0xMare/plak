#!/usr/bin/env bash
# Keep cache daemon startup independent of gate scratch and test credentials.
set -euo pipefail
leaked_names="$("$(dirname "$0")/test-env.sh" --unset-names)"
while IFS= read -r name; do
  unset -v "$name"
done <<< "$leaked_names"
for name in "${!PLAK_TEST_@}"; do
  unset "$name"
done
export TMPDIR=/tmp
# Every daemon this shim starts uses /tmp, even after an idle timeout.
# If a legacy or non-gate daemon still points at deleted scratch, run
# `sccache --stop-server` once before retrying; don't stop shared jobs here.
exec "${PLAK_GATE_SCCACHE:-sccache}" "$@"
