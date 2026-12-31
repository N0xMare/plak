# Plakous and Plak: system overview

Plakous is an embeddable, multi-provider, **single-agent** harness library
written in Rust. It runs one capable agent through one provider-neutral control
flow while preserving each protocol family's real wire semantics. It owns the
agent loop, canonical conversation, tools and effects, harness-plan
compilation, provider integrations, authentication, admission and
revalidation, durability, and semantic session recovery.

Plak is the product built on it: the actor host, the `plak` command line,
the runner and the credential gateway, which compose Plakous agents into a
workspace-shaped coding tool with configuration, queues, presentation, and
multi-agent topology.

## The crate-set rule

**L0 is exactly four crates** — `plakous-model`, `plakous-tools`,
`plakous-agent`, and the `plakous` facade — **and L0 has no topology.** One
`Agent` drives one branch of exactly one **agent line** and at most one active
root turn. A line is durable single-agent lineage: one session's branch,
the only branch that commits; a fork starts a new line in a new session. A
line has no nodes, parents or children, and no Plakous L0 file counts
topology names. Consumers may build many
Plakous agents and compose them, but each agent stays an isolated single-agent
runtime, and multi-agent composition does not enter L0 without a change to this
chapter.

Except for the product-owned host libraries under `crates/hosting` and the
client libraries under `crates/client`, every other `crates/**` package is a
Plakous library **below the facade**, composed behind it. Direct
package nameability does not confer a support promise. The facade is the
only L0 complete-workflow surface.

`plakd-wire-types` occupies the `host` layer and owns the host wire: the
session intents and observations, the typed views, the topology vocabulary,
the framed protocol and the serialized product DTOs. The facade never
re-exports it. It owns no product handlers, configuration, persistence or
runtime authority.

The repository-only host libraries own the product. `plakd-core` owns
Home, Tree and Line orchestration, product composition, the agent tree
and its store, pure-Rust ingress, gateway readiness and the runner carrier,
channel and pairing. Two deployment shells share that actor engine:
`plakd-native` binds it to native services under the `plak-host` binary, and
`plakd-cloudflare` binds it to Durable Objects. Neither owns actor semantics.
`plakd-runner` owns the runner machine and the `git`/`jj` workspaces it
serves; `plakd-gateway` owns the credential gateway service;
`plakd-accounts` owns account identity and the home's secret files, shared
by all of them. The repository-only `plak-client` owns the client side of
the wire for the `plak` command line and every UI, and depends on
`plakd-wire-types` alone among workspace crates. It also builds for browsers,
without its sockets, files and TLS. The repository-only `plak-ui-core` owns
the client rules every UI shares, with no drawing, socket or clock, and
depends on `plak-client` and `plakd-wire-types` alone among workspace crates.
The core consumes the facade and `plakd-wire-types` (the host wire and the
hosted settings document) and never depends on an executable package. None of these libraries supplies a supported Rust API.

The repository-only `plakd-cloudflare` package under
`deploy/cloudflare/host` is the composition root of the preview hosted
host (chapter 02 §4.8). It depends on `plakd-core`, `plakd-wire-types`
and the facade, never on an executable package, and contains only platform
bindings: object entry points and storage, socket, alarm, RPC and binding
adapters. It adds no agent loop, tree logic, wire semantics or
configuration parser.

Product catalog construction and attachment eligibility are host services,
independent of client presentation. CLI inspection and hosted session options
consume the same product-owned catalog facts.

| Position | Owns | Does not own |
| --- | --- | --- |
| Plakous L0 (`plakous-model`, `plakous-tools`, `plakous-agent`, `plakous`) | the loop, canonical history, checkpoints, tools and effects, profiles and resolved plans, providers and dialects, credentials, admission, revalidation, durable store and its change feed, recovery | UI, product configuration and defaults, queues, workflow, live-test procedure, topology |
| Host wire (`plakd-wire-types`) | host wire vocabulary, typed views and serialized product DTOs | runtime, stores, product configuration and defaults |
| Host (`plakd-core`, `plakd-cloudflare`, `plakd-native`) | host transports, hosted session and its feed-derived projector, workspaces, agent tree and tree store, product configuration and defaults, home and product stores | agent loop, canonical history, provider dispatch, credentials and checkpoint authority |

The host resolves its defaults, makes them visible, and passes a **complete**
configuration into the facade. Product defaults are never resume or
revalidation authority. The host never calls a provider directly, never keeps a
second inference loop, and never reconstructs canonical history from displayed
text. An account, model, or route change is a validated construction input that
creates an explicit fork boundary, not an in-place mutation.

