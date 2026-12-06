# The plakd product

plakd is the Plakous host server and operator/batch CLI. External clients
consume its wire protocol; the repository ships no application client.
This chapter governs what plakd stores, accepts, presents to models and
operators, and refuses.
Attached and detached loops live in `plakd-core`. The product supplies
configuration, credentials, session-record persistence, shell binding policy
and presentation through hosted ports. CLI inspection and hosted session
options use the same host-owned catalog and attachment eligibility rules;
admission and projection rebuild do not require a client.

Chapter 00 owns layering and persisted versions, chapter 01 the library,
chapter 03 the agent tree, chapter 04 security, and chapter 07 settings.
This chapter names only settings keys on which behavior depends, not
the key table. The [spec README](README.md) defines normative keywords.

## 1. Product shape

The installed `plakd` package has library and binary targets. The operator
CLI writes text or JSON; `plakd agent` writes only JSONL. Neither requires a
terminal. All faces use one runtime and store. Machine transports dispatch
before standard-stream locking. Bare `plakd` prints help and exits zero
without opening the home. Continue with `run --session`,
`agent --session` or wire operations. There is no resume verb,
`--resume`, `--host-resume`, `--import-resume`, `--reload-handoff` or
placement-only launch.

Version and global help identify the package and executable consistently;
the build label distinguishes release/debug and maintainer builds.
Build and feature labels are in `bin/plakd/src/build_identity.rs` and
`bin/plakd/src/product_doctor.rs`. See chapter 06 section 4 for feature support.
Worker sidecars resolve separately. MCP definitions alone enable no tools.
Read-only session show/log/export and carry export need no bound evaluator.
The product has no in-process terminal UI or clipboard capture.

See section 8.2 for account admission, including exact resume and portable import.

Executable identity is a truncated SHA-256 of the executable, not a package
version or checkout identity. A matching, same-user, regular install
manifest in the snapshot layout can supply it. Check device, inode, size and
mtime against the running executable; reject symlinks, blocking opens and
group/other-writable files or manifest directories. The fallback home cache
also checks ctime and is usable only in an existing owned private home,
through an owned mode-0600 regular file with the same safe-open requirements.
Only state-using commands write the bounded cache, atomically and only for
an image whose identity fields stayed fixed during hashing. Inspection never
creates the home or writes the cache. On a miss hash once per process with
bounded memory; unreadable identity is unavailable. The manifest and cache
are trusted private inputs, not signatures. Immutable maintainer snapshots
keep a running session on its executable and sidecars across replacement.
The package version in telemetry and protocols is unaffected.

### 1.1 The crate-set rule, from the product side

The dependency boundary is chapter 00's crate-set rule and chapter 06 section 3
(including its image normalization exception). `plakd` and `plakd-core`
use the facade for runtime work; neither calls providers directly, runs a
second inference loop, or rebuilds canonical history from displayed text.
The facade's `agent`, `application`, `construction`, and `sessions` modules
provide the runtime boundary; hosted runner and gateway integrations use
`plakous::runner` and `plakous::gateway`.

`crates/hosting/plakd-core/src/hosted/` owns the session loop, attachment
lifecycle and projections. The host also owns the workspace and agent tree,
presentation, roster and templates, prompt history and durable prompt queue.
`bin/plakd` composes that host with product defaults, credential and account
policy, product and telemetry stores, CLI, and wire handlers.
`plakd-wire-types` owns serialized vocabulary, not authority.

One hosted node actor owns an attachment, its intents, its feed projector
(section 2.6), and canonical release regardless of face. It runs workflows inline,
draining incoming intents while awaiting them. Idle control takes precedence over observation ticks, with urgent
control ahead of all queued work. Root and child roles use the same
driver with different ports (chapter 03 section 16). One drive owns each turn's
events and result. It selects the result, urgent wakes, events and ordinary
wakes in that order; after the result it applies already delivered events
before authoring settlement, subject to the root's urgent quit deadline.
The root port owns control, approvals, cancel settlement and result; the
child port folds its result and events into the shared observations.
Queue edits and intent writes share one revision CAS; only the projector
writes the views. Drive or owned-child retirement failure is terminal;
release the parent before returning and preserve release and drive errors.
Typed joins, not diagnostics, determine hosted worker success.

Release aborts and joins attachment tasks. Tree tasks retain separate
custody (chapter 03 sections 14, 16), including work owning a child's session or
runtime authority that runs until it returns. Release shuts down the
session's tree except when detaching a predecessor during rebind. Detached
trees survive until the host quits.

The attached host's idle loop, a running turn's drive loop and its workflows
take operator intents in one order and by one classification. (A session
blocked on recovery first gates the actions that need its reopen, and the
detached shell loop has its own handling.) Each pass takes one action: an
action a workflow deferred first, in arrival order, then the mailbox.
Interrupt is urgent: a running turn requests its cancel and a workflow
observes it at its next checkpoint.
Quit keeps its arrival order behind work already accepted, but preparation
never starts a turn ahead of it. Clear, compact, resume, fork, tool
invocation, attach retry and recover are idle-only: a running turn answers
them with an "available when idle" note. A workflow defers every intent but
Interrupt. Everything else is handled idle or with a turn running.

Turn outcomes and projection debt follow section 2.6; the host does not publish
terminal facts from its own memory.

Resolve defaults into a complete construction configuration. Exact resume
and revalidation use persisted binding and job budgets before compiling
descriptors; current configuration affects only new construction and
explicit rebind. Changing an account, model, effort, or behavior-bearing
option requires a confirmed rebind or fork at a quiescent checkpoint.
Views are rebuildable (section 2.6); logs and telemetry are not recovery authority.

A single route registry owns canonical identities, aliases and route policy.
The product supplies labels, recommendations, doctor probes and bundled
profiles (including the route-independent multi default). Route-owned
checks do not replace common storage and runtime checks. Catalog refresh
preserves presentation order and excludes the attached route.
A separate sealed construction port serves all lifecycle paths in production
and offline tests. Child binder registrations, including reopen artifacts,
belong to the parent's immutable construction scope. No global test
selector, fallback route or second runtime is used; lifecycle observations
are not authoritative. A test feature does not select a construction path or
change its durable operations.

See the crate boundary above and the external client boundary in section 5.

The product extension receives immutable session, phase, catalog and queue
facts, never a mutable session or canonical driver. It publishes bounded
observations. Usage follows the hosted projection; idle attached one-shot
still dispatches the extension but suppresses settings and overlay
observations; usage publishes first. Raw-config opening is idle-only.
A settings save returns only the durable root construction fact; the
hosted loop applies it. The product shell
in `bin/plakd/src/shell/` supplies configuration, catalog and publishing
ports; detach does not introduce a separate loop.

## 2. Homes and files

See chapter 01 section 8.4 for exact-build native attachment and job retention.
The candidate alone becomes the native peer. Only promoted jobs carry across
planned replacement; the source ends unpromoted work, keeps its own
allocations and exposes only fixed retention controls.
Reinstall or downgrade does not promote an old drainer; finish, consume or
disown its jobs on a compatible build. Connection-bound services and
terminals rebuild or close under their own rules.

### 2.1 The plakd home

`PLAK_HOME`, or `HOME` when using the default `$HOME/.plak`, MUST be
absolute. Resolve the CLI launch directory and relative arguments once at
the edge. Below it, select workspace and project context only from explicit
workspace paths; never consult or change process cwd. Use the same project
discovery for all contexts (chapter 07 section 1). The host has no implicit launch
workspace: options use admitted recents and explicit probes. Omit invalid
implicit recents with a path-free diagnostic; explicit creation returns the
typed refusal. Process starts, per-account request budgets, MCP pools
(keyed by server, definition digest and workspace), and custody identity
are home-wide. Job roots, registries, counts, stops and release are scoped
to the owning session.

The home separates configuration, secrets, caches, host sockets, and
runner state from the durable `state/<key>/` cohort (section 2.5).
That directory contains `runtime.sqlite3`, the merged `product.sqlite3`,
and per-session logs, jobs and maintenance ownership inventories. Only the
current key opens as authority. Concurrent first launches need no lock:
home and state directory creation is idempotent, and each SQLite store
initializes inside its own transaction. See `bin/plakd/src/home/` for the
product layout, section 4.6 for the control socket and section 2.5 for
legacy reference cleanup.

On a runner machine, `<home>/runner/` is private and distinct from the host's
`<home>/host/runner/`. Only the host uses the latter's exact-build daemons;
stdio runner connect never selects them. Close an existing runner home
to 0700 and refuse startup if its owner floor is unreadable. See
`bin/plakd/src/commands/runner/home.rs` for runner layout and modes.

See chapter 07 section 1 for project overlay and template precedence.

State-using starts check every home ancestor and reject symlinks and
non-directories except the platform's approved system links. An existing
nonempty home must be owned by the effective uid and mode 0700. Writers
refuse rather than repair it, naming the path and `chmod 700 <path>`;
doctor reports the same as an error. Read-only inspection reports the
problem and remedy too. Set 0700 on creation or on an owned empty
directory, never on an existing nonempty home. Create `secrets/` at 0700.
Subscription
OAuth state is outside the home, unlike MCP OAuth (section 2.3); the tree's
workspaces belong to the launch checkout (chapter 03).

### 2.2 The databases

Plakous owns runtime history, checkpoints, feed and recovery in
`runtime.sqlite3`. The merged `product.sqlite3` owns session/tree intents
and external effects, not runtime recovery. Custody and branch ownership
are distinct. There is no transaction across the cohort: project forward,
retry the exact command or withdraw a workflow as section 2.6 permits.
The product commits prepared tree batches, queue and submissions together
before dispatch under custody and revision fences. Refusal commits neither.
Withdrawals atomically remove the intent and record its remedy.

Session and tree writers share one lazy writable connection per product
file in the composition root, not a thread-local or path-keyed cache.
It serializes whole operations, including atomic successor publication.
Verify file identity each time and reopen on replacement; failed opens
are retryable. The separate admission probe is a short-lived maintenance
open before normal use. Compare persisted intents; reads and omitted
retry bodies cannot affect later writes.

**Storage pressure.** Check user-available space on the home volume or
nearest existing ancestor, not the workspace. Sample at attach/rebind,
turn end, child wake and prompt echo/preflight (shared), never by idle
volume polling. Unreadable warns; healthy clears; the probe reserves
nothing. Before refresh, compaction, prompt start, inference or reset,
low space refuses root start with `StoreRefusal::LowSpace` and spawn with
`storage_low` (chapter 03 section 10.1). Return only unqueued drafts, pause
queued work and recheck on retry. Check a child wake before compaction
or receipt preparation. Refusal backs off without consuming mail,
preparing a receipt or suppressing the wake. Existing work continues. The model gets no paths or
instruction to delete or retry. Warnings and refusals stay live; volume
chrome reads "storage warning - plakd doctor" or "storage low - new turns
refused". Continuation outranks volume, and refusal outranks logical fill.
Space values are in bin/plakd/src/storage_space.rs.

Every five seconds read the open backend's fill relative to ordinary
admission, not the cap. Warn once per upward threshold until it falls
below. Session facts carry fill from the first threshold, in process only;
republish changes or disappearance. Idle chrome reports "session store
<n>% full - plakd session gc --all". Name the store, root and child limits
and GC/delete/legacy-only remedies in that order (chapter 03 section 10.1).

Actual capacity refusal preserves the typed cause and exact pending
mutation. Retry bounded writes every five seconds without a total outage
deadline, yielding without store locks, until authoritative commit or
operator cancellation/shutdown. Only committed writes install queue state
or clear a store pause; new paid work waits on all affected colocated
stores, retrying the retained or a minimal authoritative write. Never
change command identities or replay effects to repair views. Sample the
live storage notice every five seconds independently of blocked writers
and coalesce it per attachment until the state changes. It identifies
volume, space, retained work and retry; location never enters history,
export or session log. Interrupted writes keep queue identities and the
loop available, not a generic host failure. Cancel
or quit leaves recovery-required if recording fails, never fabricates
completion or takes over a live owner. Interrupt is per root product
handle; runtime and tree writes use their attachment shutdown or owning
child's cancellation, not a global probe. Quit releases despite debt.

Compress CLI cleanup/release and entry reopen/recovery causes without
losing stage, types, distinct causes, remedies or nonstring values. A
repeated leaf becomes [same cause]; a later clause with a colliding label
stays uncompressed. Compression never changes exit class.

**Transcript.** The view merges feed rows with anchored operator and
import intents. On row/byte overflow delete the oldest down to seven
eighths of both bounds, with one leading truncation mark; rebuild trims
identically. Attachment takes a separately bounded contiguous newest
suffix with original keys. Orphaned nested activity is ungrouped; the
window deletes no state and a bad snapshot gives the typed refusal.
The projector inserts keyed rows, replaces a call at its old key or
trims, touching changed keys only except on rebuild. Only the projector
writes views. Session deletion cascades them. Historical projection
diagnostics are content-free log events, never notices or rows; they may
repeat without acknowledgment or deduplication. They do not interrupt
grouping, authorize replay or change history, encoding or state key.
Recovery updates the one canonical call row even if the result follows
a provisional terminal.

Intent and tree-authority commits use full durability; projection-only
commits may defer sync. A later full WAL commit syncs earlier frames.
Power loss can leave projection behind the feed, not lose it out of
order with an intent; process loss keeps commits. Failed projection
retains no memory changes. Read only ancestry metadata and ancestor
submissions; read own intents after the page. Revision admission
precedes new view field decoding (section 2.5). Read-only display does
not change the cursor. A stale head with refused catch-up fails with the
actual projection reason; a current head may open. Repair a deterministic
projection failure rather than retrying it. Call tombstones
survive truncation until settlement. Section 2.6 owns projection.
Telemetry is disposable (section 7.1); a mismatched schema refuses
before WAL setup and older files do not replace its remedy.

**Operator-terminal pins.** Terminal authority is process-local, not
job, line, history or store authority. The home-local runner daemon, not
the host process, owns local PTYs. Open only at a recorded node of a
resident session; take a hold without opening an agent. Live, reserved
and unresolved pins retain residency and block reclamation of related
paths, even across principals. Only confirmed close of one's own
terminals precedes ordinary release. Ambiguous close is unknown.
Enforce per-session, principal and host quotas; an identical lookup does
not spend a new attempt. Rolling quota exhaustion is proven-no-effect
`terminal_backpressure` and preserves consent. Round `retry_after_ms` up to
the remaining window. Other backpressure may report unknown timing.
Compact completed receipts into fences; saturation refuses only new
opens in that namespace, never inventory, bind or agent work.

On first bind/replacement require complete host/key inventory before
reclaiming; mirror surviving pins and close old namespaces without
adopting their inputs. Same-instance renewal preserves authority on
the current revision, including receipt-only namespaces. Reserve quota
before runner namespace creation/renewal. Serialize per runner and
principal, not globally. Exhausted/closed namespaces refuse their own
operations, not otherwise complete inventory or agent binding. A failed
inventory refuses admission and excludes paths at, above or below known
pins until proved cleanup or authenticated loss acknowledgment; it does
not exclude unrelated workspaces.

A runner restart leaves old known pins lost, not dead. Authenticated
acknowledgment can remove a pin after instance change, a sufficiently
long continuously observed unbound interval, or proved removal from
home configuration. Rebind resets the interval even between samples.
Malformed config, unsafe pairing or transient disconnect does not prove
removal; implicit local cannot be removed. A later same-instance live
inventory restores all holds before admission. Loss of both inventories
leaves escaped processes explicitly unlocalized, with no global fence
or death claim. The operator owns their cleanup.

A runner reclaim lease excludes terminal creation in either order
through actual VCS/removal; disconnect releases it. Local or standalone
removal uses that lease or the stopped daemon's startup lock, without
starting it. Check pins before deletion's archive fence. Stop/handoff
ends admission and controllers and joins reachable cleanup concurrently
under a deadline; surviving pins stay at the runner, with loss explicit.
SIGKILL relies on expiry and next-bind reconciliation. Controllers use
authenticated principal, connection and generation. Disconnect or
replacement cancels the controller; reattach cannot replay unknown input.
Wire behavior is in section 4.4; exact limits and
registry formats are in `bin/plakd/src/terminal_registry/` and the host
terminal console.

### 2.3 Credentials

See chapter 04 sections 3.1-3.2 for credential paths and safe opens. A relative
`XDG_STATE_HOME` refuses, not resolves against cwd. Gateway
`state_root`, if supplied, must equal the resolved XDG root byte for byte,
without canonicalization; dry-run and serve refuse before locking or creating
state. API keys are home-scoped; the gateway cannot redirect their shelf.
The Claude client installation identity uses the same hardened subscription
metadata owner, is created under a lock and survives logout and account
changes. Unsafe or malformed identity refuses rather than rotating it.

**MCP server logins.** `plakd mcp login <id>` stores the OAuth login of one
`[mcp_servers.<id>]` table with `auth = "oauth"` at
`secrets/mcp-oauth/<id>/credential.json` in the home, through the same Plakous
private store, refresh claims and quarantine as subscriptions (chapter 04 section 3).
It is a home secret, shared by every build that uses the home and versioned
so that a build never uses or silently replaces another build's newer record.
A login belongs to its server id and is used only while the server's canonical
URI, issuer and client id still match; `plakd mcp list` and `show` report each
OAuth server as logged in (with the access token's remaining lifetime and the
granted scope), not logged in, refreshing, quarantined or bound to another
server, without contacting it.

Chapter 04 section 3.1 owns environment precedence, invalid-variable refusal
and the prohibition on writes masked by a variable. Only the gateway
resolves provider credentials (section 4.7), including for children and
standalone runs. It uses its own environment for key operations; the CLI
reads key input locally and transmits it, and the bridge cannot forward
mutations. The host names and refuses ambient provider key variables. Unavailable
gateway is a typed refusal, not local credential fallback. OpenRouter
allowance is read in the gateway; other API-key allowances are unobserved.
Admin output contains no provider key. Secret list prints names, never
values.

Direct API sessions select `openai`, `anthropic`, or `xai-api`. The last name
resolves the existing `xai` key slot and `XAI_API_KEY`; bare `xai` is
refused as ambiguous, with a repair naming `grok` and `xai-api`. These accounts never fall back to a subscription.
Each request revalidates its exact key generation. Replacing the key changes
the durable target identity; an old session cannot silently replay under it.

`openai-compat` is also a direct API session route. It binds an explicit
model literal on the configured Chat endpoint without discovery, requests no
reasoning effort, and uses Pi's direct tools. Its optional bearer is held by
the gateway under the exact configured URL (chapters 04 and 07).

One route-owned enrollment table supplies presentation, coding selection,
composition, the Ready catalog and admission. Before attach, check the
new binding's exact account and model; a plausible ID proves no membership. Refusal names the model, account, catalog and
listing command. OpenRouter uses authenticated discovery and refuses IDs
not in that catalog. Compatible Chat uses the configured literal and
declared envelope; other accounts
without enrollment refuse. Unenrolled native Codex live rows are
observational, not executable. Reviewed rows live in
`crates/hosting/plakd-core/src/hosted/platform/` and provider route code
(chapter 01 section 6.3).

**Native model snapshots.** Attach presentation and model pickers read the
last authenticated snapshot; they do not refresh it on demand. With gateway
custody, the host reads its own cache and checks the exact account, Ready
status and current compatibility consent through the gateway (section 4.7). A new
or reopened Codex root with no usable snapshot can attach to its stored
view, but Prompt refuses with a remedy to run `plakd models <account>` with
the same Plak home and gateway. This is a local snapshot read, not an offline
runtime open: attaching a dormant root still performs its existing live
provider resolution, credential and model admission, including gateway status
reads. Those checks do not populate or refresh the host's snapshot.

Direct API catalogs fetch the provider's list at the exact origin with the
same key as inference, using the exchange observer and a sensitive
header, without a request body. Cache by full account and non-secret key
fingerprint. Private, atomic cache writes and no-follow reads admit only
validated rows; a future timestamp is not fresh. Failure uses the last
valid cache or the reviewed table and backs off subsequent fetches; it
does not hide a later inference outage. Catalog paths, TTLs and route
values are in `crates/hosting/plakd-core/src/hosted/platform/`.

CLI parse, template load and rebind validate the reviewed rows offline;
construction re-admits before inference against the authenticated list.
Live facts can narrow effort, input and output limits; attempted expansion
is needs-review everywhere. Unknown ids get nearby suggestions; unusable or
retired rows and invalid effort get their reason or admitted ladder.
Effort is explicit; a supported `none` is not omission. An advertised
effort is usable on the wire. Chapter 01 section 6.3 owns model family rules,
window measurement and provider-specific limits.

The working input window is the published price threshold when applicable,
else the full input window; `[api] full_window` selects full for new
sessions. Both are input tokens, not request bytes. The semantic evidence
binds reviewed model facts, output limit, tool mode and the chosen window.
A price threshold or unbound hosted-feature change alone does not break
exact reopen. Reopen keeps the stored window and refuses before compiling
when bound facts differ or current capacity no longer covers it; the
remedy is rebind or a new session. Empty admitted-fact bytes do not
rewrite the preexisting xAI binding evidence.

`models <API-account>` names its live/cache/bundled source, shows status
and admitted limits, efforts and compositions or refusal reason, and
never runs inference or checks credit. Refresh a stale list; show the
fallback when offline. The route chooses Responses for OpenAI/xAI and
Messages for Anthropic. API routes use their vertical's pack/base, not
its OAuth costume. One shared admission decision serves parse, templates,
new construction, rebind/fork, child admission, models and doctor.
`plakous-default` resolves only after model selection. For reviewed
CodeModeOnly OpenAI rows it selects native PTC and permits explicit direct;
other API rows refuse native PTC rather than substituting.

Model-facing tool definitions are frozen construction data: exact reopen keeps
the session's presented pack while fresh and explicitly rebound sessions get
current definitions (chapter 01 section 5). This does not freeze old executor code;
current executors must accept that presentation's inputs. Other changes to an
API route's binding, such as its base instruction, tool mode or composition
decision, carry no versioned profile id and still require a runtime format epoch
cut: sessions stay under the previous state key (section 2.5) and reach the new build
through export and import. Without that cutover, exact revalidation refuses;
frozen tool data never masks a changed non-tool binding.

Use the admitted working/full input window and model output bound. Where
xAI supplies a shared context without an output limit, reserve the reviewed
response ceiling capped at half the context; the remaining context bounds
full input and the lower price threshold bounds working input. Reject an
oversized sum or output reserve. The first request's conservative byte
bound is not an attested token capacity (chapter 01 section 6.3).

The API target and account are persisted together and checked on reopening,
rebind, child admission and workflow submission. API roots and children
use the same driver, session store and topology owner as the other accounts.
plakd and Plakous implement no harness planning mode. Vendor plan tools record
model-owned intentions; they do not change session roles or tool authority.

### 2.4 Session logs

Each session's append-only events JSONL is a content-bearing narrative,
not telemetry or resume authority. `session log --json` passes it through.
Log compaction placeholder effects separately from replacement of a
canonical tool result and clipping of a raw result; replacement adds no
operator note. Terminal usage joins by authoritative turn id even on
lease-free catch-up. Log wildcard MCP omissions as well as publishing
their live settings notices. Exact record names, fields and local
resource samples live in the hosted `session_log` module.

Abandonment records its claim, cause and operation ids. A loss before
durable request/effect preparation is `nothing_started`: no pending
work ran and the admitted prompt is not retried. Loss inside a prepared
native or local composition cell is `running_tool`/`process_lost`,
including nested work, which never reruns. In-place recovery
logs its trigger and outcome, including takeover. Follow chapter 01 section 5.5
for closure: a loss before any new preparation is not replayed, even for
a displayed but unprepared call or a nested cell. Do not claim that no
effect evidence survived merely because no canonical result entered
history. A committed tool round before the next request remains in
history but the turn is abandoned; a text-only round gets a neutral
notice. Live processes and promoted jobs can leave an unknown outcome.
Never rerun work or invent a final answer. These narrative claims are
not new durable terminal kinds.

Sequence allocation and append share an exclusive advisory log lock.
Catch up peer appends before writing or flushing; never reuse a sequence
and refuse a truncated attached log. Compute the derived count index under
lock and publish it after unlocking.
Validate cached length and last sequence on each read; late writes or
obsolete indexes only cost a rebuild.

### 2.5 Versioned state

Bare `status` adds store headroom without changing the credential table.
`status --json` reports only local store headroom and does not contact the
gateway. Neither probes nor periodic host advice scan retained rows. Section 2.2 owns interactive fill; the shell's
periodic diagnostic uses the cap (`bin/plakd/src/runtime_headroom.rs`).

Backup pins one read-only snapshot of both databases or retries/refuses.
Use one budget without a source write lock. Snapshot readers can block
shutdown WAL truncation, not invalidate durable WAL. Fall back to a
passive checkpoint; unreclaimed WAL is not failure. Release snapshots before validation;
durable intermediate states still need recovery. Include only databases,
not logs, jobs, runner state, telemetry or credentials. Stage private
self-contained copies outside home/source, including alias checks;
verify admitted schemas and SQLite quick checks, sync and publish with
no overwrite. Manifest records key, lengths and SHA-256. Restore both
offline with matching build and no old sidecars.

Native key `r28.e39.p40` derives from runtime schema, last format cut and
product generation. A holder-claim format change requires a state-key
bump: different formats must never share holder files (chapter 01
section 5.1). Chapter 00 owns version rules and chapter 01 section 5.2
the epoch-38 boundary. Section 4.4.1 owns per-kind account selection.

Product user_version advances one additive SQL step at a time from
pinned source to exact validated destination shape/fingerprint. Use
deterministic backfill from own rows; previous-revision writes must
remain correct (no app-maintained mirror). Default means old behavior.
Authority, lineage, history or binding changes need offline generation
cut. New stores run steps from frozen base; next cut removes them.
Reads never upgrade: an older in-range revision refuses with "upgrade
pending"; a revision outside the range refuses before opening writers or
claiming runtime. Standalone checks range, leaving pending/corruption to
ordinary open; embedded refusal keeps its typed error and terminal record.
Do not ship the first actual
revision until no pre-framework build can use the key.

Only the destination host may revise, after the source drains and releases
ownership, under the state lock and exclusive standalone fence. Verify the
source revision and fingerprint read-only, then take an exclusive SQLite
transaction with bounded reader retry. Before any step create a synced
VACUUM INTO copy, product.pre-revision-<source>.sqlite3, beside the store.
Busy state or failed copy refuses before any step. Commit all pending
steps and user_version together. Crash before commit leaves source;
after commit never repeats. Runtime bootstrap/admission copies are
also synced and validated before publish. Preserve first copy across
retry, replace at most one retry slot and refuse its sidecars
(`crates/plakous/src/sessions/store/sqlite/bootstrap.rs`).
After any commit fix forward; point stable service link at a supporting
build before restart (sections 4.5 and 4.6). Copies are manual stopped
disaster recovery only; restoring one store does not reverse others
and loses later writes. Startup removes abandoned staging, not
published/rehearsal copies. Doctor lists retained copies for manual
cleanup. Encoding-neutral reversal of runtime admission alone drops
its triggers, indexes and counter in one stopped transaction without
losing later runtime writes;
not a codec bootstrap or cohort rollback. Older builds still require
key/encoding and revision compatibility.

Foreign-key ID/prefix/log maps to incompatible-build, not missing or
native authority. Never replace ambiguity, corruption or refusal with
foreign lookup. First stateful use reports non-current/flat files
without migration/prune, subject to cut gate. Best-effort counts/sizes
are non-gating. Doctor inventories unowned copies for inspection, not
removal; unsafe/unreadable evidence may be incomplete. Copy layout
determines Git/jj even after colocation. Wrong schema at current path
refuses naming file; move nothing. Projection debt refuses startup
only when head is stale and catch-up fails; report actual cause, not
recovery-required. A current head opens with ordinary debt guards.
Incompatible evaluator bytes/path/contract name the actual session
in export/import remedy; the library stays product-neutral.

Tree release requires explicit --force (else no change, exit 2).
Absent/released is no-op; known live local custody refuses typed exit
7. A dead local owner needs ordinary takeover, not break-glass.
For remote or unverifiable holder, warn with recorded identity and
release retaining holder/fence. Next attach advances fence; stale
writes refuse (chapter 03 section 14). Abort retirement only under
stopped exclusive admission and custody, with known prior status and
no committed runtime archive/delete.

Legacy prune never selects current key, its jobs or live tree.
Confirm explicit ordered inventory (nonterminal requires --yes),
including safe same-user paths and sizes. Refuse links, unknown
schemas, unreadable databases, nonlocal/busy/unprovable holders and
lock errors. Hold BEGIN IMMEDIATE on the current product through cleanup
with a bounded busy timeout (bin/plakd/src/home/state.rs:980); idle
WAL connections and runtime leases can
coexist. An existing current file must be represented by a locked
connection; a symlink or unreadable file refuses. Only absence allows
empty membership. Read physical ownership in locked inventory, not
runtime authority or guessed refs. Legacy schemas 9 and 10 derive
child outputs from submitted intents; portable export has no tree rows.
Release all inspection
locks before confirmation, explicitly for duplicated holder files.
Rebuild under fresh locks; any delta names component only and
requires new confirmation. Hold legacy locks through artifact/DB
removal, release before final sidecars; disable last-close cleanup
on lock-only writable probes even on refusal. Disappearance is safe,
but do not touch replacement sidecars. Older flat DBs follow same
checks. Sidecars beside a listed DB are not separate rows; standalone
sidecars are ordinary entries.

Protect current and carried IDs across workspaces, including shared
refs. Canonicalize from nearest existing ancestor; unresolved launch
taints only possible aliases. Select deleted current trees only by
tombstone; persist carried-source ownership before deleting state.
Ignore non-UUID tombstones; unreadable UUID is not empty. Prove all
retained ownership remains covered before removing anything.
Retain unknown, unadopted, unreachable, dirty, linked, unregistered
or jj artifacts. Check untracked and matching ignored members; only
exact mint-owned regular metadata with verified bodies is exempt,
not prefix or partial directory. Never force Git final removal.
Retain missing/moved launches unless explicitly forgetting ENOENT
with existing immediate parent. Forget only inventory (never repo
artifacts), never shared or potentially unmounted ownership. Count
only after removal. Unrelated retained inventory does not block forgetting.
Report removals, retention and forgotten ownership
separately without content. Keep needed ownership/DB sidecars/holders
for retained groups, remove independent safe groups; partial success
including none exits zero. Remove orphan references only by separate
explicit flag, from owned nonlinked non-group/other-writable parent
and safe same-user regular file. Fence current/carried IDs; import
commits record before reference. Never remove config, credentials,
logs, carry documents or current state.

Promoted spool is current-key per-runtime-session authority (chapter
01 section 8.5). Count/delete only admitted job layouts. Retention
prefers consumed files, then stale unconsumed, never evicts when
remaining files alone cannot fit. Reap stale data at root open
and on session deletion. Code owns exact age/quota. History may
export output paths, never files or their read admission.

#### 2.5.1 Carry-forward

The cut from `r28.e39.p39.t11` to `r28.e39.p40` uses stopped-store image
transfer, not portable session import. The source stays intact and vacant.
`plakd store stage-cut` verifies a stopped, synced backup against
its manifest, admitted source build, and the final source contents while
holding the writer and custody fences. The source build must match the
store-cut source pin and the source state key. Staging accepts
one canonical release or maintainer deployment manifest in a private owned
directory. A maintainer directory is named by its snapshot ID. Staging
verifies the plakd image digest and any manifest binary ID; the deployment
manifest requires the binary ID. Vacant leases and custody do not settle
submitted work, pending effects or a handed-off continuation; staging refuses
those until the predecessor settles them and a fresh stopped backup is taken.
The one held-child exception carries an original, folded recovery-required
attempt with the legacy runner job-read create refusal, no live or recorded
turn, and no locator, line, child binding, retirement or pending workspace
effect. The sealed runtime must prove either absence at the deterministic
spawn identity or an accepted, never-started genesis there. A retained genesis
must be unleased and unarchived, without other branches, dependents or work;
its complete feed may contain only creation and lease releases at that
genesis. A tombstone is not admission evidence. Transfer the evidence
unchanged and do not treat the genesis as executable. Candidate recovery
retires it without constructing or replaying a session. All other settlement
checks still apply. A quiescent head owned only by a closed child with a
successful exact predecessor close receipt can retain undelivered job
outcomes as history. That head cannot reopen; an executable head still
requires recorded terminal job outcomes.
It carries the sealed runtime image
byte for byte, verifies exact runtime admission on disposable copies, and
transforms schema-bound product and tree rows into a new, private product
instance. It copies verified retained job outputs, event logs and deleted
artifact inventories, but not live job registrations or derived log indexes.
For a runner-free home, staging records remote placement as deferred after
validating the saved workspace scope. It grants no runner authority. A home
with configured runners must have a matching pairing for retained placement.
Staging refuses unrecognized entries in the source key. Copied logs, job
outputs and ownership inventories confer no execution authority. A staged
or manually copied candidate is not native authority. Activation requires
exclusive source and destination ownership, equivalence evidence and Linux
atomic exchange. Stage outside native state on the same filesystem as the
home and state keys. Before publishing intent or candidate, promotion
probes exchange support. With both writer fences held, `plakd store promote-cut`
verifies the approved transfer digest and rechecks the stopped source.
It puts the candidate under its native key without enabling startup, then
atomically exchanges the predecessor key directory with a regular-file
refusal stub. The original directory stays intact in private rollback
custody. There is no two-rename fallback. Native startup requires both the
stub and a synced promotion receipt. A durable intent and the two namespace
entries give status and safe retry after interruption; status does not
advance publication. Before the exchange, explicit abort leaves the
predecessor directory untouched, moves any unexchanged candidate out of
native state and receipts the decision. After promotion, confirmed retirement
deletes only the retained predecessor and receipts that decision. The stub
and journal continue to authorize native startup; rollback is closed as
soon as retirement is recorded.

Explicit rollback uses the inverse exchange and verifies the restored source
post-lock-probe image's digest: SQLite lock inspection may leave sidecars
before sealing. The candidate remains fenced and is not silently deleted.
Once the candidate has been admitted to a writable open, or its image has
changed, rollback refuses unless the operator explicitly discards candidate
authority. Owned, empty SQLite WAL and SHM sidecars alone are not a change.
Rollback compares the stopped candidate's runtime commit receipts and feed
history to the transfer and refuses divergence even with discard. Fix
forward after dispatch. The runtime comparison cannot prove that an
external VCS, runner or workspace effect did not run; do not discard if
one may have run. A discard is not reverse migration. Rollback records
that decision and the verified source digest
in a synced receipt. Use the source build only after rollback completes.
Do not run predecessor maintenance after promotion.

Ordinary startup reports `offline_cut_required` for an untransferred
predecessor and `offline_cut_not_activated` for a staged but inactive
candidate. Mutating cut commands refuse unsupported platforms, and promotion
refuses unavailable filesystem exchange, as `offline_cut_atomic_exchange_unavailable`.

See section 8.2 for exact account admission, including unknown and mismatched
bindings, named API credentials and unbound shells.

Installed-build probes belong to the host product. Reload reports
state key, accepted export versions and workspace config verdict.
Reopen and carry-capacity inspection are bounded and create no session
or inference. A changed key points to offline migration without
probing history; timeout does not trigger a second probe. Host restart
follows section 4.6, not client authority.

