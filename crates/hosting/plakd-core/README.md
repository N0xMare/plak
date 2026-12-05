# plakd-core

Hosted coordination, workspace operations and durable agent trees for
[Plak](https://github.com/N0xMare/plak), an embeddable single-agent
multi-provider harness library (Plakous) and the command-line and terminal
product built on it. This repository-only package builds with `plakd`
and carries no direct-use Rust compatibility or support
promise. Documentation and the specification live in the repository.

## Portable library build

On `wasm32-unknown-unknown`, the library currently exposes
`hosted::activity` (tool activity classification) and `hosted::effort`
(reasoning effort vocabulary). The host protocol and product wire types
build independently on the same target. Draft ID generation uses Web Crypto
on that target; the native entropy path and wire format are unchanged.

The rest of `hosted`, all of `orchestration`, and `workspace` remain native:

- Hosted session execution, local supervision, and attachment routing rely
  on process-local scheduling, queues, clocks, and shutdown.
- Session homes, logs, process environments, skills, and workspaces use
  local filesystem and process authority. VCS and runner integration still
  use the native runner and local checkout semantics.
- Tree orchestration still couples its transitions to the native workspace,
  task set, and SQLite store. Store transactions, lease clocks, and custody
  are not ported.
- Hosted route binding and credential refresh, stdio MCP, and local
  composition still use the native facade selection. This build does not
  provide a portable gateway or an executable hosted session.
