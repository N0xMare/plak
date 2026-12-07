# Plakous and plakd: system overview

Plakous is an embeddable, multi-provider, **single-agent** harness library
written in Rust. It runs one capable agent through one provider-neutral control
flow while preserving each protocol family's real wire semantics. It owns the
agent loop, canonical conversation, tools and effects, harness-plan
compilation, provider integrations, authentication, admission and
revalidation, durability, and semantic session recovery.

plakd is the product built on it: a host server, operator/batch CLI, and long-lived
JSONL transport that composes Plakous agents into a workspace-shaped coding tool
with configuration, queues, presentation, and multi-agent topology.

## The crate-set rule

**L0 is exactly four crates** — `plakous-model`, `plakous-tools`,
`plakous-agent`, and the `plakous` facade — **and L0 has no topology.** One
`Agent` drives one branch of exactly one **agent line** and at most one active
root turn. A line is durable single-agent lineage: its current head branch is
the only branch that commits; a head-advancing rebind or a same-store carry
moves the head onto a new branch of the same line, and a fork starts a new
line. A line has no nodes, parents or children, and no Plakous L0 file counts
topology names. Consumers may build many
Plakous agents and compose them, but each agent stays an isolated single-agent
runtime, and multi-agent composition does not enter L0 without a change to this
chapter.

Except for the product-owned `plakd-core` and `plakd-wire-types`, every
other `crates/**` package is a Plakous library in one of two positions.
**Below the facade** — `plakous-providers` and the engines — composed
behind the facade. Direct package nameability does not confer a support
promise. **Above the facade**,
`plakous-host-protocol` owns the neutral wire protocol and is never re-exported
by the facade. The facade is the only L0 complete-workflow surface.

`plakd-wire-types` occupies the existing `host` layer and depends on
`plakous-host-protocol` for serialized product extension vocabulary. It owns
no product handlers, configuration, persistence or runtime authority.

The `plakd` binary package owns product policy and composition. Its
repository-only `plakd-core` dependency owns hosted execution, the agent
tree and its store; its `plakd-runner` dependency owns the runner machine and
the `git`/`jj` workspaces it serves; its `plakd-gateway` dependency owns the
credential gateway service; `plakd-accounts` owns account identity and the
home's secret files, shared by all of them. The core consumes the facade, host protocol and
`plakd-wire-types` (the hosted settings document), selects image normalization
directly (chapter 06 §3), and never depends on the binary package. Neither
product library supplies a supported Rust API.

The repository-only `plakd-cloudflare` package under
`deploy/cloudflare/host` is the composition root of the preview hosted
host (chapter 02 §4.8). It depends on `plakd-core`, `plakd-wire-types`
and the facade, never on the `plakd` binary, and contains only platform
bindings: object entry points and storage, socket, alarm, RPC and binding
adapters. It adds no agent loop, tree logic, wire semantics or
configuration parser.

Product catalog construction and attachment eligibility are host services,
independent of client presentation. CLI inspection and hosted session options
consume the same product-owned catalog facts.

| Position | Owns | Does not own |
| --- | --- | --- |
| Plakous L0 (`plakous-model`, `plakous-tools`, `plakous-agent`, `plakous`) | the loop, canonical history, checkpoints, tools and effects, profiles and resolved plans, providers and dialects, credentials, admission, revalidation, durable store and its change feed, recovery | UI, product configuration and defaults, queues, workflow, live-test procedure, topology |
| Plakous above the facade (`plakous-host-protocol`) | neutral host wire vocabulary, typed views and JSONL projection | runtime, stores, product configuration and defaults |
| plakd (`bin/plakd`) | operator CLI and host transports, hosted session and its feed-derived projector, workspaces, agent tree and tree store, product configuration and defaults, home, product and telemetry stores | agent loop, canonical history, provider dispatch, credentials and checkpoint authority |

plakd resolves its defaults, makes them visible, and passes a **complete**
configuration into the facade. Product defaults are never resume or
revalidation authority. plakd never calls a provider directly, never keeps a
second inference loop, and never reconstructs canonical history from displayed
text. An account, model, or route change is a validated construction input that
creates an explicit rebind or fork boundary, not an in-place mutation.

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