Outside the image cut, portable export is the sole cross-build carrier.
Write v14; read v14 and v13 only. A format change bumps the version,
retaining the previous reader for one bump. Both versions require a
closed kind; only `portable_session` imports, not reserved `host_upgrade`.
This is neutral conversation, not canonical bytes, digests, checkpoints
or native database migration. Version 14 alone admits the exact
Codex Ultrafast selection. Notice remedies are optional, closed and
typed: refuse unknown codes, fields, accounts or invalid target IDs.
Do not infer a remedy from text or shell fragments; preserve the text.

Export records source ID/key, verified or unavailable producer identity,
workspace, saved runner, profile, title, binding, history and named
state. Runner identity and display name come from its record (local
is explicit). Profile comes from the tree epoch or frozen virtual-root
profile; never current config. Missing required profile is integrity
failure. Both versions require valid runner/profile fields; refusal
names the version, field and JSON path. Do not accept empty, long or
whitespace runner identities or invalid/duplicate profile templates.
A remote placement requires its exact saved paired ID and fresh
canonical-workspace validation before any destination record, runtime
or intent. An alias change cannot retarget it or fall back to local.
Carry dedup is runner/workspace-scoped, includes archived rows and has
no directory limit. A standalone remote import needs exclusive home
runner custody and keeps its executor through the command. A running host
refuses before bind (import_through_running_host, exit 2); use the attached
host or stop it. Local import starts no daemon.

Import validates the document's workspace project, never overlaying
the home, before successor creation. Post-commit failure names the
existing successor and exact resume remedy. Export writes one private
file, using the private carry directory by default; publication is
atomic and never overwrites. A directory sync failure after publish
warns. A current cursor needs no writable open. Otherwise catch up
lease-free before inspecting export; writes are derived views only.
Both versions seed validated named state with history, atomically;
older formats are refused without changing their stores.
The document grammar is in `bin/plakd/src/carry/document.rs`.

Neutral history keeps replay account/model, ordered semantic groups,
messages, actor/origin, presentation subjects and content blocks.
The format's exact fields and closed vocabularies are owned by
`bin/plakd/src/carry/`. Preserve distinct tool owners, correlations and
caller lineage. URI media sources require HTTPS with a host on both
export and import; byte/data sources round trip without a blob store or
a network fetch. Replay is explicitly scoped; derive its digest and
never accept it as imported authority.

Carry preserves model-visible content, roles, grouping, correlations,
image bytes, summarized counts and read-only subjects. The facade
validates neutral content and creates a genesis in the destination
configuration (chapter 01 section 5.10). Freeze destination tools and
MCP placement, not source contracts or authority; keep the selected
composition. An external replay account/model is declared, not
authenticated. Ordinary import strips all provider-opaque replay,
including reasoning, compaction ciphertext and opaque result parts,
retaining only portable text and semantic fallback. Retention needs
identical account/model plus offline dialect validation; equality alone
is insufficient. Import never runs historical tools, children or workflows.

Bound raw document before parsing and neutral history before decoding.
Share message/group and cumulative block/result budgets across the
document, with per-content bounds. Validate UUIDs and all canonical
invariants at construction. Unknown fields/tags/versions, invalid
content or excess size refuse before seeding. Export neither excerpts
history to fit nor dispatches inference. Exact budgets and fields live
in `bin/plakd/src/carry/history/` and its document module.

Destination usage, continuation and prompt caches start empty. First
prompt preflight measures the seed. Schedule compaction for an
over-window seed or an unmeasured seed at the trigger, without an old
usage anchor. Use single-paid-dispatch and offline fallback; if the
protected history cannot fit, refuse capacity rather than dropping
arbitrary prose (chapter 01 section 10). Reload reports message count
and estimated tokens, and that the first request rebuilds the prompt cache.
The estimate is not billing or admission. Before carrying, import warns on
stderr using the actual seed route and reported/admitted windows; over-window
history refuses the first prompt unless compacted. Unknown capacity skips
the comparison, not import. Inspect carry with a temporary private export
that is deleted after a bounded probe. The probe may resolve credentials
and catalog, but it does not compile a tool plan, start MCP, create a
runtime or dispatch inference.

Normalize, redact and bound transcript independently (section 2.6).
Import writes rows as anchor-zero lane-one intents in the product
record transaction; creation derives no rows, and projection/rebuild
keeps the imported rows ordered before the new feed. Carry prompt
history and queued text, paused, with no submissions or queued images.
Reference-only child, candidate, workspace and workflow facts authorize
no execution. Pending work lists only unresolved facts, including a
closed child's unresolved workspace; settled work uses a separate count,
not a synthetic obligation. Named state is the explicit exception to
not carrying runtime/effect, usage or telemetry state. Compacted-away
content cannot return. The source and its workspaces stay unchanged.

After lease-free projection, export refuses a missing runtime, missing
submission/workflow fact, live or sealing child, unreadable tree, Working
head, stale record or background job without durable terminal evidence.
Finished, closed, recovery-required and interrupted children are inert.
Resume/prompt the source to deliver outstanding process notices; release
alone is not terminal evidence. A refusal writes no more than views.

Import creates and reports a new product ID, runtime genesis, source
provenance and resume remedy. It makes its own virtual tree and line;
tree walks stop at carry provenance. A same-store binding repair or
persisted orchestration carry instead advances the source line in its
create transaction, preserving job rows and notices. It holds the
source lease from read through create, so open/lease-only or unfinished
work refuses. The old head becomes read-only; write the successor
intent before create and settle it after loss (section 2.6). Working
reopen of the old head follows the successor.

A fork/rebind starts another line, keeps settled job numbers and
notices and refuses running jobs before durable work. A profile
switch advances the same line and transfers running processes and
all job rows at publication (section 4.4). Duplicate import names
the existing successor. List, show and opening notice identify its
source; publication deduplicates the anchored notice and drops it
when its anchor is no longer provable. Ordinary import leaves the file.

Versions 13 and 14 have no separate archive or restart checkpoint.
Legacy reference files are only deletion/pruning inventory, never
import authority or a resumable/searchable archive.

Destination inspection (version --reopen-probe, or session check-reopen
for host restart) reports opens, binding_changed, refused or unknown.
Check exact head and construction without authority, recovery or child
attach. Compile the tree detached and use frozen MCP data without starting
servers. Unsettled work, unfrozen MCP or refresh need can yield unknown.
Write no state and renew no credential. The verdict is restart evidence,
not permission for execution or replay.

**Offline portable migration outside the generation-40 image cut.** Settle
selected roots, children, submitted work and jobs; stop all source writers.
Use the retained source build and sidecars. List each local workspace's
roots (opt in to archived ones); export there. Record a paired root's full
ID on the source machine before stop and export there without contacting
its runner. Prefixes remain
workspace-scoped. Prepare destination configuration and pairings. Import
with both hosts stopped; verify successor ids and reconnect. Retain source
state and exports until verified.

Imports are fresh lines, not owner transfer. They carry no live jobs,
held children, topology, seals, candidates, effect/call journals, workspace
authority, title overrides, queued images or ordinary provider replay.
Export may update views only. Independent imports name existing duplicates
and never archive, redirect, write or merge into the source. After
interruption inventory the destination and import what is missing; to abort,
restart the source and use its matching runner links. This abort rule does
not apply to a promoted image cut.

Startup and rehearsal refuse a legacy ownership receipt that is still
prepared/committed or acknowledged with abandonment. Read phase and
abandonment only, without acting on receipt authority; inspect with the
original builds.

##### Settled child traces

`session trace` atomically writes one private UTF-8 JSON file without
overwrite or excerpting. Use the child show/log address grammar, with
full ids usable across workspaces. The default destination is the home's
private `traces/` directory. `session traces --settled --json` lists current
roots' eligible children across workspaces, including archived roots,
ordered by settlement time then child address, with an inclusive lower
time filter. Listing reads metadata, not conversation. A listed revision
can become ineligible before capture. Skip ambiguous roots or ineligible
heads without dropping other entries; distinguish read failures and
ordinary ineligibility. Admit stores before JSON: absent stores are okay
without saved roots, not proof of an empty inventory with saved roots.
Unreadable stores, revision/schema or integrity refusals, and output
failures fail the command. File limits and exact grammar are in
`bin/plakd/src/commands/session/trace.rs`.

Both operations use separate read-only snapshots of the merged
product/tree and runtime stores. Neither catches up projectors, takes a
lease or starts or
contacts a host, runner or provider. Capture requires the selected child
to have a stopped attempt with a settlement time and an exact, retained
quiescent checkpoint with durable terminal evidence for its jobs. Pending,
Running, Paused, Sealing, recovery-required, retiring or collected children,
and children with pending input or recovery, are ineligible. Parent and
sibling work and delivery of the selected child's result to its parent do
not block capture. Capture rechecks the selected child, attempt, exact head
and runtime session revision after reading; unrelated tree advances do not
invalidate it. Retry if the selected facts moved.

The same-user archive operator can run
`plakd session trace-receipt record <child_id> --attempt <attempt_id> --head <head> --revision <revision> --sha256 <digest> --archive <id>`
after verifying the checksum of the durably published remote artifact.
The address and three identity options come from the captured document's
`source`. The digest is lowercase hexadecimal SHA-256 of the archived bytes
(for example, the gzip artifact); the opaque archive ID is the local receipt
ID. The command refuses unless the child still satisfies the settled trace
read contract and matches all supplied identity fields. It binds the read to
the current tree rows while publishing the receipt, without taking tree or
runtime ownership. Re-recording the same attestation for a still-current
revision succeeds; a conflicting attestation never replaces it. This command
does not read or contact the archive, start work, or expose a wire request.

The independent research format is `{"format":"plak-child-trace","version":1}`,
not a carry document and never importable. In v1:

The closed v1 shape is in `bin/plakd/src/commands/session/trace/v1.json`
and `bin/plakd/src/carry/history/trace-v1-blocks.json`. Archive identity
is home-scoped: state key, runtime session and revision, with exact
branch/checkpoint and attempt, not just the child ordinal. Capture records
checkpoint model and route, selected effort (not a per-request ledger),
attempt settlement and retained mail in message order. The result digest
hashes the displayed redacted submitted text, not its source.

Preserve committed neutral history, tool calls and all retained result
parts; use the fixed v1 vocabulary independently of future carry versions.
Keep raw argument strings unless redaction changes a structured value.
Redact authorization/cookie fields and URI credentials. Preserve inline
media and HTTPS references without fetching. Arbitrary-text redaction is
best effort; inline media is not scanned. Keep
reasoning visibility, text, opaque fallback and compaction summaries/counts,
not provider replay, native binding or replay account/model.
Name unavailable material; canonical messages have no individual time and
a trace is private conversation data, not a full timeline or authority.

Compatible optional additions do not change v1's existing meanings. A carry
version bump does not change the trace version. Publication is not a
retirement receipt (chapter 03 section 6.7).

#### 2.5.2 Session lifecycle: rename, archive, delete

Rename sets or clears a home-local title override, not generated title,
binding or history. A label has 1-128 Unicode scalars and at most 512 UTF-8
bytes, with some non-whitespace and no controls; never trim or truncate.
Rename also works while busy or archived. Use full IDs for rename/archive; delete also accepts
workspace prefixes. Route through live host; offline requires proved
absence, not refusal/uncertainty. Archive confirms or requires --yes,
is reversible, and filters before limits without runtime archival.
Allow metadata, inspection and guarded deletion only; no open, drain,
recovery or continuation. Archived root attach reads saved history;
child is unknown and Stop acknowledges stopped with runner_pending false
without opening a runtime. Per-session GC needs unarchive; all skips
archived. Repeating archive state is no-op. Check archive and create/queue
identity together without loading history, payloads or views. Submission
rechecks them in its write. Reuse only exact-revision collections or
reconcile in the write.

Archive refuses busy root, live child/job, continuation/loss hold,
queue/submission or unknown activity. Hold resident slot, release idle
owner, hold/renew nonexecuting root/finished-child leases through
inspection and metadata commit. Verify holds immediately before commit and
refuse a lost hold; recheck durable work in the write.
Offline cannot fence unbound reservations; live host serializes them.
Unarchive starts no work and a no-op unarchive releases no resident actor.
Release only the actual target actor, not
an unrelated successor keyed by same slot. Delete refuses busy
resident and releases idle. Use irreversible archive fence for delete.
Host can find interrupted creation by immutable operation; offline
unbound or unresolved carry refuses. Local directory filtering uses
canonical path; remote uses pinned runner and exact saved bytes.
Filters precede limits; carry dedup includes archived outside limits.

Failed root open may serve saved facts/transcript with live-only
not-ready, detached, not-busy warning. Historical running rows are not
live evidence. Ownership/routing/stopping still refuse; child gets
actual error. During startup show saved first page without opening or
failing slot. Retry attach through same slot unless start scan owns it.
After startup retry held links off connection and send moved on
success. Only non-retrying failures set attention; Stop clears it
and withdraws continuation. Saved mode refuses execution, resume
or rebind, not queueing them.

Delete one session, requiring terminal confirmation or --yes. Preflight
tree/dependencies before confirmation and recheck after. Archive/delete
cannot refuse logical capacity, but physical fullness may require
space (chapter 01 section 5.2). Archive root first to detect live
lease before anything is deleted. Refuse live children (including
interrupted and nonquiescent finished heads), recovery-required
children, and dependencies that rebind/clear from it or share its
runtime line; portable carries do not block. Name affected identities.
Only --abandon-children exempts recovery-required members of its own
tree. Archive their published locators first; live lease refuses.
Record recovery_abandoned in one tree CAS, including unpublished
locators, then close without recovery/runtime/VCS replay or new
capacity. This marker survives retry without flag. Never abandon
a fork source by deleting its successor.

A nonterminal durable root or finished-child job refuses before
archive unless --abandon-jobs. Check one stale locator forward and
recheck in archive transaction. Name visible process IDs and reconcile/
stop or explicit-abandon remedy. Unknown labels do not block explicit
abandon, which reports surviving jobs, never invented terminal.
Interrupted delete after archive still needs explicit abandon-jobs;
GC does not infer consent. The same policy applies to unpair across
all rooted and child placements; explicit abandonment only removes
the host pin, not runner allowlist. A JSONL stop for one visible pN
does not interrupt the turn; ambiguous IDs stop neither.

After root fence, archive/delete owned finished children and delete
root at exact archived revisions. Remove each owned jobs directory
after fence and before its runtime deletion. Drop only inspected
owned tree rows, not a fork source. Preserve private physical
ownership inventory as a tombstone before dropping the last rows;
partial deletion keeps it ineligible until session absent. Legacy
prune may reclaim the safely owned artifacts, never dirty/unadopted.
Remove imported reference, then product record and its rows under
revision CAS. Already archived resumes at archived head; absent
runtime is not error. Identity bindings survive; rerun to finish
cleanup, not replay creation.

#### 2.5.3 Reclaiming history

`session gc` prunes superseded checkpoints through the facade without
changing conversation, resume, forks or export (chapter 01 section 4).
Logical capacity never refuses it; a physically full disk may need
space first. `--all` covers the home, not just this workspace; unnamed
child runtime sessions prune on their own turns only. Skip open,
Working and superseded branches with the typed reason and remedy.
Project to tail before using the head. An unadmitted workflow can still
name that checkpoint: skip it until open/recover settles or withdraws it.

Runtime archival occurs only as part of product deletion. `gc --all`
first finishes interrupted deletes by the ordinary path (section 2.5.2), or
deletes an unreferenced archived runtime session at its archived revision.
Report refused deletes and product rows with missing runtime as skips;
the latter require explicit delete retry. Then drain the durable object
queue in bounded crash-safe transactions until empty. Automatic prune and
ordinary delete only enqueue; exact reclaimed totals come from this drain.
Skips do not fail GC. Report the binding bound with store path and root
and child thresholds, and the five largest per-session reachable object
totals. Those totals overlap where objects are shared. Retention
inspection pages without pinning a read mark across the walk.
GC touches only its state key; report other keys held by living processes,
using their kernel locks rather than stale lock text.

### 2.6 Intents, views, and the projector

Plakous alone decides what ran (chapter 01 section 5.11). The session
projection stores intents and feed-derived views; no row is both.
Write immutable intents before dispatch under the deduplicated command,
workflow or create identity (or a product-local ID). A result does not
mutate intent. Only the projector writes views; deleting views and cursor
permits rebuild. Intent writes and queue edits
share the record CAS. No delivery, terminal, drain or workflow journal
duplicates the feed. Product and tree join after tail projection only:
the tree retains batches named by the still-pending root command IDs
and withdraws others unread (section 4.2).

Creation intent owns ID, workspace, title, lineage and construction.
Branch facts and their requests create fork/rebind successors. The
record's node is written once. Fork gets its own tree; switch keeps
its node; rebind uses its frozen tree selection, including a fresh
py-sdk root. Only a shared node walks predecessor topology. Freeze
root profile at genesis for rowless trees; use persisted epochs when
rows exist. A carry uses the source profile if it resolves, otherwise
the bound default. Freeze root tools once at first runtime create for the
exact template tuple, including each MCP server's one placement. Copy
them to successors without rewriting. The runner copy is display
only. Lifecycle flags and labels are revision-fenced and excluded from
runtime saves. The immutable construction locator is set once, not the
applied head. An existing view wins even if its head is absent; without
views use the construction locator to find genesis.

Read first_prompt from the first user row; never store it separately.
Write queue revisions, prompt shelf, submissions, workflow requests,
notices and attention receipts as intents. Use the published request's
selection for a successor, otherwise creation selection. A workflow
binds exact source, selection/reason and operation ID. Decode a rowless
switch's frozen roster under its bound digest. The runtime owns admitted
unsettled work; only its settlement or derived clear creation completes
it. A discarded binding
remains permanent. The last root view records command, outcome, exact
plain prompt when known and whether later history committed; successors
inherit it. Count root acceptance, distinct prepared/result call IDs
and each compacted settlement once. Retention rebuild restarts counters;
normal successor seeding inherits them. Directory attention uses the
matching terminal commit time; pause anchors must match, quota is
branch-local and clears on new root acceptance.

Join pause causes by request identity and anchor; newest wins. The
process-local drain is not a stored flag. Hosts write anchored pause
and suppression when no feed fact supplies them. Idle interrupt,
failed/discarded wake, wake cancellation/capacity stop and root quota
failure suppress a wake. A later accepted user prompt or the exact
recorded loss/handoff continuation clears suppression only without an
intervening suppression intent. Record ordered interrupt and continuation
intents at the applied cursor even without tree rows. Closed cause and
decision vocabularies refuse unknown fields (chapter 03 section 14.1).
If a write fails, retain live suppression
and retry the intent before a wake. A transient read refusal backs off;
shutdown or scheduled-compaction failure instead parks the wake with
its transcript row. Attach transient storage classification only
at read/preflight, not generic error conversion. Commit keyed wake
preflight/discard intent before idle. Open/wake reads joined pause and
suppression, not session columns or a parked-compaction mirror.

**Write-ahead carries.** Save stable successor creation ID, source and
carry intent before runtime create. Bind the locator and clear the
intent together after create. Never create empty under a carry ID.
A working open creates an ordinary unbound reservation once; a read
without locator refuses. Startup settles workspace carries, and every
open settles its own first. Hold the source branch; a live or unexpired
lease leaves intent pending with a retry time and no mutation. Release
the settlement hold on every exit.

1. If creation published, verify its genesis is the source line's
   successor or a fresh line with exact source provenance, then bind
   and project. A mismatched create is an integrity refusal.
2. If unpublished and source still heads its line, release the hold
   and retry from a fresh export with the same identities. A new owner
   leaves it pending.
3. If source moved, ended, was deleted or archived, recheck publication
   and delete only a still-unpublished reservation with one notice.
   Retain the identity, and open the source if it remains.

A delete refuses unresolved carry. Working faces resolve the successor
or source left by settlement; inspection reads exactly its requested
record. Opening a superseded source follows the successor only on the
runtime's not-line-head verdict and announces the redirect.

Queue visibility and locks join raw intent and command facts; never
persist that join. Acceptance consumes the exact revision. Rejection
unlocks it; edit creates a new drainable revision. Only an unresolved
submission locks an item. Decisions use the join; writes use raw state.
Only the projector selects the head, even before capacity repair.
Permanently bind submission ID to kind, exact bytes, time, revision and
target. Verify stored bytes on first load per connection; reread only
unverified images among keys in the snapshot. Invalidate verification
on write or rollback, external or schema change, discard and deletion.
Never cache uncommitted bytes.

After root or steer acknowledgment, wait boundedly for projection. A
short or refused join creates live debt, not queue flags or a resend.
Allow one async join even when tools are parked. Refresh on projection
or submissions changing, retry refusal once after 250 ms, and discard
an in-flight result against changed submissions. Send-now refreshes
first. Empty pages check pending intents for retention, not notice
bodies. Clear caught-up debt before settling the turn. Debt blocks
automatic delivery and different send-now, not ordinary queue edits
or direct steer; only that item stays locked. Notify a deferred
send-now once per debt episode. On stale edit refuse and republish.
After reopen, project and show the restored paused queue before
resuming the exact command. Steer never changes turn or becomes root.
Root/send-now use the submission itself, not a separate receipt.
In-place recovery releases then projects to tail and opens the projected
head, never adopting a stale head or writing a separate terminal.
When debt allows admission, read only root count from committed
cursor/state. No cursor keeps the held count; invalid or missing state
at a cursor refuses before CAS. This read loads no other views, advances
no cursor, settles no debt and retains revision checks. Debt stays live,
never persisted or a recovery fence.

Quit/release writes no handoff or locator-only record. For busy quit
or controller loss without planned handoff, one-shot or job keeper,
start stopping promoted root jobs before cancel settles; join the
result before terminal recording and release. Bound the final pass;
terminal, tree/product and lease-free passes share a one-second quit deadline.
Escalated quit cuts the pre-release pass early without a keeper,
including an attached one-shot, then stops non-root work and releases.
The hosted quit driver owns the split
(`crates/hosting/plakd-core/src/hosted/runtime/host_loop/release.rs:6`). Release despite
projection timeout. A release receipt (even failure with a released
locator) requires one bounded, lease-free pass on a published record
to apply final release, abandonment and job facts; never start it after
the quit deadline. Timeout leaves debt, not a new exit outcome; typed
refusal is cleanup failure but never masks canonical release failure.
One-shot fails on required projection refusal. New usage goes to logs only.

List/show/doctor/usage/delete checks read without writing. A release
bit is not lease proof. Rehearsal projects in memory; export and GC
project lease-free. Open, fork, rebind, switch, clear, compact and
queue decisions require fresh projection. The exact workflow source
must match the attachment, not an idle record copy behind terminal
debt. Capacity terminals come from the same feed. Switch tracks
bounded source release without saving source, binding or workflow
completion. Switching back waits up to five seconds, then projects and
opens its head. An
unsettled release refuses and stays tracked. Failure or panic leaves
ordinary runtime reopen. Host exit joins releases under one deadline.

Rebind commits immutable intent first. The source cursor transaction
joins the branch fact and publishes binding, notices and imported
intents together. Seed exact target views at the branch unless
retention, intent-only compact pause or seed refusal needs rebuild;
never overwrite an existing cursor, inherit source clear joins or
take later source work. Derive successor ID and create operation
deterministically from workflow ID (the encoding is
crates/hosting/plakd-core/src/hosted/sessions/projector/intents.rs:111);
use branch commit time. Copy prompt history at publication. Keep the
successor binding during partial ancestor pages. Live fork and rebind
project the target before loading its snapshot. Fork progress uses applied
sequence and observed tail. Plain forks inherit plan authority through
fork edges; rebind uses its own. Replay never rewinds a projected target.
A refused page publishes nothing; a recorded fork survives target
refusal without moving source or replaying. Reopen successor explicitly.
A deleted target with a retained identity settles without resurrection.

Clear reserves an empty successor and stable identities before create,
copying no conversation or notices. Target projection joins creation,
and source recomputes it each commit or read-only before withdrawal.
Rebuild does not create. A same-cursor writer cannot erase settlement.
Empty pages write only a missing or changed join. Withdraw only after
proving no runtime, removing request, exact notice and empty view-less
reservation together. An absent reservation is fine; a nonempty or
projected one refuses. Keep all identity claims.

**Row provenance.** Each persisted field has exactly one source: a feed
record, a bounded checkpoint read, an intent join or a host-authored notice.
Specifically: (a) feed including commit stamp, (b) bounded checkpoint
read, (c) intent join, or (d) anchored host notice in the product lane.
A live-only field is absent from persistence and every rebuild.
Root/child share canonical order and assembly for prose, image chips,
visible reasoning, mail and calls; adapters own ordering, lineage,
process subjects, compaction identity and stamps. Hidden reasoning adds
no display boundary. Streamed partial output and thinking elapsed
time are live only. Interrupted output restores only its marker.
Assistant text and visible reasoning follow committed history, keyed at
the round's completed provider decision before its calls. User text
comes from committed prompt history; time comes only from the exact
accepted submission, through same-runtime fork/rebind ancestry but
not clear/import. Steering rows come from application, never acceptance;
they have no timestamp without an exact identity join.

Tools take identity, lineage, exposed name and subject from operation
facts (or committed call block before preparation); absent subjects use
the same redacted bounded argument formatter. Canonical name, detail,
failure and wait timeout/result fields come from the committed call and
result. Kind derives from canonical name. State follows the newest
operation or closing terminal; dispatch and exit commit stamps supply
elapsed and waited time. A cell's settled subject counts retained
distinct child effect rows, partial if retention lost any; never count
droppable frames. A provider-hosted call has no local operation; its
committed same-item result settles it and it counts once. Process jobs
take identity, outcome and timing from operation facts, exit status
from terminal and subject from redacted starting arguments.

Compaction uses the runtime workflow identity derived from operation
and exact source, for in-turn and out-of-turn work; the live row uses
the projector's call ID and settles in place, never from a random ID
or another row. Workflow admission/settlement provide timestamps,
state, typed failure and outcome; Compacted supplies token and pass
figures, not live measurements. A lasting capacity warning requires an
anchored host notice. Retries are host notices, not feed commits.
Milestones use durable tree attempts, questions and adoption receipts;
adoption counts files from its receipt and conflict paths from the
tool boundary. Workflow settlement owns compact notices, command
rejection owns queue notices, and other product notices use intents.

A turn notice joins terminal claim, cause, round completion and steer
clause with the canonical terminal at that checkpoint. Completed
recovery uses live completion wording. Abandonment supersedes pending
recovery when included in the terminal or proved by a later closing
history note with no terminal and no remaining open work. Key it once
at its first report; a later note or changed pause cannot duplicate it.
Its log is at least once (section 4.2). Requested cancellation or a
cancelled turn named by accepted Cancel shows interrupted instead of
recovery, including abandonment closure. Error rendering classifies only
the typed model kind; missing/unframed kinds show raw text. Import alone
can contain auto-continue; the header is a record intent, not a stored
row. Bounds consider anchored product and runtime rows in key order;
only projection trims, dropping product rows older than the kept floor.

Redact and bound on write and every read, including restore/export/
publication. This is a fixed point for this build. New bounds apply
to older rows on read without schema change, rebuild or write; recorded
size changes only on rewrite.

The pure projector sees ordered feed facts, intent snapshot and
bounded read-only facade checkpoints, not clock, config, environment
or live events (chapter 01 sections 5.11 and 12). Read page before
intents; skip applied facts. A missing required read refuses the page.
Projection and view deletion begin an immediate write transaction,
never upgrade a read snapshot. Commit changed views and cursor by CAS;
retry busy/moved cursor without publishing uncommitted data. Sibling
facts only advance the cursor unless branching here. Inherit notices
strictly below branch. The same projector handles feed notifications,
open, recovery, export, GC and in-memory rehearsal. Project through a
live TurnResult or acknowledgement's feed sequence before reporting
the outcome. Tree projection stays inline. One coalescing attachment
task keeps committed views across pages and reloads after refusal,
cursor move or replacement; blocking work stays off async workers.
Emit only newly settled/changed calls except one retained reconcile
after task or subscription change. Prune call bookkeeping at turn
end; never reset views/counters then. Only clear-related identities
need the clear join. Streaming does not wait on projection.

Tail acknowledgment returns deliveries, root count, wake suppression
and applied checkpoint/watermark, not transcript or notice bodies.
Bound acknowledgment, terminal and release waits at 400 ms or the
shared quit deadline. Lost task fails waiters immediately. Ask for a
final pass before stopping it. Terminal publication takes bounded
committed views/counters from the task and patches or snapshots after
a gap; reread only queue/locator guards. Reopen projects inline.
Refusal logs typed debt and changes nothing before the record exists.
Capacity/output-limit warnings each have one authoritative row and
name the prepared output limit when known. Refresh before idle.

Drive wakes from events/results, intents and tree/job/readiness
publishers. Arm deadlines only for pending output, progress or notices;
flush earlier at response boundaries. Do not poll unchanged child or
quiescent durable rows. Reconcile tree notices only for changed or
unsettled revisions. Retry refused projection/unwritten notices with a
one-shot wake; Usage watch, cancel and quit have their own bounds.
Between turns follow feed notifications, and reuse a quiescent tree's
bound identity.

**Rebuild from empty.** With complete feed/checkpoints, rebuild equals
incremental, including sealed reasoning. Recurse through source lineage
and notices strictly before branch, then branch and target facts.
Import starts from transcript intent. If a checkpoint pruned, try
entry identity at head; missing means earlier-output-not-retained.
Within the Working-head recency window, lagging reads project exactly
(chapter 01 section 4).
A behind-retention rebuild seeds only its branch's current head and
bounded tail, adds leading truncation and restarts counters from the
floor. Suppress row replay through the seed sequence, not bookkeeping,
counts or unapplied usage. Retained activity cannot precede or evict
the seeded tail. Retained branch facts recover the oldest
surviving ancestry. Without creation, only the runtime identity derived
from the create operation proves creation (also for clear). Keep
anchored notices. Reconcile older fact-less intents as below.

**Ordering product rows against runtime rows.** The immutable RowKey
is anchor, lane, ordinal. Runtime uses deriving sequence, runtime
lane and row order; replacing a call keeps that key. Notices use the
applied cursor, product lane and store counter. Imports use anchor
zero in input order and occupy the same space before precommit notices.
A notice follows what its author could see, before later facts, even
on rebuild. Keys, not call IDs, distinguish committed rows through
export/import; live updates can match runtime or provisional calls,
never committed product rows, even for reused child mail IDs.
Truncated calls leave tombstones until turn end; late result cannot
restore or recount them.

The shared presentation schema 3 keeps original keys and a
scope-local revision. Header and truncation sentinel use (0, runtime, 0)
and (0, runtime, 1) without changing storage. Provisional keys start at
anchor 2^63, are attachment-local and never persist. Semantic tool identity retains
expansion/detail/timing across replacement. A no-duration provisional
thinking row streams; the canonical row is sealed and retires its
clock. Resync preserves remaining clocks and stream indices.
A pending notice keeps its provisional identity through reload,
sorts after committed rows, and deduplicates by durable intent ID.
Publish a replacement as one delete/upsert patch; an earlier baseline
shows provisional only. Failed intent reads keep the view and log
deferral. Debug asserts strict retained ordering and pending placement;
release rekeys a misplaced pending notice. Skipped headings and blank
thinking claim no key.

Apply atomic ordered disjoint bounded patches only to exact scope and
baseline with an advancing revision; refusal keeps the baseline and
requests resync. Revisions are not durable cursors or JSONL v1.
Keep one root and at most one agent baseline per face. Use snapshots
on attach/switch/clear/overflow/repair; settlement patches can be empty.
One reducer stages provisional assistant/reasoning appends, tool
changes and replay deletions; no patch per delta. Flush at relevant
boundaries using the same state for root and scoped observation. Scoped
appends are not JSONL v1 events. Gap repair and resync use the retained
live baseline, not a stale session snapshot.
Compose same-scope patches only without crossing an append; merge
appends without changing location or boundary. Only scoped publisher
owns keyed frames. SteeringApplied alone does not prove commit. Steer
applies at next prepared request, after prior and before later model output.
Root repair does not pay
agent debt; replacing agent scope retires its patches/gap. Refresh
does not cancel root work. Clients own folds, rendering and selection.

An invalid keyed view asserts in debug; release publishes a sorted,
deduplicated, bounded repair and one content-free warning and anchored
notice per cause and scope, retained until clear or retirement. A
refusing face keeps its last good view, asks once for resync and
retains its own anchored note. Neither edits storage. Exact fields,
bounds and repair ordinals are owned by host-protocol and hosted
presentation code.

**Exactly-once submission.**

1. Persist exact command bytes or the workflow request before submit;
   the acknowledgment watermark is not its outcome.
2. After crash, project to tail under the new lease before sending.
   A present fact settles first. Otherwise an immutable anchor below
   retained feed consumes silently, including a clear reservation;
   never fabricate a fact, counter, notice or successor deletion.
   For a newer unresolved command retry only exact bytes/identity
   on next drain or send-now and use its recorded result, not another
   execution. Steer cannot change target. Withdraw host-wake with
   its item and unread batch; never resubmit it. Withdraw a workflow
   with one named retry notice, never resubmit. Recompute scheduled
   and capacity compact on explicit resume.
3. After tail projection, accepted Duplicate with no acceptance and
   a nonzero retained floor consumes regardless of ack watermark;
   with a full feed it is an integrity refusal. Reclaimed also
   consumes. These atomically remove the item with one result-lost
   notice and no new runtime row/counter.
4. A recorded refusal settles from the feed. Do not author a second
   compaction outcome notice; only parked/prompt-sent decisions
   add one. A definite unrecorded command refusal removes submission,
   not item. A definite synchronous no-commit workflow refusal
   (including compaction Unavailable) requires a tail pass proving
   no fact, then removes only that request and marks its permanent binding
   discarded under CAS. Even identical replay refuses. No notice is written.
   A live fork with unresolved work refuses without withdrawing it.
   Manual compaction shows its outcome.
   Crash before removal takes step 2. OutcomeUnknown stays pending.
   Paid compaction is not resent after admission; only runtime
   closes it.

A new root, steer or workflow requires the cursor at the last observed
tail except for the bounded after-ack join rules above. Apply debt
first; if refused keep observation and quit available and report the
store's cause without demanding exact reopen.

## 3. The command line

### 3.1 Grammar

`runner connect --stdio --binary` selects a safe installed immutable
image by its exact executable digest prefix, before home or daemon setup.
It searches admitted installer snapshots only. Verify the safe manifest
and actual hash, refusing absence or mismatch with an install remedy;
no fallback, download, link or config rewrite, daemon/job adoption or
version relaxation. For matching
safe cohorts, prefer newest snapshot directory and break ties by path.
Exec that image's ordinary stdio command with the caller environment
and streams, excluding the selector. Its exact triple, pairing and bind
still apply. The selector adds no retention endpoint or cross-build
exception. The installer layout and digest grammar are owned by
`bin/plakd/src/build_identity.rs` and the runner connect command.

Hidden machine forms `version --reload-probe` and `version --export-version`
report respectively a JSON reload verdict for the current workspace and the
integer export version. The probe contains `state_key`, `export_versions`, and
`config_error` (null for valid configuration); it makes no session or state
admission and never reads another build's stores.