## Packages and support classes

Publication and Rust nameability confer accessibility, not support. A published
package carries no direct-use compatibility, qualification, or support promise
unless it is in the supported class.

The registry cohort is the facade and its non-dev workspace dependency
closure (chapter 06 §6.5). Cargo metadata and the workspace checker own
the package inventory. Repository-only packages set `publish = false`.

- **Supported:** the L0 Rust surfaces, each with an exact inventory pinned by
  a compile fixture, not by whatever happens to be `pub`.
- **Published internal:** the lower-layer packages that complete the
  registry cohort, without supported direct-use Rust APIs.
- **Repository-only:** the product, host libraries and test packages. The product's CLI and wire remain supported without
  registry publication.

Complete-workflow embedders depend on `plakous` alone. Narrow component
embedders may use `plakous-agent`, `plakous-model` (Custom model integration),
or `plakous-tools` (Custom tool integration).

## Platforms

The workspace is Rust edition 2024 and forbids unsafe Rust in production
code. The supported targets are `x86_64-unknown-linux-musl` and
`aarch64-apple-darwin`; the Cloudflare shell targets `wasm32-unknown-unknown` in preview.
Chapter 06 §2 owns the platform table. On the supported targets, process
tools and the in-process Code Mode evaluators run with host authority,
without an OS sandbox (chapter 04).

SQLite is statically embedded at the version the workspace pins for
`libsqlite3-sys`, with the reviewed compile options.

## Crate map

Every workspace member declares its architectural `layer` and support class in
`[package.metadata.plakous]`. The fuzz crate is not a workspace member and carries no such table. Libraries are grouped by
responsibility under `crates/`; the complete-workflow crate is
`crates/plakous`, and the executables are under `bin/`. Directory groups do not
authorize dependency edges. Chapter 06 §3 owns the legal dependencies, support
classes and directory policy.

