# plakd-core

Hosted coordination, workspace operations and durable agent trees for
[Plak](https://github.com/N0xMare/plak), an embeddable single-agent
multi-provider harness library (Plakous) and the command-line and terminal
product built on it. This repository-only package builds with `plakd`
and carries no direct-use Rust compatibility or support
promise. Documentation and the specification live in the repository.

## Portable library build

The target gates in [`src/lib.rs`](src/lib.rs) and
[`src/hosted/mod.rs`](src/hosted/mod.rs) keep native execution, credentials
and local workspace authority off `wasm32-unknown-unknown`. The
`standalone` gate builds the portable line-construction witness: resolving
a settings profile, binding a line to an exact account and runner, ordering
its optional tools and rendering child instructions.

The native `plakd::export_hosted_settings` library entry loads the home and
its named profiles into a revisioned `plakd-wire-types` document. It
exports account references, not credential sources or gateway addresses.