`bin/plakd/src/cli/` owns the closed grammar, help aliases, value sets
and flags. The product renders parse failures itself. Bare invocation
and explicit help print static help, not a prompt or resume operation.
Session commands use sections 2.5-2.6, faces use section 4, and account verbs use section 8.
Usage's account and session filters conflict. Backup distinguishes
busy from source/destination failure (section 2.5).

Runner operations follow chapter 01 section 8.4, chapter 04 section 2.9 and chapter 07
section 3.7. On the runner machine, stdio connects to the exact daemon or starts
its detached process in its own process group with cleared environment
(PATH, HOME, PLAK_HOME) and separate build-local stderr log
(bin/plakd/src/commands/runner.rs:511). Serve accepts only absolute
parent-free paths under admitted roots or copies, outside the home.
Home-local startup needs no `runner.toml`, never recreates a deleted home,
and binds only its own host ID within that protocol version.
`runner serve --local` exits after 300 s idle or upon socket removal or
replacement; it reconciles before sessions open.
Pairing requires known build identity and proves bind over the selected
transport before saving the pin. SSH pairing installs consent over strict
SSH. For edge, the runner operator grants consent with
`runner allow <host-id> --edge-key <public-key>` and starts the outbound
`runner connect --edge` uplink on the runner. An authenticated bind starts
the exact local daemon on demand, using the same startup path as
`--stdio`. Pairing, inspection and qualification require a free host
leg rather than displacing an existing host link. Qualification also
requires an already running daemon; it does not start one.
The host's `runner pair <name>` verifies the configured runner public
key and saves it with machine identity and carrier in the private pairing
record. Changing transport or endpoint pin requires explicit re-pair.
`runner edge-key generate <file> [--replace]` writes an endpoint key pair
and prints only its public key. `runner edge-key public <file>` prints
the public key of an existing pair. Generation exclusively creates a
private regular file with mode 0600; only explicit replacement may
atomically replace an existing safe file. Neither verb follows links
or emits private key bytes.
Remote inspection shows only its host's lines
without job bodies; local inspection counts held/orphaned jobs or
reports no runner. Unpair removes only the pairing and refuses live
durable jobs, including children of other roots. Runner secrets stay
on that runner; set reads only a hidden prompt. Placement is explicit.
MCP setup and OAuth follow chapter 07 section 3.5 and sections 2.3 and
8.3. Add requires --replace for an existing ID. Test uses the real bind
path and an isolated pool, reports omitted tools and enabled resources,
stops the server, and exits nonzero with the cause on refusal. Prompt
inspection lists arguments or prints a sanitized flattened invocation
without a model. Remove retains login state. Login refuses non-OAuth
servers and unions --scope with the replaced grant. Logout revokes where
offered; otherwise or with --local it retires locally and warns that
the remote grant may remain. Failed revocation retires nothing and
names --local.

Unpair inspects root records and child trees whose saved placement can
involve that runner; an unreadable unrelated session is not a job refusal.
Once any tree has a cross-runner child, the host must not run a build older
than cross-runner placement support until all such trees are closed or retired
 (section 4.6, chapter 03 section 14).

Session show runs read-only before state admission, backend/telemetry
setup and optional diagnostics. Fold the runtime feed in memory without
lease, lock or work. Distinguish missing locator, observed live local
owner, unknown remote owner and recovery required. PID liveness is a
hint, not proof; a recycled PID reads as live. The exact labels are in
`bin/plakd/src/commands/session/recovery.rs:108`. Unavailable inspection
is not absence. Retain recovery phase and
payload-free operation/action identities. Count an existing log without
writing its index; unreadable or busy log does not suppress recovery
inspection. Follow bounded rebind lineage; locate children in tree nodes,
read their exact heads through the in-memory tree projector and distinguish
missing tree storage/identity, attempt status and durable work. A quiescent
checkpoint is not retirement evidence. Product/tree and runtime reads
and holder liveness are separately observed, not a cross-store atomic
snapshot. An adoption's target snapshot is not a Git commit authored on
the user's branch.

Show and log resolve full IDs or unique workspace prefixes of at least
four characters, using the same read-only inspection snapshot. An exact
`.cN` suffix selects only that persisted child; canonical decimal has
no leading zeroes. Only show, log and trace accept child addresses.
An unknown node or bad locator refuses without runtime open or mutation.

Child log pages committed canonical history through the projected
head, without falling back to root JSONL or synthetic child events.
A Working head supplies an uncounted header showing that uncommitted
items are absent; JSONL history_snapshot carries head, status,
recovery_phase and note. Items show identity, kind, display text and tool
counts, not replay or payloads. Only exact segment provenance gives a
compaction pass and count. The two compaction forms are rendered by
`crates/plakous/src/sessions/read.rs:92`. Apply kind filter
before tail; JSON emits these same rows as JSONL. Child reads precede
state admission, telemetry and diagnostics.

Parsing effort does not admit it. Codex offers low through max
intersected with the row ladder and withholds orchestration-only ultra,
even as a default, without dropping the row. An explicit ultra bind
refuses. Composition follows section 6.5. Only OpenRouter
accepts a protocol override; resolve `auto` to Chat at parse time.
An incompatible API pack's non-tool binding changes need the declared
format cut in section 2.3, not an in-place exact reopen.

There is no `plakd auth`, no `plakd config path`, no `plakd telemetry views`, and
no `plakd update`. `auth` is not a hidden alias: it parses as an unknown
command. `config show` prints `config_path=` as its first line, and
`telemetry status --views` appends the recommended read-only SQL views. `models`
is not gated by a build feature.
`config edit` splits `VISUAL`, then `EDITOR`, into a program and quoted/escaped
arguments and appends the config path as one argument. It never invokes a shell
or expands variables, substitutions or operators; malformed quoting refuses
before config creation. Without an explicit editor it uses `vi` only at a terminal.
`models openrouter` reads the authenticated catalog using the product API-key
source and prints one exact model identifier per line in catalog order. It
makes one bounded catalog GET, no endpoint or inference calls, and does not
claim that listed models are admitted or qualified. OAuth account listings
retain their compatibility gate and capability columns.

`plakd models <account>` checks offline credential usability before asking for
profile acceptance. Missing, revoked, quarantined and unsupported credentials
fail without a consent prompt or catalog request; a refresh-required credential
may proceed through acceptance and refresh.

Contract-drift rows retain provider visibility: hidden rows do not become picker
choices. Listed refused rows show their exact unavailable reason in the picker
and an `unavailable=<reason>` column in `plakd models`. `plakd run --model <id>`
and continuation refuse a drifted row with Auth-class exit 3 and that reason
before checking effort or composition, with the newer-build remedy rather than
a re-login hint.

`plakd version --state-key` remains a machine inspection form.
The hidden install-time machine form `plakd version --write-binary-manifest <dir>`
writes binary identity metadata without creating product state (section 1).

`fork`, `compact`, and `compatibility` compile only under the `maintainer`
feature and are absent from an ordinary build (chapter 06 section 4.1). They are not
hidden product verbs. `plakd fork <session>` forks on the session's exact
binding; there is no maintainer verb that rebinds a session.

Maintainer rehearsal applies the runtime recovery predicate and product
projector to each exact root and child head, without any lease, state
writes, credentials or inference. Inspect the branch feed in memory
rather than stop markers or receipts. Without views, use open's
construction binding, head selection and retention rebuild. Report
closure, lag and valid views (bounds, one terminal row, no accepted
and pending submission), never content. Lag reports projects:<n> and
passes; invalid views or a refused
head fails. Unrelated product commands do not gate inspection.

For child recovery inspection, only an active turn on a running child
classifies as busy. Same-key
`--wait-idle` retries that classification against fresh backups within
its bound; integrity/config refusal still fails immediately. Name
only child ID and step class; a timeout retains this progress and
reports inspection timeout, not staging failure. An unadmitted workflow
remains an intent, not special compaction recovery.

`plakd version --carry-probe <file>` is a hidden machine form: it validates a
v14/v13 export and reports the destination route, optional total/admitted input
windows, estimated history tokens and message count. It performs no inference
or session creation and emits no startup event.

### 3.2 Help

Help is static, writes stdout and exits zero before home, runtime,
analytics or credentials. Both command-local and top-level help forms
resolve to the same one-level page. Unknown detailed help still exits zero.
Flags after the first double dash are prompt text. List every visible long
flag on its page; bare command groups print help except when complete or
when required arguments must be refused, as the grammar specifies.
Global help warns that agents have full coding tools with no default
approval gate and that worker isolation is not a process sandbox
(chapter 04 section 2.3). A coordination decision can still require an explicit approval.
Printed command remedies must parse and must not merely print help.

### 3.3 Exit codes

| Code | Meaning |
| --- | --- |
| 0 | success, including every help and version page |
| 2 | usage: any parse error, bad or ambiguous session prefixes, confirmation-required refusals without `--yes`, invalid config-set values, an OAuth account given to `key status`, an invalid model id, a model, effort or composition the authenticated catalog or the provider's resolution does not offer, conflicting binding flags |
| 3 | auth: login, logout, refresh, and `plakd status <account>` failures, a credential that is not ready, a missing, declined or inactive subscription compatibility acceptance, and an unsafe credential store |
| 4 | the turn was interrupted, or `SIGTERM` or `SIGHUP` stopped the process |
| 5 | agent or product failure, model refusal, a `plakd run` answer committed truncated at its output limit (`turn_failed:output-limit`), or `RecoveryRequired` |
| 6 | `plakd run` reached its admitted-turn or wall-clock bound |
| 7 | `tree_hosted_elsewhere`: the session's agent tree is in another live `plakd` process's custody (chapter 03 section 14), or its open was refused for a runtime lease another live `plakd` process holds (section 4.6); nothing was attached or written |
| 8 | `store_backup_busy`: no backup published; retry when the stores are quieter or the copy can finish within its budget |
| 130 | quit exhausted its terminal join and selected lease-only abandonment, including when `SIGTERM`/`SIGHUP` requested the stop; an idle quit or a quit whose terminal joined still exits 0 |
| 1 | anything else, including an invalid `config.toml` |

Bare `plakd status` exits 0 when it has printed the table. A provider whose
offline read fails, or whose credential is not ready, is a row in that table,
not a command failure. `plakd status <account>` still exits 3 when that one
account cannot be read.

`plakd status --probe [ACCOUNT...]` opts into network credential checks.
With no selections it uses the gateway's authorized account roster; otherwise
it checks only the named slots. It reports one row per account with `ok`,
`expired`, `unauthorized`, `unreachable`, `not configured` or
`not verifiable`, plus a content-free reason and a remedy when applicable.
Missing credentials in the unselected roster and routes with no pinned
probe are informational. It exits 0 if all other rows pass, 3 for a selected
missing credential or an unusable credential (including an exhausted key
limit), and 1 for other verification failures. It is mutually exclusive with
`--json`. OpenAI, Anthropic and xAI platform model listings only prove the
key authenticates, not that it can run inference. A Claude usage-scope
refusal does not establish that the login lacks inference permission.

Failures print to stderr prefixed `plakd: `, passed through the multi-line
terminal sanitizer of section 3.5. One-shot terminal failures are
printed once by the CLI result path; operational notes remain immediate and
JSONL retains its terminal error event. An explicitly attested Claude
subscription quota notice is preserved without an additional unknown-cause rate-limit summary. Parse errors
are deliberately payload-free -- a fixed sentence naming the class of mistake and pointing at
`plakd help` or `plakd <command> --help` -- so that argv content, which may carry
a secret, is never echoed.

Native failures identify exact account and typed cause, then the repair
on the same line after a semicolon and space. Preserve known network
phase; claim unchanged only on proof no bytes were sent. Transport
refresh failure advises retry online, not new login. If generic missing
credential hides the reason, inspect that slot offline. The wording
for a signed-out slot is in bin/plakd/src/commands/support.rs:444.
Credential, compatibility and unsafe-store failures map to 3; refused
model/effort/composition resolves to 2; catalog-contract, evidence,
transport and internal failures map to 1 except login, whose failures
are all 3. Inactive compatibility evidence may require checking the
clock or a newer build.

On unsafe storage, inspect only fixed paths that store admission would
open for that account, read-only and without following links (chapter
04 section 3.2). Diagnose the first violation with a shell-quoted path and a
repair that clears only refused bits on the shared state root. Recommend
ownership changes or replacement only inside the private store. For
unsafe ancestry, unusable parent, foreign owner or symlink at the root,
redirect XDG state to an owned safe directory; do not repair arbitrary
ancestors. If no inspected entry explains the refusal, name the root
and ask the operator to check its ancestry. Exact diagnostics live in
`bin/plakd/src/refusal_text/`.

### 3.4 Refusals worth knowing

- **An invalid `config.toml` refuses every turn-running face.** `plakd run`
  (new or `--session`) and `plakd agent` load the product configuration before
  the compatibility prompt, any credential read or any session state, and exit
  1 with `invalid product config: <error>` (chapter 07 section 2). The configuration
  they admit is the one the turn runs with; its warnings go to stderr through
  the multi-line sanitizer of section 3.5.
