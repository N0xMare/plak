# Plak

Plak is yet another open source agent harness: minimal pi-inspired core tool
set, multi-provider, multi-machine, multi-agent, highly
configurable/customizable, durable, lightweight and fast.

## Overview

**Plak** runs durable, multi-agent coding sessions in your own checkouts. Start
a session from the `plak` CLI, expose sessions to another tool over `plak mcp`,
or connect a Web or custom client over authenticated HTTPS (`/api`) and
WebSocket (`/wire`). Sessions stay alive when you disconnect, delegate work
recursively across agent trees, and preserve history across reconnects.

**Plakous** is the embeddable single-agent Rust harness underneath Plak. It
provides a unified multi-provider loop, file/process/web tool packs, an MCP
client, in-process Code Mode evaluators, compaction, and optional SQLite
persistence for native targets and WebAssembly. You can embed `plakous`
directly in your own Rust application without deploying any Plak service.

> **Security and isolation.** Agents run shell commands and edit files with the
> full OS authority of the user running `plak-runner`. There is no OS sandbox
> or tool-approval gate, and workspace roots are consent, not containment. Run
> `plak-runner` as a dedicated user, in a container, or in a VM when you need an
> isolation boundary. See the
> [security model](docs/user-guide/known-limits-and-security-model.md).

## Architecture

Plak splits coordination, credentials, and execution across three separate
planes so a shell command on a runner can never read provider keys:

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/architecture-dark.svg">
  <source media="(prefers-color-scheme: light)" srcset="docs/assets/architecture-light.svg">
  <img alt="Plak architecture: Clients connect over authenticated HTTPS /api and WebSocket /wire to the Plak Host (native plak-host, Cloudflare Workers, or local workerd running Home, Tree, and recursive Line actors over Plakous). The Host holds no provider keys and runs no shell, separating model and MCP calls to self-hosted plak-gateway (secrets only, no shell) from outbound end-to-end encrypted tool calls to the plak-runner fleet via the in-process relay or plak-runner-link (workspaces only, no model keys)." src="docs/assets/architecture-light.svg" width="100%">
</picture>

- **Single-owner durability:** one shared actor core (`Home`, `Tree`, `Line`
  in `plakd-core`, backed by SQLite) runs either natively under `plak-host` or
  as Cloudflare Durable Objects; actors communicate through receipted messages
  and every admitted root turn produces one terminal result.
- **Unified multi-provider loop:** one codec per provider protocol (Responses,
  Messages, Chat Completions) with exact-route authentication and no fallback
  across routes.
- **Crash-safe recovery:** interrupted model responses are recovered from the
  gateway when possible or abandoned cleanly, and mutating shell commands are
  never blindly replayed.
- **Focused tools and Code Mode:** six core coding tools (`read`, `edit`,
  `write`, `bash`, `process_wait`, `process_stop`), optional discovery via
  `tool_search`, in-process JavaScript/Python Code Mode cells (`exec`/`wait`),
  and automatic context compaction.
- **Recursive agent trees:** each session's `Tree` coordinates a recursive
  hierarchy of `Line` agents (`root -> child -> grandchild`), each running its
  own single-owner Plakous loop with scoped workspace grants, child waits, and
  isolated `git`/`jj` checkouts.

Read the [architecture guide](docs/user-guide/architecture.md) for the crate
map, turn lifecycle, and extension points, or the
[behavioral specification](docs/spec/README.md) for normative rules.

## Install and setup

