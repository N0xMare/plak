# plakd-core

Hosted coordination, workspace operations and durable agent trees for
[Plak](https://github.com/N0xMare/plak), an embeddable single-agent
multi-provider harness library (Plakous) and the command-line and terminal
product built on it. This repository-only package builds with `plakd`
and carries no direct-use Rust compatibility or support
promise. Documentation and the specification live in the repository.

## Portable library build

The target gates in [`src/lib.rs`](src/lib.rs) and
[`src/hosted/mod.rs`](src/hosted/mod.rs) expose only `hosted::activity` and
`hosted::effort` on `wasm32-unknown-unknown`. The `standalone` gate checks
both exports on that target.
