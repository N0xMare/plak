# Testing and evidence

This chapter states what the repository verifies and what each kind of evidence
can claim. **Evidence binds an exact tuple**: source, binary, host, procedure,
account, provider, model, effort, composition and protocol. **Reachability is
not qualification**: a catalog listing, a nameable symbol, a command that
parses or a route that renders is not a support or correctness promise.

### Binding, upgrade and construction evidence

Pin normal-builder selected/effective configuration, model authority,
tool schemas, bindings, canonical registry bodies, projection and plan
across provider families, roles and compositions. Synthetic platform/time/
workspace inputs enter normal parsers, never patch digests. Field-level
review needs full canonical bodies; no ambient file facts or hash-only
repin. An unchanged executor accepts the structural subset of its old
schemas; narrowing is a binding cut. Distinguish changed executor, unknown
executor and provider changes.

Use predecessor-authored SQLite fixtures and immutable non-dispatching
workers. Linux checks exact locators; the other platform checks frozen
data and expected execution cuts, not Linux-native composition. Use the
tracked recipe and isolated checkout/artifacts, no live store or secrets.
Read-only inspection preserves main/WAL bytes and one coherent snapshot.
Compare source and destination to find new live refusals, not inactive
rows, original failures or external unavailability.

Same-key restart tests planned SIGTERM handoff of admitted root/child
work exactly once without a client, retained promoted jobs on local and
paired runners (including changed triples), and no replay of stopped
foreground work. Rehearsed and live pre-stop probes agree without writes.
Across keys prove portable history, named state and paused queue in a
fresh successor, not exact reopen. Test overrides do not establish
cross-version evidence. Use actual producer/consumer builds at cuts.

Install evidence on both platforms runs the deployed predecessor and
candidate with real daemons and isolated stores: admit work under old,
plan stop, take the stopped backup, restart under new. Exercise each
format exception with its real producer/consumer. Bounded fixtures
do not replace production-shaped staging. Scripted hosted construction
shares the production port, with rooted immutable registrations, scoped
observers and no prompt retention or cross-registration removal.
The external workflow and its limits are in §1.1.

### Provider wire and continuity evidence

Compiled provider reviews pin upstream request, streaming and auth
contracts; version pairs and review dates belong to provider metadata, not
offline test admission. Preserve provider-native refusal, continuation and
replay semantics; an endpoint being reachable does not qualify its decoder
or its exact route tuple (chapter 01 §§6–7).

Refusal fixtures distinguish a physically closed malformed client proposal
from an open block or a possible hosted effect. Closed, undispatched local
and MCP proposals may be discarded, but `Pending`, `Completed`, `Failed` and
provider-hosted calls cannot be revoked. Preserve identity, usage and stop
facts; publish no invented output/results and allow an explicit next turn
without replay. Continuous Claude requests retain attributable provider
continuation after exact reopen, reject ambiguous, imported and foreign
provenance, and tie the HTTP session header to the logical UUID, not the
per-dispatch request UUID. None of this shows why a provider refused; a live
file-work oracle checks the file independently of the protocol terminal.

### Process lifetime and recovery regressions

Pin prepare deadline before auth, exact idempotent/batch-atomic lease
cleanup and release-before-seal. Interrupt alone leaves promoted jobs;
live attempts/jobs block submit. Pin notice policy, admitted-turn limits,
joined cleanup, once-only stdout, wake-driven waits and inert receipts.
Branch-local job ownership protects transfer order, terminal capacity,
recorded notice/terminal consumption and honest unknown. Never infer death
from PID/disconnect or one platform from the other.

Preempt only at safe boundaries with durable proof for unstarted work.
Nested effects settle once without top-level controls, preserving buffered
delivery, deadline and output bounds. Named state is old-or-complete-new
at result commit. Recovery completes recorded decisions, never redispatches;
interruption is typed, queue remains paused, lease revival exact.
Compaction measures actual sanitized input, retains only valid reasoning
and caps paid dispatch; fault allocation before mutation proves unchanged
head and exact later publication (not a disk-fill or IOERR-as-quota test).
Drive authority clock, not elapsed sleeps.

Native process fixtures compare truthful schemas, not prompt byte
copies. Grok multi-await has one deadline and consumes only terminals;
Claude TaskStop takes only a task id and reads output through the issued
Read path. Platform scans distinguish missed observation from proof.
Serial PTY and durability cuts stay outside offline parallel (§§2.3, 6.4).

### The Harbor bakeoff plane

`eval/` is opt-in, paid harness comparison using the same `plakd run` binary.
Neither campaigns nor the zero-inference `just harbor test` suite are gate or
product qualification evidence. `eval/README.md` owns datasets, architecture-
matched pinned comparators, private digest-reviewed plans, calibration, A/A
and campaign recipes. Use interactive subscription OAuth for native Claude;
do not substitute print mode.

Calibration is unscored. A scored campaign must carry its required source,
binary and platform-bound preparation receipts. Recorders verify upstream TLS
and export structural fields and digests only; plakd uses its own wire capture
and exact-URL routes. Operators must prevent cross-host lease reuse. Incomplete
wire evidence and retry lower bounds are never complete/exact observations.
Only the documented Claude billing-nonce projection permits instruction
normalization; every other field remains pinned.

## 1. Gate layers

`tools/gate/dev-check.sh` and Justfile are authoritative. No process
paperwork or source-size quota. Canonical groups:

| Group | Coverage |
| --- | --- |
| static | warning-denied workspace all-features/all-targets clippy; Rust/Python formatting and lint, locked fetch offline-first, structure and feature checks (Mac batch shares those checks with Linux) |
| builds | plakd default (release) and maintainer resolutions, both sidecars and linkage proof, warnings denied |
| rustdoc | workspace all-features, warnings denied |
| rustdoc-alone | each supported surface (L0 and the product), default resolution, isolated target, warnings denied |
| standalone | each production package lints alone in its default resolution, warnings denied; all targets for supported surfaces; portable wasm libraries and both Worker example profiles compile with warnings denied; the Node SQL harness runs when its host tools are available |
| contracts | positive and negative external compile contracts |
| tooling | Python tests including real isolated socket/hello/directory/attach transcript and exact version refusal; fake private binding against the real loopback gateway |
| tests-parallel | offline nextest profile |
| tests-durability | core crash and SQLite SIGKILL profile |
| tests-serial | wall-clock bounded profile |
| tests-install | complete install profile including exclusive indexed campaigns |
| cloudflare | `plakd-cloudflare` wasm build and offline workerd suite: home, tree and line object admission across restarts and a refused newer stored revision, and Worker ingress (Access assertions, origin, assets and headers, admin routes and the private Home upgrade) under Node and workerd; compatibility dates match the workerd pin; required tools are pinned and a missing tool fails the group; the Line's shell tool against a fake runner through the runner-link object, with connection cuts, resets, lease lapse, tamper and backpressure |

