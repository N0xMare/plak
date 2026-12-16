# Build and support surface

## 1. Distribution

Plak and Plakous release as one exact cohort. Workspace packages inherit
the workspace version and internal dependencies; each packaged manifest
selects its exact cohort. The vendored Code Mode protocol keeps its upstream
version and is pinned exactly. The registry cohort is defined in §6.5;
a checkout is a complete build.
Compatibility is limited to the [persisted-version rules](00-overview.md#persisted-versions).

Four things ship. The `plak`, `plak-gateway` and `plak-runner` executables
ship as release artifacts: each release tag carries one tarball per
supported target and `SHA256SUMS` (§6.6). The host ships as source: the
owner builds the `deploy/cloudflare/host` bundle and deploys it to
Cloudflare or runs it under the pinned workerd (§6.2). There is no
self-update (§6.3).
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
| `x86_64-unknown-linux-musl` | Supported for `plak`, `plak-gateway` and `plak-runner`; musl evidence comes from an explicit `--target x86_64-unknown-linux-musl` build |
| `aarch64-apple-darwin` | Supported for `plak`, `plak-gateway`, `plak-runner`, the local host and daily development builds |
| `x86_64-apple-darwin` | Not supported. Process tools fail closed |
| `wasm32-unknown-unknown` on Cloudflare Workers or workerd | The host (`plakd-cloudflare`), in preview |

Anything else is unsupported: it may compile, and compiling is not support.
The `standalone` group checks `wasm32-unknown-unknown` for the portable
crates; that check does not make them a product target.

The host on Cloudflare Workers and Durable Objects (chapter 02 §4.8) is a
**preview**: it carries no compatibility promise across format cuts and
is not a release artifact. Its evidence is the cloudflare gate group
(chapter 05 §1) plus one real-deployment check per hosted milestone;
local workerd numbers do not qualify Cloudflare limits. The self-hosted
local mode runs the same bundle under the pinned workerd, which needs
macOS or glibc Linux.

The ordinary release commands use the selected Cargo target (the host target
by default); a Linux build without `--target` produces GNU/Linux binaries, and
results from it establish GNU/Linux behavior only.

## 3. Package classes

Publication and Rust nameability do not confer support. L0 has supported
Rust inventories; published-internal packages only complete the registry
cohort. Repository-only packages do not publish to crates.io. The
executables and host libraries are repository-only and retain their
release artifact roles; test packages do not enter production. Retired
packages are not yanked. The name `plak` belongs to the command-line
client; no retired alias or shim ships under it.

Cargo metadata owns layout, layers, classes and edges; directory placement
grants no dependency permission. The checker refuses unreviewed changes and
nested exclusions; `.plak` is excluded. The vendor crate keeps upstream
metadata/lints and depends on no workspace crate. The facade's private coding menus
may use packs; its prompt module depends on neither packs nor the coding
menus. Product selection stays in the product. The facade re-exports no host
authority. The host layer includes protocol contracts and `plakd-core`,
which owns hosted execution, orchestration and the tree store.
The core has no supported Rust API or dependency on an executable package.

`plakd-wire-types` owns the host wire and the product DTOs it carries,
without runtime, store or configuration dependencies, so the runner and
gateway libraries may name its vocabulary. DTO placement alone does not
change wire bytes; typed fixtures prove nameability, not support. Runner implementation lives behind the
doc-hidden facade.

Tools' wire fixtures may use the runner protocol through a dev-only edge
without defaults or features. The native engine consumes Tools, not the reverse.
Agent fixtures may use facade pack implementations through a dev-only facade
edge without defaults or features; the normal dependency still points from the
facade to the agent.

The image leaf owns inspection and limits; only normalization links a
decoder. The facade's `image-decode` feature links it and a host selects
that feature; the core's edge to the leaf remains featureless. Hosted
bounds match L0 except the decode limits a host passes. Provider
catalogs, protocols, shared exchange, transport and auth stay below the facade
in `plakous-providers`, which depends only on the model among workspace
libraries. Network packs share transport and auth; transport and gateway
framing cannot depend on auth or provider dialects. The provider crate's
agent, facade session fixture and shared fixture edges are dev-only. The
facade owns the session backends and exports raw store fixtures only under
`test-support`; `sessions-wasm-sql` gates the Durable Object store without
exposing its raw store type. API-key providers re-export one common
secret type, not compatibility aliases.

### 3.1 What each supported package promises

Supported facade and direct-library inventories are pinned independently
by their external consumer fixtures. The facade pins its curated SDK;
agent pins typed construction, turns, control and observations, not
store/host authority; model and tools pin Custom construction and
registration. Being public outside these inventories is not support.
The host pins its wire protocol 14 schema; `plak-gateway` and
`plak-runner` pin their command lines and exit behavior, not their direct
Rust libraries. `plak` pins its exit codes; its command set is not pinned.

### 3.2 Withheld authority

Embedders use the supported facade executor and construction, never the
single-owner driver, effect/refresh claims, store settlement, route
policy or auth internals. Doc-hidden nameability lets sibling packages
compose; it grants no stable embedder API. Public consumer contracts
pin the supported surface (05 §1.1).

### 3.3 Package contents

Embedded assets live in the package that embeds them. The workspace checker
keeps `include_str!` and `include_bytes!` inside the package root, including
in tests. The vendored Code Mode grammar retains its upstream license,
notice and provenance.

## 4. Product features

Features are additive; add a feature only for an independently useful
capability or cost boundary. Build flags do not change serialized
capability vocabulary or supply account readiness. The host owns route
metadata and presentation. Native routes do not imply Code Mode. The
`codemode` feature links only the in-process evaluator engines and the
vendored Code Mode protocol, no provider or credential, and also builds for
`wasm32-unknown-unknown`. The neutral named-state
JSON carrier is always on. MCP is independent except under full; its auth
implementation is not a public auth feature. JWT supports only the
explicit provider selections. Manifest edges own the remaining closure
inventory, including default-web.

Provider selectors enable only their wire families; native auth is a separate
selection. The facade's `openai-compat` capability is off by default and has a
standalone compile witness. The host binds it only when locally configured.

The facade's optional `runner` integration selects `plakous-runner/native`
and is included in `full`. Without that native feature, `plakous-runner`
has empty defaults and exposes only the portable `protocol` module.

Git and JJ support are always present in `plak-runner`; each drives its
own CLI. The `plak` command line is the one client that ships; no terminal
or web UI or clipboard capture does.
Each package declares its own features, including UUID uses in tests;
workspace unification does not prove standalone builds.

Test seams never enter default/full shipping closure or release
builds. Only reviewed test features enable clock/deadline,
fault, scripted factory/enrollment and worker cut seams; no credential
or enrollment fence is relaxed. No test seam is a supported embedder
authority.

Only OpenAI/xAI native auth requests JWT; auth, MCP and Anthropic
closures exclude it.
The reviewed optional-feature ceiling is 24 per package. Ceilings are not
raised without review. Use 2n+3 closure witnesses (none, single,
all-minus-single, default, full/public union), not a cross-product.
Repository-only seam features are excluded. Verify named transitive
exclusions and actual standalone compile profiles, including minimal
Code Mode and default and all-features executable builds; a Cargo graph is not a
compile result. Cache hits still validate checkout-specific inputs;
without a Git inventory bypass the cache. Build/no-cache selections
query Cargo directly.

The structure checker enforces source and capability ownership on the
live checkout, including authority imports, environment/process/cwd
reads, and file-specific exceptions. No ambient environment iteration,
cwd mutation, delegated login or competing session authority. Only the
composition root constructs services from ambient state; environment and
presentation remain at the product edge. Hosted startup uses typed Start
and recovers via the authoritative feed; product read models do not
authorize store/runtime mutation. The pinned public
names and exceptions live in the checker; see [05 §2.4](05-testing-and-evidence.md#derived-pins-and-fixtures)
for regeneration.

To count linkage evidence, check the release `plak`, `plak-gateway` and
`plak-runner` symbols against the Code Mode engine markers in
`tools/gate/check_workspace.py`: no shipped executable links an evaluator.
Missing or stale artifacts, or an unreadable symbol listing, are not proof.
Inspect the release selection, not all-features test output.

## 5. Unsafe surface

All local production Rust, including vendor and evaluator code, forbids
unsafe. Upstream dependencies may implement safe APIs with unsafe
internals. Lint and rustdoc inventories live in the workspace and crate
manifests; no lint exception without focused review and a spec change.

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

### 6.1 Cargo-native executable build

Build `plak`, `plak-gateway` and `plak-runner` each in its own locked
Cargo resolution with the `release` profile. None links a Code Mode
evaluator; `plak-runner` links no provider crate, `plak-gateway` no runner
crate, and `plak` only the wire client.
No build script invokes Cargo or downloads dependencies. Use separate target
dirs for simultaneous worktrees and a stable compiler-cache scratch root.

Shipping artifact recipes (`tools/build/shipping-artifacts.sh`) require a
clean Git tree, derive revision only from Git, recheck it before emission,
remap physical Rust/native paths, reject ambient `RUSTFLAGS` and scan
stripped artifacts. Prove linkage on raw symbols before stripping copies.
Cargo owns profile options and their symbol/size trade-offs.

Native x86_64 musl validates target/compiler/linker before Cargo and
uses static PIE without a dynamic loader. Caller selections win and
overrides belong in evidence. The maintainer container requires a pinned
preloaded image, executable musl tools, offline cache for both locks and
fixtures, and an isolated caller-owned export of current source without
Git or ignored build state. Repin on dependency/toolchain change. Keep a
stable synthetic machine identity and a matching named account, not the
operator's machine identity. Report source, image and lane results;
only qualification mode may record a missing wasm-target skip (§7.5).

The host bundle builds with `deploy/cloudflare/host/build.sh` under the
`wasm-release` profile with the pinned worker-build and wasm-bindgen
tools. It needs a Clang with the wasm32 target (§7.1).

### Embeddable library build

Select facade capabilities; `codemode` links the in-process evaluator
engines. There is no evaluator executable to build or
ship.

#### Which patch tables a consumer needs

No consumer patch table is required, including Python.

#### Runnable external examples

External fixture manifests and examples select only needed public
features, locked offline and without test support or patches. The
provider example accepts a key-file path and discovers no credential.
Other examples run offline in the gate.
These do not establish registry publication or binary distribution.

#### Release size and speed qualification

GNU/Linux size and launch rehearsals establish neither musl nor macOS
qualification. Instrumented offline tests are not measurements of shipped
artifacts. Use the qualifying release target and selection for such claims.

### 6.2 Self-hosted local host

`deploy/cloudflare/host/local/run.sh` serves the same bundle and the same
SQLite Durable Objects under the pinned workerd, with no Cloudflare
account. Its state directory holds every object's storage; one host
serves a state directory at a time. Back it up with workerd stopped.
Local authentication admits only loopback HTTP with the state
directory's tokens and fails closed otherwise; a Cloudflare deployment
imports no local authentication path.

### 6.3 Updating

There is no in-product updater. Install a new `plak`, `plak-gateway` and
`plak-runner` with the matching tagged installer (§6.6): new launches
follow the stable link and running processes keep their images.
Installation is not migration or restart. Drain and restart the gateway
to adopt a new one; restart the runner's uplink the same way.

Deploy a new host bundle with deferred Durable Object code updates:
existing objects keep the old code while new instances start with the new
one, so every hosted store and the object protocol change revision in two
phases (chapter 02 §4.8). An immediate code update is an incident action.
Rolling back below a written revision requires a fresh hosted home. A
local host updates by rebuilding its bundle and restarting workerd on the
same state directory.

### 6.4 Linkers

The repository does not set a GNU linker; ordinary builds use the
toolchain default. `gnu-lld-cc` and linker self-containment override
require unstable options. Personal GNU linker configuration stays out
of the tree. Musl uses the pinned static-PIE toolchain selection (§6.1).

### 6.5 Publishing the cohort

The registry release is `plakous` and its workspace dependency closure,
including optional dependencies but excluding dev-only edges. Publish
the cohort in dependency order and reuse the already-indexed vendor pin.
Dev-dependencies between publishable packages are path-only so Cargo
omits them from the registry manifests. Verify the packaged cohort
against a local registry overlay before publication.
The host layer and executables are not published to the registry.
Distribute `plak`, `plak-gateway` and `plak-runner` as release artifacts
through the installer (§6.6).

### 6.6 Release artifacts and the installer

Package clean tagged revisions only (untagged is rehearsal). A numbered
RC suffix names the archive, not the executable version. Linux artifacts
are x86_64 musl without an ELF interpreter; a source GNU install is not
shipping evidence. Package the `plak`, `plak-gateway` and `plak-runner`
executables, each built in its own Cargo resolution, a closed manifest and
complete third-party notices/licenses. Deterministic archive metadata
and the wire schema plus checksums bind deployment
facts; no negotiation. The manifest binds clean revision, release flavor,
target, product/toolchain/lock identity, file lengths/digests and the
snapshot id; each executable must report the product version. Require no
paths or ambient values. Refuse unknown
or inconsistent facts. Override builds do not prove reproducibility.

`release.yml` is the only workflow: check, build both targets, attest
archives/schemas and publish tagged artifacts. For a final tag, publish
cohort versions not already on crates.io after the GitHub Release succeeds,
skipping cohort publication cleanly while any publishable crate carries a
reviewed git dependency (such as `plakous`'s optional `codemode` engines).
A manual run rehearses packaging without publishing artifacts or crates;
tag only a passing commit. Before tagging, review each upstream reference
enrolled in `tools/dev/upstream-references.json` against its latest stable
upstream harness release outside the grace window defined in
`tools/dev/upstream_currency.py`. Adopt wire, header and client-version
differences or record an explicit decision with a reason. Release verification requires a recorded
upstream snapshot covering the cutoff and checks it offline.
RCs never become latest and never publish crates.
Pin actions by full SHA and repin the stable installer before final
release checks, not for a prerelease.

Use the matching tagged installer, unprivileged, on either supported
target. Download HTTPS by default; verify checksum and available
attestation before installation (explicit mirror/skip overrides are not
default trust). The installer refuses a release that predates the
standalone executables. It publishes one immutable snapshot per version
and target under `~/.local/lib/plak/release` and moves only owned links in
`~/.local/bin`. Uninstall validates ownership and removes only managed
links and snapshots, never the product home or credentials.

Fleet orchestration is external and grants no extra platform support.
Rollback of the executables is reinstalling the previous tag; rollback of
the host follows §6.3.

## 7. Dependency and supply-chain policy

Accept dependencies only for clear correctness, interoperability or
maintenance benefit; review MSRV, security, licensing and feature cost,
including defaults. Default JWT verification shares ring for RS256/ES256,
not signing. An alternate provider must be installed before first use;
AWS-LC and RSA crates are excluded. JJ support adds no Rust dependency:
workspaces drive the `jj` CLI, and each request runs as one bounded
blocking job that finishes even if the caller drops its future. Support
three CLI minors; on a bump update the supported range, pins and guide and
test the extremes. The opt-in compatibility lane covers all three, including
a checkout written with the previous minor's CLI.

The facade owns the MCP client and the native file, process, and web packs.
MCP uses the service-process seam for stdio and the shared HTTP stack for
Streamable HTTP. The independent scripted server uses `rmcp` and `sse-stream`
only in the test graph. Local fetch has bounded optional HTML conversion;
host web uses upgraded HTTP, not another TLS/client stack. Schema derives
reflect the exact built protocol.

### 7.1 Rules

Build locked. crates.io is the only registry. The one approved Git
exception is the Code Mode engines, `djs-core`, `djs-prelude` and
`micro-monty`, pinned to immutable revisions in the workspace manifest; while
they stay Git pins, `plakous` with `codemode` builds only as a path or Git
dependency, and crates.io publication waits until the engines publish. Any
other exception requires immutable revision, provenance and §7.3 review. Deny yanked/vulnerable versions and wildcards except versionless
repository-only path edges. Material duplicate-version costs need release
justification. Run the dependency audit for dependency changes. Provider
SDKs are references/oracles, not production dependencies. The hosted
composition root alone links rustls with the ring provider on wasm32 for
the runner edge carrier; building it needs a Clang with the wasm32
target, which Apple's Clang lacks, so its gate group runs on Linux only.
The portable library closures stay free of both.

### 7.2 Licenses

Workspace MIT does not relicense vendored code. The published `plakous`
facade package is MIT; its NOTICE attributes the adapted pi tool descriptions
and schemas, and the release third-party inventory lists the facade with that
notice. Review allowances by crate and license, not blanket
permission for a source or license kind.
Include supplemental upstream attributions and full licenses in release
notices; the allowlist and confidence threshold live in cargo-deny policy.

### 7.3 Dependency overrides and the Code Mode engines

No dependency uses a workspace patch. The only Git sources are the
in-process Code Mode engines, djs and micro-monty, each pinned to one
reviewed revision in the workspace manifest and allowed by the cargo-deny
policy.

Code Mode uses the facade's in-process djs and micro-monty evaluators. No
upstream Codex remote client or official native host binary is part of this
execution path.

The Codex Code Mode grammar, pragma parser and description renderer come from
`plakous-codex-code-mode-protocol`, a workspace path package under
`crates/plakous/vendor/`, not a Git source. It is a reviewed Apache-2.0
snapshot of upstream Codex that keeps the upstream `LICENSE` and `NOTICE`;
its `PROVENANCE.md` records the upstream revision and the exact files and
digests copied, and a re-vendor follows its update steps.

### 7.4 What is deliberately not depended on

Executable schema validation is bounded and local, without external
resolvers. The pinned canonical JSON serializer owns bytes only, never
semantic admission, duplicate detection or resource limits. Only
explicitly open provider envelopes tolerate additive fields; persisted,
internal and semantic JSON remain strict. SQLite is bundled and
source-ID-checked, not system SQLite; exact pins reach fresh consumers.
The runtime bootstrap and product use the bundled SQLite backup API.
PRAGMA overhead stays inside the
fixed admission statement budget. Pin reviewed dependency artifacts
exactly in Cargo.

### 7.5 Portable crates

The portable wasm library selections, including `plakd-core` and its
`wasm_portable` example, are checked standalone. Static fences portable
closures against native-only dependencies. Missing wasm support fails
except a recorded qualification-container skip.

## 8. Repository settings

Local gates are authoritative; release is the only CI (§6.6). Direct
authorized main commits use the owner identity for both author and
committer. Workers run fast plus affected groups, including tests-install
for install families. Integrate onto current main before batch, push
only the passing tree, and re-merge/re-gate if main moves. No individual
branch-commit gate.

Linux musl runs batch; macOS-sensitive changes also require Apple Silicon
batch-mac, concurrently when both are required, without repeating shared
checks. Otherwise record Mac evidence deferred. Landing recovery checks
are separate from batch (05 §1).
Linux batch includes standalone; every production package lints
alone, warnings denied, and supported surfaces lint all targets.
Compare both snapshots for
Mac sensitivity. Audit lock/policy changes and every RC.

Production install requires exact-tree Linux batch and complete Linux
install tier on shipped musl, including artifact linkage and the whole
install profile. A merged receipt is equivalent only when it verifies
complete disjoint profile coverage and unscoped install preparation on
the same tree. Mac deployment or RC also requires exact-tree
`install-checks`. No prior-tree install evidence. Detached Mac gate
checkout is dedicated, clean and exclusive; separate checkout, target and
scratch for independent runners. Compile and test overlap only as allowed
by chapter 05 §1.

RC additionally requires the full offline bar, live smoke and review
(05 §3.4). Changelog is cut-only from landed commits; deploy main's
passing tip. A pass after a failed row requires triage (05 §5).

Desired remote settings are not evidence: full-SHA reviewed actions,
read-only workflow tokens, security alerts/updates and private reports,
no main deletion/force-push, required PR/checks and resolved conversations.
Require independent CODEOWNERS review when multiple maintainers are
available, not impossible self-approval. Review upstream/security notes
and diffs; no dependency/action auto-merge. Maintainers update dependencies
manually with full and cargo-deny evidence. Ordinary checks are offline
apart from advisory/missing locked dependency acquisition.

## 9. Change requirements

Follow [spec admission](00-overview.md#spec-admission). Never commit
credentials, authorization headers, private session data or unsanitized
fixtures. Tracked and untracked nonignored text must not contain absolute
home paths or private host names (`tools/gate/check_workspace.py`).
Review dependency and feature changes against closure, layering and support
contracts.
Public host tests do not require an external application client. Human
client review is independent evidence, not a public gate dependency.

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
