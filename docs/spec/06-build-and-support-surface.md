# Build and support surface

## 1. Distribution

plakd and Plakous release as one exact cohort. Workspace packages inherit
the workspace version and internal dependencies; each packaged manifest
selects its exact cohort. The vendored Code Mode protocol keeps its upstream
version and is pinned exactly. The registry cohort is defined in §6.5;
a checkout is a complete build.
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
| `wasm32-unknown-unknown` on Cloudflare Workers | Preview hosted host (`plakd-cloudflare`); not supported |

Anything else is unsupported: it may compile, and compiling is not support.
`wasm32-unknown-unknown` is not a supported product target. The `standalone` group
checks it for the portable crates and the external Worker example. The
example is not a product target or an install artifact.

The hosted host on Cloudflare Workers and Durable Objects (chapter 02
§4.8) is a **preview**: it carries no support, compatibility or
production-install promise and is not a release artifact. Its evidence
is the cloudflare gate group (chapter 05 §1) plus one real-deployment
check per hosted milestone; local workerd numbers do not
qualify Cloudflare limits. Native Linux and macOS hosts remain the
production authority.

The ordinary release commands use the selected Cargo target (the host target
by default); a Linux build without `--target` produces GNU/Linux binaries, and
results from it establish GNU/Linux behavior only.

## 3. Package classes

Publication and Rust nameability do not confer support. L0 has supported
Rust inventories; published-internal packages only complete the registry
cohort. Repository-only packages do not publish to crates.io. The product,
host libraries and evaluator workers are repository-only and retain their
release artifact roles; test packages do not enter production. Retired
packages are not yanked. No retired `plak` alias or shim ships.

Cargo metadata owns layout, layers, classes and edges; directory placement
grants no dependency permission. The checker refuses unreviewed changes and
nested exclusions; `.plak` is excluded. The vendor crate keeps upstream
metadata/lints and depends on no workspace crate. The facade's private
composition compiler may use packs; its prompt module depends on neither
packs nor composition. Product selection and sidecar location stay in the
product. The facade re-exports no host
authority. The host layer includes protocol contracts and `plakd-core`,
which owns hosted execution, workspaces, orchestration and the tree store.
The core has no supported Rust API or dependency on the binary package.

`plakd-wire-types` owns product DTOs over neutral host protocol without
runtime, store or configuration dependencies. DTO placement alone does
not change wire bytes; typed and extension-free Core fixtures prove
nameability, not support. Executable probes stay in the product. Runner
implementation lives behind the doc-hidden facade; Harbor is not product
support or musl evidence.

Tools' wire fixtures may use the runner protocol through a dev-only edge
without defaults or features. The native engine consumes Tools, not the reverse.
Agent fixtures may use facade pack implementations through a dev-only facade
edge without defaults or features; the normal dependency still points from the
facade to the agent.

The image leaf owns inspection and limits; only normalization links a
decoder. `plakd-core` selects normalization directly; L0's edge remains
featureless. Hosted bounds match L0. Provider
catalogs, protocols, shared exchange, transport and auth stay below the facade
in `plakous-providers`, which depends only on the model among workspace
libraries. Network packs share transport and auth; transport and gateway
framing cannot depend on auth or provider dialects. The provider crate's
agent, facade session fixture and shared fixture edges are dev-only. The
facade owns the session backends and exports raw store fixtures only under
`test-support`; `wasm-sql-test` gates the repository-only durable Worker
fixture without exposing the store. API-key providers re-export one common
secret type, not compatibility aliases.

### 3.1 What each supported package promises

Supported facade and direct-library inventories are pinned independently
by their external consumer fixtures. The facade pins its curated SDK;
agent pins typed construction, turns, control and observations, not
store/host authority; model and tools pin Custom construction and
registration. Being public outside these inventories is not support.
The product pins executable CLI, exit and wire behavior, not its
direct Rust library. See the separate CLI contract and real-host tooling
client rather than inferring output behavior from parser grammar.

### 3.2 Withheld authority

Embedders use the supported facade executor and construction, never the
single-owner driver, effect/refresh claims, store settlement, route
policy or auth internals. Doc-hidden nameability lets sibling packages
compose; it grants no stable embedder API. Public compile contracts
pin the authority split (05 §1.1).