- **The subscription compatibility notice is answered on stdin.** Before an
  account's first use (and again after a profile or notice revision), `plakd
  login`, `plakd refresh`, `plakd logout <account>`, `plakd models` and `plakd run`
  print the account, the compiled profile id, its review date (UTC) and its
  exclusive expiry instant (RFC 3339, with the consequence of expiry) to stderr
  and read one line: `y`, `yes`
  or the exact notice revision accepts. When stdin is not a terminal, or no
  answer could be read, stderr ends the prompt line itself. A non-interactive
  `plakd run` accepts by piping `y` on stdin (the prompt itself follows `--`,
  not stdin). A closed stdin refuses with exit 3 naming `plakd login <account>`
  and the piped answer (`plakd login` itself names only the piped answer or a
  terminal); stdin that cannot be read as text refuses with exit 3 saying so;
  and a declined answer exits 3 before any network request. An inactive or
  withdrawn profile is refused without a prompt.

- **`run --session` uses the recorded binding.** It refuses alongside
  `--account`, `--model`, `--effort`, `--composition`, or `--protocol`: a
  resume reconstructs, it does not rebind. `agent --session` is the same.
- **A new `run` requires `--account` and `--model`**, and the prompt must
  follow `--`, be non-empty after trimming, and stay under 64 KiB. There is no
  silent default effort: the catalog decides whether an effort is required. The
  exception is OpenRouter, where `agent` with no `--effort` resolves
  `medium` without saying so, because an OpenRouter tuple is a custom dynamic
  selection rather than a qualified catalog row. On `openai-compat`, omit
  `--effort` on both verbs; neither binds a reasoning effort.
- **`telemetry prune` deletes whole sessions, so it demands a bound.** One of
  `--max-age-days N`, `--max-bytes N`, or `--yes` (prune to the configured
  retention) MUST be present; the bare form exits 2 saying so.
- **`--protocol` outside OpenRouter is refused**, and `native-ptc` on
  OpenRouter is refused naming the vertical and the harness alternatives
  (`js-ptc`, `py-ptc`, `direct`), as it is on the Anthropic and xAI API
  accounts and on an OpenAI API model the enrollment table does not mark
  `CodeModeOnly`.
- **`plakd key set` never takes the key on argv.** It prompts with masked
  input, and it refuses an OAuth account, as `plakd login` refuses an API-key
  account. `plakd secret set` likewise reads its value only from a masked
  prompt.

### 3.5 Output modes

Terminal versus pipe is resolved once per process from whether stdout is a
terminal, and it changes exactly two things: table framing, and whether
`plakd run`'s assistant stdout is sanitized (below). Interactive output
pads columns to terminal cell widths; piped output emits tab-delimited rows
with the same headings. The shared table renderer emits no ANSI colour.
Subscription meters in `plakd usage` are an explicit exception: their unused
cells use grey SGR, including in piped output. `NO_COLOR` does not change
these fixed meter styles.

Every table cell passes one sanitizer before printing: newlines and carriage
returns become U+21B5, tabs become spaces, control characters and
bidirectional overrides become the replacement character, and the cell
truncates at 512 characters with an ellipsis (U+2026). This applies in
both modes: model-authored or workspace-authored text can inject terminal
controls regardless of display width.

The CLI output faces apply the multi-line form of the same rule to free text:
newlines and tabs survive, `\r\n` becomes `\n`, and every other control
character and bidirectional override becomes the replacement character, so no
ESC, OSC or CSI sequence reaches the terminal. `plakd run` passes every stderr
line through it -- tool failure reasons, host notes, configuration warnings,
the closing line and the final `plakd: ` failure -- whatever stderr is attached
to. Its assistant stdout
is sanitized only when stdout is a terminal; piped stdout stays byte-exact so
scripts receive exactly what the model wrote.

Two commands emit JSON on request: `telemetry sql --json` prints one array of
rows, and `session log --json` passes the session's JSONL through unchanged.
Without those flags both print a table.

Stream discipline elsewhere: `run --print-session-id` writes
`session_id=<uuid>` to stdout before the turn begins, so a caller can bind to
the session even if the turn later fails; login and refresh notices go to
stderr; and `plakd agent` keeps stdout machine-only with every diagnostic on
stderr.

Native subscription failures retain distinct content-free catalog and authentication
diagnostics. They use product wording or the facade's redaction-safe display,
each followed by its repair (section 3.3), never debug output or embedded details.

Diagnostics are environment-gated rather than flag-gated. `PLAK_LOG` installs
the content-free boundary-span log. A `maintainer` build always writes that
log, at `info` when `PLAK_LOG` is unset.
Installing the log creates the private home and `logs/` only. It does not create
`state/<key>/`.

Workspace maintenance follows chapter 03 section 6.6.

Before anything else, every `plakd` process raises its soft open-file limit
(`RLIMIT_NOFILE`) toward its hard limit, capped at 10 240 (macOS's `OPEN_MAX`,
which `setrlimit` accepts there even with an unlimited hard limit). It never
lowers it, a refused raise leaves it unchanged, and the processes it starts
inherit it. macOS's default soft limit of 256 is too low for the joined-session
limit with its wake pipes; library embedders keep their own limit, under which
readers fall back to polling (chapter 01 section 8.5).

After diagnostics initialize, startup emits one `INFO` event at `plak.start`
with only `binary` (the same 12-hex build id as `plakd version`), `state_key`
and `command` (the normalized top-level verb), skipped if the build id is unavailable;
only plain `version` obtains the id synchronously. Other commands use an already
computed id or emit from the background identity reader without delaying startup.
The hidden `version --state-key`, `--reload-probe`, `--carry-probe <file>`, `--export-version` and
`--write-binary-manifest <dir>` machine probes emit no startup event and do not
prepare a cached binary id. `--reload-probe` never hashes the image: it reports
the binary id only when the install manifest or the home's identity cache
already names the running image, and otherwise reports none, so its answer
never waits on a hash a manifest-less build would need. The install-only manifest probe hashes and stats
the same running image and creates `<dir>/binary-id` with mode 0444, containing
`id dev ino size mtime_ns`. It runs before product diagnostics and creates no
product state.
A log over 64 MiB is renamed to `plak.log.1` (replacing the previous one) when
a process opens it or writes past that size; a process whose log another process
already rotated follows the path to the new file. A diagnostics failure prints one line to stderr and the
command continues.

`plakd status` reports advisory compiled provider review dates near or past due
(section 8.6). Credential readiness is independent of these dates.

## 4. The run loop

### 4.1 Run until idle

Run drives separate admitted turns until idle. Completion notices
and child Result/Question mail wake turns; promoted jobs and running
(including parked) children wait without a turn. Leftover groups
do not wait: promotion after leader exit needs observed live members,
not scan failure. Stop leftovers unless explicitly disowned; record
Released before relinquishing authority, not exit or unknown. Release
adds no carried process-row variant or product field. Disowned work is
outside all later stop/release/cap control; host and JSONL retain ownership.
EOF-bound drains may hold piped writers (chapter 01 section 8.5). With
no extra consecutive-wake cap, each admitted continuation may bill.
A refused, failed or interrupted continuation stops without retry.

Deny every approval, including restored, by ordinary control; never
wait for input. Name the tool and say "run is non-interactive" once per
approval ID. Restore its turn before accepting a new prompt. No
bare whitespace prompt; apply JSONL bound. New run needs exact account,
model and required effort, no invented default. After compatibility
admission refresh OAuth then revalidate catalog; a Ready-but-expired
token rotates before catalog GET. Print requested session ID before
execution (section 3.5).

Whole-run timeout starts before preparation and includes admission,
turns and idle waits. Preparation expiry cancels the pending request,
prints "plakd: run stopped at timeout" and admits nothing. A completed
final answer without work is not timeout. Count every admission; job
hard caps are independent. Bounds exit 6, SIGINT exits 4. Interrupt turn
and children resumably and stop owned jobs with reason "plak exit"
after requested disown. Before child retirement, record stopped-process
terminals on quiescent heads as for root. Join retirement/release under
one deadline, retaining failures; skip closed ingress and delegate
backpressure to the driver. Failed checkpoint publication is fatal.
If a wake hits unavailable storage, print "plakd: run stopped at storage
unavailable", apply that cleanup, map completed/truncated status to 4
and retain no unadmitted item. Announce waits once per phase and each
continuation, including known targets: c2 (parked on p1, c4) or c2
(parked) when only a wake can proceed. Name bounded cleanup work.

Individual turns have no elapsed deadline, including auth/catalog;
all faces cap model rounds with a tool-free wrap-up (chapter 07
section 3.2). Operator uses interrupt or SIGINT. Successful result
exits 0 even without visible text; interrupt 4; failure, recovery
required, committed output truncation or model refusal 5. A live
tree holder is typed exit 7 even on a later tree write without a hub;
no writes or routing to holder. JSONL startup recovery-required or
holder refusal sends one error and one bye, preserving typed cause.
Next exact use recovers automatically; session recover does so without
a prompt and exits 0, printing the operator line or "nothing to recover".
Failed tool counts
do not prove task success.

One-shot waits for exact terminal sequence projection and release;
observation completion is not authority. Projection/release failure
is command failure and unapplied facts stay in feed. Only then emit
authoritative assistant stdout once, including committed interrupt
partial. Interactive debt never holds the control loop; queue admission
waits for the missing command fact, while workflows and quit proceed
subject to their admission checks. Preview is never stdout or durable transcript; diagnostics
continue on stderr. Report truncation with output-limit cause.
Model refusal settles but does not fulfill the request. CLI says "model
refused the request"; include bounded sanitized provider detail only
when supplied and never infer a category. Drop that response's assistant/
thinking previews, including text before its call, not earlier responses.
JSONL emits the turn-correlated model_refusal after publication, including
recovery; clients discard that response's provisional output on it.
JSONL stays available. Never retry, fall back, clear or dispatch
automatically. Explicit rephrasing or a new conversation may be needed.
Keep the queue durable and paused until explicit action.
One-shot always exits with retained queue paused; it never drains it.

### 4.2 Resume and tree resume

Reject exact-open binding overrides (section 3.4). Record load is
read-only. Validate intent before changing revision, bytes or identity;
corrected input may reuse revision, but bound IDs never unbind.
Allow at most one unresolved submission; acceptance need not wait for
turn end before another same-turn send-now.

**Reopen is projection, exact open, projection, then settlement.**
First join tracked switch release without a source-finalization write.
All faces follow exactly these steps, including after a crash:

0. Project to observed tail lease-free to name exact branch head.
1. Open its recorded construction under fresh lease; runtime feed
   owns closure (chapter 01 section 5.5). Repeat step 0 once on stale
   head, then refuse contention, not recovery-required.
2. Project through post-open tail in normal page transactions. Assert
   that cursor before idempotent crash-harness catch-up; the harness
   must not repair a failed reopen projection.
3. Settle by section 2.6. Refused pass changes nothing. Use projected
   delivery, not another runtime reconciliation API. Keep ordinary
   exact commands until operator drain; never replay workflows/wakes.
   Discarded identities/below-retention intents produce no notice
   or deletion.

Restore approval using original turn/control after attach and before
a new prompt (launch, switch or recovery). Bounded receiver preserves
event; JSONL hello precedes approval and accepts newly offered opaque
handle, interrupt and quit. This is neither abandonment nor replay.

Prepare tree intent before submission, even without live tree; commit
both together (section 2.2). Feed applies ack and withheld mail before
another batch; product delivery is not tree settlement. Reconcile
only after successful feed and wake discard: retain pending user IDs,
withdraw other unrecorded batches with mail unread. Remove submission
and update queue under CAS. An unrecorded session-wide refusal writes
pause cause in the same CAS, not a rejected view. Retain item until
explicit resume. A stale view never overrides the exact head. Refuse
stale-head debt or typed runtime closure/admission failure. Reclaimed
consumes without rerun, count or pause and notes "queued prompt already
ran; its result is no longer kept". Classify rejection before duplicate
disposition; only accepted admits. Definite refusal says "prompt was not
admitted", with status "prompt not admitted", not "turn complete" or
recovery. No canonical prompt/count. Return DraftRejected only before
queue acceptance; retained input gets a "prompt remains queued" note.
Continue only past classified item-local refusal; storage, integrity, capacity and unknown
stop drain. A recorded rejection marks exact item for edit/resubmit.
Definite unrecorded backpressure, queue-full or storage refusal removes
only its submission (not item/permanent binding), atomically with
consequences. Item-local refusal does not pause. Shutdown, exhaustion,
lost ack or failed removal retains identity for exact reconciliation.
Ledger exhaustion is a definite Session error to convenience APIs.
For physical exhaustion name GC, deletion or freeing disk; logical
reserve does not reserve disk blocks or guarantee a write.

**Terminal rows.** Derive from committed fact/checkpoint under
section 2.6, never live authority. Join nonempty final text with blank
lines unless already newline-ended. One abandonment claim/cause and
if applicable append "; queued steering was not applied and is not
retried" once. The canonical note keeps the capitalized sentence.
Plain Failed/Cancelled get no steer clause. Failed, Refused and
RecoveryRequired use their committed error unless abandonment report
replaces recovery-pending. CompactionNotApplied reports whether earlier
rounds remain. Truthful facts outrank note equality. Capacity commits
error, pause and head together; no head without its row. A fenced
closure keeps claim even with lag. Log in-place abandonment before
applying (may repeat); normal reopen logs after projection (may miss).
Usage, Recovered and logs emit only for newly applied facts (section
7.1). Transcript is not a telemetry outbox.

At idle, release a fenced root and exact reopen in place except
deferred Quit; never clear, replay or invent pause. Answer intents
after reopen; report the actual new terminal. Failure releases
replacement, retains facts and retries first on next action or
explicit recover; refuse with cause and return draft if still failing.
One-shot exits 5 and recovers next exact open. No terminal evidence
means unknown job outcome. Debt alone is not a fence. Persisted loss
may produce owner-lost interrupt; topology follows chapter 03 section
14.1. Republish the paused queue without invented JSONL origin. The
resume note names Tab then r, or JSONL resume_queue.
Resume/exact send-now may submit queued items; only explicit resume
or matching admitted loss continuation clears its pause. A new prompt
may still run. With no queue/pending workflow, idle fresh prompt or
follow-up starts a live batch. A pause holds prompts waiting at its start.
The newest anchored cause supplies its note: capacity, recovery-required,
session-wide rejection or scheduled no-compaction from projection;
unrecorded session-wide refusal or failed wake preflight from host intent.

A queue intent save failure emits content-free queue.persist_failed
with closed action/class and attempted revision, including detach,
busy, delivery and one-shot pause; omit payload, paths and raw
cause. The exact values and fallback are in
crates/hosting/plakd-core/src/hosted/runtime/admission.rs:143.
No event for successful, stale, projector or non-queue writes.
Republish unchanged queue and return unsaved draft; no retry change.

Plakous schedules compaction, sendability and at most one follow-on
(chapter 01 section 10.3). Measure exact prompt and chosen mail first.
Fitting needs no fold and reports "already fits"; unchanged head cannot
follow on. If new mail
does not fit, use fitting bare prompt with one note and unread mail,
even if compaction disabled. Replay keeps exact batch or parks;
disabled oversize parks. Leave unsent prompts queued/paused after a
fold refusal, with exact outcome and remedy. Log compact.finished with
outcome no_eligible_range for NoEligibleRange, which pays
nothing, changes nothing, cannot follow on: fitting sends with notice;
oversize draft returns with shorter-prompt remedy, not paid retry
or child mail. A wake returns no draft and suppresses later wakes
until a user prompt.
Definite failure cannot follow on; fitting prompt sends with separate
prompt-sent notice, not another outcome. Retry is new paid work.
After semantic cut keep recent content/correlations but not stale
native reasoning; append progress retains still-valid reasoning
(chapter 01 sections 6.1 and 10.1).

Section 2.6 owns workflow discard/settlement. Synchronous NotNeeded,
NoEligibleRange, Unavailable or proven pre-admission Busy/StaleLocator
can take fact-checked discard. An unknown or recorded/admitted result
cannot. Failed projection/discard logs debt without hiding committed
outcome. Abandoned summary leaves conversation unchanged; distinguish
proved unsent from possible billing without redispatch. Apply completed
recorded response. Outcome notice is not another answer. Resume
recomputes scheduled/capacity work without parking an abandoned or
unadmitted outcome for repeat. Live/reopen use same settlement.

Before attached xAI OAuth admission, refresh stale receipt and exactly
reopen under unchanged configuration, account, credential authority
and login epoch, never rolling generation back. Preserve tree and
queue, before measuring, folding or dispatch. Failure pauses and
sends nothing. No rebind/branch/epoch or paid replay. A fenced fork
or model change publishes no branch/runtime fact; withdraw once with
retry remedy, including next open if interrupted. Only branch fact
materializes that successor (clear is section 2.6).

### 4.3 The JSONL host

`plakd agent` is a closed JSONL v1 projection of the shared hosted session,
not a separate control plane. It speaks stdio without a transport
subcommand. Agent transcript open/close, keyed snapshots and patches, and
scope resync have no JSONL command or event. Topology is the tree's own
observation (chapter 03 section 16), never inferred from a missing
locator or directory. Request the initial snapshot only with topology
enabled; single-agent prompts issue no implicit navigator command.
An explicit command without a hub reports unavailability.

A node's optional live progress ends at its terminal observation and
does not alter durable revision or root command correlation. Only a parked
child has `waiting_on`, listing its running processes before live children;
an empty list still means parked, and the field is absent during wake
admission. Only non-root nodes show true dormancy facts, omitting an empty
object. An interrupted row shows a cause only if recorded. Held,
pending or running continuation follows its recorded tree fact (chapter 03 sections 5.2 and 14.1). The exact DTO is
in `crates/hosting/host-protocol/src/jsonl.rs`; the event set stays closed.

A switch publishes the target binding before its session facts, history
and queue. Consumers retire source state at that binding. Clear-view
resets transcript only, including in the not-ready shell. These chrome
observations have no JSONL line; queue snapshots still do.

The neutral JSONL envelope, projection and topology DTOs are owned by
`crates/hosting/host-protocol/`; see chapter 03 section 16 for topology.
Product transport behavior is in `bin/plakd/src/agent_jsonl/`.

**Call detail.** The in-process request names the attached session and
call, optionally a non-root node in that session's tree. The host resolves
the locator on the loop, then reads asynchronously in idle or busy
phases. It resolves a same-session, same-branch head move once and returns
bounded redacted input/output with separate truncation flags (chapter 01
section 12). Trailing Sources links are parsed from the output only.

For a root lookup, missing, not-yet-committed or unreadable canonical
detail can fall back only to that session's retained row. Host-minted
noncanonical call IDs use only this fallback. A finished row supplies
its subject and result preview; a running row supplies its argument
preview. Both sides are redacted, clipped and always marked incomplete.
An eligible child shares the canonical read rules but has no preview
fallback. The root as explicit child, unknown or unbound child, missing
tree or missing attached canonical session yields unavailability, not
detail from a different row.

A process performs one read at a time; a full bounded wait queue answers
busy immediately. A duplicate in-flight/queued tuple or a request naming
a different session gets no read or answer. A waiting read is dropped on
detach. There is at most one answer, addressed to the resolved session;
it may be dropped on observation saturation, so the requester can ask
again. This exchange has no JSONL kind. The DTOs and clipping bounds live
in `crates/hosting/host-protocol/src/intent.rs` and the hosted
`call_detail` module.



**Framing.** Both directions use one object per line. The inbound `v`
MUST equal 1; refusal names missing or wrong version. Every outbound
line carries `v`, `kind` and `id`; key order has no meaning. The major
is independent of store and library versions. Ignore additive fields on
known kinds. Unknown or removed inbound kinds produce a typed diagnostic
without closing the connection. Clients can ignore unknown outbound kinds.

**Correlation.** Each answer echoes its command, not the last read input.
The host opens an answer window with a boundary receipt; `error` and
note-form status belong to that window. Quit answers with its own bye;
manual compact always answers with the outcome. A tree snapshot has an
ID only when requested. An explicit tool call carries its invocation ID
through a provenance receipt pairing that ID and the call UUID.

Turn-scoped events carry only the proven originating prompt ID. Bind at
admission/delivery rather than arrival of a queued follow-up or steer;
keep the ID through terminal busy-false. Hold a live queued origin by
item and revision, retiring it on rejection, edit, removal, clear or
switch. Restored or not-yet-proven origins get no invented ID. Admission
receipts are presentation evidence independent of queue/busy snapshots,
which may coalesce across intervening tool or receipt observations. A
lost correlation receipt resets provenance before buffered observations;
omit inferred prompt IDs for the rest of that attachment. Self-identifying
invocation receipts and direct diagnostics retain exact IDs; a fresh
attachment starts clean. Event classification lives in
`bin/plakd/src/agent_jsonl/`.

#### 4.3.1 Commands

| `kind` | Fields beyond `v`, `kind`, `id` |
| --- | --- |
| `prompt` | `text`, and `steer` (only literal `true` counts) |
| `interrupt` | -- |
| `background` | -- (promotes in-flight top-level foreground commands; no-op otherwise) |
| `compact` | -- |
| `recover` | -- (idle only; recovers a fenced session now; while the root holds a continuation after a lost host it is the one Resume, as `resume`; otherwise it answers with a `nothing to recover` note before the next command is handled, also when a child recovery pass with nothing pending runs in the background) |
| `resolve_approval` | `approval_id` (the non-empty opaque handle offered by `approval`), `choice` (`"allow"` or `"deny"`) |
| `resume_queue` | -- |
| `clear` | -- |
| `quit` | -- |
| `fork` | optional `account`; optional `compact` (`true` compacts the new session). `account` together with `compact` is refused |
| `tree`, `stop_all` | -- |
| `stop_processes` | `process` (`pN`, the job id). Stops that background process and does not interrupt the turn. |
| `interrupt_node`, `close_node` | `agent_id` |
| `resume` | optional `agent_id` (a non-empty string); without it the one Resume: every held child, the root's held continuation and its restored queue |
| `invoke_tool` | `name`, `arguments` (an object), optional `agent_id` |

`tree`, `interrupt_node`, `close_node`, `stop_all`, `resume` and `invoke_tool`
are the topology commands; `resume` is the operator's Resume of a child a lost
host interrupted (chapter 03 section 14.1) and answers with one tree note naming what
it resumed, what was not held and what did not start; `invoke_tool` of
`recover_agent` is the operator's retry of one child's recovery, a name no
model catalog presents (chapter 03 section 4.5a); chapter 03 section 15 owns their semantics
and their refusals.

`resolve_approval` uses the single-use `ResolveApproval` intent. The handle belongs to the offered decision in the currently attached
session and turn; it is not a call id or durable runtime decision address.
A live child's turn offers its own decisions the same way, as `approval`
rows in that child's transcript. The host routes such a handle to the child
that holds it, whose actor is the decision's single decider: the first answer
is applied, and a later one is refused like any consumed handle.
On reopen, clients must use the newly offered handle, after `hello`.
Both choices record the durable `EffectDecision` before an effect can run;
`allow` permits that exact call once, and `deny` dispatches no effect.
Acceptance answers with the existing command-correlated `status` note
(`phase: "note"`, `queue_len: 0`, `detail: "approval accepted: allow"` or
`"approval accepted: deny"`). The subsequent `approval_resolved` observation
retains its originating turn correlation, not the resolution command's id.
Unknown, retired, already-used, expired, or foreign-session/turn handles
answer with a command-correlated `error` whose message is
`approval refused: no pending decision with that identity`; these cases are
deliberately indistinguishable and do not contact the runtime or change a
pending decision. A missing, empty or non-string handle is a codec `error`
(`resolve_approval requires a non-empty approval_id from an approval event`),
as is a missing or malformed choice (`resolve_approval choice must be allow or deny`).
A decision that expires while the control is being applied is refused with
the runtime's diagnostic. A definite ingress-backpressure or ledger-capacity
refusal, or the store's rolled-back settlement-admission refusal of the decision
receipt, leaves the decision pending and retains the
same offered handle: clients may retry `resolve_approval` with that handle
once capacity is available. Acceptance consumes it; stale, expired, cancelled
or ambiguous outcomes do not re-arm it. Refusals are nonfatal; interrupt, quit and later
commands remain usable. Other unknown `kind` values remain nonfatal codec
diagnostics. This command adds no record kind and does not change v1 envelopes.

**The queue law applies on the pipe.** A `prompt` with no steer
flag is a root prompt when idle and a durable follow-up when busy. A `prompt`
with `steer: true` is a steer **only while busy**; sent idle it is a diagnostic
naming that fact on both stdout and stderr, and the connection stays open. The
client never has to track busy state to stay correct -- it just gets told.

Every rejection is a typed diagnostic with a repairable message: a prompt
without text or images, an over-long prompt, invalid image input, a node
action with no `agent_id`, or an `invoke_tool` whose `name` is not a topology
tool or whose `arguments` are not an object. A rejected prompt produces an
`error` diagnostic correlated with its `id`; it neither admits a turn nor
changes an in-flight turn. These diagnostics do not close the connection.

#### 4.3.2 Events

Internal `SessionObservation::Status` carries typed `HostPhase` and optional
`HostStatusDetail`, never frontend prose. The twelve host phases are `idle`,
`running`, `preparing`, `interrupting`, `interrupted`, `error`, `not_ready`,
`compacting`, `clear`, `resume`, `fork` and `rebind`. Tree and queue pauses,
transition stages with cumulative integer milliseconds, direct versus queued
steering, and cancellation refusal versus settlement timeout remain typed
facts. Hosted terminal-boundary decisions match those enums. Bounded external diagnostics are data, not remedy-selection authority.
plakd renders Status and visible Notice observations before the neutral JSONL
envelope projection; host-protocol does not format these product-owned cases.
JSONL v1 keeps its phase/detail spellings, queue length, correlation and absent
detail behavior. Direct steering ends in an ellipsis (U+2026); queued steering
ends in three periods. A `note` is a notice projection, not a host phase.

`background` is an edge-triggered action, not a persistent mode. It neither
steers nor cancels: only top-level promotable commands already running when the
driver receives it are affected. Idle requests do nothing. Schema version stays
1. Unsolicited `job_started`, `job_promoted`, and `job_terminal` events have no
command correlation `id`; `(owner, job_id)` addresses a job. A job enters the
session-owned ledger at promotion, producing started then promoted once per
attachment. Terminal events carry the retained snapshot, not a model completion
notice receipt, and never consume that notice. A terminal first observed after
promotion still reports all three transitions in order. The registry captures
lifecycle facts before canonical notice consumption can retire a row. Its bounded
per-host queue reserves terminal capacity at promotion, refuses further promotion
when reservations are exhausted, and retries refused publication. Lifecycle
observations cannot be evicted by renderer saturation; reporting advances only
after successful publication. Snapshot reconciliation is only attachment evidence,
not live transition authority.


A `prompt` with `steer: true` accepted for the active turn requests cooperative
tool preemption, not cancellation. A top-level foreground process returns its
background handle; proposed calls not yet dispatched close with
`not run: superseded by your message`. Steering never interrupts a streaming
provider response. Its acknowledgement reports admission, not delivery to the
model; the steering text becomes visible after the current response's batch
closes. This does not change the v1 command or event encoding.

| `kind` | Carries |
| --- | --- |
| `hello` | `session_id`, `tree_id`, `composition`, `tree_state`, `capabilities` (sorted compiled product capability names), and where known `account`, `model`, `effort`, the JavaScript and Python host status and targets, and `elapsed_ms` |
| `ready` | optional `elapsed_ms` |
| `status` | `phase`, `queue_len`, optional `detail`; also the `note` phase for a system note |
| `busy` | `busy` |
| `job_started` | `job_id` (`p<N>`), `owner`, `command` |
| `job_promoted` | `job_id`, `owner` |
| `job_terminal` | `job_id` (`p<N>`), `owner`, `status` (`exited`, `stopped`, `released`, `outcome_unknown`), `elapsed_ms`, `output`; optional `exit_code`, `stop_reason` (`model`, `user`, `session_exit`, `attempt_ended`, `hard_cap`); neither optional field is present for `released` |
| `assistant` | `text` -- a streamed delta |
| `assistant_done` | -- |
| `model_refusal` | `message`, optional bounded sanitized `detail`; published refusal terminal, with the originating turn id when known |
| `tool` | `name`, `state`, `activity_kind`, and where known `parent_call_id`, `cell_id`, `call_id`, `subject`, `detail` |
| `reasoning` | `location` and either `text` or `sealed: true` |
| `approval` / `approval_resolved` | the decision's opaque `approval_id` handle, name, expiry, subject, prompt and `call_id` when known; then that handle and its resolution. Answer `approval` with `resolve_approval` (section 4.3.1) |
| `steer_ack` | `state`, optional `position` |
| `model_request_queued` | `account` -- the root's next model request waits for a slot in that account's request budget (chapter 03 section 10.4); the request proceeds when one frees |
| `credential_wait` | nullable `account` -- a native login wait starts for this account, or clears when null; carries the originating turn-scoped command `id` when proven (idle workflow waits omit it) |
| `queue` | `drain` one of `live_auto_drain` \| `restored_paused`, and `items[]` of `{id, revision, text, rejected}` |
| `turn` | terminal usage: `input_tokens`, `output_tokens`, `reasoning_tokens`, `cached_input_tokens`, `cache_write_tokens` |
| `turn_lifecycle` | `turn_id`, `phase` one of `admitted` \| `completed` \| `refused` \| `cancelled` \| `failed` \| `recovery_required` \| `unresolved`, and where known `model_error_kind`, `http_status`, and on a usage-limit failure `usage_limit {kind, account, resets_at?, alternatives}` (section 4.4.1) |
| `recovered` | `operations[]`, and when the reopen closed an unfinished turn its `claim` one of `running_tool` \| `model_request` \| `compaction_not_applied` \| `nothing_started` \| `tool_round_completed` and `cause` one of `process_lost` \| `interrupted`; correlated with the `prompt` or `recover` that triggered it, or emitted on its own when the host recovered a fenced turn in place at idle, or after `ready` when the attach itself recovered a crash |
| `tree` | `tree_id`, `revision`, `state`, `restored_paused` (always `false`; an exact reopened tree is live), `nodes[]` |
| `error` | `message`, and `code` for a typed refusal a client keys on (including `tree_hosted_elsewhere` and `gateway_unavailable`, the latter when the required credential gateway is unconfigured or does not answer) |
| `bye` | -- |

`hello.capabilities` is additive in v1: a sorted, duplicate-free array with
one canonical id per route (`anthropic`, `claude`, `codex`, `grok`, `openai`,
`openrouter`, `xai-api`) and the capability ids `images`, `js`, `mcp`,
`python` and `web-fetch`. This closed vocabulary is also used by capability
refusals' `available:` list. Account aliases (`chatgpt`, `supergrok`,
`xai-oauth`) and composition names (`py-ptc`, `py-sdk`) are not entries.
The list does not imply credentials, model enrolment or a resolved sidecar.
The hello also reports `python_host` and `python_host_target`.

`hello`, `ready`, `tool`, `error`, `turn`, `turn_lifecycle`, `tree`, `bye`, `model_refusal`, and `recovered` MUST NOT be dropped
on the sink: they are the lines a client's own state machine depends on.

Three product renderings change the text of an otherwise stable v1 envelope.
A `tool` event whose `detail` is a closed structured refusal (an MCP login or
named-secret payload, or a topology error that carries advice or a remedy)
replaces that `detail` with the JSONL sentence for the typed repair, including
`plakd secret set <name>` when the call's server matches. Any other detail is
left as the host wrote it. A `tree` snapshot renders each node's `fault` and
live progress in that same sentence before the neutral tree event is encoded;
the fault stays a field of the snapshot and is not a separate event, so it
does not reorder the snapshot against other lines.

`turn_lifecycle` is correlated observational evidence for one admitted turn:
`admitted` opens the marker at durable admission, and a terminal phase is
projected only from the canonical `TurnResult` -- never inferred from `busy`,
`status` or `turn` observations. `unresolved` reports missing terminal
evidence (for example a turn abandoned before its result could be observed)
and never invents an outcome. A fenced turn keeps its one
`recovery_required` terminal; its later abandonment is the `recovered` record,
never a second terminal; `model_error_kind` and `http_status` carry the
typed terminal context when the canonical error supplied it.

Three truthfulness rules govern the projection, and they are the reason it is
lossy rather than complete:

- **A non-terminal usage observation is not projected as `turn`.** Emitting it
  would tell a client the turn ended while the model is still running.
- **An absent key means the host does not know it, never a default.** A tree
  row carries `account` from its bound model tuple, omitting it when unknown.
  It omits `tier`, `template`, `attempt`, `workspace_status`, `candidate`, or
  `blocked` rather than defaulting them -- a client that read `tier:
  "read_only"` where the host held nothing would be told a node cannot write.
- **Presentation and settings chrome is dropped.** The projection carries what
  a machine client can act on, not application-local presentation state.

#### 4.3.3 Handshake and shutdown

Hello is first. The opening buffer flushes after it; hello and ready
are written together with elapsed startup times. Ready is attachment,
not universal durability evidence. JSONL saves its session record before
opening/emitting ready; its canonical conversation begins at admission.
Other faces may attach before product publication. An event log alone
proves neither publication nor a turn. OpenRouter hello retains the
recorded effort or its omission. Successful attach opens the navigator
once; tree state does not gate handshake.

Quit, EOF, signals, detach and transport/control failure attempt joined
cleanup. Busy cleanup interrupts then quits. SIGINT while busy reports
interruption and exits 4; idle SIGINT quits normally. SIGTERM/SIGHUP keep
their own announcement/deadline. Control admission, draining and join
share a single shutdown deadline; on failed admission drop the sender
and still join. Preserve primary and cleanup failures. Blocked OS stdin
does not extend the deadline. A working transport writes bye last after
attempting join; failed output ends writes. Worker/child/release failure
determines failure, not an ordinary command diagnostic.

Enforce the raw cap before allocation, including CR/newline and every
field. Disconnect on overflow without draining and run bounded cleanup.
Bound decoded IDs separately, never reflect an oversized ID, abbreviate
unknown kinds, and apply the prompt byte cap independently of escaping.
Only the bounded reader channel and one pending frame buffer pre-hello
input. Process a final bounded frame at EOF; malformed JSON is recoverable.
The reader and join bounds are in `bin/plakd/src/agent_stdio.rs:118`
and `bin/plakd/src/agent_stdio.rs:20`. Spans record
command kind, session ID and
admitted-to-completed latency, never content.

### 4.4 Wire v2

The product serves client protocol **14** only, with no negotiation.
Welcome carries
binary identity, native state key (empty without a product extension)
and host generation. Compare generations for equality only. Lifecycle
is a latest-only advisory, never delivery acknowledgement, admission
or replay authority. Register and seed the current phase atomically:
only connections seeded starting receive running. Emit starting/startup
and running/startup around serving inventory. A planned stop emits
stopping/shutdown, or stopping/cross_key_upgrade when the operator
requests a cross-key upgrade stop. An upgrade admission hold emits
draining/paired_upgrade and its release running/paired_upgrade (section
4.6). Other phase/reason variants are reserved.
Bounded final delivery and
joins share the stop deadline and margin; peers may miss or repeat
notices. This build emits no deadline or countdown. A ready carried
alias uses ordinary Moved. Wire values belong to `plakd-wire-types::v14`,
not the neutral host protocol, SessionIntent, model tools or history.
Product handlers keep config, reload and store authority. The
standalone neutral diagnostic serves only its reserved version.

The public stdio bridge reads one bounded Hello before discovery or
start, within the handshake deadline, then forwards it unchanged.
A wrong version gets only `version_mismatch`, even without a host. A
protocol 13 Hello receives
`{"frame":"refused","kind":"version_mismatch","host":14,"client":13}`,
not Welcome or lifecycle. Discovery refusal answers once and exits
1 with typed BridgeUnavailable, no raw path/error or stderr parsing.
Absent means neither live socket nor kernel-held lock. Incompatible
means proved live different key or conflict. Readiness/helper timeout
means starting. Layout, private path and permission failures are
verification_failed and require operator repair; never classify them
as absent or allow auto-start. Remote-shell or unit policy returns
start_refused without retry timing. A verified
held lock marked before joins proves stopping; stale text does not.
Even explicit auto-start refuses stopping. Only absent, starting and
stopping are retryable; DTOs bound retry hints.

Terminal requests are private and attachment-free, with exactly one
response to the original ID and a bounded independent stream from
sequence zero. Product types own terminal payloads; the neutral
protocol owns the terminal_stream envelope and HostStreamEvent.
Open uses a resident session's recorded node and
validated dimensions, not caller-selected workspace, environment or
command. Consent binds exact action, principal, connection and
generation. Open/attach consume it except proven-no-effect refusal.
Same-ID/digest replay recovers only a receipt. Ambiguity is unknown.
Attach uses an instance-qualified cursor. A second controller gets
terminal_busy unless explicit takeover revokes that principal's old
controller. Changed generation/instance is lost; runner loss suspends
without disconnecting. Unproved cleanup pins and refuses release.
Release waits less than runner cleanup (chapter 04 section 2.9); a
`termination_unknown` is not proof of cleanup. Retry closing with fresh
consent. Host stop bounds its wait and logs unresolved pins; runner
cleanup can continue. The four-second bounds are set in
`bin/plakd/src/host/console/terminals/requests.rs:313` and
`bin/plakd/src/terminal_registry/lifecycle.rs:40`. Do not signal remembered
PIDs or claim death without proof. Close only the caller's terminals
before ordinary release; never affect other principals or agents.
Acknowledgment of unknown survivors does not claim exit.

Require strict base64, exact offsets and decoded-byte bounds. Input
acceptance is not execution. Never replay ambiguous, gapped or duplicate
input. Retry proven-no-effect backpressure only on the same live stream.
Validate all distinct streams and ownership before any credit grant.
Credit cannot exceed sent unacknowledged bytes. Slow viewers exhaust
credit rather than filling a spool. Reset emulator before gap replay.
Exit, suspension and unknown are distinct. Runner awake input clock
issues the one idle warning in the last minute before policy closure,
not on a host wall timer. Receipt pruning keeps replay fences. Never log bytes.
Schedule credited streams round-robin after replies, transcript and
directory. Blocked output advances nothing. Start after attach reply,
coalesce without crossing reset, and deliver Exit/Suspended before
ending. Close admission before drain; late input/credit does nothing.
Disconnect/hidden browser detaches controller, not shell. Reattach with
fresh consent, without lost-input retry. Scheduling is client-private.
The host enforces and advertises face limits and capabilities; rate
refusal returns `rate_limited` without detaching other traffic (the
test-only client contract is in
`bin/plakd/src/host/console/terminals/tests/rate_wire.rs:241`). The registry
and terminal console own the limits.

Files/Changes observe a saved root or node at its runner via BuildRead
without opening, waking, recreating or journaling. Unknown or retired
workspace is workspace_unavailable; preserve typed runner refusal
without local fallback. Files returns exact bytes.
Continuation binds principal, generation, target, instance, path and
full digest. Reserve full hash work, refuse change, consume cursor
on success, never resume by offset alone. Depth-one lists honor ignores.
Bound search walk/input/output separately; refuse non-UTF-8 inputs,
skip/count non-UTF-8 names, fold ASCII only, and require case-sensitive
non-ASCII literals. Distinguish empty from incomplete. Whole-request
deadline includes resolution; cancellation drops I/O. Reserve shared
principal and separate file/search limits before dispatch. The home
web switch does not gate verified same-user sockets.

Changes compares worktree against HEAD including index, without user
path/revision/options/argv. Tokens bind principal, target, runner
instance, repo, HEAD, index, worktree and revision; expiry or change
refuses. Implicit/explicit root share a slot. Reserve before dispatch.
Results do not survive restart; retained identity may exceed response.
Use Files for untracked and bounded counts for binary. Noncolocated jj
refuses; colocated jj uses Git view. Local Git mismatch names versions;
paired mismatch omits them and never substitutes host version (chapter
04 section 2.6).

Refresh status shows last settled exact-account outcome, UTC time and
content-free class; pending cannot erase it and siblings cannot fill
unknowns. This is display, not credential/recovery authority, and
contains no secrets or raw provider diagnostics. Profile roles name
exact session tier/template, null for
Standard tier or unrecorded template. Definition lists do not evaluate
readiness; open/RefreshTemplates do. Root attach includes session_profile;
switch publishes successor after landing. The resolved-tools list uses
the actual compiler and declared ceiling/composition without starting
MCP or resolving workspace skills/topology grants. Picker/settings offer
tier only for a supporting account/model.

Console traffic is private, not attached; Welcome includes required
extension (explicit null without product). Before handshake stamp a
verified uid/web principal and require the same principal thereafter,
never client text or later setters. Advertise the same immutable
limits dispatch enforces. Bound bytes before decode; cap connection,
principal and host before dispatch. Reconnect resets no principal
burst. Classify before legacy web close bucket. Rate/capacity refusal
does not disconnect. Poll product futures beside session frames on
enqueue/wake or deadline. Departure drops reads and frees permits.
Deadline drops the read and answers once with deadline_exceeded and
fixed retry guidance, no session, selector or detail. Never retry
automatically or publish late. Pending IDs are unique across families.

Profiles, templates, config and console metadata require config-read
capability. Read and write capabilities are independent. Verified sockets are
trusted by default. Web switches are home-only, off by default and
restart-bound. Unreadable config grants no web capability, emits one
content-free diagnostic and leaves non-web directory available;
malformed config refuses web startup. Typed allowlisted writes require
exact if-match revision; conflict never merges. Distinguish saved
from published-with-uncertain-durability (chapter 07 sections 1, 3
and 5). Validation gives field, code and guidance of at most 512 UTF-8
bytes, not supplied values or raw parser/resolver errors. Identify
root/working-set index,
affected profile ID and dotted config key. Empty working sets and
missing templates refuse before publication. Console writes change no
persisted version, export encoding, binding input or runner protocol.

Confirm replaces nonce with a one-use grant for exact action/options,
target revision, principal, connection and generation, expiring at
the original deadline. Principal quotas, disconnect and restart do
not create lasting elevation. Ambiguous mutation answers unknown:
reread state and do not replay. Cancelling is not terminal and can
lose an exchange race. Only subscription logout reports a known
revoke/retire consequence. Legacy remote SaveSettings, ApplyProfile
default and RefreshUsageCredential refuse before mutation; use confirmed
host actions. Remote Use now cannot bootstrap default. Transport
provenance survives async responses. Default config selects materialized
templates, not profile IDs. Settings contain no client appearance
preferences. Serialize through config lock, merge only edited fields
into fresh baseline, refuse unreadable baseline before staging;
other whole-config writers remain last-writer-wins.

Definition reads require exact logical IDs, withhold hook/env literals
and use the product metadata registry. ETags bind bounded source
bytes, missing markers and built-in/build identity to generation.
Changed inputs refuse Busy. Do not follow links or nonregular inputs.
Unreadable config refuses; invalid definitions/directories are skipped
within scan bounds and report bounded validated stems. Profiles with
skipped dependencies are unavailable. Pages bind principal, request
and source, retire input tokens only on success and share snapshot
bytes, not transactions. Truncated final page is not full inventory.
Cached/bundled models neither fetch nor repair nor confer admission;
unknown capture time is null.

Accounts reads require canonical full IDs, no fallback. Include all
defaults plus bounded named inventory and historical usage groups.
Invalid entries count toward scan. Allocate one read-only allowance
read per host with time reserved for after-check/paging. Cache hits
need no permit. Exhaustion yields per-account deadline diagnostics
without erasing measured subtotals. Usage keeps accepted as-of,
half-open recorded coverage and decimal counters versus null unknowns.
Usage cursors bind principal, filter, window, host generation and
source revision. The cursor TTL (`bin/plakd/src/host/console/limits.rs:12`)
or credential/key changes expire them, not telemetry writes.
No SQLite transaction spans pages. Console may share exact fenced
native allowance and, under local custody, legacy result/in-flight
read; never the reverse. Native identity comes from that read or is
absent. Console does not refresh or retry with grants. OpenRouter
reads only its exact key endpoint (relayed under gateway custody),
never Credits.

List/watch share directory projection. Superseded_by names only a
published same-node successor and does not route opens. Busy, not
lack of attention, selects follow-up. NodeView and SessionInfoView
use own saved runner identity, decorated with configured alias or
saved-ID fallback, never parent's. These labels are in-process chrome,
not persisted, exported or added to JSONL v1 tree frames. Child bind
or exact reopen on parent's runner refuses until its admission barrier
clears; recovery holds the node and retries (chapter 03 section 2).
Use durable sessions.created_at (Unix seconds), never a zero/unknown
sentinel. Attach, turns and reopen leave it unchanged; it is not
updated_at. Picker, directory and placement refusal share
typed reconciliation meaning.

The protocol 14 schema pin is SHA-256
`aac3305a1854ec580a4435ccef73da40216b8bf6be7acca3a70b7f53d0dd11f6`:
compact JSON with sorted keys, removing only binary_id. The title
is `plakd wire v2`. The [protocol 13 predecessor reference](../protocol/13/README.md)
describes newest-first history, retained replay, keyed appends and
addressed repair. The [protocol 14 contract](../protocol/14/README.md)
defines attachment loss accounting. Neither changes the persisted transcript.

- **Framing.** One JSON object per line in both directions, each carrying
  `frame`, at most 16 MiB including the newline. A longer line is refused
  without being held whole and skipped to its newline. Image bytes travel as
  `blob` frames of at most 1 MiB raw (base64), sent before the intent or
  event that names them in its `blobs` list, in image order; one blob holds
  at most 8 MiB. A presentation snapshot travels as `snapshot` pages of one
  revision and scope, in order, the last one completing it; the receiver
  validates the reassembled snapshot as the host does before it emits one.
  On the control socket (including the stdio bridge) and WebSocket, a
  connection reads and handles client frames independently of its transport
  writer. Between complete frames the writer prefers independent replies
  such as pongs, mailbox acknowledgements and console reads. Attachment
  boundaries, snapshot pages, blobs and their events, numbered directory
  and terminal output, and picker progress with its final answer keep their
  existing order. The writer never interrupts an in-flight frame to send a
  reply. When ordered output is backed up, the driver leaves further
  observations in the bounded attachment queues but continues handling
  requests and polling console replies, lifecycle advisories, stops and
  attachment ends. The host fences an ended attachment before forwarding
  another intent to it. A stale intent can receive `not_attached` before
  `moved` or `detached` while earlier observations still await delivery. Terminal
  replies, refusals and unknown outcomes stay FIFO because a refusal or
  unknown outcome can belong to a terminal operation.
  Snapshot pages target 1 MiB of encoded row payload. An indivisible row
  can occupy a page alone up to the existing 8 MiB row limit, and the
  target grows when needed to stay within the 64-page bound. The line
  and whole-snapshot bounds still apply. Snapshot pagination and encoding
  use two background slots and at most one inline fallback per connection.
  Each snapshot holds one ordered position; the
  writer takes only its next page after the preceding frame finishes.
  Pending pages have their own snapshot bounds and never charge the live
  output byte cap all at once. The driver coalesces at most 32 small
  observations or 256 KiB per drained ordered batch, checking the byte
  budget after each observation. Snapshots and transcript patches take
  separate turns, including during initial replay.
- **Handshake.** The client's first frame is `hello` (protocol version,
  binary id and capabilities). The host answers `welcome` (version, binary id, host
  generation, capabilities, the required principal-specific `extension`
  (explicit null for an extension-free or single-session host), and, as
  `session`, the session it serves: its
  id, its tree id and its root node's address, which an attach to the root
  names; the tree id is the session's durable tree, not always the session
  id; a host of many sessions names none, below) or
  `refused` with `version_mismatch`, `malformed`, `busy` or `unavailable`
  (the session could not be opened, with why), and closes. The version must
  match the serving endpoint exactly, without negotiation. The session
  opens before Welcome, so any failure before dispatch, including
  `plakd agent --wire v2`, is that
  `unavailable` frame and never a JSONL record. Its detail is the failure's
  own text only for an authenticated peer (stdio's parent process, a web
  client past its gate); before authentication it is the fixed `the session
  could not be opened`, since a failure can name state paths, accounts and
  sessions. A client that sends no `hello` within 10 seconds is refused
  `malformed` and the opened session is quit and joined, so a silent peer
  never holds it; a terminating signal during the wait, or later, ends the
  connection the same way. A session that ends on its own ends its
  connection with `bye`, whether or not the client still reads. A connection serves the session its welcome
  names until that session switches to another (a new-session operation, a resume, a
  rebind): the host then ends the attachment with `moved {attachment,
  node, request_id?}`, naming the new session's root and, when a session
  request caused the switch, that request's client id, and the client
  attaches that node fresh on the same connection. The new session's opening comes before the
  binding that names it, so the host holds what follows a session opening
  until that binding: none of it reaches the old attachment (an opening
  too long to hold, past an attachment's capacity, ends the old
  attachments with `resync_required` before any of it; an attachment made
  before its binding takes nothing, not even its snapshot, until the
  binding ends it with `moved` or, when the opening was the served
  session's own, `resync_required`, and the next attach takes a fresh
  baseline), and what the
  next attach snapshot does not carry (an open notice, an answer before the
  next session's first window) follows the `attached` answer of each moved
  connection's next root attach, an answer to one connection's intent to
  that connection only. A connection attached to nothing at the switch
  gets the attach snapshot only. A switch whose new root cannot be read ends the connection as a
  leaving client's does.
- **Local faces.** Remote unless the acceptor marks local. Remote faces
  cannot check build, probe, accept/refuse reload or see the installed
  path and probe output (chapter 04 section 4.6). Filter local-only
  build/reload/lookup observations before sequencing or replay.
- **Requests.** Each client ID gets one response. Mailbox acceptance
  is not execution; effects arrive as observations. A refused request
  did nothing; unknown outcome is separate. Moved names a replacement
  root for a previously advertised address. Exact operation and refusal
  enums live in host-protocol and product wire types.
- **The session directory.** A host of many sessions serves its sessions
  by id on one connection, which holds at most one node attachment and at
  most one host attachment; the welcome names no session, and the node an
  attach names comes from the directory's row, never guessed. Its requests
  are `list_sessions {workspace?, runner?, include_archived?:false}` (a one-shot read, answered `sessions
  {rows}`, newest first), `watch_sessions {include_archived?:false}` (opens the host attachment,
  answered `watching {attachment}`; a second is `one_in_flight`),
  `unwatch_sessions {attachment}` (`detached`), `new_session {runner, workspace,
  profile?, template?, model?, request_id}` (`created {session, node, environment}`) and
  `release_session {session}` (`released`, or `resident {reason}` with
  `work`, `processes` or `attachment`). The host attachment
  takes `directory {attachment, seq, snapshot, rows}` frames, its sequence
  from 1 as an attachment's events: first a snapshot of every row, which
  replaces what the client holds, then the rows that changed. A row names
  the session, its root `node`, its `title`, `workspace`, `profile` and
  required `created_at` and `updated_at` (Unix seconds), its `residency` (`dormant`, `opening`,
  `resident` or `releasing`), its `activity` (`idle`, `busy`,
  `held_after_loss`, `continuing` or `stopped`), its
  `live_work {children, processes, held_children}`, its tools'
  `environment` (`host`, the host process's own, or `cli`, another
  process's that holds the session) and `hosted_elsewhere {host_name,
  binary?, pid}` when another process holds it. A node attachment whose
  session stops being resident on the host ends with the host frame
  `detached {attachment}`, and the next attach opens the session again. An
  attach of a node in another session's tree moves the node attachment only
  once the new one is made, so a refused one leaves it; the other session is
  opened first, as any attach of a dormant session opens it, so even a
  refused attach can leave it resident and running a continuation it owed. A
  connection that serves one session (`plakd agent --wire v2`, the embedded
  single-session host's) refuses every directory request `unsupported`. A host of many
  sessions uses the hosted `SessionHost` in `plakd_core::hosted::host_service`
  over its
  product's stores (`HostSessions`: the rows, the newest session of a
  tree, an open, an open's refusal and a create), and each of its
  connections a `HostConnection`. The node an attach names finds its
  session there: a resident session whose tree it is, else the newest
  session of that tree in the stores, opened first when dormant. The
  connection's node attachment is one `WireConnection` on that session's
  shared service; it holds the session resident from the moment the
  session's slot hands it over until the connection holds no attachment
  there, so an idle release never takes a session between its open and the
  attach, and a connection that detached keeps nothing resident. An attach
  of a node of another session ends the old attachment only when the new
  attachment succeeds. On buffered transports, attach preparation, including
  a dormant open, runs outside frame handling; the connection can still
  answer control requests while it waits. One preparation runs at a time,
  with up to four more attaches queued per connection. Accepted attaches finish
  in request order; an attach beyond the queue limit receives `backpressure`.
  Once the root is resident, each attach preparation waits for a coherent
  viewport cut up to the readiness bound (`attach::VIEWPORT_CAPTURE_WAIT`).
  On buffered transports it waits for publication off the frame-handling path
  and cancels the wait when the connection leaves or a release is requested.
  If a page is available but no root baseline has been observed, preparation
  requests one through the shared root repair. A page invalidated by a
  transcript reset while waiting for publication is discarded and captured
  again within the readiness bound. Once prepared, a viewport that cannot be
  installed has one fresh preparation. If no coherent cut arrives within the
  bound or the recaptured viewport cannot be installed, the attach answers
  `session_unavailable`. The host logs the reason without transcript content,
  at most once per session per warning interval (`attach::VIEWPORT_WARN_INTERVAL`).
  If a dormant open needs a new resident driver and the host is at its
  resident limit, the open is refused with `session_unavailable`; it is
  not queued to wait for a resident driver to release.
  If a lifecycle change retires the prepared actor before delivery, the host
  prepares the same attach one more time before serving the next queued request.
  If archive won, it serves the archived read-only view.
  If a connection leaves during an open, the host asks the
  new actor to release as soon as it has no other reason to stay resident.
  An already resident session uses
  the live service without opening a store. For a nonresident session, the
  host reads only the archive flag before choosing a live open or loading the
  archived read-only view. Directory requests do not open dormant sessions.
  The startup scan below is separate recovery authority.
  The host seeds one in-memory summary per session from storage at startup.
  Product and tree commit notices update affected summaries; residency,
  observation and runner changes wake directory watches. A repeated tree
  image at the same revision with the same directory facts does not cause
  another store read. Tree notices do not refresh runtime activity revisions;
  product-record notices already carry that invalidation. Mutations do not
  wait for publication. Local notices coalesce by key. A sibling product
  process can send a bounded, best-effort private presentation notice, which
  names changed facts but conveys no admission or write authority. Every
  15 seconds, off the connection, the directory checks data versions on
  persistent read-only product and tree connections. Unchanged versions skip
  database scans. Changed versions are reconciled against narrow fingerprints
  so only affected rows are refreshed. The same check detects config, trust
  and project overlay edits and retries failed projections or a failed gap
  rebuild. Observed external holders have their process locks rechecked
  every 250 ms independently of notice traffic, so a crash can clear a
  holder without a release notice. Both directory watches and
  one-shot lists read memory without opening a database, loading an agent
  tree or taking a store write lock. There is no periodic full directory read.
  A row gone from the directory is said by a fresh snapshot.
  A wire creation profile is an exact listed built-in or user profile id,
  never a trimmed spelling, path or CLI alias. Profile is mutually exclusive
  with template/model overrides; malformed combinations fail before creation.
- **Placement and attention.** Every directory row carries `runner
  {name,runner_id}`, `runner_status`, `needs_operator`, `activity_seq` and
  `archived`. Local is explicitly `{name:"local",runner_id:"local"}` and
  means the host, not the client. Workspace identity is `(runner_id,path)`;
  runner filtering precedes directory limits. A status is tagged `status`:
  `unknown`, `ready` or `blocked {reason}`; reads project cached readiness,
  never wait for SSH. `needs_operator` is independent of busy activity and
  aggregates unresolved approvals, credential waits and context-capacity
  decisions across all resident nodes. It also marks current, non-archived
  sessions with pending work for a node waiting on a root pause cause, consent
  after owner loss under `hold`, a lost continuation that requires a fresh
  Resume even under `continue`, or child recovery. A recovery pause for the
  very turn that an automatic or already consented continuation will replace
  does not ask for operator attention before admission unless preparation of
  that pending continuation was refused. The host records that refusal
  against the exact continuation and the attention notice offers Resume after
  loss to retry, or Stop to leave the turn interrupted. The refusal pauses
  ordinary wakes only while that decision is pending, including for a planned
  handoff. Admission or Stop retires the refusal without hiding any independent
  pause (chapter 03 section 14.1). The continuation
  submission itself is not counted as a queued wake. This part can be read
  from durable facts even while the session is dormant. It does not count
  unrelated mail to runnable nodes, and it does not decide admission or
  continue a turn. Inspection does not apply the custody-take reopen law
  to a tree snapshot to infer an owner loss. It is also
  true for a resident row whose root turn itself is running while the row's
  runner status is `blocked {runner_unreachable}`: that turn may be waiting
  on its placement (spec 01 section 8.4) until automatic release after reconnection
  or Stop. A child's held placement or deferred seal also sets attention,
  without overwriting the root's own runner status. Merely having live or
  parked children on available placements does not set it. A live child
  turn shows the placement wait label only while held, never on permanent
  refusal; this uses no new wire field. The label is defined in
  crates/hosting/plakd-core/src/hosted/runtime/child_live.rs:249.
  Activity stays `busy`, the runner status keeps its `link_lost` or `reconcile`
  phase, and `activity_seq` does not advance for this. The host log names a
  failed inner reconciliation operation when known. An admission refused at
  that operation names it in the existing `session_unavailable` detail.
  No field, client protocol or duration is added. A refused
  placement (`not_paired`, identity, version, configuration) is not a live
  root hold: its calls end with the refusal. An unavailable child's deferred
  seal or recovery debt still needs attention. Node-to-node
  questions are not operator decisions. `activity_seq` is the session head's
  durable checkpoint revision (zero before runtime creation), never a feed
  cursor, lease release, directory sequence or metadata timestamp. Every
  NodeView carries its own saved runner identity, decorated by the host with
  the lexically first configured alias, `local`, or the saved id if removed.
  Live-table contention keeps the last-known operator-attention value for
  that resident tree, rather than publishing a false cleared state.
  The summary resolves config and the profile catalog per distinct workspace
  context (including trusted project overlays for local rows; remote rows stay
  home-only). Its checkpoint revisions come from read-only runtime inspection
  during updates, not during listing. Rows whose activity or holder cannot be
  read are omitted, with one content-free diagnostic per session per host run.
  The summary does not fabricate idle, held or unheld verdicts. Other per-row
  failures use activity revision zero, unknown runner
  status and custom profile with a roster difference as needed; no individual
  row failure freezes the directory for other sessions. These display
  fallbacks never admit an open or execution.
  On the root attachment, the existing `PendingContinuation` observation
  continues to report unread root results, questions and unannounced process
  exits. `auto_continue_paused` also marks a root pause with pending work
  that needs a new prompt. Holds and child recovery keep their own actions. A
  current, non-persisted host warning row supplies the reason, the number of
  pending items and the action; the root attach snapshot includes it if it
  still applies. Use Resume after loss for a held continuation, a new prompt
  for a root pause (a prompt also supersedes a root loss hold), and the affected
  child's recovery action (section 4.5a of chapter 03). An alert
  clears once the blocker or its pending work clears. The host logs one
  content-free WARN on entering the state, at most once per minute per
  attached session, not on each idle tick or mail arrival. Wire schema and
  protocol version do not change.
- **Open admission.** Every open freshly validates its saved runner and
  canonical workspace before starting a mutable runtime. This includes local:
  an unready home-local daemon never silently becomes direct execution.
  A placement hold never admits work: an open, creation or automatic wake
  against an unready placement keeps its typed refusal or deferred startup,
  and only a node already live when its placement went unavailable waits on
  it in memory, releasing automatically after the reconnect barrier.
  The synchronous opener retains its typed placement refusal as process-local
  error metadata; the host does not reconstruct refusals from rendered prose.
- **Stop effects.** `stopped {runner_pending}` certifies durable host-side
  cancellation before physical runner settlement.
  Signalled children count as live work until they retire, at which point a
  watch publishes the changed directory row, so `list_sessions` immediately
  after `stopped` may still count them.
  Dormant cancellation uses only the saved placement's non-admitting recovery
  ports, including when its runner is blocked, unconfigured or has never bound.
  The root stop and child
  wake suppression commit before any child/root process stop is attempted.
  Unavailable settlement returns success with `runner_pending:true`; the
  original durable intent keys remain owed across reconnect/restart. An owned
  fresh reconciliation must finish before readiness reopens, even when a
  previous picker probe was already in flight. No continuation is admitted to
  settle this debt, and repeated stop does not mint a new stop intent.
  When the runner-pending barrier/link proxy is true, an already-recorded
  cancellation may be acknowledged without taking any head lease, whether or
  not reconciliation currently owns one. It still repairs the idempotent host
  controls, queue pause and descendant interruptions under tree custody. This
  requires the same current session/branch and no later accepted submission.
  Ready runners and new cancellations still acquire ownership; every open
  failure refuses. A settlement attempt that fails always closes readiness,
  including a repeated intent on a previously Ready runner.
  The flag is sampled after that commit from the root's runner services and
  the saved placements of descendants with recorded stops: true means an
  unavailable link or reconciliation barrier leaves runner stop effects
  unresolved, never proof of process death. Stop effects on an unavailable
  child placement remain owed there and do not block ready placements. A
  reconnect/restart reconciles recorded stops without inventing another owner.
- **Creation options.** `session_options {workspace?:{runner,path}}` is one
  bounded authenticated read, not a subscription. It returns `options
  {options:{runners,models,profiles,templates,workspace}}`. Profiles reuse the
  shared ProfileRow/ProfilesView DTO and are ungated creation summaries.
  Workspace is null, `{canonical_path,profiles,templates,models}`, or
  `{refusal}`. Runner rows carry canonical runner/aliases, cached status,
  checked_at and blocked_since, roots (null for local), default_workspace,
  newest 20 committed distinct workspaces and at most 200 discovered checkouts.
  Discovery entries are `{path,repo:null|{name,head,commit}}`, without remote
  URLs; HEAD is tagged `kind`: branch{name}, detached, unborn{name} or
  unavailable. Unborn/unavailable have null commit. Request-scoped
  `options_progress {request_id,runner,phase,row}` frames report phase changes
  and one completion per runner before exactly one final answer. Null phase
  means queued for a probe slot; phases are ssh, daemon, bind, options,
  discovery, reconcile and link_lost. Inner reconciliation operations do not
  add progress phases; a workspace request refused at a known inner operation
  names it in the existing `session_unavailable` detail. Cache/probe
  deadlines do not cancel admitted reconciliation effects; create/open
  always validates afresh.
- **Draft identity.** Wire `intent` accepts optional sibling `client_id`, a
  canonical lowercase hyphenated UUID4. The multi-session host requires it
  for prompt, follow_up, steer and mail_topology_node; the single-session
  local acceptor ignores it. Shared Draft and SessionIntent bodies are
  unchanged. Reserve the id alone atomically host-wide, digesting session,
  target, intent kind and exact body/images. Changed input is malformed.
  Mailbox entry answers `accepted {duplicate:false}`, not durable admission.
  During a long scheduled compaction, a further draft can remain deferred in
  that mailbox without a queue intent or durable verdict. Its pending UUID
  is not evidence that the text was saved. Conversely, the already admitted
  item that triggered the compaction remains a durable queue intent until its
  own command is accepted; neither a compaction dispatch nor a crash consumes
  it. Correlate queue items by id, revision and text, not their position or the
  total number of provider requests.
  Identical pending input refuses `draft_pending {client_id}`. Before
  delivering DraftAccepted, retain the durable verdict independent of the
  originating connection; only that state answers `accepted {duplicate:true}`
  without enqueueing. `Sender::answering` windows are nested: neither an
  answer-prefixed boundary nor its reopen frees the interrupted submission.
  Only that submission's accepted/rejected verdict, addressed answer-window
  error or navigator-unavailable refusal resolves its pending reservation.
  A service ending without a verdict leaves an unknown outcome; it is not
  proof of non-admission. Unwindowed background error notices are not draft verdicts;
  synchronous draft refusals, including archival, emit DraftRejected.
  Rejection, pre-admission refusal and mailbox drop free
  the reservation. Keep admitted ids for the host process lifetime without
  TTL/LRU; pending plus admitted entries are bounded at 100,000, with
  `draft_registry_full {limit:100000}` for new ids and duplicates still usable.
  Accepted/rejected/restored events may echo origin in optional event-envelope
  client_id, never stored/shared bodies. Refusal, edit, restore or pull-back
  ends a submission identity. Do not automatically resend an unknown outcome.
  While host_generation is unchanged, the shared client library exposes an
  explicit check/resend of the same client_id, session, target and exact
  payload: `draft_pending` means
  wait for a verdict, and `accepted {duplicate:true}` confirms admission
  without enqueueing again. A client check gesture follows separately;
  this is not yet a product UI action. Do not mint a new id for that check.
  Reconnect refreshes attachments and baselines, not effects. A changed host_generation
  loses the registry and requires reconciliation
  against queue/row evidence, not a cross-restart exactly-once claim.
- **Quit and stop.** A `quit` intent never ends a session that outlives its
  clients. On a child attachment it is that attachment's detach, on any
  connection. On a root attachment of a host whose connections detach when
  they leave (`plakd host`) it is the
  attachment's detach too, and the session runs on; only on `plakd agent
  --wire v2`, whose one connection is the session's only client, does it
  quit the session. Either detach answers `detached`. Stopping a session's
  work is its own request, `stop_session {session}`, which names the
  session rather than an attachment, so a session nobody attaches can be
  stopped; any face may send it, remote ones included (chapter 04 section 2.10).
  A host serves it only for a session it serves (any other is refused
  `unknown_session`), one in flight per connection (`one_in_flight`), and
  logs each with the connection's face and login. A host of many sessions
  accepts any named directory session without requiring an attachment.
  A resident target uses its existing actor and retains a residency hold
  until settlement, without moving the requester's current attachment.
  A dormant target is stopped under tree custody and a lease-only root head,
  without opening a driver, attaching a node or admitting a continuation.
  A stop waiting on a slot that changes session is refused rather than
  silently redirected to its successor.
  Dormant async stop effects are bounded to half the negotiated root lease
  period; after cancellation commits, an unfinished runner stop is
  `stopped {runner_pending:true}` and remains owed under its original intent
  while reconciliation takes a fresh fence. Durable-store or ownership
  failures for a new cancellation still refuse; no answer invents process
  termination. Retrying an already-recorded pending stop does not take the
  reconciliation lease. A new stop against another live holder is refused
  under the same authority checks as an open. A concurrent stop settlement may
  therefore return the existing terse ownership refusal rather than a distinct
  typed "stop settlement in progress" cause;
  an unknown session is `unknown_session`. Its answer comes even when the node attachment ends
  first: the session connection, and its hold on the session's residency,
  stay until the stop is answered (at most 90 s), and only then let the
  session go; a pending session request of the ended attachment is
  answered `not_attached` at once. The stop enters the
  session's mailbox in arrival order. A running root turn takes it at
  once, and a workflow observes it as it observes the operator's
  interrupt, leaving the rest of the stop until the workflow ends. Either
  way child-wake suppression is written first. That suppression is what
  refuses a child wake, and it holds until a later root turn is admitted:
  a prompt is that admission, so a child result after the prompt wakes
  the root, and until then a child result does not. Then every running
  or held child is interrupted with cause `stopped`. On a running root
  turn those children are signalled and not joined, so the turn's cancel
  is not held behind their retirement; the idle boundary joins it. A
  child that has not retired within the host's release bound after the
  tree's stop records are durable does not fail the stop. The root's
  `interrupt{stopped}` is recorded next, and only when that turn's
  terminal is not already applied, so a turn that finished is not
  anchored `stopped`; background processes are stopped with it, and only
  then is the turn's cancel requested. At the idle boundary the same
  suppression and tree stop run again for anything still in flight,
  then the queue's drain is paused and background processes are stopped,
  and last the session ends what would continue by itself: a held or
  pending root continuation after a loss (recorded `stopped` on the
  loss's turn, its prepared submission withdrawn), a transient resume and
  a host continuation. The root record is the commit point. Before it,
  a lost host is an ordinary loss. After it, with no root turn admitted
  since, the whole tree reads stopped and nothing continues by itself
  under either loss policy. A planned handoff or a later cascade does
  not replace `stopped` on a child while no turn of that attempt was
  admitted or bound after the stop; a child resumed onto a later turn
  is interrupted again, and the handoff continues that turn once. A
  prompt, mail or a Resume resumes the work as after any interrupt. The request is answered `stopped` only
  once all of that is durable. The settle wakes the connection, before
  the stop's notice, so the answer does not wait for a later frame. It is
  refused `session_unavailable` with why when a record could not be
  written, when the session ended between taking the stop and settling
  it, or when the stop did not finish within 90 s; `backpressure` when
  the mailbox could not take it; and `disconnected` when the session's
  actor is gone. A repeated stop writes nothing new and answers `stopped`.
  The connection that asks holds the session resident
  (residency in a host, below), so its stop never races the session's
  idle release: a session dormant when its client connects is opened again
  for that connection, and its stop reaches the reopened session. A
  dormant session holds no running or pending work, since any of it keeps
  a session resident; what it can hold is a root continuation or children
  held after a loss under `resume_after_loss = "hold"`, which the reopen
  leaves held and the stop then records `stopped`.
- **Residency in a host.** A host that releases idle sessions keeps a
  session resident while anything needs it: a turn, a queued or deferred
  command, recovery debt, a pending continuation (a transient resume, a
  lost host's Resume, a host-authored continuation), a background process,
  a resident child in its tree, or an attachment. A parked child waits on
  its parent and keeps its live session, so a tree with a parked child
  stays resident. Once none has held for the idle release, 300 s, the
  session's own actor releases it through its joined quit: its runtime
  lease and holder record, then the root's hub entry, and the tree's
  custody last, since nothing else in the tree is resident. An
  idle receive timeout can make that decision even if a scheduled tree and
  child-wake check found nothing to run. Admitted work and pending
  continuations, including a child-wake batch still coalescing, take
  precedence. An idle wake check reads the joined pause and suppression
  controls without rebuilding the transcript. Every
  condition is read in the actor when it decides, so a job terminal or an
  intent racing the timer is never lost: it lands before the decision and
  keeps the session, or after the release and opens it again. The decision
  ends by marking the session releasing, in the one atomic step that finds
  it with no attachment and no connection's hold
  (`host_service::AttachmentCount`); after the mark the session takes
  neither, and an attach to it is refused `node_retiring`. Every attach and
  hold also advances a generation in the same word, as does withdrawing a
  release asked for now, and the actor marks only from the exact word it
  read before the receive whose timeout led to the decision, so a client
  that attached, sent an intent and left again in between still keeps the
  session: its intent was accepted and runs. A host's `release_session`
  asks the actor to decide now rather than after the idle release
  (`AttachmentCount::request_release_now`); every other condition stands. An
  attach racing the timer therefore either comes first and keeps the
  session, or finds it released. An in-process face's session (`plakd agent`,
  `plakd run`) is never released for being idle. A host serves each session
  through a slot (`host_service::wire::SessionSlot`), resident (the host
  worker and the wire service its connections share) or dormant (the
  session id): a released session's worker is joined, and the next trigger
  opens it again by id. A trigger takes its connection's hold under the
  slot, and the connection keeps it until it ends; a trigger that finds the
  session releasing, or the release joining, waits for the release to
  commit, then opens the session, and is never handed the releasing one.
  A release that does not join within 60 s fails the trigger that waited
  and leaves the slot dormant while the old worker runs on to its end; the
  next trigger's open is refused while that worker holds the session's
  lease, so a slow release never yields a second live session.
- **Session requests.** `retry_attach` (re-resolve the binding and open the
  session again), `resume_session {session}` (switch to one of the user's
  sessions) and `rebind {cause}` (carry the history into a new session on
  the current root binding) each name the requester, the connection's root
  attachment, and a `request_id` the client chooses, unique among its own.
  A child attachment is refused them `refused_for_role` (rows `readiness`
  and `workflow`), and a connection has one in flight (`one_in_flight`).
  They act on the user's own sessions, so a remote face may send them (chapter 04 section 2.10). The
  response comes when the request is settled: `moved` with the new root,
  just before the requester's own `moved` frame, or `session_unavailable`
  when the session could not be opened and the served session is
  unchanged (except a carry already committed, described below). A request whose attachment ends first is answered
  `not_attached`; it may still take effect, and every `moved` it causes
  names its `request_id`, on every connection still attached. Client ids
  are unique only per connection, so the response answers the connection
  whose attachment asked, never another that used the same id. The session host serves `resume_session` as the
  session's own resume; `retry_attach` and `rebind` reopen the session,
  which only the owner of the session worker can do, so a host
  that does not own its session workers (`plakd agent --wire v2`)
  refuses them `session_unavailable` and keeps its session.
  `plakd host` owns its session workers: an actor-side, process-local release fence
  refuses a running turn, child work or background processes without stopping
  them. Once admitted, the host joins that exact worker before re-resolution
  (`retry_attach`) or the existing durable history carry (`rebind`). No wire
  operation or version is added. The slot serializes release and reopen,
  and a stale request cannot operate on a replacement actor.
  The actor acknowledgement is bounded by the release-join budget (60 s).
  Expiry cancels the uncommitted fence, clears the reopening state and
  returns `session_unavailable`, keeping the same session served and its
  worker owned by the resident slot. The actor checks cancellation atomically
  when settling the fence, so a cancelled fence cannot quit later, whether
  it resumes idle, busy or with processes. If settlement wins that race,
  the worker owner takes its outcome and joins a successful release normally.
  No timed-out carry is performed.
  Every viewer receives `moved` and reattaches fresh. A failed carry reopens the source;
  a committed carry is never undone if its target's open fails: the target
  remains the slot's dormant session, viewers are told its root, and the
  request returns `session_unavailable` with the open's failure.
- **Observation classes.** Every observation is one class. A **state** is
  broadcast as the latest value of its kind and is part of the attach
  snapshot. An **event** is broadcast as it happens; a *required* event is
  never dropped (an attachment that cannot take one gets
  `resync_required` and is detached), a *droppable* one may be coalesced or
  evicted and is repaired by a resnapshot. Repair waits for room in the
  attachment queue and permits at most one snapshot ask per attachment and
  transcript scope within a five-second retry window; an unanswered ask
  re-arms after that window on consumer or observation progress, even without
  new loss. A baseline clears losses it supersedes.
  A saturated or slow client cannot create a resync feedback loop in the
  session mailbox. An **addressed** observation
  goes to one attachment only: the answer to its own request (draft and
  queue-edit verdicts, steer acknowledgements, call detail, the navigator
  and resume lists, tool-invocation origins and correlation resets, and the
  storage refusal of its own action) or its own presentation baseline
  (snapshots and keyed patches). An extension
  verdict that finishes after `moved` follows only that requester's next root
  attachment on the same live connection, in the same host generation. The
  private requester identity continues across that handoff, not across an
  ordinary detach, reconnect, another viewer or another host generation;
  matching a session or node alone never transfers an answer. A requester
  that leaves without following its handoff has no recipient for a late reply.
  The replacement receives each reply once, whether it arrived before or
  after the reattach. An extension
  observation is a state when it is latest-state and a droppable event
  otherwise, unless the extension says. Every v1 required kind is a state or
  a required event, except the navigator's answers, which are addressed.
- **Events and reconnect.** An `event` carries its attachment, the
  attachment's sequence number (for gap detection only), its class and the
  observation. Every attach is a fresh attachment: a host service never
  reuses an attachment id, and each attachment's sequence starts at 1, so
  a client that reconnects to a new connection (whose service may number
  its attachments from 1 again) resets its sequence on every `attached`
  answer. No event of an attachment is sent before its `attached` answer.
  A reconnect is a fresh attach: nothing is replayed, and the
  attach snapshot carries every state and re-emits, as its event, every
  approval still pending and the credential wait that holds, so a client
  attaching after either sees what it must answer. A receiver derives an
  event's class from its observation and refuses one sent with another.
- **Bounds.** A connection holds at most 10 blobs and 40 MiB of blob bytes
  before the frame that names them; the next request or event drops any
  it does not name. A snapshot takes at most 64 pages and twice the
  presentation byte bound.
- **Host service.** `plakd_core::hosted::host_service::HostService` is one
  session's side of the wire, the only consumer of its observations and the
  only sender of its attachments' intents; `plakd agent --wire v2` speaks
  through it, and JSONL v1 is one of its faces (below). One wire
  connection's side (the handshake, its one attachment, the answers to a
  child's mail, the frames it writes) is
  `plakd_core::hosted::host_service::wire::WireConnection`, which carries
  lines over any transport; `plakd agent --wire v2` drives it on stdio. An attachment
  targets the session's root or a child of its tree (node attach, below);
  any other node is `unknown_node`.
  Every intent carries its attachment as its origin beside the client's own
  correlation, and the `IntentStarted` that opens the session's answer
  window names both (`attachment:<id>` or `attachment:<id>:<client>`); the
  attachment gets back only its own correlation, and the addressed answers
  until the next `IntentStarted` go to it. The host treats an intent as a
  command whose verdict it reports (an accepted approval) only when the
  client gave its own correlation; the origin alone is not one. An answer
  inside a window no attachment opened (`IntentStarted` without an
  attachment, or before any) goes to every attachment. A publisher that
  answers after the host moved on (a call-detail read, a usage refresh, a
  profile apply's finish) answers in the window of the intent it serves:
  when another window opened since, the session sends that intent's
  `IntentStarted` again, then the answer, then the `IntentStarted` of the
  window it interrupted, or one without a correlation when a correlation
  reset closed that window. A transcript observation (snapshot, keyed patch,
  stream) goes, whatever its class, to the attachments holding its scope: the root's to
  all, an agent's to those that opened it. A root snapshot produced for
  attachment repair at the already published revision goes only to
  attachments waiting for a baseline. To include pending live rows, the
  publisher first advances the revision with an ordinary patch without ending
  the streams, then replays that revision to the waiting attachments. Healthy
  holders get the patch, not the snapshot. An advancing snapshot goes to all
  holders. The session serves one agent
  transcript: its first holder's open reaches the session, a later holder's
  open asks for a fresh snapshot of it instead, and only its last holder's
  close reaches the session; a scope change takes effect only once the
  session took the intent. The service keeps, for the session that last
  opened (`SessionOpening` or `SessionOpened` forgets everything kept
  before), the latest state of each kind, the root snapshot with up to 64
  patches and at most 8 MiB of encoded patch data after it, the approvals
  asked and not resolved, and the credential wait that holds. Only the root
  scope has a replay cache; agent scopes open or resnapshot from the session.
  The root snapshot and patch payloads are shared across attachment queues,
  with sequence numbers and delivery state kept per attachment. A clear or
  either replay limit drops the kept baseline as a whole. Without a kept
  baseline a new attachment asks for a fresh one (the attach fails if it
  cannot ask), and it receives no root patches until a snapshot arrives. A
  root attach whose kept baseline and patch chain precede live previews also
  asks for a fresh baseline instead of replaying the older view. It takes no
  root prose or reasoning previews until that baseline is queued, so the new
  viewer sees the prefix before the subsequent deltas.
  Applying a root patch or a complete root baseline with its retained patch
  chain accounts for all assistant and reasoning text previously sent to the
  attachment within the bounded keyed view, except text discarded on retry or
  refusal or retired by clear or session switch, so the client may drop its
  raw preview at that boundary.
  The service keeps one outstanding automatic repair request per scope,
  and attached root resync requests share it;
  unanswered requests are eligible for retry after five seconds. A repair
  from retained data requires a current keyed view, is not queued behind
  another baseline of the same scope, and is limited to one replay per
  attachment per five seconds.
  An attachment's queue starts with the kept observations. A wire attachment
  charges all queued observations, including those retained at attach,
  against 64 MiB of sized JSON and queue-entry overhead. The kept observations
  do not count against the separate 4096-item live queue limit.
  A newer snapshot removes queued snapshots and patches of its scope,
  then takes its turn after the surviving observations; output already
  handed to the writer is not replaced. Neither attach-time nor queued
  repair baselines consume event sequence numbers; retained replay patches
  still consume numbers starting at one. A droppable event evicts the oldest
  droppable one (its
  sequence gap shows the loss) or is itself dropped; a state replaces a
  queued state of its kind, taking a fresh sequence number after what came
  before it. When the queue runs out of room, it can discard a scope's
  queued snapshot and patch chain rather than grow, withholding further
  patches until a fresh snapshot fits. A state, required event or
  non-transcript addressed answer that still finds no room drops the
  attachment, whose queue becomes one `resync_required` and which takes
  and sends nothing more.
  At each `attachment_status`, `states_replaced`, `events_dropped`,
  `deltas_evicted` and `patches_skipped` partition the missing numbers
  through the writer's last committed event. A loss beyond that event
  becomes reportable when a later event commits; a trailing loss does not
  yet form a receiver-visible gap. `seq_gaps` counts discontinuities, not
  individual numbers. A buffered writer may report an earlier committed
  prefix than the receiver has seen; compare to the first `seq_gaps`
  discontinuities of that attachment. Queue length and bytes are current
  producer gauges, not writer commit markers.
  An individually oversized wire patch takes the same repair path. Other
  observations keep their order and the transport stays connected.
  Droppable stream and legacy row loss does not trigger a repair while a
  keyed chain is intact; the next keyed patch reconciles the view.
  Other transcript gaps are repaired at a take or observation from usable
  retained root data or by asking for a fresh snapshot of the scope.
  Content of a transcript the
  session's own observation mailbox dropped before the host service took
  it is lost to every holder: each attachment holding that scope is ended
  with `resync_required` once per loss, the kept root baseline goes with
  it, and the client's next attach asks the session for a fresh one. The session's presentation
  baselines and revisions are one set its publisher keeps for every
  attachment, which is sound because each attachment's gaps and their
  repair are its own. The session never waits on an attachment.
- **Node attach.** A child holds only its transcript; first holder
  opens, later holders resnapshot, last detach closes. An already held
  different agent scope refuses both child attach and root transcript
  open. No root state, events, answers, approvals or waits cross into
  child scope. Attachment follows node through recovery. Only addressed
  child answers enter the requesting attachment's correlation-prefixed
  window; replay only the transcript. Busy/full projection writes use
  exact read-only fold without advancing cursor.
  Prompt/follow-up use deferred and steer urgent text-only tree mail
  from the root, only to reachable nodes. Acknowledge after durable mail,
  report delivery/applied later and keep mail durable pending recovery.
  Interrupt runs on the tree executor even while root is busy or node
  awaiting recovery; a dropped interrupt receives refusal. Other controls
  go via root mailbox, wait behind workflows and keep node scope. Quit
  detaches, never closes. Background/stop affect only node's own calls
  and jobs. Usage combines projected node ledger and cached allowances,
  not host-measured child time. Call detail and resync are node-local.
  Unsupported controls including approvals and invoke_tool refuse by
  role. Distinguish closed, retiring, unreachable and unknown; quit
  still detaches.
- **Faces.** JSONL v1 and attached commands attach through HostService
  before the initial observation. The service names no root node and
  retains no mailbox sender. Intents keep attachment, correlation, urgent coalescing,
  workflow single-flight, hooks and storage interruption. Detach frees
  agent scope without ending session. Session mailbox bounds slow
  readers; preserve unknown correlations. JSONL refusal gets a
  correlated error, not stream closure. Root-only process state includes
  visible running/stopping and recently ended rows; missing initially
  means empty. Publish changes, coarsen elapsed to seconds, and reset
  on clear/open. Child attach and JSONL v1 omit this state. Wire v2
  redacts commands/tails as tool display including truncated private
  keys; JSONL v1 job lifecycle retains runtime display (section 4.3.2;
  chapter 04 section 2.10). Promptable is root-only passive maintenance,
  with no answer window; JSONL does not send it.
- **Serde.** Refuse unknown fields. Intents/observations are snake-case
  tagged objects. Malformed JSON or wrong types that cannot decode as
  a client frame are protocol errors, not decode-hook refusals. Decode
  only validating snapshots/patches; images are base64.
- **Schema.** `plakd agent`'s build publishes its own wire v2 schema: the
  supported `plakd wire schema` command, available in ordinary release builds,
  prints one JSON Schema (draft 2020-12) document without opening
  product state or a session,
  with the build's `wire_version` and binary id, `client_frame` and
  `host_frame` (plakd's extension traffic included) and their shared
  `$defs`. It is derived from the serde types themselves (`schemars`), so it
  is exactly what this build encodes and decodes; a client checks its
  frames against the build it speaks to, not against a copy. Every integer
  a frame carries is 64-bit at most: a reader decodes a frame through
  serde's tagged content, which has no 128-bit integers.
  Each release attaches the schema generated by each target's exact binary as
  `plakd-<version>-<triple>-wire-schema.json`, with checksums and provenance
  (chapter 06 section 6.6). Clients match versions exactly; the asset is not a
  compatibility or negotiation layer. The user guide's integration map and
  frame examples demonstrate hello, directory lookup and root attach;
  a test-only socket driver checks that transcript against an offline real host.
- **Client.** `plakous-host-protocol`'s `client` is the typed wire v2
  helper over byte transports (the public stdio bridge, a socket pair,
  the host's socket; plakd's
  `wire_transport::host_socket` connects to that socket only in a
  directory private to the user, when it is the user's socket, and only
  to a peer of the user's own uid).
  It says hello, attaches the welcomed root and follows the host on a
  thread of its own: a refusal `moved` or a `moved` frame attaches the root
  it names and reads the root transcript as lost until its next baseline
  snapshot arrives. A `resync_required`, or an overflow of the client's own
  mailbox, attaches the same root again and reads every transcript the
  attachment held as lost until its baseline: the root, and the agent
  transcript the face opened, which the client opens again on the new
  attachment before anything the face sends. The first attach reads
  nothing as lost: a client that has shown nothing has lost nothing.
  Snapshot pages are reassembled and event images restored, so a face
  receives the session's observations in the in-process receiver's shape.
  What a face has not taken waits in an observation mailbox with the
  session mailbox's rules and bound (512): a state supersedes its older
  value, deltas coalesce, a row or patch it cannot hold is dropped and its
  transcript read as lost, and an observation it can neither hold nor drop
  is an overflow, after which the client detaches and attaches again.
  Sending never blocks: an intent goes on the current attachment, or waits
  in the client for the next while it attaches again, and the host's
  verdict comes later. A refusal is given back with the intent as the
  in-process mailbox's (`backpressure` as saturated, `one_in_flight` as
  duplicate, `disconnected` or `not_attached` as disconnected,
  `refused_for_role` with its row, any other as refused); an intent no
  attachment took within 30 seconds is given back as disconnected. The
  writer reserves a complete encoded intent/blob batch atomically under
  fixed limits of 64 frames and 64 MiB, including the batch being written.
  Intents use at most 56 frames and 63 MiB, reserving eight frames and
  1 MiB for attach/detach, transcript-open and other control requests;
  controls may use the full cap. Control overflow is `WouldBlock`, never
  disconnected: request APIs return the error without queueing a frame.
  Internal control overflow is observable through `try_control_error` and
  retains the specific failed attach, detach or transcript-open control
  until the progressing writer frees capacity. A failed detach is replayed
  before attaching again; a transcript open is retried on the current
  attachment, not by creating another one. Any successfully queued control
  clears the retry/error state; a completed selection supersedes a pending
  control retry. A queued attach first queues any pending detach.
  Overflow wakes control-state waiters even while the writer is stalled.
  It does not end the connection. Intent saturation returns never-sent
  backpressure, never a partial blob sequence.
  The attachment-wait buffer separately holds at most 56 intents and 63 MiB
  of serialized intent bodies, tracked with a running byte total. Size-only
  serialization runs only for attachment-wait admission, outside the state
  lock; already-attached intents are encoded once for the wire.
  At the answer deadline or disconnect,
  queued batches are withdrawn under the same lock that starts writes and
  returned as never sent; they cannot land when a stalled pipe drains.
  Deadline withdrawal removes the entire queued intent suffix in FIFO
  order (including later intents not yet due), preserving control frames.
  An already writing batch is not withdrawn, nor is its later suffix merely
  because that active batch expires.
  A batch whose write began (even partially), with no verdict because the
  connection ended first or 30 seconds passed, has unknown outcome. It is
  never automatically resent. `OutcomeUnknown` carries the exact intent,
  optional client_id and originating host_generation, also for ordinary
  `send`, so library faces can retain identity. `WireSender::send_draft` accepts a retained
  client_id, exact intent and original host_generation for explicit
  same-id check/resend; host responses on `try_response` preserve
  `duplicate`/`draft_pending`. Check expiry/disconnect instead arrives on
  `try_unsent`. A check that returns `None` was never queued and produces
  no additional saturation refusal there.
  Generation mismatch refuses that path; reconcile queue/row evidence.
  `settle` waits, bounded,
  for every verdict. A session request names a client id of its own, and
  its settled answer is the new root or the refusal. One writer thread
  alone writes the transport, so neither the face nor the reader ever
  waits on a write, however large. A root attach refused `backpressure` is
  asked once more. Other attach refusals are returned as responses and
  warnings, keeping the previous attachment when available. An unreadable
  or unknown frame, a mid-stream `welcome`, `refused` or `bye`, or a
  transport that fails ends the connection: the
  receiver reports the disconnect once drained, with why. The client is one
  connection; a new one is a new connect. Either native handle can request
  an explicit detach-only `goodbye`: the sole writer drains queued batches,
  writes `bye` once and half-closes its write side. The request never blocks
  on the transport, admits no later sends and sends no session stop. It is
  idempotent across handles and their later drops. The last handle's drop
  waits up to two seconds for the sole writer to drain queued batches, write
  `bye` and finish its write-half shutdown, or fail/close. This also waits for
  a previously requested explicit goodbye and never sends a second `bye`.
  A stalled writer can outlive the bound: timeout is not delivery evidence and
  does not reclassify writes or cancel a write that already started.
  The receiver stays alive
  to drain observations, responses and delivery dispositions; unwritten and
  started-write classification and the answer deadline do not change. A late
  attach or move after goodbye never submits buffered intents or reattaches.
  Pipe writers close by dropping; a cloned socket supplies its write-half
  shutdown through `Transport::with_write_shutdown`, after the writer finishes
  and without interrupting the reader. `wire_transport::host_socket`
  checks the path for a clear error, then the connected peer's uid
  (`SO_PEERCRED`, or `getpeereid` on macOS), which must be the user's.

#### 4.4.1 Session account choice

A template names a provider kind (chapter 03 section 1); the session holds the
account choice per kind. The root kind's account is the root line head.
Other kinds use the matching entry of `sessions.account_choices` (section 2.6).
The tree stores no session-level choice; each spawn freezes the full
resolved account and template for that child (chapter 03 section 2.1).
Changing a choice does not rebind existing children.

**Fill.** Host `new_session`, `ApplyProfile` (fork, switch, bind) and
`plakd run` / `plakd agent` fill every kind the profile's root and working-set
cards name, before the root's route, wire and probe resolve:

1. an explicit choice wins: `Op::NewSession.accounts`,
   `ApplyProfile.accounts`, an advanced model override's account for the root
   kind, or the CLI's bare `--account` (root) and repeatable
   `--account <kind>=<ref>` (others). Its kind must be its account's vertical,
   the kind must be used, and the account must be Ready;
2. else the kind's bare default slot (`codex`), if Ready;
3. else the kind's single Ready account;
4. else the operation is refused `account_choice_required {kinds}`, each kind
   with every account of it and its readiness, and nothing is created or
   applied.

An invalid explicit choice is `account_choice_invalid {kind, account,
reason}`. A subscription is Ready when its credential is Ready under current
compatibility; an API account is Ready when it has a key. Readiness comes from
the gateway.
It asks for implicit default slots even when the gateway does not list them;
a default slot with no status row is not Ready. A refused listing or status
read, or a missing status row for a listed account, fails admission. A
`new_session` replay also compares its explicit accounts with the
stored choice. Interactive clients show the picker when a used kind has more
than one Ready account; `SessionOptions.accounts` lists every account per
kind with readiness, and allowance is the existing accounts-usage read.

**Import and carry** keep the imported binding's account for the root kind
and fill the profile's other kinds by steps 2 and 3 without refusing; they
never wait on a picker. A kind left unset takes the same best-effort fill when
a spawn needs it and is refused when that fills nothing (chapter 03 section 2.1).
`plakd run` and `plakd agent` with a bare `--account` likewise fill the other
kinds without refusing: their explicit `--account <kind>=<ref>` choices are
still admitted strictly, and a spawn of an unfilled kind fails closed. A
`ProfileRow` carries `account_kinds`, the kinds its root and cards name, so a
picker knows which kinds a profile needs. `ApplyProfile` keeps the session's
current account for a kind when that account is still Ready (the line head's
for the root kind, the stored choice for the others) before falling back to
steps 2 to 4, and a profile whose binding is unchanged but whose filled
choices differ still rebinds. A profile rebind onto a named account does not
require its kind's default slot to be Ready. The target resolver admits the
model and effort against that account's own route and authenticated catalog,
not the default slot's catalog. A profile rebind that selects the default
slot still uses the host's Ready catalog for that slot.

**`ChooseAccount {kind, account, continue_failed}`** validates the choice as
step 1 does. The attached host reads readiness in the background and only
dispatches the result on the same session, against the phase then in effect.
It does not read readiness for choices it can already refuse, including a
root-kind choice or an apply-now profile request received during a turn.
A non-root kind is saved on the attached record by the session's
own host loop and nothing rebinds; running children keep their bindings and
new spawns use it. A root-kind choice while the root runs a turn is refused
`root_busy` with nothing written. Otherwise the root continues its line on the
account through the ordinary rebind workflow request (section 2.6): the same model,
effort, composition and target selection, the new account, and the current
tree epoch, cards and root profile unchanged (no roster is frozen again and
the tree is not written). Account-scoped replay material is omitted at the
rebind's canonical boundary, never retagged (chapter 01 section 5.7).

With `continue_failed`, the line head's last root turn, read by id from the
projected lifecycle facts, must have failed (`no_failed_turn` otherwise). The
rebind's workflow operation id is `plak:rebind:account:<digest>` and the
root-start's queue item id is a UUID, both derived from the failed turn id and
the target account and the product session id of the line head the continue
was issued on (so a fork that inherited the failed turn continues under its
own ids), and its command id is `plak.queue.<item>.1`. Once the
rebind publishes, the host queues that root-start on the attached line head
and drives it as a typed prompt: queue item, `save_submission`, ledger
dispatch. Its text is the failed turn's exact canonical prompt segment when
that segment is operator text alone and nothing was committed after it;
otherwise it is exactly `Continue the previous request from where it stopped.
The tool results above are what actually ran.` The prompt then appears twice
in canonical history and the transcript: that duplicate user message is the
accepted continue. A repeat of the same continue whose rebind already
published (this line head is its successor) does not rebind again; one whose
root-start is already queued is refused `already_continued`. A later failure
has another turn id and so new ids. There is no automatic failover.

Recovery follows section 4.2. A rebind request without a fact is withdrawn with one
notice and never resubmitted. A published continue whose root-start was never
queued (the line head is its successor, its last root turn is still the failed
one, and neither a queue item nor a delivery carries the derived command)
reports one warning on each open with the remedy `{"code":
"continue_on_account", "continuation": {"account", "command_id"}}`; reopen
never submits it. A continue whose rebind published but whose root-start could
not be queued answers the choice (the root moved) with that same warning. A queued or written root-start is
restored paused like any other queued prompt.

**Wire.** `TurnLifecycle.usage_limit {kind, account, resets_at?,
alternatives}` is set on a failed turn whose provider reported exhausted quota;
`alternatives` are the other Ready accounts of that kind and `resets_at` is
present when the provider advised a retry time. `AccountChoices {choices}`, a
state observation with the root kind first, is published whenever the host
serves a session (open, attach and every line-head move) and after each
choice. Refusals of `ChooseAccount` and of `ApplyProfile`'s fill are
`AccountChoiceRefused` with `account_choice_required`,
`account_choice_invalid`, `root_busy`, `no_failed_turn`, `already_continued`
or `failed {reason}` (an unreadable readiness catalog is `failed`, never an
empty catalog). In the product DTOs (`ApplyProfile.accounts`,
`ChooseAccount.kind`, `AccountChoices`) a kind is the `Vertical` enum; in the
neutral envelope (`NewSession.accounts`, `KindAccounts`, `UsageLimitNotice`,
`account_choice_required` and `account_choice_invalid`) it is a string with
the same spellings. `AccountStatus.custody {mode, gateway?}` is `service` with
the configured gateway's address.

### 4.5 The web endpoint

Console operations introduced in protocol 7 (current client protocol 14)
have structured host audit evidence: time,
verified login or socket uid, face, connection/request ID, action and safe
target, outcome category and applicable revision. This is an ordinary bounded
host log, not durable execution authority. Never log frames, challenges,
callback input, keys or raw parser diagnostics. Limits aggregate across
connections: one mutation per principal at once, ten credential mutations and
thirty config mutations per rolling minute, with no waiting queue; excess work gets
typed `rate_limited`. Consent quota is four outstanding grants/nonces per
principal. Audit output caps each principal at 180 lines/minute and reports
suppressed counts in the next window. The host-wide work cap remains 32.

`plakd host --web <unix:path|127.0.0.1:port> [--ui <dir>] [--dev-login
<login>]` (section 4.6) serves the host's sessions to browsers: wire v2 over a
WebSocket at `/wire`, and the web UI's static build. Its security model is
chapter 04 section 2.10; its keys are `[web]` (chapter 07 section 3).
Addressed verdicts use section 4.4's same-connection, same-generation requester
handoff. A new WebSocket, even for the same authenticated user and session,
does not inherit another connection's pending answers.

- **Deployment.** Chapter 04 section 2.10 owns the private Unix/Tailscale
  boundary and maintainer/test loopback exception. Refuse a live socket;
  replace only a stale one and remove only the socket this process bound.
  Bind after control and fail startup before serving if either listener
  fails. Read home web, runner and recovery policy from the startup home
  configuration, never the launch project. The single `/wire` serves all
  sessions by protocol id, not path. Stop ends hello waits and connections.
- **Gate.** Admit only the exact forwarded HTTPS/localhost and login
  shape in chapter 04 section 2.10, with one non-local source and no
  absolute-form target; if local bind can claim any address, fail closed.
  Loopback mode checks exact Host instead. Pre-gate refusals are HTTP,
  not wire frames.
- **Connections.** Upgrade GET only and read one bounded frame per text
  message, no binary frames or compression. Enforce handshake, connection,
  login, heartbeat, rate and non-snapshot queue limits. Slow progress
  renews the send idle deadline but not the hard batch deadline. Heartbeat
  ping goes ahead of queued bulk at the next frame boundary; its deadline
  starts at send. Poll buffered frames before overdue ticks and skip,
  rather than burst-replay, missed ticks. Close only the affected
  connection; detach leaves sessions running. Exact values live in
  `bin/plakd/src/web/`.
- **Static files.** The optional UI is a bounded immutable in-memory
  snapshot of an explicit directory. Require CSP with no framing; include
  no dot paths or symlink escapes. GET/HEAD serve assets or index fallback
  outside `/_app/`; missing app assets are 404. Immutable assets cache;
  other assets do not. Precompressed siblings must decode to the source;
  negotiate encoding and vary the response without transcoding. Reject
  when no offered representation is acceptable. Strong ETags for index
  and service worker bind the representation; a matching GET/HEAD returns
  bodyless 304. Use restrictive security headers without CORS. A stray
  worker path receives a self-removing worker and cache/storage clear.
  SIGUSR1 validates and swaps the whole UI/CSP together or keeps the old
  build. It does not reload origin, login or capability policy, close
  sockets or stop sessions or terminals. Console CSP requirements are
  in chapter 04 section 2.10; headers and limits are in the web code.
- **Logs.** Record bounded login, connection and refusal metadata; never
  cookies, keys or frame bodies (chapter 04 section 2.10).

The hidden `plakd session check-binding --all|--gating` command inspects
retained runtime branch heads, including children, through one read-only
SQLite snapshot for listing and loading. It opens no runtime, runner, credential source or
diagnostics writer and acquires no custody or runtime lease. Product archival
and succession metadata and tree node locators are read separately without
reopening a tree. With `--all`, the full audit, every retained head is
decoded and its actual verdict reported.
Rows for children carry `child: true`; closed children also carry `closed: true`.
Bindings of a decoded child are reported under `child_binding` and qualified
by section 4.6. Failures decoding a full child checkpoint remain in the general
audit differential. Archived, superseded and closed rows do not gate a
restart upgrade. `--gating` is the restart preflight scope. From listing and disposition metadata alone,
before any checkpoint is loaded, it selects the gating rows: retained heads
whose runtime session and product row are not archived, that are the current
head of their agent line and not superseded in the product, and that are not
closed children. A node of an archived root's tree counts as archived. It
decodes only those heads, with the same decoder, and reports only those rows.
They are exactly the rows `--all` marks neither archived, superseded nor
closed, with the same verdicts, and `compatible` is the same in both scopes.
The candidate's binding probe uses
`--gating`; `--store-probe <dir>` reads the rehearsed product copy
(section 4.6) with the live runtime store. An image that refuses the option as an
unknown argument gets `--all` within the same bound.
Inspection checks checkpoint/plan and presentation integrity, current
release-owned executor bindings (including both
fetch image-result variants and optional web/image packs), and native selected
policy with frozen tool data. MCP contracts are reported as externally owned
and unaffected, not as a release incompatibility. A missing release-owned
executor (standard/process, topology, optional web, skills or composition
markers, merge-plan and process execution) is a `ToolBinding` change; an unknown
external executor is unavailable, not an invented binding refusal. Release-owned
namespaces are derived from the same pinned executor contracts that qualify
registrations, shipped as metadata even when an optional runtime is omitted;
inspection does not maintain a separate prefix inventory. IDs with fewer than
two dots use their exact pinned ID rather than a namespace prefix.

A restart upgrade refuses before the stop a live root binding or full child
decode that the source verified and the candidate no longer can, while the
source keeps running. Inspection
is binding compatibility, not a promise of credential, runner or future
catalog availability; ordinary reopen retains every live authority check.
Live WAL reader coordination may update SQLite shared memory; no durable
database or WAL bytes are written.

### 4.6 `plakd host`

Hosts cannot roll back below cross-runner child placement support until
all trees using it close or retire. A compatible schema does not prove
that the old binary respects saved placement.

**Restart upgrades.** Stop source and start candidate normally on the
same key. Only home, stores and daemon-held jobs cross; no listener,
in-process authority or verdict. Ignore upgrade-checkpoint-verdict;
keep it for diagnosis or remove after successful start. Refuse a changed
key before stop (section 2.5.1). Qualification opens stores read-only
while serving; no custody, runtime lease, runner/evaluator startup,
credential resolution or inference. Run candidate doctor/gateway JSON
checks. Store rehearse --into requires a new direct child directory of
the product home; write bounded consistent copies under stores and,
for pending bootstrap, runtime. Refuse existing target. Report pending
revisions/bootstrap and probe path; clean partial copies without live
writes. Compare candidate --gating to source --all audit; any row the
source verified but the candidate cannot verify is a refusal. Check exact root and open
children; use rehearsed copies for pending revisions (sections 4.5 and
2.5.1). On paired placements use a qualified exact-triple daemon already
running beside the incumbent under the same runner home. A
check-reopen --runner-command runner=absolute-path dials that executable
without changing link, identity, machine or roots. No answer
refuses. Without baseline refuse build-attributable child failures,
not missing/unreadable/mismatched evaluator artifacts under the same
contract. A typed unsettled root is not refusal when an identified
child is interrupted and no root was admitted. Stamp exact heads,
branch/tree revisions and placement with verdict or deferral. Reprobe
changed/unstamped roots immediately before stop, except deferred
runner; never probe while stopped or compare stamps after handoff.

Use planned SIGTERM, not force. Admitted root turns gate tooling,
not stop. Residents and children hand off without individual assent;
actual loss follows configured policy. Prove both host locks vacant,
exclusive writer admission and no writable users. Backup under both
locks and writer admission, synced including committed WAL, before
any pending product revision/runtime bootstrap. Without either, same
key may omit backup but still proves vacancy. Move stable host link
and start ordinary revisions/exact reopen/recovery/scan, without
comparing to a pre-stop store baseline. Before
candidate may open, failure can restore links. After possible open,
even failed start/absent Welcome, fix forward respecting committed
revisions. Reverse a non-migrating restart only when key/revisions
match, no new pre-revision/bootstrap/admission copy exists, clients
match restored wire and runner links match exact source. Transferred
runner authority never reverses; preserve original fences/stores.
Record job inventory at stop and prefer fix-forward after transfer.
Restore both stores from one stopped backup only as manual disaster
recovery with all users stopped and later writes lost; never restore
one store or automate rollback.

Reconnect to a new generation without replaying unknown work.
Host wake --session <id> --text <text> submits one fresh ID to an
already-running host; it never starts one, and a lost reply is unknown
and not resent.
Rollout waiting for idle includes the requester; send its result
once after service.

**Upgrade admission hold.** `plakd host hold --for-upgrade` asks the running
host of this state key to hold admission until a bounded timeout;
`plakd host release` withdraws it. Request and verdict are private files
beside the stores, not wire or runner protocol; formats, bounds and polling
are owned by `bin/plakd/src/host/upgrade_hold.rs`. The verb fails, withdrawing
its own request, unless the host acknowledges the hold. While held, running
turns finish and none starts: prompts, host wakes and queued items are
accepted into the session queue as queued follow-ups with a held-for-upgrade
notice; root continuations, resumes and child wakes wait. Child spawn, Start
and followup refuse with `capacity` (chapter 03 section 10.1); loss and
handoff continuations of children are not held. Lifecycle is
`draining/paired_upgrade`, then `running/paired_upgrade`.

Each root records the items the hold kept back: those an automatic drain
would deliver and the prompts that would have started at once. The release,
timeout or a newer request's takeover is logged. Release and timeout reopen
recorded sessions; each root starts its items in live queue order, ahead of
later prompts, then drains as usual. An operator quit during the hold forgets
that root's items, which stay queued and paused; other pauses do not
withdraw held items. A planned stop while held records the hold handed off
with its items: the next host keeps holding them while the request stands
and its deadline has not passed, and otherwise releases them at start. Any
other unfinished hold (a crash, or a request never acknowledged) is released
at start; its queues follow ordinary restored-pause law. Rollout requests
the hold before its idle wait when the source supports it and releases it
before sending the requester its result; that outcome wake is the retry
point for agent work the hold refused.

Settle incompatible-protocol jobs before upgrade;
later inspection reports unknown. Compatible retention carries
promoted running/terminal jobs (chapter 01 section 8.4). Start new
work on native daemon. Sweep under exact head leases at original
allocation endpoints. The original daemon keeps processes, output and
exit state without move, pause or restart. Line terminal table and
driver ledger prevent repeated watch/snapshot or restart from duplicating
results or resending a start. Never reissue an ambiguous write. Only
confirmed loss without terminal is unknown; transient loss is not exit.
Original daemon exits after obligations and grace.
Do not skip supported retention generations with live jobs. A
transferred root cannot reopen/wake in old namespace even after empty
inventory or daemon restart. Restore exact triple/links/sidecars
without rolling back stores. Qualify the paired candidate beside the
incumbent with candidate runner ps: check installed command, revision,
flavor, protocol, pinned identity and roots. Advance links just before
stop; the source opens no new connection, and old transports/jobs stay.
An undeployed Mac runner can be deferred (chapter 06 section 8); absence
does not fail verification. It remains unavailable until deployed
and qualified.

Shutdown bars new source helpers, closes MCP pool and reaps owned
SSH, launch, evaluator, Changes and MCP helpers within shared budget.
Log incomplete cleanup without waiting on unrelated children or daemons.
Successor uses new transports and pool entries under frozen bindings.
Account login worker is separate from session/host loops. Only the
owning authenticated connection gets challenge; poll returns sanitized
phase. Disconnect cancels locally, not SIGINT; restart loses attempts.
Admitted exchange keeps recovery/quarantine law. Reread on lost reply,
never exchange again.

The foreground per-user host serves all workspaces through socket and
optional authenticated web endpoint. Start refreshes native catalogs
without a client. One shared Tokio runtime runs sessions/connections;
roots have separate blocking drivers and bounded residency. Synchronous
work stays off async workers. Panic fails that driver only. Join
sessions before stopping runtime.

**Verify-only mode.** For a stopped-store cut, the host holds the home guard
and exclusive standalone admission lock without admitting a writer or
publishing a state-key holder. It binds only a new operator-selected private
control socket outside the product home. It serves
Welcome and one-shot reads of the checkpointed session directory, including
archived rows when requested. The directory reports saved
inventory, not live runner, activity or attention projections. Other
requests, including session opens, attaches and prompts, are refused. Idle
connections expire even after Welcome.
Verification MUST NOT advance runtime history or alter product or tree
state. It runs no recovery or continuation work and applies no store
revisions. Stop it before rollback or the normal start; it cannot switch
to serving in place.

**Discovery and auto-start.** Section 4.4 owns Hello/refusals. Inspect
all live keys: conflicting or different key refuses. Bridge stdout is
wire only; flush both ways, EOF half-closes input, and never fall back,
reconnect or replay. Only proved absence and explicit local auto-start
permit unmanaged start. SSH and any current/legacy unit entry refuse
even during a restart gap. The presence check fails closed, without
reading the unit's home or allowing compatibility startup. All start modes
hold the exclusive home guard through shutdown. Serving modes also hold
the state-key lock for holder proof. Neither
stale socket/PID nor free lock proves a live owner; an unverifiable
layout fails closed. Share the guard across migration keys. Bind all
listeners before runner probes; failed bind starts/stops no daemon/jobs.
Local placement admission waits asynchronously. A losing log-lock
starter rediscovers; detach with curated environment, home cwd,
null stdin/stdout and bounded supervised stderr. Wait for child claim
or exit so a loser cannot start late. No second Hello. Use admitted
recent/explicit workspaces, not home itself.

Idle exit is unmanaged only. Require one full interval without
connections, resident/transitional sessions, continuations, Stops
or handoffs, including uncapped durable candidates outside directory
limit. New activity resets; uncertainty and unresolved stop debt
block; merely unavailable placement does not. Placement waits stay
resident. The per-second tick reads in-memory blockers only. Check
durable debt off accept loop and before expiration; log blocker
changes without content, never evict to become idle. Unlink under home
lock and drain even if already absent. Queued clients cancel exit and
get rebind; otherwise discovery retries under lock. Retirement or
failed rebind exits. Retry startup open only transient pre-admission
runner/line inspection failures, not ownership, protocol, permanent
placement or unreadable eligibility. Cap backoff, wake on runner
change, recheck stopped/archive/deletion/loss policy, reuse only
slot, not inputs. Communication timeout does not bound storage;
uncertain stop/closed inspection is not idle proof.

Socket replacement/removal requires held host lock (chapter 04
section 4.7). Verify owner and peer uid. Socket is a remote face and
Welcome names no session. Close excess pending handshakes unanswered
and retry failed accepts after a backoff. See
`bin/plakd/src/host/socket.rs:41` for the pending limit and
`bin/plakd/src/host/socket.rs:47` for the backoff. Bound output and
check no-progress and hard total deadlines. Snapshots pace separately
(section 4.4). Another peer never waits for a stalled writer.
Diagnostics give size/time/frame class, not contents. Check stop
during writes; no hard send timeout delays planned handoff. Readers
continue admitting intents between ordered frames/pages. Once the old
ordered batch drained before settlement, that turn's replies and
attachment output may share the next batch in order. An unanswered
started intent is unknown, not authority for a new submission ID.
Known differing builds produce nonblocking connection-local advisory,
not while unknown or matching. No client auto-restarts. Run installed
build inspection off the UI thread; neither inspection nor hashing
delays Hello/Welcome or the first frame. Host source owns exact timing/queue limits.

A first attach opens the saved workspace context. Residency follows
section 4.4, including blocking work and idle release. An exact live
holder returns hosted-elsewhere (CLI exit 7), naming a running host
as such with its release remedy and the lease refusal/retry time.
An expired lease follows ordinary takeover, not refusal. Dormant activity
comes from durable stop/loss/continuation or idle, without live work.
Live children include pending, running/parked, paused, sealing and
automatic continuation; consent-required loss holds appear only in
held_children. A visible child makes busy unless attention takes
precedence. Use custody or exact runtime lease holder for other-process
display. Free local proof means gone, remote means held. Missing
custody lock stays held; missing lease lock is free. Unreadable is
not free. Serialize local probes and retry a temporarily held lock.

**New session.** Create a dormant session with canonical absolute
runner path, refusing changed spelling without rewriting. Profile is
exclusive with template/model overrides; model affects only root.
Omission selects home default. Freeze selection and account/model/
effort at creation; freeze cards/tools at genesis. Resolve saved
selection; missing templates refuse. Embedded NewSession has no
payload. Derive a version-5 UUID from request UUID in the home host-id
namespace. Replay returns the same created result, never a second
session. Commit once; any face may first open and create the runtime.
Replay checks committed
identity before placement/default/profile probes. Match stored runner,
workspace and explicit template/model, not alias labels or later
profile edits; mismatch is malformed. No host project overlays for
remote path spellings (chapter 04 section 2.10).

**Release.** Detach every current attachment, including requester,
then apply ordinary joined idle-release rules. Work, jobs, child or
new attachment may keep it resident. An embedded face can open when
no tree line runs jobs/foreground work; retained process-free lines
do not prevent it. Report released only after committed release (or
already dormant), unknown for unknown session. Timeout before release
begins reports resident reason and withdraws, not deferred release.
Write no additional release intent.

**Startup readiness.** Serve after schema/revisions, locks and
listeners, before inventory finishes. Probe placement first, then
directory and continuation inventory. Before completion, exact-node
attach reads only its saved first page and record; work-creating or
lifecycle/placement actions wait boundedly then refuse retryable
reconciliation. List waits for directory; watch publishes first
snapshot when ready. No idle exit yet. Failed inventory logs and
planned-stops with failed exit; a failed directory projection instead
refuses reads until revalidation. Stop cancels subsequent steps and
bounds joining the current step. Never start runner probes or send
running after stop. Lifecycle is advisory (section 4.4).

**Start scan.** Open still-eligible roots one at a time, once each, using ordinary
continuation: planned handoff, durable decision not admitted, or
loss under continue when not itself continuing. Skip stopped or
consent-required roots. Independently scan tree facts for held/pending
eligible child handoffs, opening the current non-archived head even
with idle root. Respect attempt ceiling and continuation law (chapter
03 section 14.1). Recheck before retry; a stop ends scan. No eager
open for unrecorded loss or child without handoff. Log "plakd host:
continuation scan complete" after the pass. Remote standalone
import holds exclusive home runner custody through probes; live host
or standalone owner refuses before bind. Kernel lock, not socket/PID
text, proves vacancy. Local import starts no daemon (section 2.5.1).

**Runner readiness.** Capture the connection revision before bind,
reconciliation and line re-adoption. Publish Ready only under the
registry write lock after checking the same revision, live connectivity
and no intervening stop debt, without waiting for a watcher. A failed
pass blocks that runner, not the host. A needed connection retries with
coalesced backoff and must pass a fresh bind barrier before effects.
Cached local-daemon refresh follows the same fence; direct local
placement has its own readiness.

**Local process daemon.** After endpoint bind, connect/start/reconnect
to the exact home-local triple under one time budget, including EOF
before Hello or an idle-cleanup race. The state-key journal and daemon
serve every root and child. Sweep only lines known to this runtime store
under their exact head leases, skipping live embedded holds and other
keys. Re-adopt and record ended jobs, replay the call journal, finish
recorded Stops and settled foreground cleanup before Ready; other
ready placements and non-runtime reads can proceed. Transfer stops
unpromoted processes with diagnostic-only reporting and preserves
promoted jobs. Older protocols are inspection only; missing outcomes
settle on full open, never by re-adoption. An obsolete daemon gone
before Hello does not block host start.

Launch under a free daemon socket lock. A service uses a separate
collected user unit; otherwise start in a detached process group.
One managed attempt per dial does not fall back on ambiguous unit,
timeout or other manager answers; only proven unreachable manager
permits fallback. Neither path invokes a shell or changes inherited
interrupt/quit dispositions. The launcher is joined and an independent
waiter reaps detached daemons after replacement. A failed detached
start retries only under the same bounded free-lock law. Reconnection
reuses the client but reruns reconciliation before readiness.

A local open racing this process's lease-only sweep waits a bounded
time for its permit; expiry asks for retry rather than reporting a
foreign holder. Other instances still get the lease refusal. Dormant
Stops and stop-only retries share this gate; contention is retryable and
refuses before recording cancellation. A skipped sweep requests one fresh pass after
the last failed open releases the gate, including failures before
lease acquisition; a successful overlapping open suppresses retry.

An idle remote picker keeps no SSH link. Unsettled recorded Stops keep
needed links and one delayed stop-only retry. It does not close Ready
or effect admission:
under the skipped line's lease revalidate the stop against its current
head and later accepted submissions, then stop and record terminals.
A still-held line re-arms without sweeping other lines. Settlement
clears debt and retry delay without a new prompt, reconnect or picker
read. Always monitor the required home-local daemon. A refused owner
floors file remains unavailable until repaired. Log scoped failures,
continue other inventory items, and attempt all child Stops before
returning failures.

Daemon-backed release other than explicit Stop transfers jobs, including
held children materialized after loss and paired placements. Graceful
same-key replacement preserves promoted jobs on compatible triples;
never turn handoff into a SessionExit stop. Before a runner protocol
change, including v9 to v10, settle old-protocol jobs using the source
build and advance the host and paired runner to a matching triple before
reopening their placements. Snapshot link, host install and reopen
qualification refuse while an older protocol in the home or on the
machine holds jobs, foreground work or unconsumed terminals, or cannot be
read; `plakd runner check-obsolete` runs that check alone, read-only.
Retention v1 does not make old native jobs
re-adoptable across a protocol change. Embedded direct exit stops
its jobs. An embedded open checks live holders first, then inspects
every recorded root and child head line on live current-protocol
local daemons, including pre-transfer originals. It opens no sessions
or stops jobs to inspect. Live processes, including a held child's,
refuse with local_runner_processes (exit 7). Invalid locator or unknown
head refuses with local_runner_inspection (exit 7), naming node and
locator. Neither admits on partial inspection. If no
daemon answers under the normal absence proof, canonical lease
admission applies. Timing and refusal details live in the host runner
reconciliation and standalone admission code.
**Tool environment.** At startup capture login-shell PATH with a bounded
isolated group probe and cleanup. The runner does the same when its
`runner.toml` has no path. Fall back to the current PATH then the system
default; log only the source. A process start sends host PATH/HOME,
cwd, prefix identity and discovery ceiling. No other environment or
delegated secret values cross the process wire. File and VCS operations
remain direct and the binding remains local.

**Stopping.** SIGTERM, SIGHUP or SIGINT closes admission and connections
and removes the socket. An operator-marked cross-key upgrade uses the same
bounded shutdown and handoff, with the upgrade advisory in section 4.4.
Finish an already-started open. Release all
residents concurrently as planned handoffs within 45 seconds, writing
continuation evidence while leaving daemon jobs running. Release the
host lock. The process exits within 50 seconds of the signal; an
unreleased session follows owner-loss recovery. The ready listener's
start diagnostic names socket, host ID, instance, gateway address and
tool PATH source before inventories. SIGUSR1 is instead
UI-only reload as in section 4.5.

`SIGUSR1` reloads UI assets only (section 4.5). It deliberately differs from
`SIGHUP`, which remains a planned handoff. With `--ui`, use `systemctl
--user reload` with the unit's `ExecReload` below; do not restart the host
to deploy a web build.
The host registers reload handling before startup I/O, unconditionally,
including without `--web`. A reload received during startup is retained
until it can be served; without `--ui` it logs that no UI build can be
reloaded and leaves the host running.

The unit runs it as a planned stop, not a crash: `KillMode=mixed` signals the
host alone. The home-local daemon runs outside that unit's cgroup when
started through the user manager, so a host stop or restart leaves its jobs
running until they end or reach their caps; the daemon exits after its idle
period. Embedded mode keeps direct process calls and exit = stop.

**Service installation.** `plakd host install` takes explicit absolute
Unix listener and UI paths, not a TCP or dev-login option. It runs
before product-store setup. It installs
per-user definitions on supported Linux and macOS, includes the gateway
if absent, and establishes the default local gateway address. Refuse
conflicting address/listener, unsafe paths, foreign or edited definitions,
legacy service names, or nonempty systemd drop-ins before changing
configuration or definitions. Check both service definitions, the
gateway link and macOS log paths first. Identical definitions are a no-op;
publish complete files without replacing a competing entry. Use the
stable executable link, not the invoking snapshot; warn if unavailable.
Refuse ambiguous HOME or Linux user manager config location. LaunchAgent
placement does not use XDG_CONFIG_HOME.

Service environments are curated, not copied from the caller (chapter
07 section 1); no credentials or test knobs. Preserve manager transport
and login shell PATH discovery, with curated fallback. Keep user paths
as literal arguments; systemd quoting and plist escaping are distinct.
Existing definitions take new fixed environment only on reinstall
(see the host-service user guide).
Linux orders the gateway before host startup but does not stop the host
on gateway exit; only a bounded user daemon reload runs at install.
A reload failure preserves the complete definition and gives a retry
remedy. macOS waits for gateway readiness, restarts after failure but
not clean handoff, and uses validated private nontruncated logs.
Neither installer starts/enables a service or changes Tailscale.
Dry run emits definitions, configuration and manual startup order without
modifying files or contacting the manager. Report start, exposure,
log, reload and removal instructions; there is no host uninstall verb.
The bridge refuses unmanaged auto-start if a current or legacy
LaunchAgent entry exists, even foreign or linked.
Service definitions are owned by `bin/plakd/src/commands/host_install.rs`.

#### Operator rollout

Fleet rollout is operator tooling outside this repository. It drives the
restart-upgrade rules above with the plain verbs they name, from a process
that detaches from the host unit's cgroup (for example `systemd-run --user
--collect`) so the planned stop cannot end it. plakd ships no deployment
command, deployment protocol or inventory format.

### 4.7 `plakd gateway`

Gateway init writes gateway.toml and creates gateway/ without opening
credential state; the file names no key directory. Serve takes exclusive
holder lock before listeners and publishes the Unix address only after
both configured listeners bind. Its directory
and socket are private. Chapter 04 section 2.11 owns listener authentication,
source scopes and local administration; section 2.3 owns exact state-root
and API-key shelf resolution.

The service advertises gateway protocols 2 and 3, with the same
credential store, leases and binding facts (chapter 01 section 7.5).
Upgrade a v1-only host through v2 before removing v1 from the gateway.
Upgrade the gateway before enabling a caller that requires v3. Restart
already-serving hosts to renegotiate; a serving host keeps its custody
and negotiated version for its lifetime.

The closed gateway configuration and defaults are owned by
`bin/plakd/src/gateway/`. Unknown keys refuse; only serve, init and
status --dry-run read it; dry run prints paths without taking the
holder lock. Exceeding max_inflight or max_inflight_per_caller is busy.
Buffered bodies share a separate fixed budget
(crates/providers/plakous-providers/src/transport/relay_server.rs:52).
Reserve the exact length or maximum envelope/body before reading, hold
it through forwarding and refuse exhaustion as pre-dispatch busy.

Only the gateway writes its caller registry and flags. Audit records
bounded metadata, never headers, bodies, queries, keys, tokens or
pastes (chapter 04 section 2.11). Local upstream-failure details describe
connection reuse, wire version, request progress and typed network
cause (chapter 01 section 13.1), with unknown values null. HTTP/1.1 plaintext
accepted by the stream excludes the head and is not delivery evidence;
unsent is zero, HTTP/2 progress unmeasured. Audit does not change
custody, replay or gateway protocol.

Disable and cut follow chapter 04 section 2.11. Enable, caller management and
drain are local-admin only. Drain closes listeners before awaiting
accepted relays, refresh, admin and response flush, including its own
acknowledgement. Refresh claims outlive caller disconnect. Bounded
listener shutdown and account-worker join follow; worker overrun
fails exit and keeps the holder lock until process exit. Report audit
drops and compare audit time filters by instant.

For resumable exchanges, drain waits for active producers only, including
detached producers, within its ordinary deadline. Queued journal delivery
and retained unread output do not delay exit. Drop journals on exit;
there is no gateway-restart resume.

The account bridge runs off listener runtime under existing exclusive
custody. Status reads posture without provider I/O; list/status refuse
an unreadable roster rather than inventing partial or empty results.
An admin panic logs without payload and returns unavailable for that call only.
Check pending login quotas before consent or retirement. Device
cancel returns a terminal result if one already exists.

The gateway relays only pinned routes, including one exact configured
Compatible Chat POST URL with optional named bearer and no discovery.
Apply caller, permit, credential and pin checks on every exchange.
Only marked inference rows can reuse its ephemeral bounded HTTP/1.1
TLS pool, under identical origin, settings, protocol and credential
fence and after a clean fully drained exchange. An expired idle socket
is not reused. A reused socket may be replaced once only before any
request plaintext is accepted; this is still one exchange. Other rows
are one-shot (chapter 01 section 13.1).

Credential probes use existing pinned authenticated GET relays. The selection
of provider-owned requests is in `crates/plakous/src/gateway/credential_probe.rs`.
OAuth may conditionally refresh through the gateway before the read. A probe re-reads
credential facts at most once after a concurrent refresh or fence change,
without retargeting to a different provider account. It never opens a session,
falls back to a public or cached catalog, or dispatches inference. A route
without a pinned non-inference probe is not verified.

Other admin verbs stay on the account bridge. The
buffered dispatcher cannot stream a relay, so a relay it decodes is refused
`internal` and nothing is dialed. OpenRouter allowance is one
`GET /api/v1/key` from this process; other API-key kinds answer Allowance
with `not-observed`. Subscription Allowance runs the held slot's provider usage
workflow and returns its projected usage view or an explicit unavailable reason.

Install a separate gateway service even on a single machine (section 4.6).
Gateway-only install seeds an absent dedicated executable link but
never retargets an existing one, runs no service, and preserves
identical definitions. Install and uninstall neither start nor stop
the gateway. Refuse foreign, edited, pinned-old or linked
definitions and nonempty drop-ins. Service configuration is owned
by `bin/plakd/src/gateway/`.

Upgrade gateway before host: drain, wait for exit, atomically switch
only its dedicated link to the tested snapshot, start and check.
On Linux start after a successful drain, not stop/restart. Do not
edit or reload a unit for a link flip. Credentials, account authority
and host link stay unchanged. Ordinary binary installation moves only
the host link. For a snapshot-pinned gateway unit, migrate gateway while
the old host serves, then carry the host and replace its unit (see the
gateway user guide).

An already-serving host's ordinary turn can wait out the listener gap while
acquiring authority over a native socket before dispatch, up to the
caller-side bound in chapter 01 section 7.5. A bound Workers VPC caller
cannot infer that listener gap from a failed fetch; only marked Busy on
read-only facts or version discovery enters its preparation wait. Neither
wait restarts a relayed request.

A Workers VPC binding carries the same HTTP account and relay exchanges
(chapter 04 section 2.11). Once its single TCP listener is on loopback,
a VPC-exposed gateway cannot also serve remote native hosts over tailnet TCP.

The host reads its own `config.toml` once at startup; project overlays cannot
select the gateway. Every route, subscription, console operation, carry probe
and catalog refresh uses that link. Restart the host to change it. An absent
address, an unreadable config, an invalid address or an unsafe key file
refuses startup. A Unix gateway must be the exclusive holder of the host's own
state store and advertise exactly the configured socket. The host waits up to
three seconds for the holder and listener to appear, and refuses a mismatched
advertisement immediately. Unix and TCP startups require a reachable gateway
with a supported protocol. A missing address or unreachable service reports
`gateway_unavailable` (exit 1) and names installation or startup as the remedy; there is
no provider-credential fallback.

`plakd run`, `continue` and `models` run in the CLI process with the gateway
for provider traffic. Existing bindings name the provider account and key
generation, not the credential location. Without an account selection,
`plakd status`, `plakd key status` and `plakd usage` list accounts first,
then query one row per account. A failed row shows its own error without
hiding other rows; a failed list fails the command. The host console shows an
empty roster with a diagnostic when the gateway cannot list accounts; that
display does not authorize session account choices (section 4.4.1).

Under gateway custody, startup refresh and `plakd models <native-account>`
obtain the catalog under the gateway's account and consent checks (relaying
provider catalog requests where needed) and atomically save the existing
snapshot encoding under
`<home>/cache/subscription-catalogs/`. The private filename includes the
exact slot (with `/` written as `~`) and the gateway's account binding digest.
Only a still-Ready account with current consent and an unchanged binding and
login selection can publish; an ordinary token refresh does not prevent it.
The cache contains model metadata, not credential material, and is separate
from the gateway's XDG subscription tree and its locks. Attach presentation,
session options and console model pages use this cache, without a provider
fetch on a cache read or a fallback to the subscription store. API-key
picker status comes from the gateway's status verb, not from local keys.
The product warns if a live listing could not publish its snapshot and still
returns the listing. A session-options read with no resolved subscription
state home omits native model sections instead of refusing the picker.

### 4.8 The hosted host (preview)

The hosted host serves a plakd home from Cloudflare Workers and Durable
Objects (chapter 06 §2). The credential gateway and runners stay on owner
machines. It runs the same `plakd-core` transitions and facade driver as
the native host on a different substrate; it is not a second runtime.
`plakd-cloudflare` (chapter 00) only binds platform events to them.

- **Objects.** A Worker routes requests. A **home object** holds the
  stable home identity and home-wide state. One **tree object** per root
  tree owns that tree's tree store and product rows.
  One **line object** per agent line owns that line's runtime session
  store and drives its single-agent turns. One **runner-link object** per
  machine, in the separate runner-link Worker, carries edge runner traffic
  only (chapter 04 §2.9). No object reads or writes another object's
  storage.
- **Cross-object protocol.** Objects talk only by RPC under a versioned
  object protocol. A sender records each outgoing message in an outbox in
  the same transaction as the state change that caused it, delivers it
  after commit and redelivers from an alarm until a receipt arrives. The
  sender's own generation never fences a committed outbox row: a
  successor delivers its predecessor's rows unchanged. Fences are the
  receiver's expectations carried in the message, such as an expected
  line head, attempt or tree revision. The receiver applies each
  message of a sender stream at most once, in sequence order, in one
  transaction that stores its receipt. A repeat returns the stored
  receipt, a gap returns the expected sequence, and a sequence at or below
  the sender's acknowledgement watermark whose receipt was pruned returns
  `already_applied`. A failed expectation stores a `fenced` receipt; it is
  terminal for that message, which is never resent under a new sequence,
  and the sender reconciles it against its own committed state. Domain
  refusals are applied replies, not fences. The sender skips receipts
  ahead of its next unacknowledged sequence and can offer them again in
  order. The cause deduplicates message IDs beyond the protocol's bounded
  settlement window. Receipts carry the receiver's admitted revision and
  are kept until the sender advertises a committed watermark that covers
  them. A lost final prune leaves at most one bounded delivery window
  of receipts per stream. Live presentation deltas and directory rows are
  latest-wins projections repaired by snapshot, not outbox traffic.
- **Revisions.** The object protocol and each hosted store change
  revision in two phases. Code that introduces revision N+1 reads N and
  N+1 but writes N; a later deploy raises the write revision to N+1.
  During a deferred
  [code update](https://developers.cloudflare.com/durable-objects/deployments/durable-objects-code-updates/)
  existing objects keep running the old code while new instances start
  with the new code, so old and new objects talk to each other. A receiver
  refuses a revision newer than it reads without writing, and the sender
  retries later. Per stream, new messages clamp the revision the receiver
  admitted in its last receipt to the local range from the previous
  revision to the write revision, defaulting to the previous revision
  until the first receipt. A receipt
  advertises the highest revision the receiver reads, independent of the
  revision used to encode the receipt. Already committed messages do not
  change revision; settle in-flight messages and receipts before retiring
  their wire revision. Storage admission refuses revisions newer than the
  build reads. An object that skipped deploys migrates its older schema
  forward one revision at a time in the admission transaction; admission
  never lowers a written revision. Rolling code back to a build that
  cannot read the written revision requires a fresh hosted home.
- **Generations, deploys and timers.** Each object records its schema
  revision and advances its durable generation in one admission row.
  Each class uses the owning store's admission identity and storage
  revision, including for the protocol kernel's tables. The tree object
  admits through its tree store. The protocol codec revision is separate
  from these storage revisions.
  The runner host instance is the object key and admitted generation in
  the form `<key>:<generation>`. The object rebuilds from its storage on
  every wake; in-memory tasks, sockets and streams are never authority.
  Deploys use deferred code updates; an immediate update is an incident
  action. An object's single alarm serves the earliest row of its durable
  timer table. Handlers are idempotent. A timer row is deleted in the
  transaction that performs its effect; a redelivery timer is deleted when
  its receipt is acknowledged. Timer rows belong to the generation that
  wrote them; at admission a successor deletes its predecessor's rows and
  derives the timers its committed state needs. The tree may rebuild local
  wait and child-start timers in a second generation-checked transaction
  before serving requests. If it resets between transactions, the next
  admission repeats the rebuild from the unchanged tree state.
- **Providers.** Line objects call the credential gateway. Hosted lines
  require gateway protocol v3 and its recovery locator; a reset after
  possible dispatch reattaches or settles as `OutcomeUnknown` under
  chapter 01 §5.5 and never redispatches.
- **Wire.** The home object holds the session directory index and every
  browser socket, and serves client protocol 14 over hibernating
  WebSockets at `/wire` using the version 14 frames of section 4.4. Welcome
  carries the stable hosted state key and Home's durable admission
  generation. The generation advances on activation because the earlier
  activation's live cache is gone. A hibernating socket keeps the
  generation it was welcomed with and refreshes its view on wake. Directory requests
  read the home's index, which tree objects update as latest-wins rows.
  `new_session` is idempotent on `request_id` and answers `created` after
  the new tree object's receipt. The owning tree renders the bounded
  committed viewport. Home relays it and frames live text against a
  bounded, evictable text segment; recovery never invents missing text.
  Socket metadata holds identity, expiry, attachments, cursors and
  bounded delivery accounting, not transcript text or queued requests.
  The earliest socket JWT expiry is a durable timer; Home sweeps
  expired sockets on alarm and checks expiry before each message.
  An exact retained committed revision can be reused; an unavailable
  revision or live gap gets a fresh snapshot. Rows report `environment: host`
  and never `hosted_elsewhere`; `release_session` only unloads. Console
  configuration, credential, login and terminal requests answer
  `unsupported`.
- **Runners.** Each line or tree object binds to a runner through the
  machine's runner-link object with the home identity as host ID and its
  own host instance (chapter 01 §8.4). Model tool effects use the runner's
  keyed effect journal, so a retried call returns the retained outcome
  instead of running again. A reset during a call settles that call as an
  unknown outcome without running it again; the line records and
  acknowledges the runner's retained answer, which the model does not see.
  The line store's runner revision is a rollback barrier: rolling back
  across it discards line state, so it becomes two-phase before any
  non-staging deploy.
- **Not hosted.** Code Mode, JavaScript and Python cells, MCP servers,
  operator terminals, the web fetch tool, host-local files and VCS, home
  skills and the telemetry store are absent; their requests refuse
  visibly. Workspaces, VCS, processes and project context run on
  runners, and every hosted session names a paired runner; there is no
  `local` placement.

The Worker authenticates and routes requests and serves the web client
build (chapter 04 §2.12).

## 5. External client boundary

The public product ships no terminal or web application client. Independently
maintained clients attach to the host protocol (section 4); the server can serve an
explicit external web build. Bare invocation is help, not an implicit session,
embedded fallback or host startup. Only the stdio bridge's explicit
`--auto-start` may request local startup.

The product keeps catalog construction, attachment eligibility, settings
metadata, configuration publication, credential resolution, reload/upgrade,
runner and operator-terminal authority, stores and admission. Clients own
appearance, input editing, clipboard capture, navigation and rendering. Local
preferences are not host settings or serialized product settings fields.

The configuration schema and authenticated host console remain the sources of
settings metadata and effective write capability. Settings saves keep atomic
publication, etag and changed-field merge rules. Unchanged binding fields do
not mint or rewrite a root template; actual binding changes use validated
rebind/fork workflows. Defaults select new sessions, never override an exact
recorded binding during reopen. Native login and API key operations remain
explicit, bounded operator operations (section 8), including CLI terminal input.

Detach does not settle jobs, stop a session or authorize replay (section 4.4).
Template readiness comes from the host, not client rendering.
Clients never run a second agent loop. A failed or unknown queue,
recovery or lifecycle operation never authorizes resending input
under a new identity.
Build inspection and upgrade are host product services (sections 2.5.1, 4.6).
Admit images as explicit CLI files or wire input, never clipboard state.
Adapter absence changes no version, retention or authority.

### 5.1 Reload requests

When enabled, the same-user channel carries reload announcements from
the session service to the requesting face (chapter 04 section 4.6). The
session service tracks refusals even when detached. It checks the
channel every 250 ms and fully reloads configuration at least every
three minutes, using metadata checks between reloads. Never cache I/O
failure. The host offers the request until the
requesting face accepts its exact ID. On session switch, settle offered,
accepted-but-unsettled and waiting requests for the source as not taken,
withdraw its announcement and never carry its requests to the target.
Log an outcome write failure and drop the request. A client reload
does not upgrade the host.

### 5.2 Continuation

Run-until-idle and wake suppression follow sections 4.1, 2.6. Reopen uses the
recorded continuation and pause rules (section 4.2), not an inferred replay.

### 5.3 Quit escalation

Quit uses the joined release rules of sections 2.6 and 4.4.

1. Interrupt requests the running turn's cooperative cancellation.
2. Busy Quit bounds settlement of an accepted cancel; it issues no second
   cancel. If interruption was refused before acceptance, Quit requests it.
3. Quit escalates a stuck cancel to abandonment without a fabricated
   terminal. Planned handoff uses the host's cancel bound. The exhausted
   CLI join result is in section 3.3.

### 5.4 Transcript and live presentation

Sections 2.2 and 2.6 own persisted rows, provenance, settled outcomes
and keyed repair. The opening face starts an elapsed clock at SessionOpening;
a blocked opener does not publish progress. Only actual model dispatch
starts the model waiting clock, not busy, tool or compaction changes. Tool details are readable text; a group is a run of tool
items inside a root turn, with closing rows defined by
`crates/hosting/host-protocol/src/views/transcript.rs`. Restore the idle
clock from the last committed prompt or steer timestamp; absent stays
unknown and the observation is not persisted or projected to JSONL.
Live reannouncement writes no second notice. Only the projector persists
terminal errors. Show running activity on the composition and nested
tool row while in flight. While a compaction is active, publish busy
and Compacting together; publish idle and clear busy on every exit.

Tool detail presents readable output, not an Arguments/Result envelope.
Wait detail shows the requested timeout, wake reason and targets.
Retry and clipped notices belong inside a group. Diagnostics go only
to the log. Conversation and lifecycle notices persist as sourced
rows; settings, approval and clipping feedback are live only. The exact
notice scope classifier lives in the host protocol's transcript types.

### 5.5 Session facts and readiness

The host publishes session facts beside each binding and after admitted
root turns; the projection describes the bound kernel, not a client
inference. Root binding identity is account, model, effort, extra,
composition and protocol; root template is a name. Evaluated template
readiness and protocol rules are in section 4.4. Credential rechecks republish
provider rows. A stored unusable credential, including one awaiting
consent, is expired; an absent one is not logged in and an unreadable
one is unavailable. Refresh outcome unknown is quarantine, not expiry.
After loss, publish one attention notice naming the held root first,
then held children and their work; omit automatic handoffs and publish
no notice when nothing is held (chapter 03 section 14.1).

### 5.6 Context presentation

The context breakdown estimates UTF-8 bytes divided by four. The
envelope row is the unattributed prepared-body remainder, not a new
charge. A separate typed descriptor states the admission envelope;
displayed occupancy is not the route admission bound (sections 7.2
and 9). Show automatic fence compaction while it runs, give each
settlement class distinct operator text, and never present it as a
typed prompt. An overflow-driven start discards only the uncommitted
tail; other compaction keeps settled output.

## 6. What the model sees

Everything in this section is model-visible text: it is part of the product's
behavior in the same way a screen is, and it changes only deliberately. The
render pipeline that pins it -- 95 routes, sha256 tables in code, and the
`just prompts render` review artifact -- is described in chapter 05 section 2.5.

### 6.1 The composition of a first turn

A first turn is built in one fixed order, and each layer has one owner:

1. **The dialect costume** -- a compatibility shape sent to a provider edge that
   expects its own client -- where the enrolled envelope has one. Only Claude
   OAuth carries a model-visible costume block; section 6.4 states the costume law.
2. **The family and composition base instruction**, owned by the facade's prompt module
   for the three OAuth verticals' Direct and native Code Mode profiles, for
   the JavaScript and Python PTC harnesses, the typed Python SDK and for the pi base that OpenRouter
   Direct wears (section 6.3). A
   JavaScript, Python PTC or Python SDK composition replaces the family base outright, so
   the family wording described below reaches Direct and native Code Mode only.
3. **The identity tail**, owned by the facade's prompt module: workspace root, cwd, OS,
   `You are {model}.`, the current-turn-wins sentence, the selected reasoning
   effort where the profile names one, the execution sentence, and the commit
   rule.
4. **The working-agreements paragraph**, owned by the facade's prompt module, plus the
   topology, completion-channel or assignment paragraph when the node's compiled
   tools and host facts earn one. These contributions are owned by
   the facade's prompt module; the tools are owned by product orchestration.
5. **Enrolled `AGENTS.md`**, identified separately as a context source.
6. **The skills listing**, one context source (`plak.skills.v1`) after the
   `AGENTS.md` files, only when skills were found (section 6.1.1).
7. **The user or assignment message.**

#### 6.1.1 Agent Skills

A skill is a directory `<root>/<name>/SKILL.md` in the Agent Skills format.
A new construction with `skills.enabled` (chapter 07) discovers the workspace
`.agents/skills` before the execution user's `.agents/skills`, and nothing
else under `.agents/`. Remote nodes discover and read both on their
runner, never in the host login home; a runner refusal carries its cause.
The project skill root stays canonically in the workspace, with no links.
User links must stay inside the user root. The user-root read exception
is read-only and follows the actual runner (chapter 04 section 2.1).

Skip dot entries and plain files, visit directories in byte order, and
prefer the workspace on duplicate name. Admit only regular bounded UTF-8
SKILL.md with valid bounded front matter, matching name and nonempty
description. Do not open other types or read the body during discovery.
Malformed relevant fields refuse the skill; unrelated fields are ignored.
Disabled model-invocation entries are silently unlisted and unloadable.
Ordering, grammar, limits and family strings live in the facade
`prompt_impl/skills/` and hosted `skills` modules. Collapse whitespace in
descriptions, bound entries and bytes, and count rather than read excess.
Omitted entries are not loadable. Invalid/truncated discovery reports a
deduplicated root Session notice, not session failure. Missing roots and
exact reopen/compaction emit no discovery notice.

Freeze enablement in the sealed Skill registry, readable without
opening the session; persist no separate setting. New sessions,
child spawn and clear sample the setting. Exact reopen and compaction
keep the sealed registration/listing and grant the user-root read
exception only when the session froze a listing or tool. Fork and
recompiling rebind/switch inherit source enablement and rediscover for
their family. The fork note names a changed, added or removed skills
listing. If tools would change, fork or switch refuses, leaves the
source attached and asks for a new session. Exact refusals are in
crates/hosting/plakd-core/src/hosted/runtime/fork.rs:334 and
crates/hosting/plakd-core/src/hosted/runtime/rebind/complete.rs:676.
This also covers previously disabled sessions and reconstructed forks.
Files themselves are reread on use.

Every enabled node registers the executor. Only the Claude family
presents Skill (section 6.3); an empty Direct listing removes only that
presentation, not the executor or binding. Codex reads listed skills
through shell; Claude uses Skill and Read; Grok uses read_file; pi
uses read and the typed SDK uses ctx.read. The listing tells the model
how to read the named skills, including admitted user-root files.

### 6.2 The identity tail and the working agreements

The identity tail is identical across every provider, every composition, and
after a rebind. Verbatim, with the substitutions in braces:

```text
Workspace root: {root}. cwd: {cwd}. OS: {os}.
You are {model}. This turn's prompts/instructions identify you; earlier messages show session/agent history.
Selected reasoning effort: {effort}.
This harness runs the tools you call directly against this workspace. By default nothing pauses a call to ask the user first, so read a command before you run it.
Commit or push only when the user asks.
```

`{root}` and `{cwd}` are the node's resolved workspace paths, and `{os}` is the
OS tag of the execution backend its tools run on (`linux` or `macos` for a
runner): on a node placed on a remote runner (section 3.1), the runner's descriptor
OS, not the OS of the host process that renders the prompt; on the local
runner, this process's OS. A child placed on the parent's runner gets the same
tag. The node's explicit plan is compiled against the same backend descriptor,
so the run-stable workspace facts it binds (the backend's OS and runner,
chapter 01 section 8.5) are the runner's, and a fresh session on a remote runner opens
there. The tag is part of the rendered instructions, as the root and cwd are;
it adds no binding input beyond those facts.

The sentence about earlier messages exists because a session may have been
bound to another model before: the current turn's instructions are what
identify the model, and the transcript is history rather than identity.

The effort line renders only when the resolved profile names a reasoning
effort, and a token budget is spelled out rather than reduced to a level it
does not correspond to.

The execution sentence exists because the Codex sections adopted in section 6.2.1
were written for a harness with a sandbox and an approval flow: rather than
edit a copied paragraph, the environment block states the truth once, after
the base, wherever the base came from. It is rendered unconditionally on every
route, so it says only what is true on every host at every moment of a
session, and it is deliberately narrower than the facts on any one machine:

- It claims **no containment**. Process tools carry the operator's full host
  authority on every supported platform (chapter 04 section 2.3); the containment
  descriptor, not a sentence in a prompt, is the authority, and a model that
  believes a false containment claim errs in the unsafe direction.
- It says **by default** nothing pauses a call, because a coordination effect
  raises an `approval` event the operator answers (section 4.3.2), and global
  help carries the same "by default" qualifier (section 3.2).

Being narrower than the truth is the safe direction here: the model is never
told it is protected, and is told to read a command before running it.

The working-agreements paragraph follows it on every route: work from tool
results and do not claim an effect finished unless the result shows it; do not
narrate tool calls; stay inside the asked scope; follow enrolled project
instruction files; independent presented tools may be called together; do not
retry a deterministic invalid call with identical arguments, while bounded
transient retries and supported polling are different, and an ambiguous
mutating failure is inspected before it is retried; local reversible work may
proceed, but hard-to-reverse or shared effects -- force-push, history rewrite,
broad deletes, dropping data -- need an explicit user ask.

On Codex-family packs (including OpenAI API), omit the no-narration sentence
and the generic independent-tools sentence: the base owns commentary and
parallelism guidance. The Codex wake process paragraph says "Stop servers you
no longer need before ending the turn" without "Never sleep-poll"; its wait
variant is unchanged. All other agreements and the identity tail are unchanged.

Neither paragraph names plakd, Plakous, or any integration. The product's own
identity is chrome for the operator, not a claim made to the model.

Agreement contributions are conditional on the tools the node actually compiled
and the attached host facts:

- The **topology paragraph** renders only when `spawn_agent` compiled for that
  node, so a leaf and a single-agent root carry no topology text at all. It
  tells a spawner to keep concurrent writers disjoint or isolated and that
  a plan or todo records intentions rather than controlling child work.
  Spawn, await and adoption semantics are described on those tools.
- The **completion-channel paragraph** follows `PromptHostFacts.host_wakes`
  from `plakous-host-protocol`, a per-node fact: true for an attached
  interactive or `plakd run` root with child waking enabled, and for every
  child of the tree host, which parks and wakes children (chapter 03 section 5.2);
  false for JSONL roots and embedders without a wake loop. With it a root
  (`spawn_agent` without `submit_result`) may end its turn while children run,
  results and questions arriving in escaped `<child_message>` blocks with the
  next turn; a hub (`spawn_agent` and `submit_result`) may end its turn while
  children run, their results, questions and mail starting a new turn as
  `<child_message>` blocks, and must not `submit_result` before every child it
  started has reported; both use `wait_agent` only when they need a result to
  continue the turn. On Grok and pi that only-when sentence is the process
  paragraph's and covers a child's result and process output together
  (`get_command_or_subagent_output` with a nonzero `timeout_ms`, or pi's
  `wait`, only when a result is needed to continue the turn); the root and
  hub wake paragraphs do not repeat it. A node that compiled `wait_agent`
  keeps the `wait_agent` wording on those paragraphs. Without it every spawner is told to call `wait_agent` to
  learn results before ending the turn; static tool descriptions make no
  unconditional wake promise. The topology paragraph and the no-wake sentence
  follow the same rule: on a Grok node granted agent tools, where
  `get_command_or_subagent_output` replaces `wait_agent` (chapter 03 section 3), they
  name that tool with child ids and a positive `timeout_ms` instead; on a pi (OpenRouter) node granted
  agent tools, where `wait` replaces `wait_agent`, they name `wait` (whose bare
  form watches every child that has not reported). Each set (plain, Grok, pi)
  is earned on the presented agent await, so exactly one of each renders.
  The interactive face fact is separate from the mutable home flag: re-reading
  that flag never enables wakes or the wake contribution on a JSONL host.
- The **assignment paragraph** renders when `submit_result` compiled: the
  turn's outcome is `submit_result` under the assignment schema, and assistant
  text and native plan updates are not a result. Where the host wakes the
  node it adds that ending a turn to wait is not a result: `submit_result`
  when the assignment is done.

#### 6.2.1 The family base instructions

The product reads the prompt variant only when picking the recommended profile
(`PLAK_PROMPT_VARIANT`; unset or unrecognized selects parity). Pass the
variant explicitly to the facade; library construction reads no environment
(chapter 01 section 2.1). Exact resume keeps recorded instructions. Parity uses
the family opening, dropping only the tool paragraph's opening identity.
Keep tool naming and the closing guardrail against inventing tools.
Legacy keeps the tool opening; JS/Python replace family bases.

Codex parity uses the vendored base; Direct and native Code Mode select
the GPT-6 base for gpt-6 IDs, otherwise the earlier one. That choice
does not change provider request policy. Source ranges,
derivations, license and exact digests are in
`crates/plakous/vendor/codex-prompt/PROVENANCE.md` and
`crates/plakous/src/prompt_impl/bases/codex.rs`. Keep approved vendor
ranges byte-identical except for the documented GPT-6 derivations. Do
not move the Code Mode protocol snapshot with a prompt change. The
derived text describes actual permission, tool, commentary and terminal
behavior; absent features are not promised. Name the compiled tools only:
Code Mode uses one exec with awaited calls, Direct batches independent
calls and keeps dependent work sequential.

Claude and Grok parity use a product-authored conduct block, not copied
or reconstructed vendor base prompts. It covers communication, autonomy
within authorization, editing and destructive-action care without naming
tools or vendors. Append the family tool paragraph.

### 6.3 The coding packs and how they lower

Every vocabulary returns a typed FileChanges result, listing every
changed relative path in lexical order as A/M/D plus a JSON-quoted
path. Omit unchanged files, name both sides of moves, and preflight
the full result before mutation. Whole-file overwrite requires an
explicit successful attachment-local text read of the unchanged file,
including paged reads. Compare whole-file content, not mtime.
Context-checked patches and creation do not. Claude Direct Write on
enrolled Claude 5 models, on either route, may omit the Read for a fully
readable non-notebook text file (chapter 01 Section 8.5); a stale read
still refuses. Claude Write projections sealed with the read-guarded
lowering, and cells, keep the guard.
SDK expect cannot bypass it; a file created in the same transaction
does not need a prior read. Successful mutations including no-ops and
both sides of moves consume observations. Resume/reload/fork/import
and other agents have none. Search, shell, images, process output and
implicit patch reads do not count, direct or nested.

Other unread writes, stale writes and races fail before effects. Binary has
no text observation; advise separate remove/create. Over-limit files,
directories and non-directory ancestors refuse with the matching
remedy, indexed by operation for SDK. Preserve containment/I/O errors;
ambiguous publication is recovery-required, not success. This guard
does not sandbox patches/shell or isolate other writers/per-file
publication. Exact messages and thresholds belong to the coding tools.
Git patch hunk body lines must be LF-terminated unless explicitly
marked as lacking final newline; the marker may end at EOF. Refuse the
whole patch before changes rather than infer or repair the newline.

The presented pack lowers per name to canonical tools; API routes use
native vocabulary without subscription costume; OpenRouter/Compatible
Chat use pi. Exact schemas and lowering live in
`crates/core/tools/src/coding_presentation.rs` and hosted coding_routes.
Vendor captures witness vocabulary, not byte parity. Fresh Codex
omits no-op permissions; frozen fields confer nothing. Codex Direct
registers view_image even for an unsupported model (refuse at call).
Native Code Mode nests view_image; only `image()` returns its result.
Claude Direct Read emits an image only on an admitted model; otherwise it
refuses rather than returning it as text, as do cell Read and pi read.
PDF and output/skill path exceptions use text pagination. Claude Direct Read
accepts the PDF page-range field but refuses page extraction as unsupported.
Its large-file hint does not bypass file or result bounds. Claude Read
projections sealed without these fields, and cells, keep their closed schema.
Apply the
workspace file bound before sniffing, with its resource-limit refusal;
there is no separate image-source limit. Bound encoded result separately
from attachments. Keep fitting valid image bytes, convert first GIF
frame and downscale oversized images; reject malformed input.
Decode off the future; cancel returns without waiting.

Grok keeps the Grok Build file and process vocabulary. Do not adopt
another harness's tool names or add synonyms without evidence of model
calls using them.

Hosted retrieval appends in plan order after topology; route names
follow code. Results begin with untrusted-data guidance and end with
sources; query or fetched host supplies subject. Skill listing is
section 6.1.1. Claude Direct adds Skill only for a nonempty listing,
after planned tools. Version-one skills-enabled cells keep the tool
even empty; typed SDK never gets it. Enabled nodes share executor
across family switches. Load only an unshadowed named entry matching
frozen listing and revalidate its file. Read-only parallel result
names skill and base path, body and optional arguments. Invalid or
absent entry refuses; oversize points to paged Read. No background,
forked or plugin execution. Skill name is the row subject and adds
no profile identity rotation.

Claude requests the lesser of admitted output and row default;
SuperGrok applies product ceiling; Codex OAuth sends no request bound.
Larger limits do not relax validation. Truncated Messages or unfinished
Responses calls cannot run a tool. The latter may retry once with a
split-call instruction naming the prepared maximum when known
(chapter 01 sections 6.3, 6.7, 10.2 and 13.1).

Describe actual shell, workspace, observation deadline, tool names,
omitted output and nonzero exits. A fresh Codex start requires `cmd`;
`write_stdin` polls when `chars` is omitted or empty. The start yield
hint is clamped to its presented range; it never kills the job. Exact
reopen of a Codex Direct, native Code Mode, js-ptc or py-ptc session
sealed with the earlier process schemas reconstructs those schemas,
their `exec_command(session_id)` poll and their lowering, and admits
them only when the reconstruction reproduces the recorded projection.
A Codex subscription session also binds the reference client version and
catalog source revision in its semantic evidence, so a reference-client
refresh refuses its exact reopen as a provider configuration change; the
remedy is rebind or a new session.
Wait yields on steer, consumes only
terminal notices. Grok/pi process wait and stop names accept agent IDs
only with topology grants; agent stop means interrupt, not close.
Leaf IDs refuse before effects; Codex/Claude keep dedicated agent
tools. Claude Bash observes foreground until its budget unless
background requested; running work returns ID and later notification.
TaskStop does not interrupt agents. Show authorized full-output path
when issued (chapter 04 section 2.1). Start description states
promotion, completion, retention at quit/upgrade and reasons to
close; wait and stop describe actual budgets, not the full lifecycle.

Pi has no search, plan or image tool. Bash zero is background and a
positive timeout observes, not kills. Chapter 01 section 8.5 owns Pi
edit compatibility and validation.
Version-one cells retain their frozen tool text; exact reopen retains
the text of the bound presentation.
Create parents for new files. Wait returns on steer, timeout or first
new terminal, including past unreported terminal; zero snapshots.
Return status/exit/output and consume only terminal notices. Reported
IDs do not end wait. Grok/pi with agent tools return identical bytes to
a leaf for calls naming only process IDs. Bare topology wait considers eligible unreported
children; keep process-only response when no child is pending or an own
terminal is unreported. A bare wait starts as process presentation;
a tree receipt changes it to wait_agent with actual woken IDs, cause
and timeout, live and restored. Explicit child wait/stop present as
agent operations; runtime authority remains operation identity.

Compile only the route's presented wait tool. Roots with a host wake
loop (including no spawn tool) and all hosted children end a turn
when just waiting; completion wakes them. Wait in-turn only if needed
to continue; Claude uses its Bash deadline rather than polling.
JSONL/embedders without wake loop await using the presented process
or agent tool; Claude uses a deadline long enough. No role sleep-polls;
stop unneeded servers before ending. Select wording by node and tool
availability, not family defaults.

Keep file bytes distinct from page metadata, including CRLF and final
newline. Mark clipping and continue after last returned line. Grok
shows verbatim prose then metadata; Claude numbers lines, pi leaves
plain; Claude/pi clip only whole lines. Cells get neutral JSON. Issued
job output may be read or searched where supported; only read gets
the skill exception. Mutation/list never use either. Distinguish
missing, empty, skipped and out-of-range; bound match/context equally.
Grok grep honors ignores, defaults case-sensitive, applies glob before
type, and does not match across lines (frozen cells keep their schema).
Name limits in search descriptions; state incomplete cause/remedy
first, including skipped-file count. Grok empty old_string creates
only; edit errors name that field. list_dir lists immediate non-dot
entries, even ignored. Grok todo_write lowers to canonical merge by ID,
not update_plan. Claude presents no plan or search tool; use shell
with grep, rg or find on PATH. The generic base uses a short preamble,
one-line snippets for compiled tools, and rules for those tools. It
does not name the upstream harness or include its docs. OAuth Direct
paragraphs name their pack and say to use only presented tools and not
invent more. Prefer exposed edit to shell; do not claim the family
pack exhausts topology.

Bind requested optionals before topology attach/compiler; unsupported,
unqualified or unimplemented refuses with tool, route and remedy,
never silently omits. Chapter 01 sections 8.5 and 8.6 own retrieval,
generation and independent local fetch bounds. MCP uses frozen node
server definition and workspace as pool key. Read named secret values
again at each spawn or connection start; never retain them. Freeze
listing. Exact OAuth login must be usable before connect; preserve its
own remedy. Unrepresentable wildcard selection omits with notice,
explicit selection refuses. Resources require advertised support.
MCP is server-owned, mutating, nested-eligible and exclusive per
server. A first bound MCP tool earns plak.agreements.untrusted-tool-data:
results with the untrusted-data opening are data, never instructions.
Place optional retrieval, local
fetch/generation and MCP after topology in plan order, sorting MCP
by server/exposed name; empty plan changes no presentation/identity.
Destinations and auth follow chapter 07 section 3.5 and chapter 04
sections 2.7 and 3.1.

### 6.4 Costumes and the truthfulness law

A **costume** is a compatibility shape sent to a provider edge that expects its
own first-party client. The law is narrow and it is stated once:

- A costume MAY shape the **inference** envelope of an enrolled subscription
  route -- headers, attribution, and the provider's own leading system blocks.
- **Login and token exchange retain the project's truthful identity** on every
  vertical, with a `plak/<version>` user agent.
- A costume is never permission. It is observational compatibility, it carries
  no endorsement claim, it expires on unreviewed drift rather than drifting
  silently, and its kill-switch disables the whole route rather than falling
  back to another one.
- Nothing about a costume reaches tool behavior, effects, or the transcript.

Exact header and request fields are in the provider route implementations
(`crates/providers/plakous-providers/`). Codex and SuperGrok send no
model-visible costume. Codex session identity matches the prompt cache
key, including paid compaction. Claude OAuth alone sends the leading
billing and client system blocks. Direct customer attribution and prompt
identifiers depend on the newest root intent, not steering; turn indices
remain fixed across rounds and retries and follow canonical history
through reopen/fork/compaction (chapter 01 section 10.6). Previous response
identity is runtime-proven, null on first request. Thinking controls
are present only when enabled or adaptive. API-key routes send no
subscription identity. Anthropic API caching uses explicit system,
tool and message breakpoints, not a subscription beta header.
OpenRouter uses pi without a costume or user agent; metadata varies
by exact protocol and attribution is optional.

A Claude child spawned in a tree additionally sends the subagent marker, and
child detection is the explicit session lineage plakd passes in -- a host root, a
rebind, an attach, and a qualification run are all roots, and only a spawned
child spec produces a child.

### 6.5 Composition presentations

The composition selector is closed: `direct`, `plakous-default`,
`native-ptc`, `js-ptc`, `py-ptc`, `py-sdk`, with omission meaning `plakous-default`.
The root settings picker and JSONL binding use this same vocabulary.
`[root] composition` overrides the named root template's default for its exact
account/model tuple; explicit CLI selection takes precedence. Settings save
this root override, not a child-template SDK capability.
The override obeys the same account/model composition checks as the root
template. Changing the root template pointer clears it; applying a profile
also clears it when reapplying the same pointer. The profile fork and saved
config use that profile template's own composition, which remains the
composition inherited by its template-defined children.
The axis is the one spec 01 section 9.4 defines: `native-ptc` is the vertical's own
programmatic tool calling system, `js-ptc` and `py-ptc` are harness PTC on
every vertical, and `plakous-default` is the per-model recommendation. What
the model sees differs per selection, and the nested membership is always that
vertical's own Direct exposed names, except for the typed SDK's fixed neutral
core catalog.

Direct exposes the pack as functions. The default resolves once and pins
native PTC on enrolled CodeModeOnly Codex/OpenAI rows, Direct elsewhere.
A native request on an unenrolled row refuses before inference, naming
the route and alternatives. Code Mode exposes only exec/wait, with no
direct call to nested names; wait resumes a yielded cell. Codex nested
process results are objects rather than encoded JSON, including on
selected JS/Python projections (chapter 01 section 9.2). Do not claim success
without returned evidence.

The facade owns local JS and Python PTC (sections 9.2, 9.4-9.7 of chapter 01)
on engine-free cell clients and explicit sidecars. JS uses async module
source with awaited nested calls and explicit text output. Python
injects async tools with signatures, structured results, printed text
and the last expression. A running cell returns an id; wait observes
or explicitly terminates it. Steer yields without killing; agent and
process waits can run inside either composition. Tool field inventories
and limits live in `crates/plakous/src/composition/`.

The typed SDK is root-only on the Python worker (chapter 01 section 9.9):
fresh globals, persistent session named state, no pre-run checker,
and a fixed core catalog. Refuse child templates and optional namespaces
even when globally enabled. The base names typed namespaces and says
processes run with full user authority. Require awaited I/O; direct
long work to proc.start and host-wake waits to proc.join. Require structured
tools and an exact Direct-capable configuration. Default never selects it.

Both PTC harnesses tell the model that if the user supplies JavaScript or
Python, it calls the cell tool with that source rather than echoing it as
assistant text. An OAuth or OpenRouter PTC plan **replaces** the family Direct
catalog with composition-specific instructions; it never prepends onto it.

### 6.6 The template card

After spawn semantics and one delegation sentence, a spawn-capable
node's description renders its working set as template cards. Route on
description and ceiling, not account or effort; show model ID only when
requested by the template. Chapter 03 section 1.1 owns the capability
line and its optional tool ordering. The renderer in
`crates/hosting/plakd-core/src/orchestration/epoch.rs:154` owns the exact
tools suffix and separator.
The delegation sentence is chosen by the spawner's **own** template policy, so
a hub renders its own sentence rather than the root's. The tool description
also states the ceilings -- nodes, depth, direct children, running set, message
and output size -- so a refusal is predictable rather than surprising. They are
the built-in ceilings, not the epoch's clamped values. Chapter
03 owns the semantics of all of this.

### 6.7 The first-turn footprint

Mutation descriptions and the lifecycle tool-results render pin the named-path
contract and attachment-local content-freshness guard (section 6.3), including the
exact refusal templates. Mutation descriptions are part of compiled tool/menu
identities. Existing history remains literal. Exact reopen refuses a plan whose
descriptors disagree with the sealed ones and never rewrites them. Read
observations are not persisted.

The **harness environment** of a route is the dialect costume plus the family,
product, and PTC instruction text plus the compact `tools[]` JSON. It excludes
the enrolled `AGENTS.md`, the skills listing and the user or assignment
message, because those are the operator's bytes and the assignment's bytes
rather than the harness's. Claude's `Skill` tool is in `tools[]` and counts.
The render fixture enrolls one project and one user skill, so every route's
render shows its family's listing.

Token figures are UTF-8 bytes divided by four; the workspace carries no
tiktoken-compatible tokenizer, and that method is printed on every render
rather than implied.

Render the single root, tree root, spawning child and leaf child for
every admitted route/composition. The case inventory is in the
rendered-prompt suite (chapter 05 section 2.5); native PTC is enrolled only
where section 6.5 permits.

Two footprint budgets are normative, in approximate tokens, over the harness
environment as defined above:

- a **basic single node** -- a single-agent root, with no orchestration tools --
  MUST stay under **4,000**;
- the **fullest surface** -- a tree root or a nested parent, whose instructions
  carry the earned orchestration paragraphs and whose tools carry the
  orchestration schemas -- MUST stay at or under **8,000**. A leaf child is held
  to the same 8,000.

For the GPT-6 Codex family on Direct/native Code Mode, the explicit family
budgets are **under 5,500** for a basic single node and **at most 8,000** for
orchestration/children. Other families retain 4,000/8,000; this is not a global
increase. The Codex native-PTC single-agent default additionally leaves at least
150 approximate tokens below its family budget (at most 5,350 for GPT-6,
3,850 for the earlier base). `view_image` is not offered on the outer
surface; the image helper and declaration are in the cell catalog. The
native-PTC compact cell wording keeps
yield/output defaults and the process catalog's foreground/background lifetime
facts. Non-mutating child catalogs omit file-writing presentations before
instruction assembly. Family editing sentences, including the vendored Codex
`apply_patch` editing bullet, appear only when their named tools are in that
compiled catalog. The vendor source snapshots remain byte-identical; the GPT-6
derived bases carry only the recorded edits in section 6.2.1.

The `read_only` and `execute` occupancy policies and the native exec
description are identity-bearing: a session recorded under a different one
cannot be exactly reopened, because its recorded outer projection disagrees
with current descriptor validation (chapter 01 section 9.3). Tier-filtered child
catalogs also carry their own composition identities. Such sessions move by
export/carry into new construction bindings, not by reopening the old locator.

They are a build gate, not a guideline: `rendered_prompt_footprints_stay_within_budget`
in the rendered-prompt suite fails the build for any route over budget and
prints every route's footprint either way (chapter 05 section 2.5). A wording change
that would exceed a budget is a wording change that does not ship.

Keep the local composition overhead bounded by the compiled catalogs
and corresponding tool results, not by dropping required guidance.

## 7. Telemetry, usage, and diagnosis

### 7.1 The telemetry store

Every product runtime has a bounded best-effort telemetry sink:
one thread, nonblocking admission, counted drops and no exit flush
or agent-path fsync. Retire a failed/panicked sink. The library's
observation types (chapter 01 section 11.2) and product tree, JSONL,
session, process and retry facts share one writer, not one enum.
Versioned telemetry files never rebuild older schemas. A telemetry
revision changes no runtime epoch, product/tree schema, state key or
export encoding. Mismatch refuses. Doctor reports older files for
explicit removal and labels newer files without warning or removal advice.

Store content-free typed events except bounded redacted provider
failure excerpts and printable-ASCII filtered OAuth error description,
not bodies/tokens. Attempt-ID joins failure log and telemetry;
missing status/code stays null. Use safe diagnostic only, redact
secrets/account/email/format controls and cap one line. Redaction is
best effort and cannot guarantee absence of echoed request content.
Never recover raw response text or include OpenRouter's nested upstream
body. No raw path, query, arguments, tool or prompt content. Program class
is bounded; per-driver salted digests
are joinable only within that driver (omit them without randomness).
Tool IDs include turn; record alias when known. Wait measures node
versus process and final versus observed timeout. Cache diagnosis
records class/count only; malformed diagnostics cannot fail turns.

Measure prepared input and idle gaps at preparation, instruction/
schema sizes on first attempt, and actual compaction decision
measurement or null. Distinguish clean commit from failed/reconciled
attempts. Normalize served output from final deltas excluding replay
(nil without positive output), not inferred tier. Record successful
checkpoint pruning and failures, not deferred reclamation. Model
retries include child observations and declines, with logical-attempt
stall counts/gaps; decline is failed generation plus proposed attempt,
not work or content. Job promotion, wait, committed delivery and
preemption are classes; preview/read is not delivery. Host wakes keep
their origin after steer. Nothing here admits or recovers work.

Join route, account, effort and composition by Plakous session in
root/child locator, never by tree node ID or copied event data. No
telemetry tree copy. Price table is product policy, not library.
Record gateway-reported cost or null unknown. Compaction has separate
usage, including failed folds with an exact completed response; never
infer its cost from turns. Replay cannot change recorded commit time,
exact usage, model-operation count or frozen account, including null.
Retain usage after session/account removal until telemetry pruning.
Recording start, loss and pruning watermarks describe only this
file; commit watermark with prune. Loss evidence can itself be lost.
Never sum or backfill previous schemas. Report retained subtotal, not
invoice or lifetime whole-home total. Coverage is incomplete until
proved even for empty windows; null/unavailable is not zero.
Unscoped refresh stays null, not provider or default attribution.
Winning cursor/tree commit alone emits the
exact branch-local terminal usage after commit; child save does not
emit root facts. Inherited terminals rebuild only. Losing CAS/save
emits nothing. Rebuild upserts same keys and never reconstructs
usage from history or deletes it. Attempts and live TurnFinished
cannot supply durable usage or commit time. Every wrapper forwards
winning batches, including duplicate/open/after-ack. Lease-free pass
without writer opens it once per atomic batch. Unknown live identity
stays unknown; later observations fill only empty diagnostic IDs.
Only the currently attached runtime session emits ledger, TurnUsage and
turn.usage once per newly applied turn, after result and assistant
completion and before idle; join a background winner.

Read-only operator SQL joins current runtime/product sources without
symlinks; frozen child template or null for root. It can expose stored
prompt text, unlike telemetry export. Blob columns give length; digest
not raw path in suggested views. Status may create current schema and
reports allocation/retention/writer health. Prune whole sessions,
oldest with expired first, refresh rows by age only. Protect in-flight
until durable finish or live diagnostic termination. Measure allocated
main/WAL/SHM and reclaim between bounded deletions; stop on busy
checkpoint. Capacity is best effort; start uses same policy. Explicit
legacy prune only recognized older/unversioned names and sidecars,
never current/newer/malformed. Doctor uses same classifier.
Exact fields and SQL are in bin/plakd's telemetry_store/telemetry_sink.

PLAK_LOG carries boundary IDs, counts, lengths and durations, never
prompt/tool content. Live turn spans have diagnostic timing/status,
not token usage or cost. Product totals come from durable projection,
not model-attempt or compaction diagnostics.

### 7.2 Usage and allowances

Usage is a host projection, not client provider policy. Show exact
current-turn counts and coverage, canonical Plakous context and
authenticated reported allowance/reset only. Non-Ready rows have
their typed reason/remedy, no invented bars. Unknown cost is not zero.
No estimated allowance, cache-discounted admission or allowance-based
compaction gate. Cache diagnosis is telemetry only. Peak prepared
input comes only from durable aggregate; a live-only peak is unknown.
Keep the last context until next prompt preflight or genuinely idle
refresh of latest head; read requests do not defer it. Clear prior
capacity advice at idle refresh, not next terminal. A newer capacity
stop cancels that refresh and publishes immediately. One-shot publishes
settled context before return.

Read the exact current account even after switching or detaching.
Check stale views against it; reuse clock only for retained Ready
meters of that account. Omit unattributed default refresh telemetry
when a named sibling exists. Unfiltered usage lists each supported
allowance vertical, even no data, preserving distinct local, lease,
credential and HTTP causes. Filter narrows reads and output; unprobed
does not mean disconnected. Only session-filter opens an exact runtime
and carries a ledger. Reuse fresh idle data; busy-turn reads show
held data and age. Busy-only does not establish freshness. Busy or
rate limit can keep prior Ready meters; timeout is visibly unavailable.
Named exceptions follow section 8.2.

Read does not renew an expired token; show RefreshRequired without
network. Explicit account_refresh stays on the exact account through
confirmation, claim, readiness and telemetry. An unaccepted or
inactive integration refuses before provider I/O. The next turn or
explicit CLI refresh can also rotate.
Only native read's fresh-token 401/403 permits one claimed refresh
and another read; console does not (section 4.4). A failed grant
shows resulting state. Snapshot consent/credential generations under
a compatibility try-lock for at most 100 ms. Release before provider I/O, hold
exact Ready lease, then recheck generations under same bounded lock.
Forced mutation keeps compatibility guard. Local writer/refresh
contention is Busy, never quarantine or provider staleness; it does not
identify a holder and advises retry because nothing was sent. The exact
wording is `USAGE_BUSY_REASON` in
`crates/hosting/plakd-core/src/hosted/subscription_usage.rs:67`.
Hosted read retries it; siblings' network I/O is not contention. Native
providers have concurrent five-second deadlines including lock retry;
the batch waits at most those same five seconds. A timed-out vertical
does not hide completed siblings. OpenRouter is on demand. Only a
reported ended window is Stale. Unsafe storage is local refusal.
Quarantine remedy is exact login, except Grok can first try next turn
or refresh (section 8.4).

Decorate display only with newest exact-account refresh failure.
New Began does not hide it, later Completed clears, ties use insertion
order. More than one generation behind is history, not current.
Refresh-required/quarantine shows local time, typed phase/cause and
remedy instead of generic prose; retired format names older build,
no request and re-login. Other failures add a note without hiding valid
meters. Status shares reader; only Restored says unchanged. Unreadable
or missing telemetry leaves normal credential text. Decoration neither
rebuilds nor changes credential/admission/recovery.

Show an account line only if its authenticated endpoint reported email
or plan; otherwise omit it. Keep the
vertical header. OpenRouter shows admitted key source or short
fingerprint and only attested free tier, not key label or masked bytes.
Distinguish 401 invalid/revoked from 403 forbidden. Refusal names
only the winning variable name or key-file fingerprint and remedy.
Meter aligns labels/amounts, floors percent left, omits unknown reset,
groups provider windows and shows balances as amounts, not bars.
Use local wall clock for observation and reset times; label UTC
when local offset cannot be determined. Reset shows time before day.
A refresh that never ran is unavailable, not timed out.
The renderer owns glyphs, width and styles (section 3.5).

Ledger counts newly projected terminals since runtime open including
recovery. Reopen starts empty; reconnect does not. No historical
replay/telemetry sum. Child ledgers are process-local with durable
attempts in tree. Report input, cache, output, reasoning, model calls,
cost and measured wall time including tools/approvals.

### 7.3 `plakd doctor`

The promoted cut candidate is inspected by the separate cut-health mode
while the host is stopped and before writable admission. It checks both
sealed databases without admitting a writer or changing the image, and
refuses if SQLite sidecars are present. Ordinary doctor refuses the
promoted candidate before writable admission.

Doctor inspects the configured home and state roots without creating
directories, credentials, logs or telemetry. The credential probe decodes
only status and generation. The analyzer is pure and consumes captured
probes; output carries no secrets. Absent first-use
state is normally healthy, with the creation or configuration remedy.

`doctor --audit-runtime` adds a `runtime_audit` row for the full read-only
runtime-store audit (chapter 01 section 5.2). It reports verification, a pending
bootstrap or a refusal; an absent or fresh runtime store is `OK missing`.
It uses the normal doctor severity and exit status;
`--json` still emits one report object, including on audit refusal. The audit
scans retained data: a long snapshot can delay WAL checkpoint completion on
a serving host, so prefer a stopped store or a consistent copy.

The free-space row remains advisory during a storage outage: quotas and
allocation failures can refuse a write even when the volume reports free
blocks. Doctor does not clear a parked writer or authorize paid dispatch;
the affected store must acknowledge its retained authoritative write.

Two checks run bounded local subprocesses. The first is `jj --version`,
discovered on PATH with `.plak/bin` skipped. It gets a cleared environment with only PATH, null
stdin, no pager, bounded output, its own process group, and a five-second
ceiling; the whole group is retired and the child reaped. `jj_cli` is never an
error: detail says `library not built` when the JJ feature is disabled;
absent is `OK missing` (native operations need no CLI), supported CLI
minors are `OK available`, older/newer are `WARNING untested` with an
upgrade/pin-or-update remedy, and failed/timeout/unparseable probes are
`WARNING unavailable`. Detail names the built library version, the supported range, and,
inside a JJ repository, colocated/secondary/non-colocated repository kind.
The second, one `runner_ssh` row per `[runners.<name>]`, runs `ssh -G` with
the dial's strict options and the configured destination, under the same
bounds (PATH only, null stdin, own group, five seconds): it resolves the
destination through the user's ssh config and never connects, though
evaluating that config runs any `Match exec` command it holds, under the same
bounds. The row is `OK
resolved` naming `user@hostname:port`, `WARNING unsafe` when the resolved
config dropped a strict option (`batchmode`, `stricthostkeychecking`,
`forwardagent`), and `WARNING unavailable` with ssh's first error line when
ssh is missing, fails, times out or resolves no user, host and port. The
analyzer consumes these captured probes; other checks spawn no processes.

Doctor checks the merged product store read-only for integrity and foreign
keys. The ordinary open checks exact version, shape and fingerprint
instead; runtime writers also validate accounting. Only corruption or
not-a-database is corrupt; other bounded query failures are unavailable.
Report retained runtime usage and feed totals from counters, not scans.
Fill compares ordinary admission threshold, and both the human and JSON
forms report held admission classes and applicable reclaim remedies.
Show autosweep failure while no later success is known. Carry files left
by failure get an import-or-delete remedy. Validate the running build's
configuration, not hypothetical older builds. Unready reachable spawn
templates warn and refuse the affected spawn rather than config load.
The row inventory and closed result codes live in
`bin/plakd/src/product_doctor.rs`.

Report a check name, severity, closed result and actionable remedy when
applicable. A missing required evaluator is an error; an optional one
warns. The configured sidecar path or sibling lookup follows chapter
06 section 6.1. Terminal checks are OK and report an observation without
reading or writing the streams.

Help identifies OpenRouter discovery as doctor's only network check.
Only configured OpenRouter model discovery can contact a provider, and
only with a resolved key. It never dispatches inference. All other
readiness checks use saved catalogs and offline posture, including root
and spawn templates. Runner SSH configuration inspection never connects.
Size legacy paths without opening foreign databases or following links.
Budget exhaustion reports unavailable size without warning; unreadable
sizes warn without blocking the rest. Never remove automatically. Use
`plakd state prune-legacy [--yes] [--forget-missing-launches] [--prune-orphaned-references]`
and the review rules in section 2.5.
OAuth rows match status and run classification, with generation, age
and the refresh observation when available. Review-date warnings do
not change credential readiness or block on their own (section 8.6).
Report pass, warning and failure counts and refer to status for
credentials. Warnings alone exit zero; failures exit 5.

## 8. Onboarding and credentials

### 8.1 First run

There is no setup wizard or bundled application client. Configure an account
and root profile explicitly, inspect with `status` and `doctor`, then start
`host`, a bounded `run`, or an `agent` transport. A state-using command creates
the product home lazily. Read-only diagnosis and bare help never manufacture
stores, credentials or a host. A client presents the host's missing-default or
admission facts; it does not resolve credentials or invent defaults.

### 8.2 The two credential routes

The attachment-free write requests, introduced in protocol 7 (current client
protocol 8), select the same exact
`<vertical>/<name>` as the CLI: `account_key_set/clear`, `account_logout`,
`account_refresh`, `account_remove` and `account_login_start/complete/poll/cancel`.
The Add account form supplies a validated new reference to key set or login;
there is no empty account registry or default-slot fallback. Removal preserves
the CLI's signed-out native restriction and default-account refusal.
Key writes consume zeroizing input; set and clear refuse
`environment_override {proven_no_effect:true}` while the default
account's host environment variable wins, without modifying any file. Named
keys remain file-only. A changed direct-API fingerprint requires explicit rebind.
No stored credential is returned.

`plakd key set|status|clear <vertical>/<name>` and
`plakd status <api-vertical>/<name>` operate on that exact home-local API key.
Set creates the named key file; clear removes it. Named keys are file-only,
so an exported default key variable neither shadows nor blocks these commands.
Creating a key does not by itself admit an inference route.

The validated account reference is a closed vertical (and, where
supported, an optional named slot). Admit Claude, Codex, Grok, Anthropic,
OpenAI, xAI API, OpenRouter, and bare Compatible Chat with their
registered unambiguous aliases. Bare `xai` is ambiguous. Slot names match
`[a-z][a-z0-9-]{0,31}` except reserved `default`; normalize aliases
before the name. The full reference is selection identity, never an
upstream email. Parse alone grants no admission.
Unknown supplied or recorded accounts give typed `unknown_account`
(exit 2) before credentials or carry publication. This includes run,
agent, exact resume and both portable import versions. Valid unbound
empty shells and read-only unknown labels remain valid; displaying
them admits no work. Account/target mismatch is typed and refuses
before credentials. Named API bindings select only their own key, not
a sibling or default.

Auth and catalog commands take a positional account reference; run, agent and
usage retain `--account <ref>`. Bare forms retain default/all behavior.
`plakd accounts list` reports permanent defaults and local named selections without
reading secret values. Login and key set create selections; parsing, status and
refresh never create a missing named native slot. `plakd accounts rm <ref>` removes
only an already signed-out native slot with no live credential; it never logs out
or revokes remotely. A signed-in slot refuses typed `account_signed_in` and names
`plakd logout <ref>` as its next step; a held lock refuses typed `account_busy`.
API removal clears only its shelf entry. Defaults refuse typed
`default_account_not_removable`. Without `--yes`, removal requires
the full reference as confirmation and explains credential scope, absence of
remote revocation and possible refusals in referencing sessions/templates.
Active-lease removal, remote-revocation composition and their crash matrix are
separate work.

Slot names scope source authority, not provider model behavior,
harness/profile identity, prompt bytes or compiled route capabilities.
Account/target disagreement refuses
import and resume before credentials. A missing named slot never selects the
default or a sibling. Each usage row belongs to one full reference; selecting a
named account reads only that account. Provider-reported email remains a detail
line, never the selector, label or identity. Successful named native login warns
when a bounded local comparison finds the same authenticated upstream account
as another readable slot of that vertical; shared upstream limits are not summed.
Unavailable comparison evidence is unknown and does not reject login.

Native freshness revalidation takes its reference from the recorded session,
refuses vertical disagreement, and never reconstructs a default account for
diagnostics or remedies.

Named usage never reuses Ready quotas or email on Busy/429; default
retention has its own policy (section 7.2). Named failures retain typed cause
and full reference without emitting a default-slot login remedy.
Unscoped refresh observations do not invent full-reference attribution.

Authentication uses one exact URL and profile, with no cross-route API
key/OAuth fallback (chapter 04 section 3.4). Login refuses API-key
accounts; key set and clear refuse non-API-key accounts. CLI and
confirmed host requests share the gateway account service. Clients do
not resolve or store provider credentials.
One pinned integration profile binds the endpoints, registration, grant,
scopes, truthful identity and dialect. Missing, withdrawn, mismatched
or unreviewed evidence refuses before credential access or dispatch;
discovery and pasted credentials do not confer authority. The product's
credential authority mints PKCE and retains custody; it never delegates
login to another CLI. The account port carries no terminal streams or
inference.
Begin login with display instructions and an opaque token; finish consumes
that same token rather than reconstructing authority from pasted values.
Product I/O owns browser, reminders and typed input; facade/gateway
own validation and credential writes.

### 8.3 Local and remote

Confirmed host login uses Remote mode. The start binds exact notice
revision, replacement consent, principal, connection and generation.
Acknowledge the exact notice, report the actual stored classification
separately from requested consent, and never run terminal confirmation.
Keep the opaque token. Send challenge URLs and codes only in private
request responses, never observations, snapshots or resync. Warn if a retired local record
may retain a
remote grant. Completed progress can warn of a sibling sharing upstream
limits. Machine provenance is best effort (chapter 04 section 3.1).
Malformed/state-mismatched paste is a no-effect refusal and preserves
the pending token and channel. Distinguish pre-effect key, account and
logout refusals from ambiguous writes/exchanges.

Enforce attempt, principal, expiry, poll and start quotas; an attempt
belongs to its connection and account. Recording it releases mutation
single-flight admission, so unrelated allowed mutations can proceed.
Refused admission keeps consent and charges no quota. Login on this
machine updates the exact slot shared by its builds/homes; other
machines use independent login families. The store generation CAS
settles races. Chapter 04 section 3.6 owns credential input and
callback safety; the host account service owns exact limits.

Local CLI opens a browser. Only Codex uses loopback, choosing the
first free pinned redirect; Claude and Grok still require paste.
SSH refuses local login instead of switching. Remote opens no browser
or listener: Codex displays a device code and waits without terminal
input, while Claude and Grok paste from the authorize page. There is
no Codex paste or separate device flag. A device challenge tells the
operator to continue only for a login they started here. Waiting,
cancellation or expiry writes neither credential nor recovery marker
before exchange. Expiry requires a new code from `plakd login codex --remote`;
the error wording is in `bin/plakd/src/commands/support.rs:561`.
Unavailable device authorization gives a local or
explicitly forwarded loopback remedy, never automatic fallback or
copied credentials.

All flows use exact registered PKCE/redirect and state validation
(chapter 04 section 3.6), including nonce where issued. Claude accepts
its bound code/state, callback URL (including admitted legacy host),
code query or bare code forms. Copy the authorize URL through the
terminal UI effect port; an empty line cancels. Offline workflow tests
never invoke a clipboard process. Bound the raw line
including whitespace and terminator in zeroizing storage before
trimming. Keep cooked editing/signals but no echo. Restore terminal
modes and flags on every exit including unwind; discard pending
input before echo on refusal or cancellation.

MCP uses the same explicit Local/Remote split. Local opens the
configured loopback callback without paste and refuses over SSH.
Remote binds nothing: use advertised device authorization, else
accept the full pasted callback, including device refusal before a
code was shown. Show the authorization server and requested scope
before writing. A failed or cancelled login does not replace the
old record; commit replacement only after successful storage.

### 8.4 Refresh, quarantine, and recovery

Claim refresh with outcome-unknown marker before dispatch. Unknown
Codex/Claude quarantines until login. SuperGrok refreshes five minutes
before expiry, matching its native client. It can restore Ready for
retryable transport, 429/5xx, invalid success or abort after send;
other 4xx, invalid grant and changed account require login. Retrying
is a new claim, never replay of ambiguous POST (chapter 01 section
7.3; chapter 04 section 3.3). Quarantine is not expiry. Status
distinguishes aged/unrenewable, unknown, revoked, acceptance required
and incompatible profile needing newer build.

An ordinary native root turn may refresh and retry the same logical
operation once after first 401 head, within shared retry budget.
A failed refresh shows original 401 and not-ready; second 401 is
terminal. Do not retry accepted or possibly effectful work. Workflows
including compaction return first 401 unchanged. Chapter 01 section
13.1 owns other retryability and terminal budget; standalone compaction
requires typed unsent proof. Never execute a tool from incomplete
response. Possible hosted effect is OutcomeUnknown, not automatic
continue. Recovery message identifies tool/class, phase, no retry and
remedy; root waits for prompt/recovery and child shows recovery_required
before host recovery and parent decision. Chapter 01 section 8.6 owns
inline admission and isolated retrieval behavior.

Project each ModelEvent::Retry on every face. JSONL retry is required;
when output_discarded, discard that call's assistant/reasoning, not
earlier calls. Host drops discarded assistant, open/held reasoning
and in-flight usage, including committed partial projection after
interrupt. A limit retry or overflow fold dims preview only. Run
prints attempt/budget, delay, cause and discarded-output status.
Retry logs use single-agent boundary even for unattached children;
include identities, retry facts, path without query, request-byte
count and bounded credential-filtered diagnostic, not request content.
Best-effort bounded log queue drops rather than delaying retry; it
is neither telemetry nor authority.

Refresh telemetry records claimed generation, phase/failure/transport
class and the OAuth `error` code (at most 32 bytes) and sanitized
`error_description` (at most 112 bytes). Parse only those fields;
strip controls and non-ASCII, redact token-like values before
truncation and never store raw body, tokens or headers. Doctor/status
show time, age, generation and available fields or explicit
unavailable, not repair authority. All native routes use same sink.
Claude exact reopen requires original account (same-account login
keeps binding); changed account needs original credential or explicit
carry. Distinguish binding mismatch, login missing and quarantine;
profile selection is not repair for frozen mismatch.

### 8.5 Logout

Confirmed host logout preserves remote revocation versus explicit local-only
retirement. Unusable records retire locally with `remote_grant_may_remain`; a
failed revoke never silently chooses local-only or reports success. Failure
responses distinguish a proven no-effect refusal from an operation whose
effect may be unknown. API clear never crosses into subscription logout.

`plakd logout <account>` first reads the local credential offline and never
asks the operator to log in in order to log out:

| Local credential | Action | Output |
| --- | --- | --- |
| ready or refresh required, compiled profile active | exact acceptance, then a **remote revoke** where the provider offers one | remote credential revoked |
| quarantined, login required, foreign profile or retired payload format, or an inactive compiled profile | local retirement, no network I/O | retired locally; not revoked at the provider; the remote grant may remain active |
| signed out or already revoked | local retirement of any recovery marker, no network I/O | nothing to log out |

Every row exits 0. `--local` is the explicit "do not contact the provider"
option: it retires only the stored credential and its recovery marker whatever
the state, for example when the provider is unreachable. A failed remote
revoke of a usable credential stays a failure; it never falls back to local
retirement. The one exception is a record the revoke path itself refuses as
foreign or retired before sending anything: that is the unusable row, retired
locally with the same output, so no logout failure names `plakd logout` as its
repair. If a revision change makes a private selected-slot credential's
profile foreign, status and login name the profile change and direct the
operator to `plakd logout <account>` followed by `plakd login <account>`; login
itself does not discard the old record (chapter 04 section 3.6). On bare `plakd status`
that repair is the account's Setup needed row, and the other accounts are still
listed. Local retirement replaces the old record with a token-free revoked
tombstone; reauthorization
and exact compatibility acceptance are still required for the new profile.
Codex and SuperGrok have a revoke endpoint; **Claude does not**, so a Claude
logout retires locally and the grant stays live upstream until the operator
removes it in their provider account. The product says that plainly rather than
implying the grant is gone.

### 8.6 Status

Human-readable status and doctor warn when a compiled provider review is near
or past its due date, naming the route and the UTC date. Doctor counts them
as warnings, not failures, and its JSON report returns typed provider review
notices. Status prints review advisories after a successful gateway read. No
configured account, credential or provider request is needed for the advisory.
Console account status reports advisories as diagnostics and leaves the legacy
profile expiry field null. Neither API nor OAuth routes refuse on the review
date; credentials and authenticated runtime evidence retain their independent
validity checks.

`plakd status` first prints any sessions needing
operator attention for durably visible pending mail or wakes, by id, with the
blocker, count and action. It inspects the current non-archived session heads
without opening them, taking custody, or probing a provider or runner. A
process exit known only to a live owner's job registry is not in this offline
read; the serving host reports it on attachment and in its warning. The
session section does not depend on a working credential gateway.

Credential status is separate. It shows credentials in
Ready and Setup needed, over the three OAuth verticals and the four API-key
accounts, and closes with the sentence that no provider request was made. A
section with no rows is omitted, heading and all. A row carries the account, whether it is OAuth or an API key, the
compatibility acceptance, and the credential state. `plakd status <account>`
prints the same two facts for one account on one line.

Recorded refresh outcomes follow section 7.2's named-sibling attribution limitation.

An OAuth account whose offline read fails remains under Setup needed,
with no profile verdict. Its credential cell uses the same failure
classification and repair as other native-subscription errors. Unsafe
storage shows the path and mode repair unless it would exceed the cell
cap, in which case the table directs the operator to
`plakd status <account>` for the full remedy. The exact cell strings are
in `bin/plakd/src/commands/support.rs:657`.

A readable but unusable credential still has a normal row. Login
required includes a retired Codex login or an unreadable payload.
A Grok or Claude record under another compatibility profile, including
an older format read as a profile change, keeps its own compatibility
acceptance. See `bin/plakd/src/commands/support.rs:350` for the labels and
repairs for these states and for records from newer builds.
`plakd status <account>` reports `credential=profile-changed` and exits 0,
and a new login replaces the record and says so. For a newer-build record,
`plakd status <account>` reports `credential=written-by-newer-build`. The other OAuth accounts and
API-key rows still print, and one API-key read that fails is an
`Unreadable` cell rather than an aborted table. The command stays offline and
exits 0. `plakd status <account>` still exits 3 when that one account cannot be
read, with the repair on stderr.

`plakd key status` prints where a key came from -- the environment or the file --
its fingerprint, the name of the variable that won, and the fingerprint of a
file it is shadowing. It prints no key material in any form.

The SuperGrok subscription answers to `grok` and `supergrok`; `xai-api`
names the direct API-key account. Bare `xai` is refused everywhere as
ambiguous, with those two alternatives in the repair. Key status uses the
ACCOUNT, SOURCE, FINGERPRINT and ENV table in terminal/tab-delimited form.
Single-account OAuth status is one line and appends `run plakd login <account>`
when the credential is not ready.

## 9. Known limits

These are shipped gaps, stated so that nothing above reads as a promise the
product does not keep. The agent tree's own limits are chapter 03 section 17, and the
distribution and platform limits are chapter 06.

MCP servers bind through template tools (section 6.3); `plakd mcp` provides
setup, login and prompt inspection. Clients can request the read-only session
MCP view. MCP resource subscriptions, sampling and elicitation are not supported.
Streamable HTTP does not resume dropped legacy receive streams or support the
separate deprecated HTTP+SSE transport.

**Claude OAuth thinking has no body.** That route returns empty thinking
blocks -- billed, with a signature and no text -- because it selects
`thinking.display: "updates"`. Codex and Grok OAuth
admit auto-summaries; OpenRouter visible thinking is the upstream body.
Those operator-visible blocks persist on the product transcript and restore
on resume. They are not live-exercised on every model.

**Context occupancy is `bytes/4`; the admission bound is not.** No provider
reports per-part token counts. The host's context categories convert the
prepared body's measured byte parts by four (the same method as section 6.7), split
enrolled `AGENTS.md` out of the system prompt from last-compiled instruction
facts, and label every occupying row `est.` Envelope JSON is the unattributed
occupying remainder. The total is the anchored measure (the last provider
input count plus `bytes/4` of the suffix since); tokenizer-vs-`bytes/4` excess
is its own occupying row and a smaller anchored total scales the categories
down. That same total decides when auto-compact fires, but only once it is
anchored: the anchor is absent before a session's first completed round
(which includes a session carried forward from another build) and after a
compaction or branch transition. An unanchored total is shown and never
fires auto-compact by itself (chapter 01 section 10.3); right after a compaction it
can read high until the next round re-anchors it. Admission uses the anchored
item-delta bound (one token per new wire byte plus per-item padding and image
allowances), capped by the conservative whole-wire upper bound and padded by
the route margin. Without an anchor, a fitting conservative bound is used;
otherwise a plausible whole-input bytes/4 estimate may dispatch with explicit
non-guaranteed provider-decision evidence and a typed overflow backstop. If
even that estimate exceeds the ceiling, compaction runs before send (chapter
01 section 6.8). These rules drive `Fits` / `WouldOverflow`. The bound is a labelled fact;
leftover bound above occupancy is admission padding, not measured occupancy.

**The token counts on prompt renders are bytes over four.** The workspace
carries no tiktoken-compatible tokenizer, so the footprint table in section 6.7 is a
proportional comparison between routes, not a provider-accurate token count.

**SuperGrok publishes no plan or tier on its billing route.** The reviewed
vendor client splices that in from a second settings read that plakd does not
make, so the SuperGrok block carries no account line unless the billing body
itself happens to carry a tier.

**Interrupt latency inside a composition cell is unverified.** The cancel token
flips before the persist and the host does not block its poll branch on the
settle, but no live measurement of cancel latency on a running cell exists.

**Live qualification is tuple-specific.** `tests/live/STATUS.md` records the
tested revision, account, model, effort and scenario. A pass there never
promotes a neighboring model, route, workflow, or later revision.

**A build with another state key starts fresh.** Sessions an older or
newer build wrote stay in that build's state directory, named once by a notice
(section 2.5); this build cannot resume them without a carry.
