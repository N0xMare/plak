# Plak / Plakous recipes (Linux/macOS). Gate tiers and cadence: spec 06 §8.
# Each module sets its working directory to the repository root, so recipes
# keep root-relative paths.

set shell := ["bash", "-eu", "-o", "pipefail", "-c"]

mod musl 'tools/musl/musl.just'
mod perf 'tools/perf/perf.just'
mod dev 'tools/dev/dev.just'
mod upstream 'tools/dev/upstream.just'

_default:
    @just --list

# Global fmt/structure, affected-package clippy, then the touched packages' tests.
[doc("static and touched-package parallel tests; --rdeps includes dependent tests")]
fast *PACKAGES:
    tools/gate/dev-check.sh --fast {{PACKAGES}}

[doc("integration batch: static, standalone (including portable runner protocol), contracts, tooling and scoped tests")]
batch:
    tools/gate/dev-check.sh --batch

[doc("macOS integration batch: workspace clippy and platform-sensitive tests")]
batch-mac:
    tools/gate/dev-check.sh --batch-mac

[doc("exact-tree macOS install supplement: complete offline test suite")]
install-checks:
    tools/gate/dev-check.sh --install-checks

# Exactly these comma-separated groups, in canonical order (for independent lanes).
[doc("comma-separated groups in canonical order (PLAK_BATCH_BASE applies batch scope)")]
steps GROUPS:
    tools/gate/dev-check.sh --steps {{quote(GROUPS)}}

[doc("offline authenticated edge runner relay tests")]
runner-link:
    source tools/gate/dev-tools-prefix.sh; \
    PATH="$(plak_dev_tools_prefix "$(pwd -P)")/bin:$PATH" sh deploy/cloudflare/runner-link/tests/offline.sh

[doc("offline private binding test against the loopback gateway")]
gateway-vpc-offline:
    sh deploy/cloudflare/host/tests/offline.sh

[doc("offline Cloudflare host wasm build and Durable Object admission smoke")]
cloudflare-host:
    source tools/gate/dev-tools-prefix.sh; \
    PATH="$(plak_dev_tools_prefix "$(pwd -P)")/bin:$PATH" sh deploy/cloudflare/host/tests/smoke.sh

[positional-arguments]
[doc("regenerate derived pins and fixtures (omit parts to regenerate all)")]
regenerate *PARTS:
    python3 tools/gate/regenerate.py "$@"

[doc("release candidate: every group and the long-turn soak")]
full:
    tools/gate/dev-check.sh --full

[doc("opt-in long-turn retirement evidence (also included in full)")]
soak:
    tools/gate/dev-check.sh --soak

[doc("check development prerequisites without installing anything")]
doctor:
    bash tools/dev/doctor.sh

[positional-arguments]
[doc("run an isolated loopback host, gateway and runner (--smoke for a readiness test)")]
dev-host *ARGS:
    python3 tools/dev/dev-host.py "$@"

dev-tools *ARGS:
    tools/gate/dev-tools.sh {{ARGS}}

[doc("cargo fmt, then ruff format on the checked Python paths")]
fmt:
    root="$(pwd -P)"; \
    source tools/gate/dev-tools-prefix.sh; \
    export PATH="$(plak_dev_tools_prefix "$root")/bin:$PATH"; \
    cargo fmt --all; \
    ruff format tools tests/tooling deploy/cloudflare/host/*.py

[doc("workspace all-features clippy, warnings denied")]
clippy:
    tools/gate/clippy.sh

# cargo nextest with the isolated test environment (spec 05 §1).
# Inner loop: just nextest -p PKG --all-features --profile offline -E 'test(name)'
# Positional arguments: an unquoted {{ARGS}} splice breaks on `-E 'package(x)'`.
[positional-arguments]
[doc("isolated cargo nextest")]
nextest *ARGS:
    root="$(pwd -P)"; \
    source tools/gate/dev-tools-prefix.sh; \
    export PATH="$(plak_dev_tools_prefix "$root")/bin:$PATH"; \
    tools/gate/dev-tools.sh check-nextest; \
    if [[ "${1:-}" == -p ]]; then set -- run "$@"; fi; \
    tools/gate/test-env.sh -- python3 tools/gate/test-processes.py -- cargo nextest "$@"

[doc("exact-tree install gate")]
install:
    tools/gate/dev-check.sh --install