The `just wasm-worker` smoke runs the same Node SQL harness and exercises
fixture-backed Responses API-key memory and durable sessions under local workerd.
It uses a fake v3 gateway binding for six streamed routes (Anthropic Messages,
OpenAI-compatible Chat, OpenRouter Chat, Messages and Responses, and xAI Platform)
and a full OpenAI Responses turn in a Durable Object session.
Missing tools are reported separately for the two parts. Neither is
live-provider or product-platform evidence.

Tiers are not nested. Fast is static and scoped parallel for touched
packages; batch is static, standalone, contracts, scoped tooling/parallel,
core durability and serial. Mac batch runs clippy and the three
platform-sensitive test lanes on a shared build. Linux install is builds,
workspace rustdoc, full tooling/parallel and complete install; Mac
install-checks runs all four unscoped lanes. Full selects every group
and ignored retirement soaks; soak alone is selected long evidence.
Linux batch includes cloudflare when the hosted package or its portable
dependencies change; Mac batch never does. Batch does not include install. Install-family changes require
explicit tests-install before handoff. Steps refuses unknown/empty groups
and can share batch scope without adding groups implicitly.

Landings that affect recovery run pinned-predecessor restart checks and
any relevant strict crash-sweep cases in addition to batch. Compare both
snapshots so a change cannot weaken its own test selection.
`tools/gate/recovery_sensitive.py` owns the path and coverage rules.
Landing subsets are not install evidence.

Independent install shards retain the install profile's reservations.
Their results cover exactly the runnable install profile, without overlap.
Use separate checkout, target and scratch for each shard; share verified
predecessor images, not candidate build directories.

Fast scopes own tests to affected packages (or explicit package list),
including reverse deps only with `--rdeps`; clippy includes reverse deps
and workspace manifest inputs select all. Global formatting/structure
remains; facade/hosted profile compiles can be scoped. Use Git working
tree or applicable JJ root/copy base; `PLAK_FAST_BASE` overrides fast only.

Set `PLAK_BATCH_BASE` to pre-batch commit. Include nonignored untracked
files; choose longest-prefix package, shared Cargo/nextest/fixture
inputs select workspace, reference config selects plakd, standalone MCP
test server is a package. No Rust inputs selects no parallel work.
Absent batch base selects `all()`, never the fast base. Install and
native full ignore batch scope. Add runtime binary edges on top of
parallel reverse deps: cell and workers → facade/hosted/plakd;
MCP fake → MCP/hosted/plakd; plakd → crash harness; follow transitively.
Mac intersects the same scope with F/F_SERIAL and lane predicates;
empty intersection passes. Shared checks run once on Linux.
Batch always runs the mandatory tooling subset declared in the runner;
changes to tool/test/eval/config inputs, unknown scope or unscoped
tooling run all. The private-binding fixture also runs when Node.js supports
`JSON.rawJSON` and the JSON parse reviver's `context.source`; otherwise it
reports SKIP. The runner owns exact path and module lists.

Validate prerequisites then attempt independent groups even on failure;
skip dependents of failed preparation and report every refusal/skip.
Replay logs in canonical order. Keep distinct checkout/target/scratch
per runner. Compile-only work may overlap independent test preparation,
not tests; tooling overlaps parallel only in combined Linux batch and
joins before wall-clock/weighted lanes. Keep feature closure isolation
and separate public-contract caches; don't relax diagnostic pins.

Reuse all-features host/worker test artifacts across lanes. For exact
product resolutions append warning denial without discarding effective
Cargo/linker flags or exporting them into test builds. Qualify musl with
explicit musl target on builds/tests/helpers; GNU evidence is not musl.
Check wasm independently; only the qualification container may report
an absent-target skip.

Use the shared hermetic test environment: private physical per-checkout
scratch, isolated product home for test invocations, emptied Git config,
no inherited operator credentials or latent test knobs. Keep HOME for
Cargo; tests must not create the real product home. Fixture identities
are local to their repos. Linux prefers RAM scratch for fsync timing and
macOS requires no symlinked temp path; report disposable overrides.
Use the resolved jj under the tool gate's precedence (§6 in chapter 06).
Bound every fixture shell loop by an explicit pass count and all sleeps/
waits; no unbounded polling. Exact helper exports and watchdog bounds
are owned by gate code. Live credential exceptions are §3.2 only.

### 1.1 The public compile contracts

Run locked offline external manifests with their own resolution and
prefetched dependencies, not workspace feature inheritance. Positive
fixtures pin supported inventories and executable public custom
workflow/cancellation/durable reopen/shutdown; standalone JS needs no
patch or repository seams. Negatives must fail for their exact unavailable
authority, not any compiler error. The checker owns cases and selectors.
These prove public boundaries, not provider, interpreter or distribution.

### 1.2 What is not gated, and why

These are real procedures with real evidence. They are kept off the daily gate
because they are slow, paid, host-specific, or measurement rather than
correctness.

| Not gated | Run it when |
| --- | --- |
| `cargo deny --config .config/deny.toml check advisories bans licenses sources` (`just dev-tools deny`) | Dependencies change. It needs advisory acquisition, so it is not offline |
| `cargo check --workspace --all-features --all-targets --locked` as an MSRV probe | The MSRV is the toolchain pin, so the ordinary build already is the MSRV build |
| `python3 tools/perf/check_prod_loc.py` (`just perf density`) | A density question is live. It always exits 0 |
| `bash tools/perf/perf-smoke.sh --check` (`just perf smoke`) | A performance question is live. Six offline product measurements and four worker timings against this machine's seed row (§2.7); informational |
| `cargo bench` for `perf_core`, `perf_project`, `perf_store` | A performance claim needs numbers. There is no portable numeric baseline; every claim carries its emitted host, feature, and toolchain metadata |
| `cargo nextest run -p plakous-offline-crash-harness` | Process-crash matrices are wanted on demand. Unix only |
| `just prompts native-compare` | Comparing plakd's prompts against installed vendor CLIs using isolated synthetic credentials and local mock responses |
| `eval/` Harbor two-rung bakeoff (Rung A weekly plumbing + TB 2.1 A/B; Rung B one-task TB 4.0 wire; `just harbor smoke` hard TB 4.0 slice) | Harness-comparison against vendor CLIs. Opt-in, paid, never a qualification row. `just harbor test` runs its adapter tests. See `eval/README.md` |
| Live scenarios (§3.2); the pre-release bar (§3.4) | A claim needs live evidence. Paid and opt-in. The bar is not a gate tier |
| `just live census` (`tools/dev/api_model_census.py`) | Before an install, to diff the bundled API model tables against the providers' lists and docs. Opt-in, networked, never a gate tier. See spec 01 §6.3 |