### 3.3 Package contents

Embedded assets live in the package that embeds them. The workspace checker
keeps `include_str!` and `include_bytes!` inside the package root, including
in tests. The vendored Code Mode grammar retains its upstream license,
notice and provenance.

## 4. Product features

Features are additive; add a feature only for an independently useful
capability or cost boundary. Build flags do not change serialized
capability vocabulary or supply account readiness. Hosted owns route
metadata; plakd adds presentation and operator probes. Native routes do
not imply composition. Composition witnesses link no provider, credential
or interpreter; sidecars retain evaluator engines. The neutral named-state
JSON carrier is always on. MCP is independent except under full; its auth
implementation is not a public auth feature. JWT supports only the
explicit provider selections. Manifest edges own the remaining closure
inventory, including default-web and optional native JJ.

Provider selectors enable only their wire families; native auth is a separate
selection. The facade's `openai-compat` capability is off by default and has a
standalone compile witness. The host binds it only when locally configured.

The facade's optional `runner` integration selects `plakous-runner/native`
and is included in `full`. Without that native feature, `plakous-runner`
has empty defaults and exposes only the portable `protocol` module.

No-JJ product handles colocated repos as Git with diagnostics; JJ-only
refuses. Git support is always present in the product; native JJ is optional.
Source builds without web reject the web host capability.
No product terminal UI, clipboard, or application client ships.
Each package declares its own features, including UUID uses in tests;
workspace unification does not prove standalone builds.

Test seams never enter default/full shipping closure, release or
maintainer builds. Only reviewed test features enable clock/deadline,
fault, scripted factory/enrollment and worker cut seams; no credential
or enrollment fence is relaxed. All-store tracing requires
`plakd/test-support`; the dev edge alone traces only runtime (§2.6 in
chapter 05). No test seam is a supported embedder authority.

Only OpenAI/xAI native auth requests JWT; auth, MCP and Anthropic
closures exclude it. No-web excludes the host's inbound web endpoint,
not the outbound runner edge transport.
The reviewed optional-feature ceiling is 24 per package. Ceilings are not
raised without review. Use 2n+3 closure witnesses (none, single,
all-minus-single, default, full/public union), not a cross-product.
Repository-only seam features are excluded. Verify named transitive
exclusions and actual standalone compile profiles, including minimal
composition and default and all-features product builds; a Cargo graph is not a
compile result. Cache hits still validate checkout-specific inputs;
without a Git inventory bypass the cache. Build/no-cache selections
query Cargo directly.