| Crate | Directory | Layer | Role |
| --- | --- | --- | --- |
| `plakous-model` | `crates/core/model` | `core` | Provider-neutral model contracts: the object-safe `LanguageModel` boundary, validated descriptors and capabilities, canonical tool definitions and schemas, model events and the validated complete response |
| `plakous-tools` | `crates/core/tools` | `core` | Portable tool contracts, registries, exposure and projection maps with their durable descriptors, policy, the `ToolPack` seam and its compiler, deferred tool search, prompt pins and the standard identity vocabulary; and the execution environment with its local backend (process sessions, jobs and their output, workspace files, text search and change tracking) and the runner backend client |
| `plakous-agent` | `crates/core/agent` | `core` | The single-agent runtime: private single-owner driver, canonical history, checkpoints, tool/effect scheduling, compaction, telemetry sink. Implementation lives in the unsupported `internal` tier of the same package |
| `plakous-image` | `crates/common/image` | `common` | The one image sniffer (re-exported by `plakous-tools`) and, under `normalize`, the one tool-result image normalizer: decode within caller-given limits, downscale by area averaging and re-encode; no runtime, and it reads no files |
| `plakous-runner` | `crates/runtimes/runner` | `engine` | Portable `protocol` framing and wire types (chapter 01 §8.4) |
| `plakous-providers` | `crates/providers/plakous-providers` | `provider` | Three wire codecs, the route registry, one dispatch loop, subscription OAuth, bounded HTTP and SSE framing, exact-route auth and portable credential gateway framing |
| `plakous` | `crates/plakous` | `facade` | Public facade: curated re-exports, session workflows with memory and SQLite backends, reusable composition, prompts and profiles, the MCP client, file, process, and web packs, and feature closures. The only dependency a complete-workflow embedder needs, and the only L0 complete-workflow surface |
| `plakd-wire-types` | `crates/hosting/plakd-wire-types` | `host` | The host wire shared by the hosted session, the product and its clients: session intents and observations, the typed views, the topology wire vocabulary, the presentation limits, the framed protocol and its protocol 14 dialect, and the serialized product DTOs; no settings, store, probe or mailbox authority |
| `plakd-accounts` | `crates/hosting/plakd-accounts` | `host` | Account identity (`AccountRef`, `Vertical`) and its admission errors, the product and state homes, no-follow private secret reads and, under `api-keys`, the home's API-key store with its named-key shelves, and under `usage`, the Usage projection of one native subscription allowance read; portable identity, native files; no provider, subscription login, Code Mode or agent tree |
| `plakd-runner` | `crates/hosting/plakd-runner` | `host` | The runner machine: runner home, native execution service, daemon and ssh bridge, edge uplink and the `git`/`jj` workspace operations the daemon serves; no provider, credential store, Code Mode or agent tree |
| `plakd-gateway` | `crates/hosting/plakd-gateway` | `host` | The credential gateway service: holder lock, Unix and TCP listeners, caller keys and scopes, the kill switch, audit, local API-key and subscription custody with an optional host custody extension, the account worker, the service verbs and the account admin verbs; no runner, Code Mode, agent tree or product configuration |
| `plakd-core` | `crates/hosting/plakd-core` | `host` | Shared Home, Tree and Line actors, tree store, session directory, settings admission, projections and wire handlers, ingress, gateway readiness and runner carrier, channel and pairing |
| `plakd-native` | `crates/hosting/plakd-native` | `host` | Native shell over `plakd-core`: actor scheduling, SQLite files, listeners, token authentication, relay and lifecycle |
| `plak-client` | `crates/client/plak-client` | `host` | The client side of the host wire: host configuration, credentials, authenticated wire protocol 14 connections, one attached transcript and the session API; without sockets, files and TLS it also builds for browsers; depends on `plakd-wire-types` alone among workspace crates |
| `plak-ui-core` | `crates/client/plak-ui-core` | `host` | The headless client state rules every UI shares, with no drawing, socket or clock (also builds for `wasm32-unknown-unknown`): connection and session lists (grouped and archived), notices, one open transcript with its sub-agents, queue, controls, processes, recovery, workspace files and outbox messages, machine monitoring, gateway accounts, usage, sign-ins and limit choices, new-session planning with projects, and host settings edits; depends on `plak-client` and `plakd-wire-types` alone among workspace crates |
| `plak` | `bin/plak` | `bin` | The command line over `plak-client`, argument parsing and output only, including the `plak mcp` stdio server; links no provider, runner, gateway or Code Mode crate |
| `plak-host` | `bin/plak-host` | `bin` | The standalone host binary over `plakd-native`: `init`, `serve`, `status`, `doctor`, `drain`, `backup`, `restore`, `token`, `settings` and `runner` |
| `plak-runner` | `bin/plak-runner` | `bin` | The standalone runner binary over `plakd-runner`: `serve`, `connect --stdio`/`--edge`, `allow`, `identity`, `init-edge`, `edge-key`, `ps`, `status`, `stop`; links no provider or Code Mode crate |
| `plak-gateway` | `bin/plak-gateway` | `bin` | The standalone credential gateway binary over `plakd-gateway`: `serve`, `init`, `status`, `check`, `doctor`, `caller`, `disable`, `enable`, `drain`, `audit`, and the account verbs `accounts`, `login`, `logout`, `refresh`, `key`, `remove`; accepts an optional leading `gateway` group word; links no runner or Code Mode crate |
| `plakd-cloudflare` | `deploy/cloudflare/host` | `bin` | Preview hosted composition root: Worker and object entry points and platform adapters over `plakd-core`; no runtime, tree or wire logic of its own |
| `plakous-test-support` | `tests/support/plakous-test-support` | `test` | Shared offline fixtures |
| `plakous-offline-crash-harness` | `tests/harnesses/offline-crash` | `test` | Offline crash and recovery driver |
| `plakous-mcp-fake-server` | `tests/fixtures/mcp-fake-server` | `test` | Scripted stdio and Streamable HTTP server |

Code Mode evaluators are not workspace crates: the facade links the pinned
djs (JavaScript and TypeScript) and micro-monty (Python) git dependencies
in process under `codemode`. Releases ship `plak`, `plak-runner` and
`plak-gateway` in the primary archive and `plak-host` in a separate host
archive under the closed schema-3 shipping manifest (chapter 06 §§1, 6.6);
the Cloudflare host shell ships as source.

## Facade features

`plakous` default features are empty. The embedder-safe workflow surface —
agent, construction, model, tools, profiles, `VERSION` — is always on, and
`application` on native targets. The [facade manifest](../../crates/plakous/Cargo.toml)
defines feature closures, including `full`. The [embedding guide](../user-guide/embedding.md)
describes the supported surface.