Local verification is the authoritative gate for every layer above; chapter 06
§8 owns the repository-settings rule.

### 1.3 Source-size reporting

Density is an informational physical-line report by production ownership,
not a gate or cap. Check each production source is classified once; exclude
test-only, generated and vendored sources as defined by the reporter.

## 2. Offline test conventions

No real network, operator credentials or provider reviews on the clock
in offline tests. Use real adapters against controlled synthetic peers
where transport matters. Freeze fixture authority in the normal
construction path; support seams never enter shipping builds. A fixture
owns its child/group, has finite waits/sleeps (never above 600 seconds),
and joins on failure as well as success. Shared tests never depend on an
operator's config. Representative refusal covers exact account names,
no alias/slot inheritance and visible typed diagnostics, not guesses
from provider text. Use fixed clocks for review advisories and expiry tests.

### 2.1 Placement

Test at the lowest layer that can fail; retain a real-stack regression
when the failure crossed the seam. Unit tests live with implementation,
public integration tests in crate integration targets, consumer and
shared fixture code in tests, private tools in tooling, paid drivers in
live. Never ship feature-gated fixture authority. The offline harness
uses public facade composition and deliberate test seams, no alternate
runtime. Reference homes load offline (§4).

Use real process/link cuts for runner ownership: distinguish live,
stalled, transiently disconnected, replaced or proved gone, generation
and holder fences, absent vs written terminal, exact keyed stop, held
read and independent cleanup. Host serving is not runner readiness;
wait on the actual bind or witness, never craft readiness from process
start. Placement holds release only on their fenced evidence; old requests
cannot consume/cancel successors. Strict runner cases and test window
overrides live in the authority registry and scripted parser, never
substitute test windows for production semantics. Paired-machine
suspend, awake time and loss require independent acceptance.

Protocol fixtures pin exact closed frames and schema. A served wire bump
regenerates the normalized current pin with `just regenerate wire`, checks
both directions' examples against it, and tests the previous Hello's typed
refusal. Draft acceptance
is distinct from pending, effect, delivery and outcome unknown; generation
loss never authorizes auto-resubmit. Read-only workspace/placement
queries grant no authority.

### Model fuzz targets

Fuzz through the separate nested workspace and its toolchain; no fuzz-only
dependency enters ordinary resolution or release.

### 2.2 nextest profiles

Use hermetic profiles and compiler-built real executable fixtures.
Missing/invalid required fixtures fail, not skip. Offline excludes every
serial, durability, install-only and ignored soak member. Profile reports
and fixture path setup are owned by the gate. Fail leaks and real timeouts;
no test retries. An opt-in weighted-lanes trial keeps membership and
isolated scratch, cannot change gate policy, and does not establish timing
under concurrent load.

Match profile fixture paths to the actual binary and worker build;
coverage/manual nextest and isolated child harnesses resolve missing
fixtures explicitly rather than reuse a different resolution. Test-specific
timeouts start at their declared boundary, and a remaining child may
still make a completed test leak. The pinned reports belong to nextest,
not evidence of product authority.

### 2.3 Serial groups and the budget lane

Keep CLI contract interference separately serialized; OAuth fixtures
use ephemeral ports, never production callback ports. Use serial for
idle-machine wall clocks, real PTY/process joins and script-controlled
watchdogs that measure timing. Use durability for explicit ownership/
restart/publication cuts, never retry to mask a race. Paused-time and
deterministic tests stay parallel; use notifications, settle markers
and barriers, not sleeps, for ordering.

Serial, durability and install are sequential lanes. Pin reviewed
thread limits against env overrides. Weighted durability/install
scale to a bounded host pool; restart families reserve a fraction.
Install's internally parallel indexed campaigns reserve the full pool
at late priority; closed-cell signature-sensitive work is exclusive
and early. Ensure a single partition across named profiles; no empty
required families or missing root/child restart groups. Install is
unconditionally complete and not batch-scoped. Ignored full soaks run
one at a time. A wall-clock hang watchdog is not a latency assertion;
don't weaken proofs under contention. The exact selectors and counts
live in the nextest files, not this document.

### 2.4 Goldens live in the crate

Pin only portable bytes. Compare the real registration first, then
normalize only the test shell binding for the durable descriptor golden;
host inode/device is not a format constant. Never normalize production
authority, other bindings or nested eligibility. Crates own their wire,
descriptor, prompt and projection pins.

#### Derived pins and fixtures

Resolve a generated conflict by taking either generated side, merging
its inputs and running `just regenerate <part>`. Review and commit the
result, never hand-merge digests. Regeneration does not approve prompt
or binding changes. For `shard_inventory.json` wire-count conflicts, use
`tools/dev/crash-sweep.py --update-wire-inventory` instead. Do not
regenerate the predecessor SQLite seed to resolve a merge; use its
[fixture instructions](../../crates/hosting/plakd-core/tests/hosted/fixtures/current-bindings/README.md)
only for format/presentation changes. Historical witnesses are not
regenerations of current behavior.

The Linux contracts gate compares public API listings for the empty,
OpenAI-only, full and wasm Worker facade profiles. The Mac batch compares
the wasm profile. Each listing covers the facade and the whole public API
of every first-party library in that resolution's normal dependency
closure, including doc-hidden items and excluding blanket impls. This
pins definitions behind cross-crate re-exports without extending the
support contract to internal crates. Review intentional changes and run
`just regenerate public-api` on Linux. Compile contracts still verify
that external callers can use the supported APIs.

The wasm Worker public-API profile excludes the repository-only
`wasm-sql-test` feature and its doc-hidden
`SessionBackend::open_wasm_sql_fixture` signature; the standalone Worker
build checks that fixture seam instead.

### 2.5 Prompt renders are pinned in code, not in files