For the latest tagged Cloudflare release (`v0.0.8`), install `plak`,
`plak-gateway`, and `plak-runner` into `~/.local/bin` on Linux x86_64 or Apple
Silicon macOS (`v0.0.8` predates `plak-host`; for native self-hosting from this
checkout, [build all four binaries from source](docs/user-guide/getting-started.md#build-from-source)
so the host, gateway, runners, and CLI stay on the same revision):

```sh
curl -fsSL https://raw.githubusercontent.com/N0xMare/plak/v0.0.8/install.sh | PLAK_VERSION=0.0.8 sh
export PATH="$HOME/.local/bin:$PATH"
```

1. **Gateway:** run `plak-gateway` with your provider keys or subscription
   logins over loopback/tailnet for [`plak-host`](docs/user-guide/self-hosting.md)
   or [connect it via Workers VPC](docs/user-guide/gateway.md#private-workers-vpc-binding)
   for Cloudflare.
2. **Host:** run [`plak-host`](docs/user-guide/self-hosting.md) natively on
   Linux or macOS (e.g. behind `tailscale serve`), or
   [deploy on Cloudflare](deploy/cloudflare/host/README.md#deploying), then
   [push settings](docs/user-guide/configuration.md#reading-and-pushing)
   (or follow [Getting started](docs/user-guide/getting-started.md) to test
   settings and gateway access on local `workerd` without pairing runners).
3. **Runners:** [pair `plak-runner`](docs/user-guide/runners.md) on each Linux
   or macOS machine whose checkouts agents should reach.
4. **CLI:** point `plak` at a native host (`--bearer-file` with a `user` token)
   or a Cloudflare host (`--access-file` with your Access client ID and secret
   on two lines in a `0600` file) and run a session (`plak run` makes a live
   model call and may incur charges):

```sh
plak host add team https://host.example.com --access-file ~/.config/plak/team.token --default
plak status
plak run --machine build --workspace /home/me/src/app "Run the tests and summarize failures"
plak log --last --full
```

### Embed Plakous in Rust

With Rust 1.100.0, run the deterministic offline example (using `plakous::faux`
and SQLite persistence, no provider account needed):

```sh
cargo run --locked -p plakous --example durable_session --features sessions-sqlite
```

Add the facade in `Cargo.toml` (default features are empty; see
[embedding.md](docs/user-guide/embedding.md) and
[provider_direct.rs](crates/plakous/examples/provider_direct.rs)):

```toml
plakous = { git = "https://github.com/N0xMare/plak", tag = "v0.0.8", features = ["sessions-sqlite"] }
```

### User guide

- [User guide index](docs/user-guide/README.md),
  [Getting started](docs/user-guide/getting-started.md), and
  [Native self-hosting (`plak-host`)](docs/user-guide/self-hosting.md)
- [Configuration](docs/user-guide/configuration.md) and
  [Providers and accounts](docs/user-guide/providers-and-accounts.md)
- [Gateway](docs/user-guide/gateway.md) and
  [Runners](docs/user-guide/runners.md)
- [CLI and MCP](docs/user-guide/cli.md) and
  [Client integration](docs/user-guide/integrating.md)
- [Agents and orchestration](docs/user-guide/agents-and-orchestration.md) and
  [Embedding Plakous](docs/user-guide/embedding.md)
- [Security model](docs/user-guide/known-limits-and-security-model.md) and
  [Troubleshooting](docs/user-guide/troubleshooting.md)

## Development

Plak targets **Rust 1.100.0** (pinned toolchain and MSRV) on Linux x86_64 musl
and Apple Silicon macOS.

| Path | Contents |
| --- | --- |
| [`bin/`](bin/) | `plak`, `plak-host`, `plak-gateway`, and `plak-runner` binaries |
| [`crates/plakous/`](crates/plakous/) | Published `plakous` facade over L0 (`plakous-model`, `plakous-tools`, `plakous-agent`) and `plakous-providers` |
| [`crates/hosting/`](crates/hosting/) | `plakd-core`, `plakd-native`, `plakd-gateway`, `plakd-runner`, `plakd-accounts`, and `plakd-wire-types` |
| [`crates/client/`](crates/client/) | `plak-client` wire and session client library |
| [`deploy/cloudflare/`](deploy/cloudflare/) | `host` (`Home`, `Tree`, `Line` Workers) and `runner-link` relay |
| [`docs/`](docs/), [`tests/`](tests/), [`tools/`](tools/) | User guide, normative spec, offline integration contracts, and gate/release tooling |

```sh
just dev-tools install     # install pinned dev tools and wasm32 target
just fast <packages>       # fast worker gate for touched crates
just batch                 # Linux integration gate (macOS: just batch-mac)
```

**Compatibility:** wire protocol 14 · runner protocol 11 · runtime epoch 44
(upgrades epoch 43 in place; pre-epoch-43 stores cannot cross the format cut,
and `0.0.x` releases make no general compatibility promise; see
[persisted versions](docs/spec/00-overview.md#persisted-versions)).

See [Spec 05](docs/spec/05-testing-and-evidence.md) for testing and opt-in live
checks, [Spec 06](docs/spec/06-build-and-support-surface.md) for release gates,
[CHANGELOG.md](CHANGELOG.md), [CONTRIBUTING.md](.github/CONTRIBUTING.md), and
[SECURITY.md](.github/SECURITY.md).

## License

Project-authored code and the `plakous` facade are licensed under the
[MIT License](LICENSE). Third-party notices live in
[`crates/plakous/NOTICE`](crates/plakous/NOTICE) and the release `THIRD-PARTY`
inventory:

- **OpenAI Codex** (Apache-2.0,
  [`crates/plakous/LICENSE-APACHE`](crates/plakous/LICENSE-APACHE)): Code Mode
  `exec` pragma parser and `exec`/`wait` descriptions.
- **In-process Code Mode evaluators** linked by `plakous`: `micro-monty`
  (`MIT AND PSF-2.0 AND Unicode-3.0`) and `djs` (`MIT OR Apache-2.0`).
- **[pi](https://github.com/earendil-works/pi)** (MIT): condensed tool
  descriptions (1.10.0, Copyright (c) 2026 Earendil Inc.) and file/shell tool
  schemas (1.1.0, Copyright (c) 2025 Mario Zechner).