The workspace is Rust edition 2024 with MSRV 1.100.0 and forbids unsafe Rust in
production code.

| Target | Status |
| --- | --- |
| `x86_64-unknown-linux-musl` | Supported; process tools and the in-process Code Mode evaluators run with host authority, without an OS sandbox (chapter 04) |
| `aarch64-apple-darwin` | Supported; process tools and the in-process Code Mode evaluators run with host authority, without an OS sandbox (chapter 04) |
| `x86_64-apple-darwin` | Not supported for process tools or Code Mode; fails closed |
| `wasm32-unknown-unknown` on Cloudflare Workers | Preview hosted host only (chapter 06 §2); not supported |

SQLite is statically embedded (3.54.0) with the reviewed compile options.

## Crate map

Every workspace member declares its architectural `layer` and support class in
`[package.metadata.plakous]`. The fuzz crate is not a workspace member and carries no such table. Libraries are grouped by
responsibility under `crates/`; the complete-workflow crate is
`crates/plakous`, and the product is `bin/plakd`. Directory groups do not
authorize dependency edges. Chapter 06 §3 owns the legal dependencies, support
classes and directory policy.

| Crate | Directory | Layer | Role |
| --- | --- | --- | --- |
| `plakous-model` | `crates/core/model` | `core` | Provider-neutral model contracts: the object-safe `LanguageModel` boundary, validated descriptors and capabilities, canonical tool definitions and schemas, deterministic response assembly |
| `plakous-tools` | `crates/core/tools` | `core` | Portable tool contracts, registries, exposure maps, execution environments and policy, the `ToolPack` seam and its compiler, durable composition markers and the standard identity vocabulary |
| `plakous-agent` | `crates/core/agent` | `core` | The single-agent runtime: private single-owner driver, canonical history, checkpoints, tool/effect scheduling, compaction, telemetry sink. Implementation lives in the unsupported `internal` tier of the same package |
| `plakous-image` | `crates/common/image` | `common` | The one image sniffer (re-exported by `plakous-tools`), the attachment count and per-message byte budget, and, under `normalize`, the one attachment and tool-result normalizer and image-file reader: decode, bound, downscale and re-encode, clipboard RGBA, the 64 MiB unread refusal; no runtime, and it reads only a caller-named file |
| `plakous-runner` | `crates/runtimes/runner` | `engine` | Portable `protocol` framing and wire types (chapter 01 §8.4); with `native`, the host link, runner service and retention endpoint, joined in process as a loopback for conformance. Product use is through the facade's hidden `plakous::runner` |
| `plakous-providers` | `crates/providers/plakous-providers` | `provider` | Provider dialects, three wire families, shared exchange, bounded HTTP and SSE framing, exact-route auth and portable credential gateway framing |
| `plakous` | `crates/plakous` | `facade` | Public facade: curated re-exports, session workflows with memory and SQLite backends, reusable composition, prompts and profiles, the MCP client, file, process, and web packs, and feature closures. The only dependency a complete-workflow embedder needs, and the only L0 complete-workflow surface |
| `plakous-host-protocol` | `crates/hosting/host-protocol` | `host` | Provider-neutral host wire types shared by the hosted session and the product: session intents and observations, their bounded channels, the typed views, the topology wire vocabulary, the presentation limits, and the JSONL projection |
| `plakd-wire-types` | `crates/hosting/plakd-wire-types` | `host` | Serialized product DTOs and extension classification over the host protocol; no settings, store, probe or mailbox authority |
| `plakd-accounts` | `crates/hosting/plakd-accounts` | `host` | Account identity (`AccountRef`, `Vertical`) and its admission errors, the product and state homes, no-follow private secret reads and, under `api-keys`, the home's API-key store and named secret shelves, and under `usage`, the Usage projection of one native subscription allowance read; portable identity, native files; no provider, subscription login, Code Mode or agent tree |
| `plakd-runner` | `crates/hosting/plakd-runner` | `host` | The runner machine: runner home, native daemon serve and ssh bridge, edge uplink, operator-terminal admission and the `git`/`jj` workspace operations the daemon serves; no provider, credential store, Code Mode or agent tree |
| `plakd-gateway` | `crates/hosting/plakd-gateway` | `host` | The credential gateway service: holder lock, Unix and TCP listeners, caller keys and scopes, the kill switch, audit, local API-key and subscription custody with an optional host custody extension, the account worker, the service verbs and the account admin verbs; no runner, Code Mode, agent tree or product configuration |
| `plakd-core` | `crates/hosting/plakd-core` | `host` | Internal hosted coordinator over `plakd-runner`'s workspace operations, agent tree and its persistence, product session rows, intents and projections, hosted settings admission, wire v14 session handlers and the session directory |
| `plakd` | `bin/plakd` | `bin` | The product: CLI grammar and the `plakd` binary, the JSONL stdio transport, the plakd home, product configuration, native product store files and admission, the telemetry store, and the composition root |
| `plak-runner` | `bin/plak-runner` | `bin` | The standalone runner binary over `plakd-runner`: `serve`, `connect --stdio`/`--edge`, `allow`, `edge-key`, `ps`, `status`; links no provider or Code Mode crate |
| `plak-gateway` | `bin/plak-gateway` | `bin` | The standalone credential gateway binary over `plakd-gateway`: `serve`, `init`, `status`, `check`, `doctor`, `caller`, `disable`, `enable`, `drain`, `audit`, and the account verbs `accounts`, `login`, `logout`, `refresh`, `key`, `remove`; accepts `plakd gateway`'s group word; links no runner or Code Mode crate |
| `plakd-cloudflare` | `deploy/cloudflare/host` | `bin` | Preview hosted composition root: Worker and object entry points and platform adapters over `plakd-core`; no runtime, tree or wire logic of its own |
| `plakous-codex-code-mode-protocol` | `crates/plakous/vendor/codex-code-mode-protocol` | `vendor` | Pinned Codex prompt and schema renderer |
| `plakous-test-support` | `tests/support/plakous-test-support` | `test` | Shared offline fixtures |
| `plakous-offline-crash-harness` | `tests/harnesses/offline-crash` | `test` | Offline crash and recovery driver |
| `plakous-mcp-fake-server` | `tests/fixtures/mcp-fake-server` | `test` | Scripted stdio and Streamable HTTP server |