Pin in-memory route instructions, tool definitions, request and compaction
wire; never read a generated render in a gate. Assert UA format separately
and normalize only its release version. Require canonical kernel-lowered
JSON, native costume and verbatim admitted descriptions. Footprint counts
harness-only text/tools, excluding enrolled workspace, skill and user
inputs. Apply chapter 02 §6.7 budgets and Codex headroom, report every
route's split and fail above budget. Preserve unaffected pins.

Review actual model-visible changes, regenerate in-code digests and run
comparison mode; exclude print/update modes from gates. Local human
renders never become fixtures. Exchange capture is distinct evidence:
bounded response, explicit required capture fails closed if unwritable,
passive maintainer capture cannot stop inference. A production fixture
cannot be made by copying actual inference; see §3.5.

### 2.6 Spawned-binary lifecycles

#### Process ownership and synchronization

Own the child and process group before waiting for readiness. On every
exit path cancel, join or record unresolved ownership; do not mistake
leader exit or closed output for cleanup. Require real event/ack, PID
identity or commit markers, not elapsed guesses. Fixture watchdogs bound
failure without altering production assertions; use physical safe scratch,
avoiding symlink and Unix socket length failures.

#### Offline faces and fixture controls

Drive real run, agent and host with explicit isolated scripted selection;
unknown fixture input refuses, never falls through to paid work.
Fixture selectors, windows and test-only producers compile out of
default/maintainer/release. Harness-only Code Mode enrollment uses
scripted identities without modifying production enrollment. Offline
composition shares normal admission, commit and recovery, with no
manufactured ResolvedProvider or exported credential authority.

#### Authority and convergence families

| Family | Required observations |
| --- | --- |
| Remote runner and skills | Workspace and user-root discovery is through the runner; exact reopen keeps frozen skills. Bounded slices must preserve file identity across reads and refuse escaping links, torn pages and unavailable runners, not read host fallbacks. Stop may return without a held link's answer. |
| Host lifecycle | Real signal, blocked reader and failed-shutdown evidence checks bounded joins, published locators and terminal stream behavior. UI asset reload keeps the same session WebSocket on `SIGUSR1` and retains the previous assets on refusal; `SIGHUP` is planned handoff. |
| Runner reconnect, startup and stop | Check exact physical owner and command receipts through acquisition, foreground/job transfer, terminal recording, job adoption and keyed stop. An answered start is not a committed terminal. Preserve the matching process and start environment on live reconnect; do not recreate it after proof is lost. Sweep all lines and collect failures; held work cannot block unrelated cleanup. Embedded open must not adopt running runner work implicitly. |
| Host loss, release and handoff | Busy handoff continues at most once from its own durable decision; an unrecorded turn remains held and an idle handoff cannot borrow an old decision. Release does not turn an answered turn into loss. Real holders fence takeover until proved gone, with exact tree custody separate from runtime lease. A replacement cannot treat an absent daemon as proof that an orphan was stopped. |
| Product bind and residency | Rebind/retry-attach restart from the actual custody fence, release, carried history or opened target; keep one canonical terminal and one actor, without replay. Explicit retry after pressure keeps exact input/mail and submission identity. Full capacity refusal and image-residency fallback preserve the paid guard and cannot publish unstaged authority. |
| Durable tree and process work | Spawn, refreshed workspace, adoption and conflict resolution use real intent/feed boundaries. Retained copies keep pinned provenance, sealed artifacts and exact result mail once; live remote jobs retain their owner. The single-root sweep cannot enroll real child-turn recovery without multi-branch summaries and child-specific relaunch binding; the durability child matrix is separate. |
| Recorded decisions | A checkpoint atomically records each decision and its history, control, usage and budget facts. Completion races may leave a durable decision without its consequence, never half a consequence. Open publishes it once; `recovery_verdict` is the sole predicate for live open, inspection and rehearsal. Every closure-table row has a synthetic witness for claim, note, closed operations and exact usage. |
| Feed and projection | A commit appends its facts atomically; event and fact witnesses agree. Each row has an owning source; a stale cursor cannot overwrite newer derived rows or admit foreign work. A lingering owner's intents are revision-fenced, and its submissions cannot reach the provider. Incremental, clear-and-replay, and plain reopen produce exactly the same views. Export, GC, open and rehearsal share the same reconciliation path. |
| Projector idempotence | Apply every pilot feed and a generated corpus of well-formed feeds twice in both projectors, exercising every page boundary and a replayed page. The second application leaves byte-identical views and plans no further writes or successors; on converged real-host memory and SQLite views the cursor advances zero. Compare all SQLite view cells, including head and keyed bookkeeping, and refuse unknown tables in the snapshot inventory. |
| Capture versus inference | Read-only inspection must preserve main/WAL bytes. Runtime/test hooks and append-only dispatch evidence distinguish root, child, tool and paid summary operations. Provider-hosted tool results never cause local dispatch. A new explicit work request is distinct from replaying a recorded dispatch. |

Exercise real create/open/release and signal cuts, including a lingering
owner with a live lease. Keep feed-tail and projection proof separate from
stopped-process evidence. UI reload and planned handoff are distinct.

#### Indexed crash-point sweep

Strict default means all tracked shapes, authority cases and root/child
wire restart groups; a subset or pruning trial is not full qualification.
Nightly run on exact main and shipped target. Shards bind clean unchanged
source and target; keep all pilots/cuts per shape together. Rebuilds
after initial compile refuse. Accept a merge only with exact inventory,
each shard/cut/runner case/restart group once and all passing invariants.
Update inventory from real unsharded affected cuts, not estimated cost.
A wire-count refresh uses both complete restart families and issues no
qualification evidence; use `tools/dev/crash-sweep.py --update-wire-inventory`.
Receipts bind stored format identities; any format change changes at
least one. Merged time is oldest shard; verify tracked driver/inventory,
fingerprint and counts. Shards alone do not qualify. Apply chapter 06 §8
with fresh main: ancestor receipt and commit both within 24h, completed
after commit, exact matching formats. Receipts rely on private custody.

Clean seed per cut; twin pilots agree per-store indexed signature and real
effect/dispatch evidence. Cut only the selected store ordinal after its
durable row, retaining exact prefix and other-store prefixes. Cross-store
order and receipt/lease noise are not identities. Require actual busy-to-
idle and progress bounds, no renewal-based progress, bounded divergence
retry then report. Retirement twins compare exact facts/counters across
interleavings, not randomized root IDs. Reclamation trials preserve
deterministic scheduling and do not widen release claims.

