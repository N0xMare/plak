#!/usr/bin/env bash
# Keep cache daemon startup independent of gate scratch and test credentials.
set -euo pipefail
unset OPENAI_API_KEY XAI_API_KEY ANTHROPIC_API_KEY OPENROUTER_API_KEY
unset PLAK_PRINT_PROMPT_PINS PLAK_UPDATE_GOLDENS PLAK_UPDATE_BINDING_CONTRACTS
for name in "${!PLAK_TEST_@}"; do
  unset "$name"
done
export TMPDIR=/tmp
# Every daemon this shim starts uses /tmp, even after an idle timeout.
# If a legacy or non-gate daemon still points at deleted scratch, run
# `sccache --stop-server` once before retrying; don't stop shared jobs here.
exec "${PLAK_GATE_SCCACHE:?missing cache executable}" "$@"