Code Mode evaluators are not workspace crates: the facade links the pinned
djs (JavaScript and TypeScript) and micro-monty (Python) git dependencies
in process under `codemode`. The product ships `plakd`; runner machines may
run the standalone `plak-runner`, and credential gateway machines the
standalone `plak-gateway`, instead.

The facade's private `composition::cell::codex_exec` consumes the reviewed vendor snapshot at
`crates/plakous/vendor/codex-code-mode-protocol`, packaged as
`plakous-codex-code-mode-protocol` (upstream `codex-code-mode-protocol`, renamed),
which carries only the description and schema-rendering closure Plakous calls,
with its upstream identity and license recorded in its `PROVENANCE.md`. It is
the one member of the `vendor` layer, with no internal dependencies, and keeps
its upstream edition, rust-version, license and lints. Its independent
manifest keeps the Apache license and NOTICE in the release inventory. The
facade depends on it by path and exact version; no consumer needs a Codex
`[patch]` table.

## Facade features

`plakous` default features are empty. The embedder-safe workflow surface —
agent, application, construction, sessions, model, tools, profiles, `VERSION` — is always on.

| Feature | Gates |
| --- | --- |
| `openai`, `xai`, `anthropic`, `openrouter` | Re-export that provider crate as `plakous::<name>`. Provider internals, not a presentation surface |
| `auth` | `plakous::auth` secret, credential-store, OAuth, pin, and account-binding foundations; enables no provider |
| `web-fetch` | The independent plakd-run `fetch_url` HTTP tool and HTML-to-Markdown converter; enables no provider |
| `codemode` | `plakous::codemode`: the in-process djs and micro-monty engines with bounded resources and durable suspend and resume; pure Rust, builds for `wasm32-unknown-unknown` |
| `composition` | The local composition attachment seam in `plakous::agent` (`LocalCompositionAttachment`, `attach_local_composition`): Code Mode and JavaScript on the in-process engines. Implies `codemode`; reaches no credential, HTTP or subscription machinery |
| `composition-python` | Explicitly admits Python PTC and Python SDK profiles on the same engines; implies `composition` |
| `codex`, `grok`, `claude` | Each selects exactly its native subscription implementation, without a provider re-export or evaluator. Subscription vocabulary remains readable without any route |
| `mcp` | The MCP client (Streamable HTTP over the portable `HttpTransport`, native stdio, and the tool pack) through `plakous::mcp`; it builds for `wasm32-unknown-unknown`. The frozen `McpToolRecord` vocabulary remains available without the client or its transports. It enables only `plakous-providers/transport` of the provider crate |
| `gateway` | The credential gateway (chapter 01 §7.5) through the doc-hidden, unsupported `plakous::gateway` module: the wire protocol, and as they land the remote custodian and the relay server core. Implies `auth`; enables no provider and no JWT crypto. plakd always enables it |
| `runner` | The native runner link, service and retention, and the wire protocol (chapter 01 §8.4), through the doc-hidden, unsupported `plakous::runner` module. plakd always enables it |
| `runner-protocol` | Only the portable runner wire protocol, as doc-hidden `plakous::runner::protocol`, for hosts without the native link; the hosted host enables it |
| `store` | `plakous::sessions`: the session workflows, the feed, portable histories and the SQLite `SessionStore`, file-backed or `:memory:` on native targets |
| `sessions-sqlite` | Alias of `store` |
| `sessions-wasm-sql` | The Durable Object SQLite `SessionStore` on wasm32 (`SessionBackend::open_wasm_sql`); implies `store`. Not in `full` |
| `full` | All of the supported features above, plus the unsupported `gateway` and `runner` integrations |