Rehearsal is read-only; keep main/WAL bytes. First real reopen closes
obligations and catches up all cursors itself; second creates no extra
publication/dispatch. Refusal preserves decoded authority. Classify by
durable witness: completed once, abandoned with exact claim, requeued
paused without admission, not admitted, fenced recovery, or exact refused.
No generic UNCLASSIFIED, divergent or failed invariants. Refusal allowlist
is empty; only genuine externally uncertain signatures could be named,
never product/tree divergence. Every product/tree cut converges without
duplicating output, usage, notices or effects. Paid compaction follows its
recorded receipt or uncertainty, no redispatch; unadmitted summary
withdraws with one remedy. Image residency proves offline one-CAS
placeholder publication, not paid dispatch. Install root delivery cuts
cover prepare through terminal-ready, not replacement for component,
child, real-process, GC or facade cut families.

Compare artifacts on exact pre-cut indexed prefixes and ledger inputs,
not repeat number, random identity or recovered output. Separate floating
and missing samples from genuine changes; pair equal outcomes first.
Independently count failed tip outcomes against matching baseline failures
one-to-one, including invalid/refused samples with no paired input.
Success does not certify unavailable evidence.

**Commit trace contract.** Tracing is repository-only. The harness dev
edge alone traces runtime; full cuts require plakd/test-support to trace
all three writable WAL stores (not telemetry, read-only or pre-install
commits). Complete statement execution before settle: reset/finalize
writes lose the WAL callback. SQL `RETURNING` is forbidden in the traced
sources, including test string literals, and VACUUM is unsupported.
Settle after commit/rollback and before reply, including unwind.
`PLAK_TEST_COMMIT_TRACE` must name a new writable JSONL file per traced
process, including each relaunch. The tracer owns hook installation and row
schema. Publish and fsync one content-free record for a framed commit;
no row or ordinal for a frameless commit.
Renew/revive do not advance indexed counters. The kill key is store and
indexed store ordinal, not global interleaving. Cut after fsync before
later commit. Only externally joined SIGKILL can excuse one unterminated
tail, never clean pilot/self-cut. Invalid controls, I/O, semaphore or
ownership failure is divergent, not clean. Table names are observed
rowid touches, not an authoritative mutation list; savepoint rollback
can leave touches. Classification/retirement fields are content-free
facts at that exact runtime checkpoint, not independently replayable
history. Not a product format.

Default strict is unpruned, not a short run or explicit shape subset.
Install's tracked subset must include representative cut windows in
every store, with the separate closed-cell and live-child campaigns.
Other install shapes still prove deterministic twin pilots and a runtime
publication. Inspectors compare incrementally maintained and replayed
views against a plain reopen of byte-identical canonical twins; recover
any legitimately unsettled input before cloning. The Rust inventory
owns shape lists; the trace oracle must not depend on fixture labels
as proof of a durable command.

### 2.7 The offline performance smoke

Compare short scripted paths only for the same machine/profile and
record versions, sample spread and chosen baseline; no measurement is
not zero. Seed baselines only from a complete run, not from an outlier
or passing subset. Assistant volume and growth fixtures test different
limits. Instrumented, small, offline timing does not prove release
throughput, another platform, production load or live behavior.
Large-store/closure comparisons and isolated test-support load runs
are diagnostic; keep model/fixture/profile and measured phase explicit.
No tier gates on the perf smoke.

### 2.8 Transport fault injection

Explicit test-only transport plans inject at the exact host/path,
hop and occurrence; malformed plans refuse. Preserve pre-I/O,
before-head, after-head and after-counted-event distinctions.
SSE comments/keep-alives dispatch no event; same record assembly counts
cut and oracle. MCP Streamable HTTP uses the same transport fault plans.
A stall against a real endpoint is paid and not an
offline fixture. Match typed phase, transmission and disposition, not
prose. Provider hints/quota can deny otherwise retryable outcomes.

Replay only when exact send/receipt or cost-only policy permits it.
Discard provisional output, never replay a possibly mutating hosted
effect, and do not repeat local tools. Pin cancel, retry budget,
partial-stream discard, terminal/next-prompt behavior through actual
Responses/Messages/Chat adapters and product faces. Gateway-hop vs
upstream faults preserve distinct evidence; a lost relay before/after
head is not proof of unsent. Test control names, event counts, timeout
defaults and per-kernel scenarios are owned by code.

### 2.9 Credential gateway evidence

Prove scoped relay/admin and direct-vs-relayed exact wire parity with
real HTTP boundary and synthetic upstream, not provider reachability.
Verify no secret leakage or route widening, mode/owner and restart
authority, typed unsent vs ambiguous effects. Crash actual key publication
and the claimed Claude refresh at durable boundaries: unsent restoration,
possible-send quarantine, exact generation/login fencing, one terminal
publication and no duplicate upstream call. The gate uses isolated
credentials and real stores. Paid gateway diagnostics are opt-in and bind
only the tested route; do not treat them as qualification.

## 3. Evidence classes

Offline fixtures and exact live evidence answer different questions;
neither substitutes for the other. A valid decoder or catalog row is
not model behavior. Offline Changes checks independent internal status,
runner frame and client projection bounds, unchanged inputs and bounded
omission; a large frame cannot legitimize over-budget status.

### 3.1 Offline fixture evidence

Use deterministic synthetic, hermetic, credential-free fixtures.
Fail-closed tests are coverage, not bugs to paper over. Use independent
bytes, tool/state and typed evidence, not self-verification or mock-only
happy paths. Pin request/wire/typed stop, selected evaluator and exact
reopen, malformed bounds and publication. Native examples and local
proof do not establish a provider tuple. Physical TLS tests are for
transport, not upstream acceptance.

Drive standalone and hosted faces at the real boundary and pin shared
observations, projection order, streams, flow-control and exact bridge
identity/version. Slow/stalled peers cannot hold another client's
authority or replay output; bounded writer failure and link loss are
not absence. Proven absence only permits explicit launcher startup;
empty auto-start exits without making foreground/unit hosts idle.
Normalize fixture-specific identities only, never hide route/version,
custody or terminal differences.

Test replaced bindings, explicit carry, profile/settings publication,
read-only inspect and real SIGKILL with durable old-or-new effects;
release or reload refusals never submit continuation. Assert true
product-to-tree and model observation parity, not reconstruction from
display. Use real worker to prove Python typed calls, validation and
cancel/completion; evaluator-only evidence is not credential/model
admission. Hosted retrieval is a scoped side request; model continuity,
retry, side-effect and response bounds use the real kernels.

