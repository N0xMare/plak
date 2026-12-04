# Contributing

Contributions are accepted under the repository's [MIT license](../LICENSE). By
submitting a pull request you agree to license your contribution under it.
There is no CLA and no DCO sign-off.

## Before you change anything

- Use the section map in [`AGENTS.md`](../AGENTS.md) to read the spec section
  that owns your change. Follow [spec admission](../docs/spec/00-overview.md#spec-admission)
  when updating it.
- Report security issues privately; see [SECURITY.md](SECURITY.md).

## Build and test

You need Rust 1.100.0 (pinned by `rust-toolchain.toml`), a C/C++ toolchain,
[`just`](https://github.com/casey/just), Python 3.11+ and `nm`. Supported
platforms are Apple Silicon macOS and Linux x86_64 musl.

```sh
just dev-tools install   # once: pinned cargo-nextest, cargo-deny and ruff
just fast PKG...         # worker gate; add --rdeps for dependent tests
just steps static        # workspace static group
```

There is no CI except the release workflow ([spec 06 §6.6](../docs/spec/06-build-and-support-surface.md)).
A pushed release tag builds, attests and publishes the GitHub Release.
Only final tags then publish missing cohort versions to crates.io. Before
tagging, create the `crates-io` GitHub environment and set its secret with
`gh secret set CARGO_REGISTRY_TOKEN --env crates-io`. Provide a current
crates.io token authorized to publish the cohort. If publication
fails after the GitHub Release succeeds, rerun the failed job; versions
already on the index are skipped. A manual run rehearses the build,
attestation and crate packaging without publishing. Rehearse crate
packaging locally with `just steps contracts`.

Worker branches iterate and finish with `just fast <packages>`
plus the groups their change needs; say in the pull request which gates passed
and on which platform. The integration batch, install and release candidate gates
are [spec 06 §8](../docs/spec/06-build-and-support-surface.md).

Run `just upstream check` weekly and open a co-design task for drift
in tools and schemas, prompts, the wire protocol and headers, client versions,
or model catalogs. Use `just upstream check --compare` for a local mock
request diff under `target/upstream-currency/` (optionally reuse pinned native
captures with `--baseline`); check upstream catalog and protocol evidence
separately. Before tagging, update the manifest for adopted changes or record a
decision for the exact upstream version with `version`, `retained_version`,
`reviewed_at`, and `reason`. Run the check again, copy its snapshot from
`target/upstream-currency/` to `tools/release/`, commit it, and run
`just upstream verify`. Grok's channel has no public release history, so it
costs a review or explicit decision for the current stable release even if
it was just promoted: the grace window cannot defer it.

## Pull requests

- Keep each pull request small and focused on one change.
- Explain user-visible changes in your commits.
- Test externally meaningful behavior and failure modes deterministically.
  Live provider tests are opt-in and paid; do not add them to any gate.
- No credentials, auth headers, private session data or unsanitized provider
  captures in code, tests, fixtures or logs.
- No `unsafe`, and the narrowest visibility that works.