Evaluator capability and subscription authentication are separate choices. A
Custom-model embedder that wants JavaScript or Python selects `composition` and links
the in-process engines without shared auth or transport. No facade consumer needs a `[patch]` table.

## Persisted versions

Backward compatibility is not preserved outside the rules below.
Remove obsolete paths rather than add compatibility layers, fallbacks or
migrations. Unshipped APIs and databases have no compatibility claim.

The latest workspace release is **0.0.4**. This build opens only its current
state key, `r28.e39.p40`, as native authority (chapter 02 §2.5).
Explicit legacy pruning may take schema-blind SQLite and holder locks
to prove another state directory is unused.
The 0.0.4 release uses `r28.e38.p38.t11`; migrate its settled sessions
offline using export and import (chapter 02 §2.5.1).

| Store | Owner | Current version |
| --- | --- | --- |
| Runtime session store (`runtime.sqlite3`), including the change feed | Plakous | SQLite schema **28**, additive admission revision |
| Runtime checkpoint graph and feed records (inside `runtime.sqlite3`) | Plakous | writes **39** until first locator publication, then admits **40**; reads **40** and **39**, state key component **e39**, context codec **4** |
| Product store (`product.sqlite3`): session and tree intents, views and effect records | plakd | generation **40**, revision **40** |
| Telemetry store (`telemetry/telemetry-v<schema>.sqlite3`) | plakd | schema **22**, disposable, never recovery authority |
| Session export document | plakd | writes **14**, imports **14** and **13**, refuses **12** and older |
| Hosted home and tree stores, object protocol (preview) | plakd | admission row per object; two-phase revisions |