### 3.2 Live scenarios

Opt-in paid scenarios drive the real test-support binary, selected
provider and independent work/log/capture oracles. Default smoke covers
coding, resume, compaction, cancellation, transport faults and child
adoption. Intentional headless soak uses repeated reopens, faults and
an identified rebuild. Explicit long-session covers growth, overflow,
kill/reopen and child_compaction; jobs cover promotion, steer, notices,
waiting, crash, live-work submit and parent stop. Features are separate
opt-in cases and grant only listed tools; a bind refusal records the
product decision. Harness-owned exact names/recipes live in tests/live.

Long-session size uses the exact admitted route window and per-round/
call bounds, not a nonexistent configuration override. Independent
file and canonical log facts, not model prose, prove read coverage and
compaction. For OpenRouter require the exact observed per-protocol input
ceiling before paying. A small/unknown-window smoke may accept a proved
capacity recovery after the failed turn with a committed compact and
fact carried; not silently treat any ContextLimit or second compact
as success. At adequate measured input a missing compaction is harness;
without it or in child history alone, the model can miss. Child history
must contain the real committed segment and retained fact without reread.
Classify round-cap exhaustion as harness only for a plan that cannot fit.

`pass` requires the independent oracle. `model` means completed work
missed it (including typed output exhaustion, model-selected stop or
proven malformed finished tool input); visible tool-free Length is judged
as completed text. `provider` means exact typed rejection or outage,
including Policy refusal of request content, not an injected fault or
incidental prose. `pending` identifies a named unresolved change and
does not pass. `harness` is product/evidence failure or dead end; it
takes precedence. Use structured lifecycle/exit evidence and exact
terminal diagnostics where no typed channel exists. Missing consent/
compatibility input is a harness remedy, not upstream rejection.

No silent scenario inference retries. Injected faults must fire and be
absorbed as prescribed: proven pre-acceptance or cost-only replay
completes once, never replay possible hosted effects; a next prompt must
still work. The narrowly credited `fault_reset` early-provider-end
exception needs exact target request, earlier authentic provider
failure and failed or proven retried turn, not missing fault evidence.
Count events as the injector does (§2.8). A different real provider
failure is still provider; do not reclassify the matching injected failure.

To reclassify a stream-validation failure, require the documented
provider wire violation or complete finished model arguments in the exact
failing process/protocol/last relevant exchange with matching diagnostics
and integrity. No earlier process, unfinished newer exchange, truncated
body, unpaired metadata or generic suffix qualifies. Parser/aggregation
rules are protocol-specific and the classifier owns enrolled exceptions.
Otherwise harness.

Timeout is harness unless same-process capture proves provider wait.
Classify only authentic HTTP/in-band provider failures or eligible
response-phase network faults, not internal/protocol-limit, decoding or
cancellation failures. Account for overlapping exchanges once and
separate token-explained healthy work, credited exact retry waits and
local time. The kill must land in credited wait or a nonstale pending
provider exchange. Require no injected fault or request loop, all other
exchanges complete or proved provider failures, bounded local share and
lookups, and at least half the window as provider/credited time. Do not
credit a pending body with its own terminal or no progress beyond its
route deadline. Identical resends need authentic failure, backoff and
retry budget; a longer continuation is not a resend. Only the one pending
exchange of a proved provider timeout may be incomplete.

The required capture cap can certify a single-item model runaway only
at its exact byte cap, with successful HTTP head, matching partial body
and internal transport abort and only preamble/one item in its complete
events. To relabel a scenario, the aborted stream must explain the
failure and be the last response-bearing exchange of the last process.
Unrelated failures and the soak's own result retain their class.
The classifier owns the numeric budgets and exact terminal catalogs.

Use a disposable private home. Subscription OAuth intentionally uses
real XDG custody and can refresh it. API drivers stage the installed key
at the isolated home and remove competing environment overrides; never
print secret material. Required socket-bearing scratch is physical,
private and short enough for both supported wire socket layouts.

### 3.3 The support rule

Publication and Rust nameability confer accessibility, not support. Neither does
a passing test on an adjacent surface. Every claimed API belongs to an explicit
supported inventory, and publication or internal nameability is kept distinct
from qualification and compatibility promises. The `plakous_agent::internal`
tier is deliberately nameable so official sibling crates can compose against it;
that accessibility is not a support promise, and `#[doc(hidden)]` is not a
boundary.

### 3.4 The pre-release bar

For the same candidate revision require full on both supported
platforms, native and container musl, full strict sweep and dependency
audit; separately require live cells and maintainer review through an
independent client. No private client is a public gate/build prerequisite.
Daily-use diagnostics are not a cell. The bar runs per release candidate,
not each install; library evidence remains offline. The blocking live bar
is smoke on all full rows and the first-rung direct API rows on both
supported targets. Other enrolled rows' class depth is Apple Silicon smoke. New
or changed tuples need smoke at their class depth before they count.

Bind revision/clean checkout, target/host, binary and worker hashes,
account kind/reference, model, effort, protocol, requested
`plakous-default`, all actual bound compositions and scenarios.
No dirty, cross-tuple or unexpectedly changed binary qualifies.
Published rows can be grouped only by one recorded revision.
Intentional soak rebuild binds both hashes and checks current bytes
before restoration; never overwrite an intervening operator build.

Run the code-owned spend ladder cheapest first, fixing lower harness
failures before higher spends. Sparing confirmations are named and
targeted only. Maintain a schedule for long-session, jobs (including repeated
crash_jobs) and the one-hour headless soak on Apple Silicon. Run them at
least once per release cycle and after changes to the areas they exercise.
Run the long-session and jobs cells on full rows and the soak on the
least-used full row. Short or filtered diagnostics cannot fill complete
cells. These runs do not block releases. Record red results in
`tests/live/STATUS.md` and fix them forward as ordinary defects.
Informational lanes run at their row's depth and keep their class scoring.
Set a separate input ceiling for each enrolled OpenRouter protocol.
Refused crash reopen is harness regardless of diagnostic bucket.

Every blocking oracle must pass. Harness fails a cell without a rerun;
pending does not pass. Only a first MODEL or PROVIDER permits
one final fresh complete attempt of the same tuple/prompt and seed.
Allocate independent homes/artifacts and record their mappings and
capture integrity even on failure. Validate lane options even in a
dry run; parser refusal is harness, not a missing attempt report.
Record both attempts and capture-backed reasons in order. No chaining.
Final MODEL fails full/light cells, not informational; only a second PROVIDER
on best-effort can be waived, not PROVIDER after a MODEL rerun.
Informational/free rows are best-effort, not paid rows except explicitly
informational lanes. Missing evidence, no valid input ceiling and
unexpected build change never earn a paid attempt.