Provider adapters, native subscriptions and evaluators are independent
choices. Auth, web fetch and MCP select no provider. Frozen subscription
and MCP vocabulary stays readable without the corresponding implementation.
Code Mode, MCP and external agents support `wasm32-unknown-unknown`.
The hidden gateway and portable runner integrations remain unsupported
even under `full`. Neither gateway feature selects a provider or JWT crypto.
See [feature isolation](01-plakous-library.md#121-feature-closures).

## Persisted versions

Backward compatibility is not preserved outside the rules below.
Remove obsolete paths rather than add compatibility layers, fallbacks or
migrations. Unshipped APIs and databases have no compatibility claim.

This build reads runtime format epochs **43 and 44** and writes **44**.
The previous release, 0.0.7, wrote epoch 40. Its sessions cannot cross the
epoch-43 cut: the history
and binding encodings changed (chapter 02 §2.5.1).

| Store | Owner | Current version |
| --- | --- | --- |
| Runtime session store, including the change feed: a SQLite file the caller names natively, a Line object's storage when hosted | Plakous | row schema **30**, format epoch **44**, context codec **5** |
| Session export document | hosted Home and `plak` | writes **16**; admits **16** and **15** by envelope; Home restores **16** only |
| Hosted Home, Tree and Line stores and the object protocol (preview) | `plakd-core` | admission row per object; floor-pinned additive migrations (chapter 02 §§4.6, 4.8) |

Bump the runtime format epoch only when persisted runtime encoding changes,
not on a release or protocol cadence. Epoch 43 is the last declared runtime
format cut. Open advances epoch 43 to 44 in place and refuses an
epoch-42 or older store as unsupported; older stores need offline migration. Between
cuts, read the current and immediately previous epochs in place. Batch
incompatible stored-format changes into declared cuts. Running host
upgrades stay within a cut. Only a cut that preserves the history and
binding encodings lets settled sessions cross by offline export and import
into the same hosted home, or into another hosted home under explicit
owner-authorized adoption (chapter 02 §2.5.1). An older-epoch store never
serves as session authority across a cut.

The first exception is the session export document. A reader MUST admit
export documents of its own version and of the immediately previous version
by their envelope (format, version and `portable_session` kind); the previous
version is kept for one bump only. Older builds need not admit newer
documents. Changes to the document, including history or binding encodings,
bump the version. Version 16 is the hosted Home's: it carries the root line's
history and named state with its seed commitment, the frozen binding,
runner placement and root transcript rows, not subagents or tree seal
outcomes. Home refuses to restore version 15, whose frozen binding and
history hold encodings the runtime format cut removed (chapter 02 §2.5.1).

The second exception is the credential gateway protocol (chapter 01 §7.5): a
gateway MUST serve, and the next build's callers MUST speak, the gateway
protocol of its own version and of the immediately previous version, so that
a planned upgrade of either side keeps inference and account operations
working. Its endpoints are fixed and path-versioned. It never retries,
translates or fails over, and reattachment and cancellation never send
upstream. Changes to endpoints, encodings or binding facts bump its version;
the previous version's speaker is kept for one bump only.

The third exception is in-place store revisions. Hosted Line objects store
runtime sessions under the runtime rules above. The hosted Home, Tree and
Line object stores and the object protocol (chapter 02 §4.8) carry no
compatibility claim across hosted homes. Within a release series, each
object store pins its format-cut floor and migrates any store from that
floor to the current write revision atomically in place on open, one
revision at a time, on both native and Cloudflare shells; stores below the
floor are refused unchanged (chapter 02 §§4.6, 4.8). A non-additive revision either declares a format cut or starts a fresh
hosted home, which refuses default imports from the retired home unless
the owner explicitly adopts them across homes (chapter 02 §2.5.1).

## How to read the rest of these docs

The [spec index](README.md) maps current behavior; the
[user guide](../user-guide/) owns usage. Read the section that owns the change.

### Spec admission

Change spec text only when a rule changes or the text is wrong. Replace the
text in its owning section rather than append to it; keep no decision history.
Do not add values that live in code, strings, inventories, private mechanisms,
test descriptions, or tool mechanics. Refer to the owning code rather than
copy its values.

Changes to public semantics, crate boundaries, persisted or wire formats,
security boundaries, or supported platforms MUST update the owning section
in the same change. Update the user guide in that change too if what an
operator types or sees changes.

Normative statements are present tense. **MUST**, **MUST NOT**, **SHOULD**, and
**MAY** appear only where omission would change safety, portability, or a
claimed contract.