Bump the runtime format epoch only when persisted runtime encoding changes,
not on a release or protocol cadence. Checkpoint component revisions are
frozen. Epoch 39 is the last declared runtime format cut. The v3 transmission
locator changes the runtime ledger encoding. Keep writing epoch 39 on a line
until it publishes its first epoch-40 locator. In the same transaction admit
epoch 40 as the store writer; opening or bootstrapping alone does not activate it.
Once activated, the store requires a 40-capable build even for lines that have
no locator. Read 40 and 39 in place and keep the key's epoch component at e39. An epoch-39 record
without a locator is non-resumable. The runtime reads the current and
immediately previous record epochs in place. No store under
the epoch-39 key was written with epoch-38 records; stores under the
epoch-38 key still require offline migration. Non-cut bumps leave the key's
epoch component at the last declared cut, separate from the writer epoch
(chapter 02 §2.5). Batch incompatible stored-format changes into declared
cuts. Running host upgrades stay within their current key. Migrate across
keys offline, never by opening a foreign key as native session authority.
Settled export and import is the portable carrier (chapter 02 §2.5.1).

The first exception is the session export document. A build MUST import
export documents of its own version and of the immediately previous version;
the previous importer is kept for one bump only. Older builds need not import
newer documents. Changes to the document, including history or binding
encodings, bump the version. The carrier preserves conversation history and
exact account/model replay scope, CarryBinding, named state, runner and
profile, not tree seal outcomes. Version 13 distinguishes `portable_session` from
the reserved `host_upgrade` kind; ordinary import accepts only portable
sessions (chapter 02 §2.5.1).

The second exception is the runner job-retention endpoint: a runner daemon MUST
serve, and the next build's daemon MUST speak, the retention endpoint of its own
version and of the immediately previous version, so that jobs started by the
previous build survive a planned upgrade within the same native runner protocol.
Across native protocols it provides inspection, not adoption. The endpoint is a same-user,
same-machine private socket with a fixed verb set (lines, transfer, jobs
snapshot/watch, read/poll, write, stop, disown, ack); it never starts work,
performs workspace effects or replays effects. Any change to its verbs or
encodings bumps its version; the previous version's speaker is kept for one
bump only.

The third exception is the credential gateway protocol (chapter 01 §7.5): a
gateway MUST serve, and the next build's callers MUST speak, the gateway
protocol of its own version and of the immediately previous version, so that
a planned upgrade of either side keeps inference and account operations
working. Its endpoints are fixed and path-versioned; the gateway serves
v3 and v2. It relays at most one upstream exchange per relay request or
v3 transmission and grants no session or store authority. It never
retries, translates or fails over; the pre-plaintext idle-socket replacement
rule (chapters 02 §4.7 and 04 §3.4) stays within that exchange. Changes to
endpoints, encodings or binding facts bump its version; the previous version's
speaker is kept for one bump only. Reattachment and cancellation never send
upstream.

The fourth exception is in-place product store revisions. A build
can advance an older revision of its own generation by additive changes only,
after exclusive owner admission, a consistent copy, and exact schema validation.
The revision moves in one transaction, and older builds refuse newer
revisions without writing. The first real revision can ship only when
no build that predates revision admission can run against that key; those
builds may write before their version checks. Generation changes discard the
revision steps and require offline migration (chapter 02 §2.5.1).

The runtime has a one-time, same-key exception to rebuild the object table
into epoch-neutral exact DDL. This is not an additive product or tree revision.
It requires a stopped store, exclusive SQLite ownership and a synced backup;
one transaction changes the shape without rewriting encoded payloads or
retained authority (chapter 01 §5.2).

Retention-only authority is irreversible for a host/line during that worker's
lifetime. Downgrading or reinstalling the drainer's own build triple does not
restore native control of that line: native adoption refuses until its retained
jobs are finished and consumed or explicitly disowned through a compatible
retention endpoint. Unrelated native lines remain usable. This exception grants
no cross-build native-store reader and changes no runtime schema or state key.

Hosted line objects store runtime sessions under the runtime rules above:
the same schema, format epochs and current-and-previous epoch reads. The
hosted home and tree stores and the object protocol (chapter 02 §4.8)
carry no compatibility claim across hosted homes; a change that is not an
additive revision starts a fresh hosted home and moves sessions by export
and import. Their revisions change in two phases, reading the next
revision before writing it.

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