A row whose own prompt/lifecycle/wire pins or footprint changes reruns
smoke at class depth, including its Linux smoke when enrolled. Unchanged
rows may carry only after the candidate meets the blocking live bar;
unrelated pins do not invalidate them. No earlier revision substitutes for
a required smoke.

Before spending, estimate with the local rate card and operator's
OpenRouter window and cost ceiling. Price planned cells, one shared
possible rerun and contingency; report all even above ceiling. Missing
window refuses when needed. Subscription quota and API rows without a
price are explicitly unpriced. The estimate is neither evidence nor
the ceiling. Unenrolled routes, platforms, composition and diagnostics
do not qualify by analogy.

### 3.5 Private provider wire captures

Raw capture is private local observation, never a public fixture or
qualification receipt. Never quote capture contents in a report, issue or
test log. Use owned private process directories under
ignored tests/provider-authority for explicit capture, never reuse one;
ordinary maintainer capture is under home and starts only on inference.
Required capture refuses if unsafe or incomplete; a successful turn with
no bodies is not wire evidence. Passive capture failure only warns.
Retention protects failed/incomplete/abandoned exchanges individually;
record omissions and retain bounded reason/count diagnostics. Keep copies
privately outside managed retention after process exit.

Reference comparison records exact client version, route, request path,
account kind, model and capture conditions, not identity. Use the real
interactive client. Synthetic TLS/mock observations establish structure,
not upstream acceptance, and capture timings are not production speed.
Extract sanitized event/field names, order, safe enums and anonymized
lengths only; remove headers, credentials, prompt/tool/reasoning/signature
data, identities and private/host paths. Review before sharing, prefer
synthetic fixtures, and name the tested client/path and limits.

## 4. Reference product homes

`docs/reference-config/` holds the annotated reference plakd home, and
`tests/fixtures/config-scenarios/` holds complete scenario homes. Each is a
`config.toml` plus one flat template file per agent under `agents/`. They are
opt-in copies, never loaded automatically. To use one, run
`plakd config show | head -1` to learn the home, copy the scenario's
`config.toml` and its `agents/*.toml` beside it, and `plakd login` to the
accounts it names — templates name accounts only, and no credential ever appears
in these files. A project may also carry templates under
`<project>/.plak/agents/`, where a project file wins over the user file of the
same name.

The shipped default — an empty `[roster] working_set` and no `[root] agent` —
remains in force when no config file exists, so these scenarios never change
default behavior. `bin/plakd/tests/integration/product_config_fixtures.rs` loads
every scenario directory offline, so a schema change breaks the examples rather
than silently rotting them. Each scenario's `config.toml` opens with a comment
that names it and describes the configuration; the same test requires that
name and refuses a scenario pinning `gpt-5.3-codex-spark` or `gpt-5.4-mini`.

## 5. Known flaky classes

Remove environmental assumptions without weakening assertions. Physical
scratch, isolated Git and ephemeral auth ports address ambient collisions;
serial lanes cover real-clock timing and CLI interference; weighted lanes
isolate actual crash work. Signature-sensitive closed-cell twins have
whole-pool containment, not a proven product fix. On reproduction compare
both traces; report ordering defects instead of changing the oracle.

Use explicit script/notify barriers; keep setup outside timed transport
measurements, pace buffered bodies with the real I/O accounting, and
separate process death from late response. Validate teardown on fresh
connections. Separate wrapper hang watchdog from join latency, settle
projected counters before asserting, wait for the actual new terminal,
and test jitter bounds without letting a randomized retry change phase.
Use async descendant joins, not a nested executor. Live transient
provider failures are recorded, never silently retried.

For process/serial/durability failures check load, isolate the family,
compare reproducibility, and compare unchanged source under the same
load if needed. Repeated or isolated failure is a defect. Never use
nextest retries or a wider assertion window as a fix.

Only infrastructure failures without an assessed failed row may retry
automatically. A later pass on the same tree does not qualify an earlier
failed row until the failure is triaged.

## 6. Review focus

Review layering, protocol reuse, fail-closed paid/credential behavior,
offline coverage, exact necessary live evidence and supported inventory.
Recovery is epoch/scope-bound; build ID is provenance only, changes use
explicit fork/rebind, and working obligations fail closed. Never commit
private data or unsanitized fixtures.

Use real adapters with synthetic TLS, exact official route/headers,
literal request shape, bounded stream termination and no effect on
refusal. Distinguish HTTP status versus in-band terminal and partial
output versus commit. For native attribution use independent byte/order/
checksum witnesses and distinguish continuation, follow-up and reopen;
self-verification and imported provenance are not oracles. Unified patch
fixtures compare exact bytes; incomplete hunks refuse before writes.

### 6.1 Identity, finalization and codec regressions

