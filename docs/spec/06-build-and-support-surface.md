# Build and support surface

This chapter states how the workspace is built and installed, which packages
carry a support promise, what may be depended on, and what the repository
distributes. Chapter 00 gives the crate map and the facade feature table; this
chapter gives the classification rules, the build recipes, and the policies that
constrain them.

## 1. Distribution

plakd and Plakous release as one exact cohort. Workspace packages inherit
the workspace version and internal dependencies; each packaged manifest
selects its exact cohort. The vendored Code Mode protocol keeps its upstream
version and is pinned exactly. Only supported and published-internal
packages are publishable (§3); test fixtures and fuzz targets do not publish.
Registry publication is deferred (§6.5); a checkout is a complete build.
Compatibility is limited to the [persisted-version rules](00-overview.md#persisted-versions).

Each release tag carries one tarball per supported target and
`SHA256SUMS` (§6.6). There is no self-update or `plakd update` verb (§6.3).
Provider feature selection grants neither retry nor credential authority;
the header-free exchange observer is shared across those routes.

## 2. Platforms

`Cargo.toml` owns the workspace edition and MSRV; `rust-toolchain.toml`
pins the MSRV toolchain and lint/format components. Ordinary development
builds exercise that MSRV; Clippy suggestions and Cargo resolution honor it.
The wasm check target is installed by the tools recipe, not listed in the
toolchain file, so offline toolchain entry does not try to download it.

| Target | Status |
| --- | --- |
| `x86_64-unknown-linux-musl` | Supported target; musl evidence comes from an explicit `--target x86_64-unknown-linux-musl` build |
| `aarch64-apple-darwin` | Supported for daily maintainer builds and the product |
| `x86_64-apple-darwin` | Not supported. Process tools and Code Mode fail closed |

Anything else is unsupported: it may compile, and compiling is not support.
`wasm32-unknown-unknown` is not a supported product target. The `standalone` group
checks it for the portable crates.

The ordinary release commands use the selected Cargo target (the host target
by default); a Linux build without `--target` produces GNU/Linux binaries, and
results from it establish GNU/Linux behavior only.

## 3. Package classes

Publication and Rust nameability confer accessibility, not support. A package
being present, a symbol being `pub`, and a crate being resolvable are facts about
reachability. None of them confers integration status, context evidence,
provider qualification, recovery certification, or source compatibility.

| Class | Meaning |
| --- | --- |
| Supported | A documented consumer product with an explicit inventory, a compatibility baseline, a direct external workflow, and a correctness obligation |
| Published internal | A necessary dependency and deliberate advanced-use implementation surface, released in the exact cohort, with no direct-use compatibility, qualification, or support promise |
| Repository-only | Test, fixture, and crash-harness packages, kept outside the production dependency closure entirely and never published |

Root `Cargo.toml` and each package's `package.metadata.plakous` own the
package inventory, layer, class, layout and legal production edges.
`tools/gate/check_workspace.py` enforces them. Directory placement grants
no dependency permission; additions, moves and reclassification are reviewed.
The workspace excludes `.plak` (operator state and fork worktrees), not
arbitrary nested packages. The supported packages are L0 plus `plakd`,
whose library and executable have the same name. No legacy `plak` alias or
shim ships; retired packages are not yanked.

`plakd-wire-types` is serialized product vocabulary over
`plakous-host-protocol`, not a command SDK. It depends on no hosted, store,
configuration or runtime package. Reload probes stay in the product. DTO
placement does not change serialized bytes or require a protocol cut by
itself. The external host-protocol compile fixture verifies both typed
extension envelopes and extension-free Core, not a support promise.

The common runner protocol and engine's daemon/client/loopback are
implementation packages, exposed through the doc-hidden facade runner
module to `plakd runner`, not a stable embedder API (chapter 01 §8.4).
Paid Harbor packaging does not qualify musl or extend product support
(chapter 05, Harbor bakeoff).

The `harness` layer sits under the facade and depends on `core`, `common`,
`engine`, and itself: a composition crate may depend on a pack. One rule
narrows that — `plakous-prompts` depends on no pack and no composition crate in
production, so instruction text never acquires an opinion about which tools
exist. The `host` layer sits above the facade and consumes only `plakous` and
other `host` packages, except for `plakous-hosted`'s recorded edge to the
common `plakous-image` described below; nothing in it is re-exported by the
facade. The
`vendor` layer holds `plakous-codex-code-mode-protocol` alone; it depends on
no workspace package. The `engine` layer may depend on it; the composition
compiler's explicit `plakous-compose` exception is the only harness edge.
It is a member of the cohort and keeps its upstream edition,
rust-version, Apache-2.0 license and `unsafe_code = "forbid"` lint table rather
than the workspace's.

`plakd` names `plakous-host-protocol` under its recorded host-layer edge
exception. The product ships no application-client module.

The facade's optional native-route edge to `plakous-exchange` is an explicit
exception for shared model-lookup backoff policy. Its Grok route also names
the shared `plakous-responses` configuration error type, without linking
another provider for that vocabulary. Neither exception moves catalog
transport, parsing or provider admission into the facade. A separate narrow
`plakous-auth` to `plakous-model` exception lets the credential HTTP adapter
consume the one provider-neutral classified request gate. It does not put
provider names, credentials or HTTP into the model crate.

`plakous-image` (layer `common`) is the one image sniffer, the attachment
count and per-message byte budget, and, under its `normalize` feature, the
one image normalizer and image-file reader. Two recorded edge exceptions reach
it: `plakous-tools` re-exports its sniffer as `plakous_tools::{sniff_image,
ImageHeader, ImageSniffError}` and takes it with default features off and no
feature, so no L0 crate links a decoder; and `plakous-hosted` names it
directly, its `images` feature forwarding `plakous-image/normalize`, the
single reviewed host feature edge below the facade besides the
repository-only store tracer. Hosted keeps thin `DraftImage` wrappers and
asserts at compile time that the image count, image byte bound and
per-message budget equal `plakous-agent`'s admission constants. The workspace
checker requires the crate to name no workspace package and the
`plakous-tools` edge to stay featureless. A client product that does not
link the facade depends on `plakous-image` alone, with chip text from
`plakous-host-protocol::labelled_chip`. The crate has no runtime and reads
only a caller-named file; its only external dependency is the optional
`image` crate.

`plakous-auth::api_key` is the common owner of injected API-key secrets,
generation fingerprints, typed sources and the static source. The facade's
`api_key` module is enabled by auth or any credential-bearing route feature;
each API provider declares the common dependency itself. Provider namespaces
re-export the same `ApiKey`, not separate secret wrappers, and retain concrete
request and account-authority types. The old branded key/source/grant APIs are
removed rather than kept as compatibility aliases.

### 3.1 What each supported package promises

Support is limited to five inventories, and each is pinned by code rather than
by whatever happens to be `pub`.

| Package | Supported inventory | Pinned by |
| --- | --- | --- |
| `plakous` | The curated root: `VERSION`, plus every import and workflow in the facade fixture, including the explicitly named model, tool, coding-pack, registry, and workspace values, and the opaque session workflows | The external `tests/fixtures/facade-consumer`, the one list of the supported root: the contracts gate builds and runs it, so every name compiles from outside the workspace and every workflow in it executes |
| `plakous-agent` | The explicit construction, prompt/turn, control and acknowledgement, result, observation and atomic attach contract, context-source, profile and policy, usage, and telemetry reexports. Hosts own presentation; no raw checkpoint, store, or runtime authority | `crates/core/agent/src/lib.rs` and `tests/fixtures/agent-consumer` |
| `plakous-model` | The Custom-model construction and registration seam: `LanguageModel`, validated preparation inputs and results, Custom descriptor and implementation identity, the identifiers and capability values needed to build them, and the typed preparation error | `tests/fixtures/model-consumer` |
| `plakous-tools` | The Custom-tool construction and registration seam: executor, future and context, invocation and outcome, registry builder and frozen registry, registration and executor identifiers, the image-normalizer hook and its typed sourced refusal, plus the model-owned definition, schema, effect, and concurrency values | `tests/fixtures/tools-consumer` |
| `plakd` | The installed process behaviors of the binary: version, help and recursive help; `wire schema` (chapter 02 §4.4); `config init/set/show`; `doctor`, `session list`, key status; confirmation and no-guessed-context failures; non-TTY bare invocation; missing-auth exit 3; malformed-argv exit 2. There is no supported direct Rust library API | `bin/plakd/tests/integration/cli_contract.rs` and the tooling real-host integration client. `cli.rs` is implementation grammar, not output or exit authority |

A direct-package symbol outside the corresponding fixture is nameable, not
supported — even when a facade reexport of the same name is separately
supported through the curated root. Root-facade support and direct-package
support are curated independently.

### 3.2 Withheld authority

The facade's always-on `application` executor and `run_once_until_signal` take
caller-supplied cancellation and contain no terminal policy. Ctrl-C, secret
reading and browser opening are plakd implementations. The neutral
`sessions::isolated_tool_scheduler` supports concurrent sessions in one
process without exposing scheduler authority. Assignment prompt renderers
and their unchanged digest pins live in `plakous-hosted::child_prompts`;
no multi-agent prompt module is exported by the L0 facade.

Some items must be `pub` for cross-crate composition inside an unpublished
source tree. They are not consumer surface:

- the `plakous_agent::internal` tier — the single-owner driver, private
  endpoint, durable coordinator, checkpoint/manifest/lifecycle authority, object
  graph and codecs, recovery-scope table, rehydration,
  runtime ledgers, and the runtime-only tool scheduling, authorization, effect,
  timer, task, and supervision values;
- `plakous_tools::internal`, a construction-only seam that grants no scheduling,
  admitted-effect, or supervision authority;
- `plakous-store` mechanics — the semantic store trait, commands, leases, CAS,
  receipts, backend errors, SQLite schema, and rows;
- any facade bridge returning either authority family; and
- fixture, crash-harness, campaign, pricing, approval, reservation, settlement,
  anti-rollback, and maintainer-liability policy.

The internal tier is deliberately nameable so official sibling crates can
compose against it. `#[doc(hidden)]` is not a support boundary, and the lasting
proof is the supported-root inventory plus the compile-negative pins described
in chapter 05.


### 3.3 Package contents

Embedded assets live in the package that embeds them. The workspace checker
keeps `include_str!` and `include_bytes!` inside the package root, including
in tests. The vendored Code Mode grammar retains its upstream license,
notice and provenance.

## 4. Product features

Product catalog construction and attachment eligibility do not depend on the
application client. Credential and model-admission tests, settings metadata
default checks and JSONL compaction-view rebuild tests run on the host surfaces.

Library compile-time capabilities are additive. A capability merits a feature when it
adds at least five exclusive packages, a C/system build or 1 MB stripped; ships
or spawns an executable; has a distinct trust, legal or network posture; or
integrates with a platform. Other choices belong in runtime configuration.
Feature selection must not change persisted or wire vocabularies. The release
profile remains speed-focused; feature work does not change its optimization.

The hosted `RuntimeFactory` is a sealed host-level construction port, not an
embedder extension point despite the published-internal crate's nameability.
Only production construction is available without `test-support`; the cfg'd
test kit supplies the scripted implementation and the private registered-route
authority token. Native and API rebind target opens use that same sealed port.

Test-only deadline overrides are reviewed exceptions: `plakous/test-support`
reads `PLAK_TEST_SESSION_LEASE_SECONDS` only in `test_session_lease.rs`, and
`plakous-cell/test-hooks` reads `PLAK_TEST_CELL_HELLO_MS` only in
`test_hooks.rs`. Other builds do not compile those readers.
`plakd/test-support` enables `plakous/test-support`, which enables
`plakous-cell/test-hooks` when the cell client is already linked, and
`plakous-agent/test-hooks`, whose `test_hooks.rs` names on stderr a
credential-wait clear the event hub refused (a production build drops it
silently, as before). The hello override accepts 1 through 30 000 milliseconds
and no more. Those three seams on the facade, cell and agent are hidden from
the 2n+3 closure witnesses, the same way `test-clock` is. `plakd/test-support`
and `plakous-py-worker/test-hooks` stay in their package witnesses.

The workspace checker enforces host/bin authority boundaries using reviewed
package-relative file lists for runtime and compile-time environment reads,
process imports and construction, working-directory reads and launch-directory
constructors. It does not match call counts, order or arguments. Ambient
environment iteration, `set_current_dir`, `/proc/self/environ`, foreign
environment/process FFI declarations, delegated-login symbols and options, and
competing product session-authority identifiers remain forbidden. The CLI edge
reads the launch directory; the build-identity check and workspace fence may
read the working directory for path resolution. Only the composition root calls
`Services::from_env`, and only `Services` calls `Home::from_env`. Only `plakd`
may call `PlakPaths::from_env`, and host/bin production sources reach L0 only
through `plakous` (outside explicit layer edge exceptions).

Hosted owns route metadata; the product adds labels, recommendations, doctor
probes and presets. Routes, supported compositions, MCP, image decoding,
local fetch and Git are built in; that does not prove login, sidecar
presence or admission. Record vocabularies do not report readiness.
Installed-build probes stay product-owned, independent of terminal re-exec.

Manifest features own the closure inventory. `web` is the default
product's HTTP/WebSocket endpoint, independent of local fetch; `maintainer`
adds JJ and web only at the product. Without JJ, colocated repositories use
Git with doctor/new-session notices and JJ-only repositories refuse.
Hosted defaults enable JJ, but plakd disables those defaults and forwards
JJ only by its feature. With defaults off, backend consumers select Git,
JJ, both or neither. `images` normalization adds the decoder, not L0 sniffing.
`composition` and `composition-python` select the engine-free cell client, not
providers or interpreters. MCP and web fetch are independently selected.

Test features are repository seams, never default/maintainer/release
authority. In particular: scripted enrollment does not relax Code Mode
admission; fault injection and worker delivery cuts compile out; native-auth
fixtures do not enable native auth; host-protocol, workspace, tree and tool
doubles are test-only. The all-store sweep requires `plakd/test-support`:
the dev edge alone traces only runtime. The tree-to-store trace edge is
test-only and adds no facade API (§2.6 in chapter 05). The hidden SQLite
inspector and hosted restore/child-page helpers confer no embedder authority.

Product and hosted production dependencies follow the recorded Cargo
metadata edges (§3); each explicitly declares its own facade and backend
selection. Both enable Git. The product reaches workspace only through the
tree layer, and owns the typed product wire vocabulary. Persisted route and
tool records remain readable without linking their implementations.

Every package declares the features its own targets use, including UUID
constructor features in production and test targets. Workspace unification
cannot prove a standalone build. Chapter 05 §1 owns the per-package build,
lint and rustdoc gates; supported-package lint includes all targets under
the standalone default resolution. The facade's portable named-state JSON
is always on; it activates no workers, provider or HTTP implementation.
Native facade routes do not imply composition.

The reviewed public-feature sanity cap in `tools/gate/check_features.py`
is **24 per package**; growth requires an amendment here. `mcp` is independent:
no other facade feature implies it except `full`. `plakous-mcp` depends on
`plakous-auth` with `http-refresh`
(the private credential store and claimed refresh, for MCP OAuth), so an
`mcp` selection reaches `plakous-auth` without exposing `plakous::auth`.
The internal `plakous-auth/jwt` feature adds shared JWT rejection
classification and implies `http-refresh`; only the OpenAI and xAI
`native-auth` features request it. The `auth`, `mcp` and `anthropic`
closures do not acquire JWT crypto; the feature checker's closure exclusions
pin that.
Every package uses the same **2n+3** witnesses for n public optional features:
none, each feature alone, all public features minus each feature, `default`
and `full` (all public features when the package has no `full` key).
Package selections are never cross-multiplied. These witnesses bound gate
cost; they do not claim an exhaustive power-set proof. Named external-closure
exclusions are checked independently. Hidden repository-only clock and
deadline seams (`test-support` on the facade and OpenAI, `test-clock` on
providers that only expose a clock seam, and cell/agent `test-hooks`) are
excluded from these witnesses. They never enter `full` or the product
default/maintainer release closures.
plakd has four optional features (`web`, `jj`, `maintainer`, and
`test-support`), for 11 closure witnesses. Hosted has two (`jj-lib` and
`test-support`), for seven. The product and hosted manifests carry reviewed
dependency/feature surface digests; the workspace checker pins each exact
facade dependency feature list. The product's default and the facade's full
and native-auth closures exclude aws-lc and rsa. The product still excludes
terminal/clipboard libraries. The default closure excludes `micro-monty`,
`rquickjs` and `plakous-js-runtime`; the product does not embed either
evaluator's engine.
A build without `web` also excludes the WebSocket dependencies.

The Cargo closure cache is checkout- and input-specific, validates hits,
and recomputes invalid entries. Build and no-cache modes bypass it. Without
a Git file list, query Cargo directly and do not read or write the cache
(`tools/gate/check_features.py`).

Closures prove dependency edges, not that the code compiles. The checker
normally also runs `cargo check --lib` on thirteen profiles. Eleven are
facade resolutions, each without workspace feature unification:

The checker owns the named representative compile selections: minimal,
all-public, composition-only, individual provider and independent tool
selections, gateway without providers, and APIs without subscriptions.
No selected profile may rely on unification with another package.

`plakous-hosted` is compiled without optional features and with
`--all-features`. Both profiles include every product route and tool; only the
JJ and test-support features vary. A rustc warning or error fails the profile.
`static` runs these library compiles (scoped by package in a fast gate).
`--build` on the checker checks every witness and skips the standalone
profile step. Cargo fingerprints avoid recompiling unchanged inputs.

The checker also pins, over the complete closure Cargo reports, what a named
selection must *not* reach. A `composition` selection reaches no
`micro-monty`, `plakous-auth`, `plakous-http`, `plakous-py-worker`, or
`rquickjs`. Both language presentations use this closure. That is
what makes the decoupling provable rather than asserted.

`cargo tree` proves the closure, not that the crate compiles under those gates.
So `check_public_compile.py` also type-checks the documented composition-only
consumer manifest: `cargo check -p plakous --no-default-features
--features composition`, locked and offline. It uses `check` rather than
`build` because the question is whether the feature gates leave a compiling
crate. Every other positive in that checker selects a session backend
alongside the evaluator or the whole product closure, so without this check
the minimal evaluator manifest would never be compiled.

The workspace checker runs live and uncached, enforcing manifest/layer and
source boundaries, package isolation, portability, file hygiene, offline
fixture bounds and traced SQLite write boundaries. Compatibility scan flags
do not change the check. Ceilings are not raised without review.

Linkage evidence inspects the release product and both workers, not the
all-features test artifacts. Each engine's actual symbols appear only in its
own worker; host-side adapters do not count as engines. The three executables
must be distinct by digest, and the evidence records each digest. Missing or
stale release artifacts cannot satisfy linkage proof; the symbol rules
apply on both supported object formats.

Neither product nor hosted owns an application client, terminal UI or
clipboard feature. The server still owns settings/catalog data and
attachment admission.

Hosted child startup uses the public `TurnCommand::Start` submission to retain
its original typed rejection acknowledgement. Recovery learns what became of a
Start from the child session's feed (`plakous::sessions::feed`); neither raw
store rows nor private runtime authority crosses that boundary. The checker names these public
symbols and permits JSON serialization only in the result-context module.
Host and product job construction use the facade's root `JobConfig`; product
job observations use root `JobStatus`, `JobStopReason`, and `JobView`; product
compaction telemetry uses `agent::CompactionRefusalReason`. These are enrolled in
the checker's approved-symbol inventory, without exposing private runtime authority.

The product's `carry/history.rs` alone may name the public model content
constructors and canonical-history validator needed to decode the neutral
export document (chapter 02 §2.5.1). Its closed tag-mapping macro and the
installed-build carry-capacity process probe are enrolled source-specifically;
this grants no mutable runtime/store authority or general source-generation
exception to the CLI. The facade inventory also pins the compaction replay
binding accessors and advisory `SessionRuntimeBinding::input_window`.
Host-protocol's private `observation/vocabulary.rs` macro and its invocation
in `observation.rs` are likewise enrolled only at those sources. They generate
the received and content-only observation enums from one closed variant list,
not runtime code or authority; the CLI gains no general macro exception.
Hosted usage also names the facade's existing `openrouter::OpenRouterKeyUsageError`
to distinguish HTTP 401 and 403 and attach product-supplied safe key-source labels
and remedies; the error is enrolled in the same inventory.

API and gateway agent construction pair an explicit clock with the supported
`model::SystemIdGenerator`. The provider facade review-due constants
(`*_REVIEW_DUE_AT*`) expose read-only compiled review metadata, never
credential or runtime authority.
Both are pinned by the external facade inventory fixture and permitted by the
checker for their host/product consumers.
The facade reexports `openrouter::OPENROUTER_CHAT_PROTOCOL_ID`,
`openrouter::OPENROUTER_RESPONSES_PROTOCOL_ID`, and
`openrouter::OPENROUTER_MESSAGES_PROTOCOL_ID`; hosted admission uses these
provider-owned protocol names, enrolled in the same inventory.
The external facade consumer pins all four `JobStatus` variants (`Running`,
`Exited`, `Stopped`, `OutcomeUnknown`) and all five `JobStopReason` variants.

See [chapter 05 §2.4](05-testing-and-evidence.md#derived-pins-and-fixtures) for regeneration of derived pins and fixtures.

### 4.1 The `maintainer` feature

`maintainer` gates these verbs:

```text
fork   compact   compatibility
session rehearse <full-session-uuid>  # hidden, offline, read-only
```

The default product enables `web`, the supported `plakd host` and its web endpoint
(chapter 02 §4.5, §4.6): `hyper` and `hyper-util` (HTTP/1.1 server and
upgrades), `http-body-util`, `bytes`, `futures-util`, `ring` (the cookie
HMAC, the WebSocket accept digest and `new_session`'s name-based ids) and
`tokio-tungstenite`. A source build without `web` parses `plakd host` and
refuses with a typed capability error. `maintainer` also selects `web`. There is
no `plakd web`: the web endpoint is `plakd host --web`.

`models` is not gated — it is an ordinary product verb alongside `login`,
`logout`, `status`, `refresh`, `key`, `run`, `agent`, `session`,
`usage`, `doctor`, `config`, `telemetry`, `help`, and `version`.

Without the feature the maintainer tokens do not parse: argv carrying one is
rejected, they are absent from help, and the processing-tier selection is
inert. `tools/build/build-plakd.sh` builds with `--features plakd/maintainer`, so the daily
maintainer binary has them; an ordinary `cargo build --release` does not.

`session rehearse` inspects the current `PLAK_HOME` without creating product
state or opening credentialed providers. It reports the build ID, state key,
importable export versions and config verdict using the reload probe's policy
loader at the stored root workspace and each selected child cwd. Closed nodes
and unbound nodes report `skipped:<status>` without inspecting their worktrees
or sessions. Bound recovery-required nodes remain eligible for inspection.
Each exact root/selected-child head is decoded through the repository-only facade inspector (chapter 01
§12.1), which also reports the evaluator and process-budget verdicts.
For each exact root and selected-child head it reports the one recovery
verdict an open would execute (chapter 01 §5.5) and the number of feed records
the product and tree projectors are behind (`projects:<n>`, passing). It
applies those records in memory and validates the resulting views and the
root's `PresentationSnapshot`. The product side never refuses; only
a head the verdict refuses fails the rehearsal. Inspection leaves the
databases byte-identical.
For children it validates a snapshot projected from only the first Forward
committed-history page (32 items, 4096 bytes). This is
neither a full transcript snapshot nor live attachment/recovery.
The report contains identities, counts and categories, never transcript,
checkpoint, credentials, arbitrary failure text or stored paths. Any offline
refusal exits nonzero. A passing report always states `not rehearsed: needs
credentials`: provider construction, harness compilation and runtime
revalidation are not exercised. Each session separately labels the stored
tool descriptor/presentation comparison as not rehearsed because it requires
credentialed runtime compilation. Success is an offline preflight, not a
promise that authenticated resume succeeds.

## 5. Unsafe surface

The workspace lint table forbids unsafe Rust, denies `rust_2018_idioms` and
`unused_lifetimes`, and warns on `unused_qualifications`. Clippy's `all` and
`pedantic` groups warn, except that `must_use_candidate`,
`missing_errors_doc`, `too_many_lines` and `too_many_arguments` are off.
`unwrap_used`, `expect_used`, `dbg_macro`, `todo` and `unimplemented` are
denied, and `allow_attributes_without_reason` warns. The externally consumed
Rust libraries deny missing docs and broken or private intra-doc links:
`plakous`, `plakous-agent`, `plakous-model`, `plakous-tools`,
`plakous-hosted`, and `plakous-host-protocol`. The seventh library,
`plakd-wire-types`, denies broken and private intra-doc links only.
Local production packages inherit the workspace lint table; only the
reviewed vendor snapshot retains its upstream local table (§3).
The sidecar client and evaluator use
safe Rust interfaces. Unsafe implementation inside upstream binding crates does
not require an in-tree allowance. Every local production crate, including the
vendored Code Mode protocol snapshot, forbids unsafe. Any exception requires a specification
change and focused review before the workspace policy changes.

## 6. Building, installing, and updating

Gates require the verified tools in `tools/gate/dev-tools.pins`.
`just dev-tools install` installs the pins outside Cargo's target tree,
adds the wasm check target and prefills locked compile-contract dependencies
for offline checks. The prefix wins over PATH. Nextest and cargo-deny accept
a newer version; Ruff requires the exact pin. Manual nextest/coverage
require nextest, not Ruff.

Every gate requires a working jj before tests can silently skip it.
`PLAK_TEST_JJ` wins (set-but-empty fails), then PATH, then the newest pinned
local installation. The isolated gate makes that same jj visible to
name-based tests without changing other tools' precedence. Cloud setup and
resume install/check the same prerequisites, including the appropriate targets.

### 6.1 Cargo-native product build

Kept installed snapshots record `state-key` and `export-version` next to the
binary, obtained from its hidden version answers. These are build facts for
deployment and installed-build probes, not session reopen authority.

The installed stable `$HOME/.local/bin/plakd` link is also what
`plakd host install` records in an explicit per-user service file: a systemd user
unit on Linux, or `$HOME/Library/LaunchAgents/com.plakd.host.plist` on macOS.
Both use the same explicit Unix-socket/UI arguments and cleared host environment;
installation never enables or starts the service. The macOS installer never
loads the agent or invokes launchctl; it prepares private stdout/stderr logs
under `$HOME/Library/Logs/Plak` and prints the exact user-domain load, start,
log and removal commands. A later GUI login also loads that LaunchAgent.
Atomic publication refuses a different existing file, including a symlink;
a matching generated file is unchanged. No snapshot is pinned, no credentials
are embedded, and no new service prerequisite or toolchain is installed.
Chapter 02 §4 owns the service contract; `docs/user-guide/host-service.md`
gives setup and removal steps. Updating the stable link needs no service-file
rewrite; host/runner revision and sidecar matching still apply.

`just install release` builds and installs the default release artifacts
with linkage proof. Bare Cargo can build the same package selections but is
not shipping evidence. Shipping installs and artifact builds require a clean
Git checkout (including nonignored untracked files), derive the source
revision only from Git and recheck it before manifest emission. They remap
physical Cargo, checkout and target paths for Rust and native compilation,
refuse ambient `RUSTFLAGS`, and check all three stripped outputs for build
paths. Artifact staging allows a clean linked worktree; source installation
does not. Ordinary/maintainer builds do not claim those shipping guarantees.

The workspace default member is only `plakd`. The parent and evaluator workers
are built in separate Cargo invocations to keep product features off the
sidecars. The interpreter is not a product dependency, even under
workspace-wide feature unification. The two
commands produce `plakd`, `plakous-js-host`, and `plakous-py-host` in the same directory.
Apply the same profile, target selection and target-directory settings to both
invocations; apply product features only to the parent. Bare `cargo build`
produces only the parent, not a complete install. The locked dependency graph
is Cargo-owned; no build script invokes Cargo or downloads dependency source.
Native dependencies still require a platform C/C++ toolchain and linker.
Development lanes of concurrent worktrees must use distinct Cargo target
directories: one shared target directory is safe only for one worktree at a
time. Share dependency compilation through sccache, not workspace artifacts.
The shared sccache server must start with a stable `TMPDIR`, never a gate's
per-checkout test directory, which another gate can remove while compiles run.
Cargo defaults to the host target; the supported Linux musl build requires
`--target x86_64-unknown-linux-musl` and a musl C compiler/linker as described
in the getting-started guide. A GNU host build is not musl qualification.

Native Linux qualification explicitly selects x86_64 musl, a musl C compiler
and static-PIE linker. Validate prerequisites before Cargo; caller compiler
and linker selections win. Record linker/flag overrides. A wrapper that
injects a dynamic loader does not qualify. Native build and test on a GNU
host are musl evidence, not Alpine container evidence. The selected native
tier follows chapter 05 §1 and §8 below.

Release candidates also require the maintainer qualification container on
Linux x86_64. Use the pinned preloaded image and matching executable musl
tools, never a pull, online tool install or GNU host substitute. Container
source contains the current tracked and nonignored untracked inputs, not
Git metadata or ignored tools/artifacts. Offline caches must cover both
candidate and predecessor dependencies and the compile fixtures; refresh
and repin the image on toolchain/dependency changes. Cache seed publication
is complete and per-image. The image supplies its own stable synthetic
machine identity and a named account matching the caller UID/GID; do not
copy an operator machine identity or qualify as an unnamed UID.

Keep source and writable build output caller-owned, tools read-only and
scratch isolated; use the image Rust toolchain, explicit musl target and
bounded concurrency and low priority inside the container. The wasm check
uses its separately pinned target; only `--qual-container` may record
an explicit missing-target skip (§7.5). Cargo resolution errors fail
closed with diagnostics. Evidence names the source revision/diff, image,
result and nextest counts, not merely the image tag.

`tools/musl/musl-toolchain.sh`, `musl-native.sh`, `musl-check.sh` and
`image.Dockerfile` own the toolchain and container pins and mechanics.

`plakous-cell` contains only the cell protocol, worker client and session.
`plakous-js-runtime` owns QuickJS and the JavaScript worker. Selecting that
package alongside plakd cannot enable an in-process runtime feature in plakd.
The Python worker `plakous-py-host` speaks the cell protocol and embeds the
exact `micro-monty` dependency. It preserves the 256 MiB charged interpreter heap limit, the
656 MiB hard allocator ceiling (2.5 times the charged limit plus 16 MiB), and a best-effort loss
frame on panic. It does not ship the upstream `mm-cell-worker` binary.

Before upgrading or explicitly reopening, qualify the candidate with
`tools/build/reload-rehearsal.sh`. It builds maintainer and workers offline,
stages them privately and normally never installs. Its build ID names the
same build inputs as installation. Back up committed WAL state read-only
to a disposable home, selecting the source state key by session membership.
Never mutate the live session or workspace. Each store is a separate
snapshot; disagreement can refuse, so retry idle rather than suppress it.

For the same key, rehearse the copied runtime/product/tree and inspect
the live home's exact reopen from the recorded workspace read-only,
without taking a lease. Distinguish exact, carry required and refused.
For another key, the installed source exports from a source copy and
the staged candidate validates config, imports and rehearses in a fresh
destination home. A missing/non-absolute recorded workspace refuses,
with no build-directory fallback. Only missing isolated-home credential
or native acceptance evidence permits an explicitly partial passing
rehearsal; it never certifies authenticated import.

Copy only non-secret configuration/reference inputs, refusing links and
special files; an explicit overlay replaces config/templates/profiles.
Never copy credentials, subscription state, holder locks or event logs
or inherit credential/provider/telemetry/test overrides. Check historical
workers at recorded physical paths, not staged substitutes. Backup and
inspection are bounded; cleanup runs on success, failure and handled
signals. Report distinct busy versus staging/backup refusal categories
without leaking paths, SQL or config.

An explicit idle wait retries only a running/parked turn, an ahead
runtime or unsettled job outcomes, using fresh backups until the bounded
idle window expires; other export refusals fail immediately. Build time
is outside that window. Detached waits require that mode and an exclusive
private log outside the live home, and retain the selected checkout,
absolute input paths and timing. Optional install runs only after a
passing rehearsal and disposal of copies, with the same linked-worktree
refusal. It never interrupts the live session; host restart is separate.

Builds do not install or change PATH and may use linked worktrees.
Release install selects the default parent; ordinary debug/release/
maintainer dev builds and maintainer install select the maintainer
feature. Profiling builds only the default parent. Worker-skipping builds
do not prove linkage. `tools/build/build-plakd.sh` owns recipe switches.

The snapshot id hashes the ordered three executable digests. The
immutable snapshot links each worker at its own canonical content
address, so an unchanged worker survives a parent rebuild at the
same path and changing only a worker changes the snapshot id. Identical
concurrent installs retain one artifact; publish by staged rename.
Canonicalize existing installation prefixes. Owned, non-group/world-
writable physical ancestors are checked even through linked homes;
system ancestors must be safe. Never follow a symlinked digest directory,
replace a foreign or tampered cache entry, or fix unsafe ownership/modes
implicitly. Snapshot and worker digest directories are owner-only;
executables are immutable and markers/manifests private regardless of umask.

Update stable links only into the installation/cache/target roots.
Repair corresponding existing Cargo-bin links but create no new ones.
Never overwrite a foreign/unrelated file or change the binary a running
session executes. For new bindings use the explicit worker override or
the sibling beside the physical snapshot executable, not the PATH link;
exact reopen uses the worker recorded in that session (chapter 01 §9.4).
Pruning state does not delete workers; full uninstall does.

The installer's read-only binary-id manifest records the digest and
attributes of the same finalized open executable. A matching manifest
saves startup hashing; it trusts the private installation, not a
signature. An absent manifest falls back to hashing. Build-only identities
can reuse the product state's stat-fenced hash cache; commands without
product state do not write it (chapter 02 §1).

State-key and export-version markers select the old producer for a
bounded restart checkpoint/readable archive; the new reader does not
open an incompatible state directly or carry every historical decoder.
Search approved owner-verified release and maintainer snapshots by full
digest directory. Missing producers refuse without touching old state.
Keep snapshots, workers and abandoned staging until explicit cleanup;
an installer removes only its own duplicate stage. Cleanup must preserve
all identities needed by running sessions, exact reopen and carry.

At run time, js-ptc and Codex native-ptc locate `PLAK_JS_HOST` or a sibling
`plakous-js-host`, and py-ptc/py-sdk locate `PLAK_PY_HOST` or a sibling `plakous-py-host`.
Keep all three executables together when installing manually. Missing workers
fail closed and `plakd doctor` names the missing configuration. Official V8
and `@openai/codex` are not fetched and are not evaluators.

The source-build recipes and reload-rehearsal build staging require Python
3.11+ and `tools/build/check-artifact-linkage.py` over the produced artifacts
before use. The source recipe delegates publishing to its built binary's
hidden native `snapshot install`; the recipe still owns its worktree,
clean-tree and flags checks.
The linkage check matches QuickJS entry points and length-prefixed micro-monty
runtime crate names in raw ELF or Mach-O symbols, so Apple's `nm` needs no
demangling support.
Both worker positive controls and distinct artifact digests are mandatory;
missing artifacts, a missing symbol lister or an unreadable listing fail closed.
For release-profile helper builds, Cargo outputs retain raw symbols solely for
this check (`CARGO_PROFILE_RELEASE_STRIP=debuginfo`). After successful proof,
the helper copies all three executables into the profile's `stripped/`
directory and strips those copies. Release installs and `--artifacts` use
only these staged copies; the original Cargo outputs remain inspectable.
The gate's `builds` group reuses its default worker builds and isolated
maintainer parent build to require the same check on both supported platforms;
the install and full tiers include it without another release build.
Workspace all-features test binaries are not shipped artifact evidence.

### Embeddable library build

Embedding an agent and embedding an interpreter are separate decisions. The
admitted model, the evaluator deployment, and the durability mode are chosen
independently, and an unsupported combination is refused rather than repaired.

For Code Mode and JavaScript through the worker:

```sh
cargo build --locked --release -p plakous --no-default-features --features composition
```

Both evaluators run in worker processes; Plakous has no in-process evaluator
option.

#### Which patch tables a consumer needs

No selection requires a patch table, including the Python worker.

There is no Codex patch table. `plakous-compose` owns the Code Mode parse/DTO
and description helpers in `cell::codex_exec` and depends on the
reviewed vendor snapshot `vendor/codex-code-mode-protocol`, the package
`plakous-codex-code-mode-protocol` (the upstream crate renamed so it can be
published without claiming the upstream name), by path and version; its
`PROVENANCE.md` records the upstream repository, revision
`b1a547b1f73ce86205d9222ac19cff334b3b7a2e`, version `0.153.3`, Apache-2.0
license, and the exact files and line ranges copied.
The composition package alone has the harness-to-vendor dependency exception;
other harness packages cannot depend on the vendor layer.

#### Runnable external examples

The standalone facade and JavaScript fixtures use only the supported
facade, locked offline manifests, and no patch or repository test support.
The broad fixture pins the public inventory; the JavaScript fixture pins
the single-language workflow. Each supported example declares just its
required features. `provider_direct` takes a key-file path, never the key
text, and discovers no credential. The JS sidecar example requires an
explicit built-worker path; the offline gate compiles it and runs the other
examples. Mutating packs require a durable session backend. The scripted
quickstart is repository evidence, not a downstream example (§1.1 in
chapter 05). None establishes registry publication or binary distribution.
Three profiles beyond the Cargo defaults exist. `release` uses
`codegen-units = 16`, speed-focused `opt-level = 3`, thin LTO (`lto = "thin"`), and
`strip = "symbols"`. Panic unwinding remains enabled: stripping retains unwind
tables and panic messages (including source locations), but release backtraces
lose symbol names and source-line resolution. Use the maintainer or profiling
profile for symbolized backtraces. `maintainer` inherits
release without LTO, with 16 codegen units, incremental compilation and line
tables, so dogfood rebuilds are fast and backtraces name source lines;
`just build maintainer` builds it and `just install maintainer` installs it. `profiling` inherits
release with full debug symbols, no stripping, and LTO off so frames stay
attributable; `just build profiling` produces `target/profiling/plakd`, and
`just perf samply`, `just perf flamegraph`, `just perf stat`, and `just perf bloat` drive it.

#### Release size and speed qualification

GNU/Linux size and launch rehearsals establish neither musl nor macOS
qualification. Instrumented offline tests are not measurements of shipped
artifacts. Use the qualifying release target and selection for such claims.

### 6.2 Isolated playground

```sh
just build release && just dev home-install
```

`just dev home-install` points `~/.local/bin/plakd-dev` at `tools/dev/plakd-dev.sh`,
repairing a stale symlink from an earlier layout, and seeds
`~/plakd-dev-home/config.toml`. The wrapper pins the login user's `HOME`, uses
the isolated `~/plakd-dev-home`, and unsets provider API keys so they cannot
displace OAuth. Run `plakd-dev` from a scratch working directory, never from the
git tree, and never point `PLAK_HOME` at the worktree. `just dev home-reset`
wipes the `state/`, `telemetry/`, `logs/`, and `secrets/` roots in that home
while keeping `config.toml` and `agents/`.

The development wrapper defaults to `target/release/plakd` (`PLAK_DEV_PROFILE=debug`
selects debug, `maintainer` the `just build maintainer` output) and clears `PLAK_TEST_EXCHANGE_CAPTURE_DIR`, so the binary
uses its own passive capture. It retains argv and cwd and uses `exec` so
signals reach the binary directly. A `maintainer` binary captures inference
passively into a fresh private run/process directory under
`$PLAK_HOME/wire-captures/` (mode 0700; an insecure root disables capture),
including installed CLI and hosted use. The run is selected on
the first inference transport, not at process startup; commands that send
no inference create no capture directory. An explicit
`PLAK_TEST_EXCHANGE_CAPTURE_DIR`, available with `maintainer` or `test-support`,
is the fail-closed qualification hook: it must name a private run directory
under the checkout's ignored `tests/provider-authority/`, and a capture that
cannot be written fails the exchange. Builds without either feature refuse
an explicitly requested capture rather than silently ignoring it.
Chapter 05 (§2.5, §3.5) describes the bounded, required capture and its
privacy and coverage limits.

### 6.3 Updating

Rerun the release installer (§6.6), or pull the source and rebuild:

```sh
git pull && just install release
```

(Maintainers install the dogfood snapshot with `just install maintainer`.)

Either installs a new snapshot and moves the symlinks from §6.1 to it, so
new launches use the new binary once the install succeeds. Existing processes
retain their immutable image until they restart. There is no in-product updater.
Installation removes an obsolete `monty` launch symlink only when it points
into the plakd sidecar or snapshot roots; independent files and links remain.

A host upgrade is a restart: a planned stop of the serving host, then a
start of the new snapshot on the same stores and state key (chapter 02
§4.6). It is same-key only; a changed key is an offline migration.
Declare format cuts for incompatible changes to stored formats, not for
routine releases. At the cut, settle work and stop the source, export with
the retained source image, import with the destination, and then start it
(chapter 02 §2.5.1). Keep both immutable snapshots and their matching
sidecars through verification. Installation alone does not migrate or
remove old snapshots or state.

Before the stop, qualify the candidate snapshot against the serving home
with its read-only verbs: `doctor --json`, `gateway check --json`,
`store rehearse --into <dir>` when it needs a store revision or the runtime
bootstrap, `session check-binding --gating` and `session check-reopen <id>`
(both with `--store-probe <dir>/stores` after a rehearsal). They dispatch no
turn, start no runner and do not open a foreign state key as session
authority. At startup after the stop the candidate applies stopped-store
revisions and the runtime bootstrap with their synced pre-change copies
(chapter 01 §5.2, chapter 02 §2.5).

Use a tested maintainer snapshot for product host changes; report both binary
IDs. For a remote placement, advance its dedicated command link to the
matching immutable snapshot before the host stop. Normal maintainer
installation does not move that link.

### 6.4 Linkers

The repository ships no Cargo linker configuration: `.cargo/config.toml` sets only
the resolver, and ordinary product builds link with the toolchain default.
The dev profile already keeps line tables only (`debug = "line-tables-only"`,
dependencies carry no debug info), which is what backtraces need to name a
source line. The pinned toolchain rejects `linker-flavor=gnu-lld-cc` and
`link-self-contained=+linker` unless `-Z unstable-options` is also passed, so
GNU host builds, debug included, stay on the toolchain linker. rust-lld remains
the musl linker's default (§6.1), not a GNU host setting.
The native musl qualification script selects the environment's compiler/linker
and defaults to rust-lld for static PIE as described in §6.1. A
contributor who wants faster Linux links configures `clang` plus `mold` for
`x86_64-unknown-linux-gnu` in their own Cargo configuration, outside the tree.
Warning denial appends `-D warnings` to those configured rustflags instead of
replacing them, so the linker stays on every group that denies warnings
(chapter 05 §1).

### 6.5 Publishing the cohort

Crates.io publication is deferred until a registry release is planned.

### 6.6 Release artifacts and the installer

Release packaging requires a clean revision and its matching version tag
(or a matching numbered RC tag); untagged packaging is rehearsal only.
RC archive names include the RC suffix without changing the executable's
workspace version. Ship only the two supported targets, with the pinned
musl/linkage recipe on Linux and no ELF program interpreter. A GNU release
source install is not a shipping or local-import artifact. Packaging stages
from the same remapped release build as §6.1 without installing.

The tarball contains the three executables, their closed manifest, the
project license and notices/licenses for all reached third-party packages,
including vendored ones. Sorted entries with fixed ownership and commit
timestamps make the archive deterministic for a fixed input. Publish
target-specific exact wire schemas and SHA-256 sums over tarballs and
schemas, not a negotiated schema.

The closed canonical release manifest binds revision, target, plain
release flavor, product/toolchain/lock identities and the exact length
and digest of all three executables, plus the ordered snapshot id. It
contains no timestamps, local paths or environment values. Its build-info
probe is hidden and read-only, mutually exclusive with other hidden version
probes; it binds state, export, runner/retention, gateway and wire/schema
identities. Require no test-hooks and no omitted features; inconsistent
or missing build facts refuse. These schemas belong to
`tools/release/release_tarball.py` and the native manifest/build-info
producers. Ambient overrides are not captured; independent clean-build
comparison is diagnostic, not a cross-toolchain or SDK reproducibility
guarantee.

When preparing the next stable release, run
`python3 tools/release/pin_installer.py <version>` on the release candidate
tree before its final checks. This updates the tagged installer URL and
matching `PLAK_VERSION` in the README and getting-started guide. A
prerelease does not point users at a different installer tag.

`.github/workflows/release.yml` is the repository's only workflow. A pushed
`v*` tag first runs a `check` job (`cargo fmt --all --check`, `ruff check`,
`check_workspace.py`, `cargo deny`, workspace `clippy -D warnings`, and the
offline `tests-parallel` lane) on Ubuntu x86_64, then runs
`package-release.sh --tag <tag>` on a GitHub macOS arm64 runner
and an Ubuntu x86_64 runner with `musl-tools`, attests each tarball and schema with
`actions/attest-build-provenance`, and creates the GitHub Release with both
tarballs, their target-specific JSON Schemas and combined `SHA256SUMS`, marked as a prerelease for a
`-rc.<n>` tag so `releases/latest` never resolves to a candidate. A manual run
of the workflow on a branch (`gh workflow run release.yml --ref main`) is the
pre-tag dry run: the same `check` job, two builds, `package-release.sh --untagged` and the
attestations, with the tarballs and schemas kept as workflow artifacts and no release
created. Cut a release by tagging a commit whose dry run passed. Every action
is pinned to a full commit SHA.

`install.sh` at the repository root is a POSIX `sh` installer that never
needs elevated privileges. `sh install.sh uninstall [--dry-run]` removes plakd-owned
links in `~/.local/bin` and `${CARGO_HOME:-~/.cargo}/bin`, including Cargo entries
relinked by `just install`, and the release, maintainer and shared sidecar roots
after validating installation ancestors. Link ownership uses physically resolved
target directories, including relative targets and symlinked home components.
`--dry-run` lists the links and roots it would remove without deleting anything.
Unrelated links and files are retained. It never
removes the product home or credentials and offers no home-deletion flag.
The installer is versioned with its release. Use the matching tag and version:

```sh
version=0.0.4
curl -fsSL "https://raw.githubusercontent.com/N0xMare/plak/v$version/install.sh" |
  PLAK_VERSION="$version" sh
```

It supports exactly `aarch64-apple-darwin` (including an x86_64 shell under
Rosetta) and `x86_64-unknown-linux-musl`; any other host is refused with a
pointer to the source build. It resolves the latest release from the
`releases/latest` redirect, downloads the tarball and `SHA256SUMS` over HTTPS
only, and refuses a missing entry or checksum mismatch before writing
anything under `~/.local`. When `gh` is installed and signed in it also runs
`gh attestation verify --repo N0xMare/plak` and refuses on failure;
otherwise it reports that only the checksum was verified
(`PLAK_SKIP_ATTESTATION=1` skips the step). `PLAK_RELEASE_BASE` replaces
`https://github.com/N0xMare/plak` for mirrors and tests and lifts the HTTPS-only
restriction. The native-installer release format starts at v0.0.5. If the
archive lacks `manifest.json`, the newer checkout's installer refuses and
names the matching tagged installer to use. For a native-installer release,
the shell extracts only the shipping files into a private directory using
`tar` from PATH after its checksum and attestation checks, then delegates
to the extracted binary. The install is exactly the §6.1 layout: the snapshot
`~/.local/lib/plak/release/<id>/` with the same `<id>`, its install-time
`binary-id`, `state-key` and `export-version` manifests, the shared mode-0555 workers under
`~/.local/lib/plak/sidecars/`, the same ownership and writability refusals for
installation directories and their physical ancestors, and `~/.local/bin`
links that replace only links already pointing into the maintainer, release
or sidecar roots. A release install and a `just install release` of the same bytes
therefore share one snapshot, and `plakd doctor`, carry discovery and host upgrade
behave identically. `~/.cargo/bin` is not touched; the installer notes a `plakd`
earlier on `PATH`. Downloads use `curl`, which sets no quarantine attribute on
macOS.

For local artifacts, run the repository installer:

```sh
sh install.sh --from ARTIFACT_DIRECTORY --no-link
sh install.sh --from RELEASE_TARBALL --manifest MANIFEST_JSON --no-link
sh install.sh link SNAPSHOT_ID
```

A directory supplies `manifest.json` by default. Supply a trusted manifest
with the archive; local verification does not authenticate its provenance.
Before executing the local artifact's bootstrap image, the shell hashes a
private copy and compares it with the manifest's `files.plakd.sha256`.
Both shell entry points delegate the layout to the authenticated artifact's
hidden `plakd snapshot install --from` and `plakd snapshot link`; the release
path keeps the shell download, checksum, and attestation checks. No Python
interpreter is needed on the installing machine. The native installer checks
the closed manifest and platform, verifies all three
file lengths and full hashes in private scratch space before writing
installation paths, and publishes the release snapshot and canonical sidecars.
It generates `binary-id`, `state-key` and `export-version` on the target,
never copying builder markers. Identical snapshots are reused. `--no-link`
prints the staged snapshot path and does not touch links in `~/.local/bin`
or `${CARGO_HOME:-~/.cargo}/bin`. Without it the local install links after
publication. The explicit `link` step takes an already staged release snapshot
ID and validates the snapshot before linking; it creates the three commands
under `~/.local/bin`, replaces only links already pointing into plakd's
snapshot or sidecar roots, and updates existing owned Cargo links without
creating new Cargo entries. Use this installer to stage the image first:
its link command cannot relink pre-port snapshots. Neither local step
starts or changes a service or moves a dedicated paired-runner or gateway
command link.

Fleet rollout is operator tooling outside this repository (chapter 02
§4.6). It stages snapshots with this installer and `--no-link`, advances
links itself, and owns its canaries; none of that widens the shipping or
supported platform policy or adds a host upgrade gate. The host never
restores a store backup; restoring the stopped backup after the candidate
may have opened the stores is the manual procedure of chapter 02 §4.6.

A successful reverse same-key restart does not prove that the prior snapshot
can reopen existing roots. A changed runner triple can leave a durable
retention-only fence in the original native runner namespace; a downgrade to
an image using that namespace cannot run the affected roots, even after their
jobs finish. This includes the return from exact-triple home-local runner
directories to the earlier protocol-keyed layout (chapter 02 §4.6). To
qualify a transition as reversible, reopen and run a pre-existing root that
ran on the new build, on each affected placement; a preserved PID, intact
history and fresh-root canaries are not sufficient. Keep the compatible
exact-triple snapshot and sidecars. If a return strands a fenced root,
restart again to that snapshot on the same intact home with the matching runner links. This
does not discard committed state; do not restore older runner files to
make the reverse appear to work.

## 7. Dependency and supply-chain policy

Accept a dependency only for clear correctness, interoperability or
maintenance benefit. Review maintenance, correctness, MSRV, license,
security and feature cost, including default features.

JWT identity verification is verification-only RS256/ES256 by default, with
the shared ring TLS stack. An embedder must install an alternative provider
before the first Plakous verification; otherwise the default is installed
process-wide and later installation cannot replace it (chapter 01 §7.2).
AWS-LC and RSA crates are forbidden by closure and dependency checks.

Native JJ enables Git without Watchman. Its repository types stay private
to the workspace port; no nested async runtime or detached worker. Supported
external jj CLI minors match the library minor and its two predecessors, not
future formats or custom backends. On a bump update both compatibility pins
and the guide, and retest the lowest and highest. The opt-in compatibility
lane tests all three pinned binaries; fixtures honor `PLAK_TEST_JJ`.

The MCP SDK handles MCP lifecycle and correlation but does not own process
launch, HTTP, OAuth or tool schema policy. Use the execution backend for
stdio and the single `plakous-http` stack for streamable HTTP, not reqwest,
SDK OAuth, proxy defaults or an in-product MCP server. The scripted server
is test-only. Chapter 01 §8.5 owns transport bounds; oversized stdio lines
are discarded without closing the connection.

Local fetch's optional HTML converter keeps structure, bounds tree depth
and uses a bounded dedicated stack. Only the facade's independent
`web-fetch` feature selects it. Web serving uses the WebSocket protocol over
the HTTP upgrade without adding TLS/client connector/handshake machinery;
Tailscale Serve terminates TLS. The build's schema comes from unconditional
derives on the host protocol wire types (chapter 02 §4.4).

### 7.1 Rules

- crates.io is the only allowed registry; unknown registries and unknown Git
  sources are denied;
- wildcard dependency requirements are denied, except a versionless path
  dependency on a repository-only package;
- a Git dependency requires an immutable revision, a provenance entry, and an
  entry in §7.3;
- yanked and known-vulnerable dependencies fail the supply-chain gate;
- the committed `Cargo.lock` is authoritative for applications and for release
  evidence, and every build command passes `--locked`;
- duplicate versions warn, and must be justified before a release when they
  materially affect size, security, or type interoperability; and
- provider SDKs are protocol references and differential oracles, not default
  production dependencies.

`.config/deny.toml` enforces the mechanical half: `advisories.yanked = "deny"`;
`bans.wildcards = "deny"` with `allow-wildcard-paths = true` and
`multiple-versions = "warn"`;
`sources.unknown-registry` and `unknown-git` both denied with crates.io as the
only allowed registry and no allowed Git source.
Run it when dependencies change:

```sh
just dev-tools deny   # cargo deny check --config .config/deny.toml advisories bans licenses sources
```

### 7.2 Licenses

The workspace is `MIT`; vendored sources and the Codex and pi excerpts named in
the README keep their upstream licenses. `.config/deny.toml` allows Apache-2.0,
BSD-3-Clause, CDLA-Permissive-2.0, ISC, MIT, MIT-0, MPL-2.0, PSF-2.0, Unicode-3.0, and
Zlib at a 0.8 confidence threshold. micro-monty and its engine crates are
`MIT AND PSF-2.0 AND Unicode-3.0`. PSF-2.0 covers adapted CPython source and
algorithms; Unicode-3.0 covers generated character tables. The release
`THIRD-PARTY` inventory and per-package notices include the upstream
attributions and the full supplemental license texts.

The other reviewed transitive allowances are:

- **Unicode-3.0** covers Unicode standard tables bundled by otherwise approved
  crates; it does not broaden plakd's own source license.
- **MIT-0** and **Zlib** cover the reviewed transitive graph of the Draft
  2020-12 JSON Schema validator — `borrow-or-share` through `fluent-uri`, and
  `foldhash` through `hashbrown`.
- **MPL-2.0** is an allowance with no current consumer in the lock graph.

An exception approves those crates, not additional license kinds or unknown
sources.

### 7.3 Dependency overrides and the Code Mode protocol

No dependency uses a workspace patch or a Git source.

Code Mode uses the reviewed `vendor/codex-code-mode-protocol` snapshot and the
local `plakous-js-runtime` rquickjs evaluator, which runs only in the
`plakous-js-host` sidecar. No upstream Codex remote
client or official native host binary is part of this execution path.

### 7.4 What is deliberately not depended on

- No general JSON Schema engine and no schema resolver. The executable-tool
  runtime uses the bounded validator owned by `plakous-model`, and there is no
  network or filesystem resolver.
- RFC 8785 byte serialization uses the exact-pinned, locally reviewed
  `serde_json_canonicalizer`. Plakous keeps strict semantic JSON parsing,
  duplicate-key rejection, resource bounds, the deliberately small portable
  schema language, and input/output validation authority. Provider response
  envelopes may ignore additive metadata on explicitly open DTOs (chapter 01
  §6.1); the semantic JSON, persisted and internal wire codecs do not inherit
  that tolerance.
  L0 dependency review: `plakous-agent` also uses this existing pin to encode
  session-owned named values. Its own validators retain key/count/byte bounds
  and require exact canonical bytes on restore; the serializer receives no
  store, tool or interpreter authority. This adds a dependency edge, not a new
  package or a provider dependency in the neutral core.
- SQLite is statically bundled through `rusqlite =0.41.0` (MIT, upstream MSRV
  1.89) and `libsqlite3-sys =0.39.0` (MIT, MSRV 1.88), bundling SQLite
  3.54.0 with reviewed compile options; there is no system SQLite dependency.
  This fixes the mismatched-page-size WAL memory disclosure. The bundled
  build no longer enables `SQLITE_ENABLE_MEMORY_MANAGEMENT`; page-cache and
  store limits remain explicit. SQLite's file format, store schemas, runtime
  epoch, canonical codecs and session export version are unchanged.
  The store's SQLite feature declares the exact sys pin too, so fresh consumer
  resolutions retain the engine admitted by its exact runtime source-ID check.
  The product alone declares `rusqlite/backup` for the online three-store
  snapshot command (spec 02 §2.5); this enables no new dependency package.
  Rusqlite's PRAGMA helpers validate names through `pragma_list` before
  execution; admission's statement budget includes that fixed overhead and
  remains independent of retained-history size.
- Provider SDKs are absent from the production graph.


Exact pins (`=`) are used where a version is a reviewed artifact rather than a
range: `filedescriptor`, `jsonwebtoken`, `nix`, `portable-pty`, `rusqlite`,
`serde_json_canonicalizer`, `tracing`, `vt100`, and
micro-monty at `=0.0.3`.

### 7.5 Portable crates

`wasm32-unknown-unknown` is a planned target for the portable crates; `PORTABLE_CRATES` and `PORTABLE_DEFAULT_LIBRARIES` in `tools/gate/check_workspace.py` list them, the standalone group checks them and static fences their closures.

## 8. Repository settings

Some controls cannot live in the worktree. Authorized commits go directly to
`main` when both author and committer use the owner identity. Local verification
is the authoritative gate. **The repository uses local gates and has no CI
except the release workflow** (§6.6), which runs its pre-packaging `check` job,
builds and attests a pushed tag, and creates its GitHub Release. A manual run is
the pre-tag dry run and releases nothing.
Worker branches use `just fast <packages>` plus the groups their change needs.
A change to an install-family test or code it exercises, including crash-sweep
shapes, requires `just steps tests-install` before handoff.
The integrator merges each reviewed branch with current main before the
integration batch gate. Push exactly the tree that passed that gate as main's
new tip. If main moves first, re-merge and re-gate. When both runs are
required, they run concurrently:

- Linux x86_64 musl runs workspace and standalone lint, the test build, and
  the rdeps-scoped parallel, core serial and core durability lanes
  (`just musl native --batch`). The parallel lane includes runtime-binary
  edges (chapter 05 §1). Batch does not select the install profile, even
  when its tests change.
- Shared formatting, workspace/feature structure, public compile contracts
  and path-scoped tooling run once per batch. The dependency audit runs when `Cargo.lock`
  or `.config/deny.toml` changes and at RC.
- When any changed path is macOS-sensitive, Apple Silicon macOS runs
  `just batch-mac`: workspace all-features clippy, the workspace test build,
  and three platform-sensitive passes intersected with the change scope
  (chapter 05 §1). It does not repeat the shared checks or build install
  artifacts. `tools/gate/mac_sensitive.py` defines macOS-sensitive paths
  and checks both snapshots. Other landings record "Mac evidence
  deferred"; the next cut that deploys a Mac runner or the next release
  candidate closes that gap with exact-tree Mac installation checks.

Every integration batch runs the `standalone` step: each non-repository-only
crate is linted alone in its default resolution
(`cargo clippy --locked -p <crate> --lib --bins`, all targets for supported
packages, warnings denied), and the portable crates are checked for
`wasm32-unknown-unknown`. No path-based trigger skips standalone.

Commits inside a branch are not gated individually.
`CHANGELOG.md` is written only at the cut, from landed commits.
The cut deploys the
resulting main tip, not a separately integrated branch. Main can carry an
install-profile failure that the install tier catches before production.
A production install always requires the Linux batch gate **and** the Linux
install tier on the exact tree: the full parallel and install profiles, full
tooling, workspace rustdoc, and the release-resolution and maintainer builds
with the linkage check. It also requires the complete macOS suite
(`just install-checks`) on that tree if the cut deploys a new Mac runner binary
or is a release candidate. A cut can proceed while a Mac runner is offline;
the runner stays disconnected until separately qualified and deployed. The
Linux batch supplies core serial and durability; the Linux install profile
runs unconditionally, including the two exclusive indexed crash-sweep
campaigns (chapter 05 §2.3). Run the Linux install groups with `just install` or
`just musl native --install` for the shipped target. An explicit `release` or
`maintainer` argument to `just install` installs a snapshot instead of running
the gate.

The install gate resolves `.config/install-predecessor` to the exact deployed
Git revision and builds its host and workers with the candidate toolchain
and the predecessor's lockfile. It fetches dependencies offline first and
verifies the image reports the pinned source revision before publishing the
cache entry. It reuses a revision/toolchain/target/recipe entry only when its
record and all executable digests match. A cache hit does not reserve
candidate build jobs. A successful publication retains the current and one
previous revision's images.
The offline qualification container takes the pinned
revision's archive as a read-only input and verifies its revision even on a
cache hit; its registry cache must cover both lockfiles. A missing revision,
dependency or build is a gate failure.

Cut checklist: confirm that the pin names the serving revision before gating
the new cut. After a successful production cut, update
`.config/install-predecessor` to the revision actually deployed, not a later
qualification or evidence commit.

A production install also requires qualifying strict crash-sweep evidence
(chapter 05 §2.3): a passing full or merged receipt on the shipped target for
the candidate, or for a main first-parent ancestor completed within 24 hours
with identical stored-format identities; otherwise a passing strict sweep on
the candidate. Crash-sweep evidence is the only prior-tree evidence admitted.

A prior tree's install evidence is not evidence for a changed tree. A
dedicated detached Mac gate checkout with its own stable target directory
keeps installation checkout switches from invalidating artifacts; it refuses
dirty or shared worktrees and concurrent use. Independent runners have
separate checkout, target and scratch roots. Compile-only groups may overlap
the test build, but not tooling or test lanes. A combined Linux batch can
reuse matching Cargo units between the feature checks and standalone lint;
each command still resolves its own features. Linux batch also overlaps
independent static checks with test preparation and tooling with the parallel
lane, never with the wall-clock or weighted lanes (chapter 05 §1).
The batch targets an eight-minute warm wall time and a 15-minute cold wall
time with empty build and public contract caches. A warm repeat uses the same
checkout with populated workspace build, lint, standalone and public contract
caches and no changed Rust inputs requiring recompilation. Core-crate edits
do require recompilation and
currently exceed the warm target (about ten minutes on one Linux host with
populated caches). Install and release evidence are timed separately.

A release candidate runs `just full` on both supported platforms,
`just musl native` and `just musl container`, the full strict crash sweep
and the dependency audit. Full adds per-package standalone rustdoc and runs
the ignored 5,000-call
and full indexed retirement soaks. `just soak` selects only that long test
evidence (chapter 05 §2.3).

Test lanes are sequential; chapter 05 §2.3 and `.config/nextest.toml` own
their pinned thread counts, weighted reservations and exclusive soak rules.

This does not weaken release requirements, nor claim that an unprotected branch
is suitable for public collaboration. The desired remote settings are:

- allow only GitHub-authored actions plus exact reviewed third-party actions,
  and require every action pinned to a full commit SHA;
- grant workflow tokens read-only contents permission by default;
- enable dependency alerts, security updates, and private vulnerability
  reporting;
- protect `main` from deletion and force pushes;
- require pull requests, resolved conversations, and status checks before
  merging;
- avoid an impossible self-approval rule while there is one maintainer, and
  require independent review for CODEOWNED policy paths when more than one
  maintainer reviews; and
- never auto-merge a dependency or action update without reviewing the diff and
  the upstream release and security notes.

These are documented desired-state controls, not evidence that the remote
settings have been changed.

Dependency updates are manual: a maintainer raises a version and the change is
verified by `just full` and `cargo deny` before it lands. There is no
automated update service. Routine checks are deterministic and offline except
for advisory acquisition and the static group's locked dependency fetch,
which goes online only for missing cache inputs.

## 9. Change requirements

See [spec admission](00-overview.md#spec-admission) for which changes update
the spec or user guide.

Credentials, authorization headers, private session data, and unsanitized
provider fixtures are never committed.

Review feature and dependency changes against the manifest diff, internal
edges, feature forwarding and facade exposure; run the structure checks.

The public product is server/operator-only; no application client is packaged,
installed or published. Neutral protocol libraries remain published-internal,
not a newly supported client SDK. Package classes and the cohort are unchanged
by removing presentation modules. Bare invocation is help, terminal resume and
hidden launch/re-exec flags are removed, and explicit run/agent/wire session
resume remains supported. The runnable Python example is test-only support.

The product has no terminal/clipboard features. The 2n+3 witnesses, standalone checks,
portable builds and contracts run per batch.
Public host tests do not build or require any external client repository.
The product's outbox tests cover ordered snapshot jobs, one page exposed
at a time, and output for a retired agent view queued before its successor
(chapter 02 §4.4). An opt-in Linux probe exercises three simultaneous
attaches to a resident transcript, with one throttled output, and measures
first-page latency, replay time, process RSS and CPU.
Human client review is independent evidence, not a public gate dependency.

### Code style

Beyond the mechanical gate in chapter 05, **the simplest implementation
that fully meets the current architecture wins**, without speculative
abstraction, configuration, or indirection. **Visibility stays as narrow as it
can be** — private, then `pub(crate)`, then public — with parsing and
presentation kept at the product boundary, so neutral core types never depend on
the CLI or client presentation and provider names never enter `plakous-model` or
`plakous-agent`.

Write comments only for non-obvious invariants or trade-offs. Do not record
history, narrate the code, or restate an item's name in its doc comment.
Doc comments that `missing_docs` requires state the item's contract (units,
invariants, errors, ownership), not its name; an item with nothing beyond its
name is a candidate for narrower visibility.