The structure checker enforces source and capability ownership on the
live checkout, including authority imports, environment/process/cwd
reads, and file-specific exceptions. No ambient environment iteration,
cwd mutation, delegated login or competing session authority. Only the
composition root constructs services from ambient state; environment and
presentation remain at the product edge. Hosted startup uses typed Start
and recovers via the authoritative feed; product read models and private
carry codecs do not authorize store/runtime mutation. The pinned public
names and exceptions live in the checker; see [05 §2.4](05-testing-and-evidence.md#derived-pins-and-fixtures)
for regeneration.

To count linkage evidence, prove each engine's symbols only in its own
worker and all three artifact digests distinct. Ignore adapter names;
missing or stale artifacts, or an unreadable symbol listing, are not proof.
Inspect the release selection, not all-features test output.

### 4.1 The `maintainer` feature

Only the maintainer build accepts its gated verbs and processing-tier
selection; their help entries are absent otherwise. It selects web
and JJ. `models` is ordinary product. There is no separate web verb.

Offline `session rehearse` inspects exact bound root/selected child heads
and their recorded workspaces without writes or credentials. Closed or
unbound nodes skip; bound recovery-required nodes are eligible. Check
config, evaluator, process budget and the exact reopen recovery verdict;
fold feed lag into in-memory views, with only the first bounded child
history page. A refused head fails, projection lag alone does not.
Report identities, counts and categories, never paths, credentials or
content. Success does not prove credentialed compilation, descriptor
comparison, provider revalidation or live resume.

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

### 6.1 Cargo-native product build

Build parent and both workers in separate locked Cargo invocations with
the same target/profile/output directory, product features only on the
parent. A bare build is incomplete and never installs. No build script
invokes Cargo or downloads dependencies. Use separate target dirs for
simultaneous worktrees and a stable compiler-cache scratch root.

Shipping install/artifact recipes require a clean Git tree, derive revision
only from Git, recheck it before emission, remap physical Rust/native
paths, reject ambient `RUSTFLAGS` and scan stripped artifacts. Staging
allows clean linked worktrees; source install does not. Prove linkage on
raw symbols before stripping copies; no worker-skipping build qualifies.
Ordinary dev builds and maintainer install select maintainer; the shipping
and parent-only profiling resolutions use product defaults. Cargo owns
profile options and their symbol/size trade-offs.

Native x86_64 musl validates target/compiler/linker before Cargo and
uses static PIE without a dynamic loader. Caller selections win and
overrides belong in evidence. The maintainer container requires a pinned
preloaded image, executable musl tools, offline cache for both locks and
fixtures, and an isolated caller-owned export of current source without
Git or ignored build state. Repin on dependency/toolchain change. Keep a
stable synthetic machine identity and a matching named account, not the
operator's machine identity. Report source, image and lane results;
only qualification mode may record a missing wasm-target skip (§7.5).

Read-only reload rehearsal uses an offline staged maintainer build and
private copies of committed state. For the same key, rehearse copied
stores and inspect live reopen read-only, without a lease. For a new
key, the installed source exports from its copy at the recorded workspace;
the staged build validates config, imports and rehearses separately.
Missing workspace refuses, not cwd fallback. Only isolated-home missing
credential/acceptance evidence permits explicitly partial success.
Never copy credentials, XDG subscription state, holder locks or logs;
validate non-secret inputs and reject links/special files. Historical
workers are checked at recorded physical paths. Busy exports retry only
for admitted idle-wait categories via fresh backups; staging/backup
failures are categorical and bounded. A detached wait requires private
exclusive logging. Optional install follows passing rehearsal and
disposal of copies; no live state or serving process is changed.

Snapshots are immutable and content-addressed by all three digests.
Workers have independent canonical content addresses, unchanged across
parent-only rebuilds. Verify owned non-writable-by-others physical
ancestors, owner-only digest directories, and exact bytes/modes; refuse
unsafe entries, symlinked digest dirs or overwrite. Staged publish is
atomic; identical concurrent installs retain one copy. Move only owned
links into recognized roots, repairing but not creating Cargo links
where applicable. Service units name the stable link, never a snapshot;
unit installation is separate and does not start/enable it (02 §4.6).
New bindings use an override or physical sibling; exact reopen uses the
recorded worker. Missing workers refuse. State pruning never removes them.

The target computes private `binary-id`, state-key and export-version
markers; a stat match avoids startup hashing, not signature checks.
No manifest falls back to hashing; the dev cache is stat-fenced and
written only by state-using commands. State-key/export-version locate a
retained trusted old producer, not reopen authority for the candidate.
If none exists, carry/reference creation refuses untouched. No automatic
pruning: preserve immutable producers, staged history and canonical
workers required by live sessions, reopen or carry.

### Embeddable library build

Select facade capabilities separately from workers. Evaluation is
sidecar-based, not an in-process facade interpreter.

#### Which patch tables a consumer needs

No consumer patch table is required, including Python.

#### Runnable external examples

External fixture manifests and examples select only needed public
features, locked offline and without test support or patches. The
provider example accepts a key-file path and discovers no credential;
the sidecar example takes the built worker path and requires durable
storage for mutating packs. Other examples run offline in the gate.
These do not establish registry publication or binary distribution.

#### Release size and speed qualification

GNU/Linux size and launch rehearsals establish neither musl nor macOS
qualification. Instrumented offline tests are not measurements of shipped
artifacts. Use the qualifying release target and selection for such claims.

### 6.2 Isolated playground

Use the separate development home and scratch cwd, not the checkout.
The wrapper preserves argv/cwd/signals, pins the user's HOME and
removes API-key and explicit capture overrides. Reset affects only
its data/secret roots, retaining config and agents. Passive and required
capture differ as specified in chapter 05; unsupported explicit capture
refuses rather than being ignored.

### 6.3 Updating

Install a new immutable snapshot with the matching installer or source
recipe; there is no in-product updater. New launches follow the stable
link; existing processes retain their images. Installation is not migration
or restart; remove obsolete launch links only if owned.

A planned host restart is same-key only. Before stopping, qualify the
candidate against the serving home read-only (doctor, gateway, exact
binding/reopen and store rehearsal if needed); take no session authority,
start no runner, dispatch no turn. Apply revisions/bootstrap only on
stopped stores with synced pre-change copies. A declared incompatible
format cut settles work and uses the retained source to export offline,
then imports before destination start. Keep both snapshots and sidecars.
For product changes use a tested maintainer snapshot and report both IDs;
advance the paired runner's dedicated stable link before the host stop.
Ordinary installation does not move it.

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
The host layer, product binary and evaluator workers are not published to
the registry. Distribute `plakd` and its matching workers as release
artifacts through the installer (§6.6).

### 6.6 Release artifacts and the installer

Package clean tagged revisions only (untagged is rehearsal). A numbered
RC suffix names the archive, not the executable version. Linux artifacts
are x86_64 musl without an ELF interpreter; a source GNU install is not
shipping evidence. Package the three executables, closed manifest and
complete third-party notices/licenses. Deterministic archive metadata
and target-specific exact wire schema plus checksums bind deployment
facts; no negotiation. The manifest binds clean revision, release flavor,
target, product/toolchain/lock identity, file lengths/digests and the
snapshot id. Read-only build-info pins format identities; require no
test hooks or omitted features, paths or ambient values. Refuse unknown
or inconsistent facts. Override builds do not prove reproducibility.

`release.yml` is the only workflow: check, build both targets, attest
archives/schemas and publish tagged artifacts. For a final tag, publish
cohort versions not already on crates.io after the GitHub Release succeeds.
A manual run rehearses packaging without publishing artifacts or crates;
tag only a passing commit. Before tagging, review each upstream reference
enrolled in `tools/dev/upstream-references.json` against its latest stable
upstream harness release outside the grace window defined in
`tools/dev/upstream_currency.py`. Adopt model-visible differences or record
an explicit decision with a reason. Release verification requires a recorded
upstream snapshot covering the cutoff and checks it offline.
RCs never become latest and never publish crates.
Pin actions by full SHA and repin the stable installer before final
release checks, not for a prerelease.

Use the matching tagged installer, unprivileged, on either supported
target (including Rosetta on Apple Silicon). Download HTTPS by default;
verify checksum and available attestation before installation (explicit
mirror/skip overrides are not default trust). A legacy archive without
manifest requires its own installer. Local imports verify a trusted
manifest and hash the private bootstrap before executing; hashes do not
authenticate provenance. The native tool verifies platform and all
three lengths/digests before publishing (§6.1), without Python on the
installing host. No-link stages only; explicit link revalidates the staged
snapshot and changes only owned links (download installs leave Cargo
links alone). No install/link changes a service or paired command link.
Uninstall validates physical ownership and removes only managed links,
snapshots and sidecars, never home or credentials.

Fleet orchestration is external and grants no extra platform support.
Rollback is an operator restart, not automatic restore. A successful reverse
restart cannot prove prior-root reopen after a runner namespace loses
native authority; even job completion does not remove its retention fence.
Prove reversible operation by running a pre-existing root used on the new
build on every affected placement, not fresh canaries, PID or history.
If fenced, return to the compatible exact-triple snapshot and matching
runner links on the intact home; never restore old runner files to fake
reversibility.

## 7. Dependency and supply-chain policy

Accept dependencies only for clear correctness, interoperability or
maintenance benefit; review MSRV, security, licensing and feature cost,
including defaults. Default JWT verification shares ring for RS256/ES256,
not signing. An alternate provider must be installed before first use;
AWS-LC and RSA crates are excluded. Native JJ uses Git without Watchman
and hides repo/async machinery behind its port. A matching `gix` dependency
with defaults disabled supplies local object and exact private ref access without
exposing Git types on the workspace port. The JJ feature uses its existing
Rayon dependency directly (MIT or Apache-2.0, upstream MSRV 1.80) for a
bounded read-only stat pool that joins inside the calling job. It adds no
dependency to the Git-only release closure. It also uses JJ's existing Prost
codec directly (Apache-2.0, upstream MSRV 1.85) to read pinned tree-state
records without initializing them. Each native request runs as one
bounded blocking job; a started mutation finishes even if the caller drops
its future. Plak does not depend directly on `pollster`. Support the library
minor and two preceding CLI minors; on a bump update pins/guide and test
the extremes. The opt-in compatibility lane covers all three, including a
checkout written with the previous library minor's CLI.

The facade owns the MCP client and the native file, process, and web packs.
MCP uses the service-process seam for stdio and the shared HTTP stack for
Streamable HTTP. The independent scripted server uses `rmcp` and `sse-stream`
only in the test graph. Local fetch has bounded optional HTML conversion;
host web uses upgraded HTTP, not another TLS/client stack. Schema derives
reflect the exact built protocol.

### 7.1 Rules

Build locked. crates.io is the only registry; no Git source is approved.
A future exception requires immutable revision, provenance and §7.3
review. Deny yanked/vulnerable versions and wildcards except versionless
repository-only path edges. Material duplicate-version costs need release
justification. Run the dependency audit for dependency changes. Provider
SDKs are references/oracles, not production dependencies. The hosted
composition root alone links rustls with the ring provider on wasm32 for
the runner edge carrier; building it needs a Clang with the wasm32
target, which Apple's Clang lacks, so its gate group runs on Linux only.
The portable library closures stay free of both.

### 7.2 Licenses

Workspace MIT does not relicense vendored code. The published `plakous`
facade package declares `MIT AND Apache-2.0` for its bundled excerpts. The
release third-party inventory lists the facade and includes the excerpts'
license and notice. Review allowances by crate and license, not blanket
permission for a source or license kind.
Include supplemental upstream attributions and full licenses in release
notices; the allowlist and confidence threshold live in cargo-deny policy.

### 7.3 Dependency overrides and the Code Mode protocol

No dependency uses a workspace patch or a Git source.

Code Mode uses the reviewed `crates/plakous/vendor/codex-code-mode-protocol` snapshot and the
local `plakous-js-runtime` rquickjs evaluator, which runs only in the
`plakous-js-host` sidecar. No upstream Codex remote
client or official native host binary is part of this execution path.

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

The portable wasm library selections and the locked external Worker's default
and gateway-custody configurations are checked standalone. The Worker check
includes the repository-only SQL fixture seam, which is not part of the public
API profiles. Static fences portable closures against native-only dependencies.
The Worker example supplies its own scheduling and time and does not require a
native Tokio runtime. Missing wasm support fails except a recorded
qualification-container skip. Wasm is not a product platform.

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
the same tree, with the same verified predecessor and store-cut source images across
shards. Mac deployment or RC also requires exact-tree
`install-checks`. An offline Mac runner stays disconnected until
qualified and deployed. No prior-tree install evidence. Detached Mac
gate checkout is dedicated, clean and exclusive; separate checkout,
target and scratch for independent runners. Compile and test overlap
only as allowed by chapter 05 §1.

Pin the deployed predecessor in `.config/install-predecessor` before
gating; advance it after the cut to the revision actually deployed, not
an evidence commit. The historical store-cut source stays pinned separately
as the install predecessor advances. Build the predecessor's matched host/workers
with the candidate toolchain and predecessor lockfile. Offline container archive and caches
must verify source and dependencies even on a hit; require matching
revision/target/toolchain/recipe/executable digests. Missing input fails.
Keep both pinned images and the most recent unpinned revision.

Require strict full/merged crash-sweep evidence on the shipped target
for the candidate, or main first-parent ancestor within 24 hours with
identical stored-format identities. Otherwise run strict on the candidate.
This is the sole prior-tree evidence exception. RC additionally requires
the full offline bar, live smoke and review (05 §3.4). Changelog is
cut-only from landed commits; deploy main's passing tip. Qualification may
run on main before the cut; select only a passing main revision qualified
against the deployed predecessor. A pass after a failed row requires
triage (05 §5).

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