| Family | Evidence law |
| --- | --- |
| Credentials | A synthetic profile GET hydrates a provider UUID without a new login. Hydration/refresh/reopen preserve identity and fence stale writers; malformed, missing and conflicting evidence refuses. Concurrent managers cannot block the executor while reading or replacing shared credentials; account, installation and session identities stay distinct. |
| Finalization and codecs | Shutdown attempts remaining stages and exact release after an earlier dependency panic; fatal cleanup does not masquerade as a refused model command. Canonical codecs round-trip each closed typed capacity, store and tool failure, reject unknowns, and reopen the same result without preparation or dispatch. |
| Admission reserves | Both stores enforce exact ordinary, settlement and recovery bounds. Ordinary refusal is definite before effect admission; already dispatched work may settle in reserve. A refused terminal settlement needs recovery and can consume only its own reserve. Repeats are inert; under-limit refusal does not prevent deletion or reclaim. Test doctor and CLI from observable typed classes, not backend failure text. |
| Custody and deletion | Memory and SQLite run the same custody laws and seeded transition corpus. Only the exact prior holder/fence and independent evidence allow takeover; missing lock files alone prove nothing. A second face must refuse with the typed owner error and write nothing. Clean quit releases every held face. Withdrawal removes exact seeded fork state only; published forks keep their authority. Deleting a root cannot touch a child while the root is still owned. |
| Lines and carry | Line head and generation publish atomically; old heads refuse even with a live lease. Branch-scoped jobs transfer only to the succeeding head/owner, with terminals and numbers preserved. Only the current head records/folds exact job terminals; duplicate receipts are inert. Carry requires a valid quiescent source and target binding, never creates an empty intent runtime, and after an interruption converges to one successor or an unchanged/withdrawn intent. |
| Line conformance | Run one ordered corpus against memory and fully verified SQLite. A predecessor's commit, prune or second rebind refuses as `NotLineHead` without moving the head, even under a live lease. The driver self-fences after that refusal from commit or prune and makes no further store calls. An incorrect terminal fold refuses as `LineTerminalsNotFolded` without changing the head; same-store carry from a Working head refuses as `CarrySourceNotQuiescent`. Hosted carry refuses as `Ownership` under a lease-only holder and `NotQuiescent` for an unfinished turn. |
| Line SIGKILL cuts | Cut rebind at `fork-before-commit` / `fork-after-commit`, carry at `carry-before-commit` / `carry-after-commit`, and lease-only terminal recording at `record-terminals-before-commit` / `record-terminals-after-commit`. Fully verified reopen has one committing head: the generation-1 source with no target, or the generation-2 successor with the source fenced. The terminal record is wholly present or absent. |
| History retention | Reclaim preserves the exact retained ancestry, counters and typed receipt window; discarded checkpoints/receipts are `Pruned`, not corrupt. Cut-tests reopen either exact unpruned or exact pruned history. Working-head prune requires owner assent, retains the bounded terminal window and cannot run while a paid fold awaits its receipt. Child recovery consumes feed facts before deciding which retained head to open. |
| Prune SIGKILL cuts | Cut at `prune-after-enqueue`, `prune-before-commit` and `prune-after-commit`. Fully verified reopen must see the exact unpruned or pruned store, not an intermediate state. |
| GC and inspection | GC applies the feed before pruning, skips live/recovery/workflow authority and finishes eligible archived deletions. Pending workflows block GC and export until settled or withdrawn. Reopen must derive one compaction row even if the old projection was behind; read-only inspection uses the live recovery predicate without writing. |
| Compaction queue | Summary-specific evidence distinguishes a paid fold from ordinary turns. At a cut, an accepted item survives in the paused queue and a draft without durable admission does not. Resume may authorize a new workflow, not a second dispatch of an uncertain one. Endpoint loss preserves the exact item and a typed queue remedy; that fixture is not a claim about ordinary reopen. |

### 6.2 Lease admission regression evidence

Grant validity is checked on the store authority clock at the actual admission
boundary, strictly before expiry, not inferred from a heartbeat/response time.
Drive dispatch after delayed ACK, exact receipt recovery, stale renewal,
failed clock reads and lease expiry without a heartbeat. Refusal preserves the
recorded receipt and makes no prepared start. Tools and evaluators recheck
after waiting for a scheduler permit and before entering the executor; a
lease, cancellation or policy refusal authorizes no effect. A fake evaluator
entry witness checks the runtime callback contract, not placement inside each
interpreter; those placements are separately reviewed and exercised offline.

Public cancellation joins a pending compaction start or stream once and never
dispatches after the cancellation wins, even with a delayed store ACK.
A successful held fold retains accepted follow-up, prompt and steering records
in their specified order under both start and streaming schedules. Offline
prepared-start counters are not provider, billing or network evidence.

A root turn has no wall-clock ceiling (chapter 01 §3.3). Paused-clock tests
allow long ordinary turns, end a non-finishing composition at the operation
round cap after wrap-up, and restore the cap originally admitted without
a second wrap-up or a retroactive configuration change.

### 6.3 Tree folds, reopen and measurement

First intent fixes scope/input. Refused consequence restores acknowledged
view without reviving live ownership; acknowledged effect never repeats.
Accepted live steer produces no revision until applied. Replay and cold
reopen match incremental; use exact cursor or retained seed. Never let a
stale page undo retirement or mutate unrelated rows. Deleted folds refuse
live writes, rebuild from witnesses, not cached terminal inference.
Finalize consumes exactly the saved consequence from accepted boundary;
wrong caller/generation/terminal cannot mutate. Parent and child
propagation is projection-order independent. Test intent without effect.

Reload inspection and staged tests own no live creds, holder locks,
paid work or child recovery proof. Cleanup on signal/refusal and keep
busy remedy categorical (06 §6.1). Coverage is informational; use matching
real executables, not mocks to inflate subprocess coverage.

Reclaim compares independent reachability and pre/post SIGKILL ancestry,
objects, counters and queue. Admission is bounded by statement/VM work,
independent of store size: no scans, payload read, recursive walk or
aggregate. Renew then commit, at most one bounded pressure reclaim first.
Branch lifecycle reads don't materialize heads; idle/deleted/repeated close
must not clone/write unrelated work. Large store benches are opt-in.

### 6.4 Operator console and retained-runner evidence

Drive real sockets/WS for exact wire version, private principal/consent,
advisory lifecycle and handoff boundaries. Credentials/challenges stay
write-only; effect witness latches on real dispatch, not invalid paste.
Files/Changes no-follow and authority checks precede work; verify cursor/
revision/generation binding, exact bytes, honest omissions, guard release
and budgets. Config cuts prove old-or-new bytes, and response/sync loss
is not no-effect. Local defaults and remote Use now preserve provenance.

Real PTY serial and durability tests distinguish queued input, execution,
offsets, credits, pin, process identity, joined cleanup and acknowledged
loss. Never replay ambiguous input or signal remembered IDs. Verify
principal/residency even on receipt exhaustion. Retention exercises
current/previous codecs and exact original/receiver owners, no foreground
adoption or double capacity; actual daemon loss resolves receipts without
inventing death or resetting lifetime. Install owns restart, durability
owns publication SIGKILL, wall-clock discovery remains serial.

### 6.5 Opt-In MCP OAuth Interoperability

This is local zero-inference interoperability, never a gate or owner
credential qualification. Use pinned disposable authorization server/
browser and test-support builds, isolated homes and local gateways,
independent metadata/dispatch/effect witnesses and sanitized hashes.
An alternate state key needs a second explicit binary; absence is
blocked, not pass. Check split-origin issuer verification, failed
revocation pre-secret refusal, ignored callback extensions and refused
duplicate state independently of device preference. Keep no tokens/
URLs and tear down grants/state on failure too. Tooling runs only
offline parser/redaction checks, not Compose/browser.
