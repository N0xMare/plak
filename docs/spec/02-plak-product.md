# The plakd product

plakd is the Plakous host server and operator/batch CLI. External clients
consume its wire protocol; the repository ships no application client.
Attached and detached loops live in `plakd-core`. The product supplies
configuration, credentials, session-record persistence, shell binding policy
and presentation through hosted ports. CLI inspection and hosted session
options use the same host-owned catalog and attachment eligibility rules;
admission and projection rebuild do not require a client.

Chapter 00 owns layering and persisted versions, chapter 01 the library,
chapter 03 the agent tree, chapter 04 security, and chapter 07 settings.

## 1. Product shape

The installed `plakd` package has library and binary targets. The operator
CLI writes text or JSON; `plakd agent` writes only JSONL. Neither requires a
terminal. All faces use one runtime and store. Machine transports dispatch
before standard-stream locking. Bare `plakd` prints help and exits zero
without opening the home. Continue sessions by explicit session selection
or wire operation. The legacy resume verb, resume flags and placement-only
launch paths are not alternate entry points.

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
writes the views. Drive or child retirement failure does not skip release;
composed failure preserves both drive and release errors. Typed joins, not
diagnostics, determine hosted worker success.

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
observations; usage publishes first. Raw-config opening is idle-only. A settings save returns a
durable construction fact; the hosted loop applies it. The product shell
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
current key opens as authority. See `bin/plakd/src/home/` for product layout
and section 4.6 for the control socket. On a runner machine, `<home>/runner/`
is its private runner home, not the host's `<home>/host/runner/`.
Only the host uses the latter's exact-build daemons; stdio runner
connect never selects them.

See chapter 07 section 1 for project overlay and template precedence.

State-using starts check every home ancestor and reject symlinks and
non-directories except the platform's approved system links. A home that
already contains data must be owned by the effective uid and mode 0700;
writers refuse rather than repair it, and read-only inspection reports
the problem and remedy. Creation may set the mode on an empty directory
owned by the user. The home secret directory stays private. Subscription
OAuth state is outside the home, unlike MCP OAuth (section 2.3); the tree's
workspaces belong to the launch checkout (chapter 03).

### 2.2 The databases

Terminal usage is separate from diagnostic attempts. Replay never changes a
key's commit time, exact usage, model-operation count or frozen full account;
missing attribution stays unknown. Retain facts across session/account
removal until telemetry pruning. Recording start, loss and prune watermarks
describe only this store; prune and its watermark commit together, and
loss evidence can itself be lost. A schema cut starts a new disposable file,
without summing or backfilling older ones or changing runtime/export formats.
Report a retained subtotal, not an invoice or whole-home total. Coverage
is incomplete until proved, even for empty windows; null means unmeasured,
and unavailable is not zero. Unscoped refresh attribution stays null,
never inferred from the provider or default. See sections 7.1-7.2.

New work checks available space for the current user on the product-home
volume (nearest existing ancestor if missing), not the workspace. Sample
at attach/rebind, prompt echo and preflight (one shared sample), turn end
and ready child wake, not by a background volume poll. An unreadable probe
warns without refusing; a healthy sample clears the warning. Warn below
5 GiB; below 512 MiB refuse new root turns and spawns with a typed low-space
cause. Refuse before PromptStarted, refresh, compaction, inference or
continuation resets; retain queued prompts with drain paused and return
unqueued drafts. The spawn refusal is path-free and does not instruct
the model to delete files or retry. The probe reserves no disk space. Retry or a new request rechecks. Child wakes back off
without consuming mail, suppressing a wake, or preparing its receipt.
Existing turns, jobs, retirement and stores continue. Warning levels
are chrome only; refusals use the live operator-settings notice scope.
No location or warning row enters the transcript, export or model. A pending continuation outranks volume chrome.

Logical runtime-store headroom is separate (chapter 01 section 5.2). The host reads
the open backend's last usage snapshot, without reopening files, every
five seconds. Warn at the first crossing of each configured threshold
since the last dip below it. Publish the in-process fill from the first
threshold, republishing session facts when it changes or clears. Fill is relative to the ordinary admission threshold,
not the cap. Volume refusal outranks logical-fill chrome. Name the store
and binding bound with both admission thresholds. Give the remedies in
order: GC, deletion, then pruning only for other builds; child
work stops one reserve before root work (chapter 03 section 10.1). Thresholds and
rendering live in `crates/hosting/plakd-core/src/hosted/storage_pressure.rs`.

An authoritative storage-full refusal is distinct from preflight. Keep the
typed cause and exact pending mutation and retry publication every five
seconds, with per-write deadlines but no overall outage deadline.
Release store mutexes and yield while parked. Install cached queue state
only after commit; never consume the submission, change its identity, or
replay model/tool work to repair projection. New paid starts wait for
every flagged colocated authoritative store; retry the retained operation
or a minimal write. Only an authoritative write clears that store's pause.
One coalesced live notice per attachment, sampled independently on the
same cadence, names the home volume, space, retained work and retry timing.
No location enters exports, model history or the session log.

Cancel/shutdown retains recovery-required if it cannot be recorded; it
does not invent completion or reopen a living owner. An interrupted
product write preserves queue identities and leaves the host available.
Quit releases even with projection debt. Root interrupt stops only that
root's product wait; runtime handles share attachment shutdown and tree
writes observe the owning child's cancel or the tree's original attachment
shutdown. No store-wide interrupt probe is shared.

CLI rendering deduplicates repeated leaf causes in cleanup, release and
reopen errors, even in nested chains. Preserve stages, remedies, distinct
causes that would collide after compression, and numeric, Boolean and null
values. Formatting does not change typed sources or exit classification.

`runtime.sqlite3` and `product.sqlite3` are the authoritative cohort.
Plakous owns canonical history, checkpoints, the feed and runtime
recovery. The merged product file owns session/tree intent and external
effect records (chapter 03 section 14) and contains feed-derived views. Tree
custody and branch ownership are distinct. No transaction spans both
files: catch projection up, resubmit under the original identity or
withdraw only as section 2.6 permits. Discard and withdrawal are revision-checked;
withdrawal's notice commits with it. Operator notices use record commits.
For a prepared root batch, the product writer commits tree batch, queue
and submission together under the custody fence and session CAS. A
failure publishes neither side. Runtime dispatch follows durable commit.

The product composition root shares one lazy `SessionRecordStore` across
commands, roots, workers and shell fallback. Session and tree authority
share one writable connection per physical product file in a process;
the maintenance admission probe is short-lived. Serialize complete
operations including successor publication. Recheck the retained file
identity before use; detach replaced connections and retry failed opens.
Compare persisted intent collections for changes; reads and omitted
terminal retry bodies must not influence a subsequent writer.

**The transcript is a view, ordered by a feed-anchored key.** A session's
transcript is the merge of rows the projector derives from feed records, the
operator notices the product authored and, for an imported session, its
imported transcript (section 2.6), each carrying an immutable
ordering key (anchor sequence, lane, ordinal). It is bounded to 10,000 lines
and 16 MiB. Past either bound, the oldest lines are dropped in one batch down to
seven eighths of both bounds, and a truncation marker becomes the first row.
Trimming depends only on the rows in key order, so a rebuild trims identically.
A dropped line is gone from the view; a rebuild re-derives only what the
retained feed and canonical history still hold (section 2.6).

On attachment, the typed presentation is a contiguous newest suffix of that
projection, bounded separately to 10,000 conversation blocks, 4,096 activity
items, 64 notices and 18 MiB (with conservative encoded-row overhead). The
suffix ends at the first category or byte bound; original row identities and
ordering survive. A child activity whose composition parent is outside the
window is displayed without that parent or cell grouping. This window never
deletes stored rows or canonical history. Invalid snapshots remain refused,
with the typed validation reason reported rather than a generic warning.

Every transcript change is one of three row writes, all made by the
projector inside its transaction: insert a row at its key; replace the one tool
row that carries a call id, found through the unique `(session_id, call_id)`
index, keeping that row's key; drop the oldest rows after the marker. A
projector transaction touches O(1) rows per derived row and never reads, diffs
or rewrites the whole view, except a rebuild, which writes it from empty. An
operator notice is an intent write (section 2.6), and its row is inserted at its key by
the same transaction.

Projection-only transactions run under `synchronous=NORMAL`; every intent
write and any projection transaction that settles tree authority runs
under `synchronous=FULL` and restores it first. Because the store runs WAL, the
next `FULL` commit syncs every earlier frame. A projector transaction lost to
power loss is a cursor behind the feed, applied again on the next open; it can
never be lost out of order with an intent. A process crash loses nothing that
committed.

Typed historical projection diagnostics are log-only: the host records each
as a `model.history_projection` session-log event with its content-free identity
and message. They are never rendered as transcript notices or persisted as
transcript rows, and there is no acknowledgement or transcript deduplication
state. Repeated requests may log the same identity without interrupting tool
grouping. Other model diagnostics remain live turn notices. These observations
never authorize replay or change canonical history, transcript encoding, export
format or the state-key version.

When a projector transaction is refused, nothing of it is kept in memory: the
cursor stays where it was, and the next tick, action or open applies the same
records again. `submissions`, `workflow_requests` and `operator_notices` are
indexed by `session_id`, because every load reads them by session, and
`sessions` by its tree node (`node_tree_id`, `node_agent_id`), because a
spawn's account resolution and every tree-scoped head lookup read the root
line by node.
Each pass snapshots same-runtime ancestry once with a narrow metadata read and
loads only ancestor submissions. It never hydrates ancestor records, transcripts
or unrelated intents. Own intents are read after each feed page.

The product schema and CAS writes are in `bin/plakd/src/store/`.
One projector transaction writes the changed view keys and cursor;
session deletion cascades keyed views. Imported transcript rows are
notices enrolled once at anchor zero (section 2.6). Workflow requests and
feed-derived completions replace a separate workflow journal; only runtime
disposition blocks recovery. The optional `directory_attention` view field
requires revision admission before decoding; it is not a key change.

**Operator-terminal pins.** The private host registry owns terminals separately
from sessions' agent jobs, history, accounting and line ownership. Opening requires
an already resident session and its recorded node workspace; acquiring its
`ResidencyHold` must not open an agent or admit a turn. Every live or unresolved
terminal retains that hold and prevents dormancy and host idle exit, including
when another principal requests release. The private residency outcome is
`operator_terminal`. Release never implicitly closes another
principal's shell; confirmed close of the requester's terminals precedes normal release.
Completed unpinned rows
are skipped, and ambiguous close dispatch reports `operation_outcome_unknown`.

The host enforces two pinned terminals/session, four/authenticated principal and
sixteen total across all runners, including reservations and lost-instance pins.
New confirmed open attempts admit at most six per principal in a rolling minute;
lookup-only retries do not spend that budget. Exhaustion is proven-no-effect
`terminal_backpressure` with `retry_after_ms` equal to the remaining rolling-window
time (rounded up to milliseconds), and preserves confirmation for a later attempt.
Other terminal backpressure refusals carry a required nullable `retry_after_ms`;
null means no timed retry estimate is available. Eight
completed receipts remain per principal namespace; older key/digest identities move
to at most 4,096 compact fences. Fence exhaustion affects only that namespace's
new opens, never authoritative inventory import, runner bind or agent work.

A periodic same-instance/current-revision renewal preserves reconciled authority
throughout its round trips, including namespaces with only retained receipts.
A new open reserves host quota before creating or renewing its runner namespace.
Closed or quota-exhausted principal namespace receipts do not invalidate a complete
scope inventory or block agent binding; their own terminal operations remain refused.
First-bind/replacement barriers remain strict. Runner operations use per-runner
reconciliation exclusion and per-principal namespace
serialization; unrelated runners and namespaces do not share an operation mutex.
Shutdown joins runner cleanup concurrently within its existing overall deadline.
Acknowledging an unreachable terminal can release a host pin after an instance
change, after at least 90 awake seconds of continuously observed unbound state,
or after the runner id is proven absent from current home configuration. A transient
same-instance disconnect is insufficient. The unbound interval starts at the first
host observation and resets on any rebind, even one followed by another disconnect
between host observations. A malformed configuration or unreadable pairing pin is
not removal proof. The implicit local runner cannot be removed from configuration.
Every path still requires explicit authenticated acknowledgment and reports Lost,
never cleanup or death. A same-instance inventory reporting a live terminal restores
its pin, residency hold, idle-exit refusal and workspace barrier before admission.

Terminal tables, host mirrors, workspace pins, quotas and output rings are process-local.
There is no terminal table or pin file in the product store, no persisted-format
change and no state-key change: product schema remains 37. Local PTYs live in the
home-local daemon, never in the host process. On first bind after host loss, the
host obtains the paired runner's complete host/state-scope pin inventory before
any reclamation admission. It mirrors surviving pins and closes old namespaces,
never adopting old terminals or enabling old ids for input. A failed inventory
refuses admission; known pinned workspaces and their ancestors/descendants remain
excluded until cleanup proof or authenticated owner loss acknowledgment.
Unrelated workspaces are not held behind those precise pins.

A runner-only restart with surviving host memory retains known old-instance pins
as lost: an empty replacement table does not prove those shells died. If both host
and runner state are lost, surviving escaped (setsid or HUP-ignoring) processes
are explicitly unlocalized unknown loss, outside cleanup guarantees. Workspace
reclamation does not know about them. No cleanup or death is inferred and no global
first-use or unrelated-workspace barrier is added. The operator is responsible
for those processes; terminals do not survive host restart (chapter 04 section 2.9).

Reclamation admission spans actual removal/trim. A connection-scoped runner lease
excludes terminal opens in either order; drop/disconnect releases it. The runner
also guards its own VCS effects. Host-local and standalone removals use the daemon
lease, or hold its existing startup lock while no daemon is running. This neither
starts a daemon nor persists pin metadata. Session deletion checks runner inventory
or the live host mirror before its existing runtime archive/owner fence; terminal
admission cannot open an agent or bypass that fence.

Host stop/handoff ends terminal admission and controllers, then joins reachable
namespace cleanup for up to four seconds. Unresolved loss is explicit; a surviving
runner retains its pins, not a host database record. SIGKILL leaves namespaces to
runner expiry and next-bind reconciliation. Renewals run every thirty seconds.
Controllers bind authenticated principal, connection and generation, not supplied
names. Disconnect/replacement cancels them; reattach never replays ambiguous input.

`session show` reports the projected tool-call counter alongside transcript size.
Recovery keeps one transcript row per canonical call id even when the recovered
result is published after a provisional terminal. Counted call tombstones survive
until the canonical result, even when the transcript row was truncated.
If the pre-open projection fails, a current recorded head still opens. A stale
recorded head refuses with the actual projector or store failure, not lease
contention or recovery-required. Retrying a deterministic projector error is
not a recovery remedy; the reported failure must be repaired.

Telemetry is disposable; see section 7.1 for writer, schema and retention.
A mismatched current file refuses reads and writes before WAL setup;
older-file reports do not displace the current-file remedy.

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
mutations. The host refuses ambient provider key variables. Unavailable
gateway is a typed refusal, not local credential fallback. OpenRouter
allowance is read in the gateway; other API-key allowances are unobserved.
Admin output contains no provider key.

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
listing command. OpenRouter uses authenticated discovery, Compatible Chat
uses the configured literal and declared envelope, and other accounts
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

`status` reports recorded headroom on stderr without changing the
credential table; doctor also reports it. Probes do not scan retained rows; `status --json` reports only local storage and does not call the
gateway. Periodic host warnings compare fill to the cap, not the ordinary
admission threshold. Cadence and thresholds live in
`bin/plakd/src/runtime_headroom.rs`.

`plakd store backup` pins read-only snapshots of both cohort databases at
one instant or retries/refuses. Copies use one budget without a source
write lock; snapshot readers can delay checkpoints, not invalidate
durable WAL at shutdown. Release snapshots before validation. The backup
may contain durable intermediate states and does not replace recovery.
Logs, jobs, runner state, telemetry and credentials are excluded.
Stage private, self-contained copies outside the home, verify current
schemas and SQLite quick checks, sync and publish without overwrite.
Reject destinations inside the home or source stores, including symlink
aliases. The printed and saved manifest records state key, lengths and
SHA-256. Restore offline with a matching build, both files together, and
without old SQLite sidecars.

Native state is `r28.e39.p40`: exact runtime schema, last declared runtime
format cut and product generation, derived from the owning constants.
See chapter 00's persisted-version rules and chapter 01 section 5.2 for epochs
and the epoch-38 offline boundary. Holder-file formats also require a
key change; a same-key build must understand them. Per-kind account
choices omit the root kind, whose account comes from its line head (section 4.4.1).

The product store revision is a monotonic SQLite
`PRAGMA user_version` value. A step advances one revision and
may only add tables, indexes, views, or nullable or defaulted columns whose
default means exactly the old behavior. It uses only SQL and deterministic
backfill from that store's own rows. It must stay correct while the previous
revision's code keeps writing: a new table must not be an app-maintained mirror
of an existing table. A change to authority, lineage, history encoding or
binding digests instead bumps the generation and requires offline
migration at a declared format cut (section 2.5.1). Steps accumulate within a
generation and are deleted at its next
generation bump. A fresh store creates the frozen generation base and runs
the same steps in order. Each step starts at the pinned source fingerprint and
validates the exact destination shape and fingerprint.

Ordinary read-only opens and inspections never upgrade: they refuse an older
revision in range with `upgrade pending`. A revision below the generation or
above the build's current revision is incompatible and refused without
writing. Host startup, standalone commands, and embedded agent admission
check the product revision before opening a writable product or runtime store
or writing a runtime holder claim. Standalone admission checks only the range:
pending revisions and corruption keep the ordinary per-open refusals, and an
embedded refusal retains the face's error and terminal record. A
framework-capable older build therefore refuses an incompatible revision
without writing to any store there. The first real revision may ship only
once no pre-framework build can run against that state key: those builds can
open writers and the runtime store before checking the product revision.

Only the destination host, after the source drains and releases ownership,
may revise live stores. It holds the state lock and exclusive standalone
admission. It verifies each source revision and fingerprint read-only, then
uses a dedicated exclusive SQLite connection for the copy and revision
transaction. A short bounded retry tolerates transient readers; if a pending
store stays busy, admission refuses before any step commits. Before changing a
store it makes a consistent, synced `VACUUM INTO` copy beside it:
`product.pre-revision-<source>.sqlite3`. A failed copy refuses without
revising the store. All pending steps in that store and its user-version update
commit together. A crash before commit leaves that store at its source
revision; a crash after commit does not rerun its steps.

Stopped runtime revisions keep synced pre-bootstrap or pre-admission
copies. Do not publish a copy on failed validation. Retry preserves the first
copy and replaces at most one retry slot; refuse sidecars at that slot.
Names and publication are in `crates/plakous/src/sessions/store/sqlite/bootstrap.rs`.

After the first revision commit, same-key recovery is fix-forward: start the
destination or another build supporting the committed revision. Before any
restart, point the host service's stable executable link or pinned executable
at that build. The copy is for manual disaster recovery only: stop all users
of the store, restore the pre-upgrade copy, then run the older build. Writes
after the copy are lost; restoring just one store does not roll back changes
in the other stores. No host restores a copy automatically. On startup the
host removes abandoned copy staging and does not remove published copies;
`store rehearse` directories belong to the operator.
`plakd doctor` reports retained copies in the current state directory.
An operator may remove them after verifying the new host and deciding not
to restore the earlier state.

The additive runtime admission revision alone has a lossless stopped-store
reversal: drop its `admission_*` triggers, indexes and counter table in one
transaction. This restores the encoding-neutral schema while preserving
runtime writes after the revision. It is not a rollback of other stores or
of a codec-table bootstrap. Use an older build only if it also supports the
state key, record encodings and other stores' revisions.

See sections 4.5-4.6 for independent pre-stop binding inspection and reopen.

Session commands, including `run --session`, recovery, inspection and
export, use the same incompatible-build refusal for an id (or uniquely
matching prefix) recorded only under another state key. It does not present
that session as missing or open its foreign store as current authority.
Current-store ambiguity, integrity and storage failures are never replaced by
a foreign-session lookup.

A first stateful command warns once about non-current state, including
pre-key flat files, and otherwise starts fresh subject to the offline cut
gate. Nothing migrates or prunes implicitly. Best-effort startup counts and
sizes report unknown when unreadable or over budget and do not gate admission.
Doctor also inventories unowned copies under the home, current project and
known launches without treating them as removal targets. Missing or
unreadable ownership evidence other than absence of a disappearing path can
make the inventory incomplete; warn and require verification before manual
removal. A sizing budget exhaustion is informational. Copy layout determines
Git versus jj even after the launch is colocated.

`plakd tree release --force <tree-id>` is the agent tree custody break-glass
(chapter 03 section 14). It reads the tree's custody record in the current state's
`product.sqlite3`: none, or an already released one, prints that there is
nothing to release and exits 0. A holder proven to be running on this machine
(this process, or one whose `custody-hosts` lock is held) is refused with the
typed `tree_hosted_elsewhere (<binary id>)` refusal and exit 7: quitting it is
the remedy. Otherwise (a holder on another machine, or one whose lock cannot
prove it gone) it prints a `plakd: warning:` naming the holder's host, machine,
instance and build, releases the record keeping its fence and holder, and
prints the released fence; the next attach takes the tree under the next
fence, and every tree write the old holder still offers is refused. A holder
on this machine that has exited needs no break-glass: the next attach proves it
gone and takes the tree over. Without `--force` the command changes nothing and
exits 2; a bare `plakd tree` or `plakd tree release` prints its help.

`plakd tree abort-retirement <tree-id> <child>` changes a pending retirement
only with the host stopped and exclusive standalone admission. It checks
runtime archive and delete evidence before publishing the restored status
under normal tree custody. It refuses any archive or delete already
committed, as well as earlier intents that lack a recorded preceding status.

`plakd state prune-legacy` confirms explicit non-current removal, showing
paths and sizes; non-terminal input requires `--yes`. Reject unsafe or
linked entries, unknown schemas, unreadable databases and non-local,
busy or unprovable legacy holders. Never select the current key or walk
its jobs. Fence current product/tree writers, not current runtime readers,
writers or leases; idle WAL connections can coexist. Existing current
product state must appear in the locked inventory: only ENOENT permits
empty membership. Enumerate physical ownership from admitted tree
inventories, not from runtime opens or ref-name guesses.

Inspection releases database and holder locks before confirmation. Rebuild
the same ordered inventory under fresh locks and compare removals,
artifacts and carried ownership before any deletion; a difference requires
confirmation again and exposes only the component name. Hold legacy
locks through artifact and database deletion, release them before final
sidecar cleanup, and keep the current writer fence through cleanup.
Legacy lock probes open read-write only for locks and disable last-close
checkpoint cleanup even on refusal. Unlock holder files explicitly even
if duplicates retain the description. Distinguish busy from a lock error;
both refuse. Check and
remove owned SQLite sidecars with their database; disappearance is safe,
reappearance must not touch a replacement database's sidecars. Other
inspection or removal errors refuse. Apply the same safety checks to
pre-key files; known database sidecars are not separate confirmation rows.

Current and carried session ids, including source ids across workspaces,
protect exact physical ownership, including shared refs. Canonicalize
launches and copy paths (resolve missing suffixes from the nearest existing
ancestor). An unresolved protected launch taints only possible aliases.
Current trees are never selected; deleted current trees are selected only
through their tombstones. Keep ownership for carried sources in a durable
UUID tombstone before removing their state. Ignore other tombstone names;
an unreadable UUID tombstone is not empty ownership. All potentially
retained ownership must remain covered before any removal.

Retain unknown, unadopted, unreachable, dirty, linked, unregistered and jj
artifacts. Check all untracked and matching ignored files; exempt only
exact mint-owned regular metadata paths with valid bodies, not a prefix.
An ignored directory is exempt only if every member passes the same
validation. Git's final worktree removal is never forced. Retain missing or moved
launches. Explicit `--forget-missing-launches` only forgets inventory for
ENOENT with an existing immediate parent directory, never deletes repo artifacts,
and does not forget shared or potentially unmounted inventory. Report
retention reasons without content; independently safe groups still go.
Keep only ownership-bearing legacy entries and tombstones for retained
groups (with required DB sidecars/holders). Report removed artifacts,
forgotten ownership and retained inventory separately. Count forgotten
ownership only after removing its actual inventory. Partial success,
including nothing removable, exits zero.

References remain by default. Only explicit `--prune-orphaned-references`
selects safe, same-user regular references whose parent is owned and
not linked. Neither file nor parent is group/other-writable. The same current writer
fence protects current and carried ids across workspaces. Import commits its row before
publishing its reference. No configuration, credentials, logs, carry
documents or current state are removed. Maintenance schema and layout
inventories live in `bin/plakd/src/home/state.rs` and the state command.

Promoted processes spool their output under the current key's `jobs/`
directory (0700), one directory per runtime session (chapter 01 section 8.5). These
are current state: `state prune-legacy` never selects them and its current-state
lock probe does not walk the jobs root (a retention sweep may delete files
under it at any time). They are removed 24 hours after their job's notice was
consumed, by eviction under the root's 1 GiB budget (consumed files first,
then files 7 days without a write, never while the remaining files alone
leave no room), at the first open of the root after 7 days without a write
or consumption, or with their session (section 2.5.2). Only job layout names are
ever counted or deleted. Their paths appear in
tool-result and notice history, which is exported like any history; the files
themselves and their read admission are never exported or carried.

A foreign-key session found by its event log gets the same incompatible
session refusal: stop the host, export with the source build and import
with the destination, subject to the declared image cut (section 2.5.1).

Startup may refuse for projection debt only when the recorded head is stale
and the pre-open pass cannot catch up. It reports the actual failure, never
recovery-required; a current head opens and per-action debt checks still apply.

A store in this build's own directory at another schema version can only be a
damaged or hand-placed file. It is refused with a message naming the file and
saying it was created by an incompatible plakd build; nothing is moved.

An exact reopen refused for incompatible recorded evaluator bytes, path or
contract names the actual session id in the `plakd session export <id>` recovery
command, followed by `plakd session import <file>`. The library refusal stays
product-neutral; the hosted product renderer supplies the recovery commands.

#### 2.5.1 Carry-forward

The cut from `r28.e39.p39.t11` to `r28.e39.p40` uses stopped-store image
transfer, not portable session import. The source stays intact and vacant.
`plakd store stage-cut` verifies a stopped, synced backup against
its manifest, admitted source build, and the final source contents while
holding the writer and custody fences. It carries the sealed runtime image
byte for byte, verifies exact runtime admission on disposable copies, and
transforms schema-bound product and tree rows into a new, private product
instance. It copies verified retained job outputs, event logs and deleted
artifact inventories, but not live job registrations or derived log indexes.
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
runner custody and keeps its executor through the command; use the
running host or stop it on refusal. Local import starts no daemon.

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
arbitrary prose (chapter 01 section 10). Estimated size is not billing
or admission. Import warns on stderr using the actual seed route and
reported/admitted windows. Unknown capacity skips the warning
comparison, not import. Inspect carry with a temporary private export
that is deleted after a bounded probe; credential/catalog resolution
is permitted, but tool-plan compilation, MCP, runtime creation and
inference are not.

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

Destination exact-reopen inspection checks head and construction
without authority, recovery or child attach; tree compilation is
detached and MCP uses frozen data without starting servers. Unsettled
work, unfrozen MCP or refresh need can yield unknown. It writes no
state and never renews credentials. The verdict is restart evidence,
not permission for execution or replay.

**Offline portable migration outside the generation-40 image cut.** Settle
selected roots, children, submitted work and jobs; stop all source writers.
Use the retained source build and sidecars. List each local workspace's
roots (opt in to archived ones); export there, or use a paired root's full
id from the source machine without contacting its runner. Prefixes remain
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

Both operations read the merged product/tree store and the runtime store
read-only. Neither catches up projectors, takes a lease or starts or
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
media and HTTPS references without fetching or scanning media. Keep
reasoning visibility, text, opaque fallback and compaction summaries/counts,
not provider replay, native binding or replay account/model.
Name unavailable material; canonical messages have no individual time and
a trace is private conversation data, not a full timeline or authority.

Compatible optional additions do not change v1's existing meanings. A carry
version bump does not change the trace version. Publication is not a
retirement receipt (chapter 03 section 6.7).

#### 2.5.2 Session lifecycle: rename, archive, delete


A home-local title override sets or clears a label without changing
generated title, history or binding. Validate length, non-whitespace and
control exclusions without trimming; rename works busy or archived.
Archive/unarchive and rename use full ids home-wide; delete also permits
workspace prefixes. Forward lifecycle through a live host. Offline
mutation requires proven absence, not a refused or uncertain reply.

Archive is reversible, hides rows by default and filters before limits.
It allows rename, unarchive, inspection and guarded deletion only; no
runtime open, recovery, queue drain or continuation. Archived root attach
serves stored facts/history; child attach is unknown and Stop is a
successful no-op. Single-session GC requires unarchive; all-session GC
skips archived rows. Repeated archive/unarchive is a metadata no-op.
Archive and exact identity are checked together for prompt admission;
submit rechecks archive and revision in its write transaction. Saves
reuse only exact-revision collections or reconcile them under the write.

Refuse archive for a busy turn, live child, process, continuing or held
loss, queued prompt, submission or unknown running state. Hold the
resident slot, release idle owners, then renew and verify non-executing
branch leases on root and finished children through activity check and
commit; recheck durable work in the metadata transaction. Offline
archive refuses unbound reservations, where no lease can fence initial
creation; a live host can serialize them. Unarchive starts no work.
Lifecycle targets product id, not slot key: release the actor actually
serving the target (including a rebind successor), not one serving its
successor when operating on a dormant predecessor. Delete refuses busy
residents and releases idle ones.

Deletion fences with irreversible runtime archive rather than temporary
branch holds. Offline deletion refuses unbound reservations. Host deletion
can find creation by its immutable operation if its locator save was
interrupted. An unresolved carry still refuses until reconciled.
Directory workspace filters use canonical local paths only for local
placement; remote uses pinned runner id and saved UTF-8 workspace bytes.
Workspace, runner and archival filters precede limits. Carry dedup uses
source session and operation within runner/workspace, includes archived
rows and does not use directory limits.

On root open failure offer a read-only stored transcript and facts with
not-ready, detached and not-busy status. Its saved-history notice is
live-only; historical in-progress rows prove no work. Ownership/routing and
stopping refusals remain refusals; child attach returns the actual open
error. Retry a plain attach through the same slot except while the start
scan owns retry. During initial inventories show a retryable placement
refusal and saved first page without attempting open or failing the slot.
After start, open sessions still held by those links off the connection;
on success send `moved` for live reattach, otherwise retain read-only.
Only failed opens without automatic retry cause directory attention;
durable Stop clears it and withdraws continuation. Read-only rejects
execution, Resume and rebind rather than queueing. Validated retry-attach
uses the same slot and sends `moved` on success. Archived Stop remains a
no-op.

`plakd session delete <id> [--yes] [--abandon-children] [--abandon-jobs]` removes one session and all of its retained
runtime history. It is a remedy when logical retention bounds are full; physical
disk exhaustion may first require freeing disk space: Plakous never
refuses archive or delete for capacity (Plakous section 5.2), while a new-session operation,
compaction and recovery do not reclaim retained state. It resolves the id like
every session command (full id or unambiguous prefix in this workspace) and
refuses with one typed reason. The tree and dependency refusals are checked
before confirmation and again after it; **open** is found by archiving the
session's own runtime session, the first change it makes. Nothing is deleted
when any of them refuses:

- **open**: the runtime branch lease is live, so a running plakd owns the
  session (or its owner died less than a lease ago); close it there first;
- **live tree**: the session's agent tree has a child that is not finished
  (running, pending, paused, sealing or interrupted); the children are named;
- **recovery-required tree**: the session's agent tree has a child whose state
  needs recovery; the children are named and the remedy is the host's recovery
  (the Agents list's `u` retries one) or explicit `--abandon-children` on
  deletion;
- **fork dependency**: another product session continues from it (its rebind
  or clear source) or keeps its head
  in the same runtime session, as a fork does; the dependents are named. A
  session carried forward from it holds its own copy and does not block it.
- **running jobs**: the session or a finished child still has a durable job
  row with no terminal evidence. The refusal names the process ids (`pN`)
  and both remedies: open the session to reconcile and stop the jobs, or
  pass `--abandon-jobs`. Nothing is archived or deleted unless that flag is
  set. The check follows one stale locator, and the archive transaction
  refuses again if the head still has a non-terminal job, so a stale root or
  child locator with no running job still deletes. `--abandon-jobs` archives
  regardless and the command names the processes left running; unreadable job
  labels are reported as `unknown` and do not block this explicit choice. If
  deletion is interrupted after archive, `session gc --all` cannot recover the
  original abandon consent from the archive listing; rerun
  `plakd session delete <id> --yes --abandon-jobs` to finish it. It does not
  invent a terminal status. The same check refuses `plakd runner unpair
  <name>` while any session on that runner, or a finished child in its tree,
  has such a row. `unpair --abandon-jobs` drops the pin anyway and names
  those processes. Either way unpair removes only this host's
  `runners/<name>/runner.json` and does not edit the runner's allowlist.
  JSONL `stop_processes` with `process` set to one `pN` id is the user stop
  for that one visible background job and does not interrupt the turn. The
  same number on two visible lines is refused and neither job is stopped.

Without `--yes` it asks on a terminal and refuses on a non-terminal stdin.
Without `--abandon-children`, recovery-required children still refuse deletion.
With it, only recovery-required children of this session's own tree are exempt
from the unsettled-head refusal; live children and fork dependencies still
refuse. The root is archived first, then every exempt child runtime session
with a locator is archived: any live lease refuses before abandonment is
recorded. One revision-fenced tree save records their obligations as
`recovery_abandoned` on the existing attempt records (or records the same fact
for a child whose startup never published a locator). Recovery will not run;
the nodes are closed without runtime or VCS replay (chapter 03 section 14.2). No retention limit
is raised. The ordinary deletion steps then remove their runtime sessions and
the tree. An interruption after that save leaves the abandonment durable, and
the cleanup can be retried without the flag. A fork-source tree is never
abandoned by deleting its successor.
It then refuses, as a live tree, a finished child whose runtime head is not
quiescent (the tree row alone does not prove the child's runtime session is at
rest). It archives the session's own runtime session at its current head
first: that fences out a running owner, so an open session is refused before
anything is deleted. Then it deletes the runtime sessions of the agent tree's
finished children (each archived, then deleted at exactly the archived
revision), the session's own archived revision, the agent tree rows (only a
tree this session roots, at the revision it inspected; a tree reached through
a fork source belongs to that source), the job output directories
`state/<key>/jobs/<runtime session id>` of every runtime session it deletes
(removed after the archive fence, before that session's deletion), its retained imported reference file,
and finally the product record and the rows it owns at the revision it checked.
Before dropping a tree's only ownership rows it durably retains its physical
worktree, branch and candidate-ref inventory in a private
`state/<key>/deleted-artifacts/<tree_id>.json` tombstone. `state prune-legacy`
lists and reclaims these artifacts after the session is absent; dirty or unadopted copies
remain for inspection and retain their ownership inventory. A partial deletion keeps the inventory
but does not make it eligible while the product session still exists.
A runtime session found already archived (a previous run archived it and then failed) is deleted at its
archived head revision (`AgentSessions::delete_archived`), and one already gone
is not an error, so a delete that failed at any step is completed by running it
again. Identity bindings are kept, so a replayed operation is refused rather
than re-run. Deleting many sessions at once is not offered.

#### 2.5.3 Reclaiming history

`session gc` prunes superseded checkpoints through the facade without
changing conversation, resume, forks or export (chapter 01 section 4).
Logical capacity never refuses it; a physically full disk may need
space first. `--all` covers the home, not just this workspace; unnamed
child runtime sessions ordinarily prune on their own turns. Skip open,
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
and child thresholds, and the largest per-session reachable object
totals. Those totals overlap where objects are shared. Retention
inspection pages without pinning a read mark across the walk.
GC touches only its state key; report other keys held by living processes,
using their kernel locks rather than stale lock text.

### 2.6 Intents, views, and the projector

Projector reads are planned only for records on the product session's followed
lineage (or its initial creation record); sibling-branch facts advance the
cursor without loading their checkpoint contents. Missing required reads still
refuse the whole page. Fork and rebind catch-up projections observe interrupts
between pages, each committed under the cursor CAS. Partial ancestor pages
preserve the successor's recorded branch binding until its own head is
projected. The source publication settles the canonical receipt before
stopping successor catch-up: the source stays attached and any saved successor
remains available through an explicit resume operation.

Plakous is the only authority for what an agent did (chapter 01 section 5.11). The
product store holds exactly two kinds of state:

- An **intent** is something the operator or the product asked for. It is
  written by the product before it is submitted, keyed by an identity Plakous
  already deduplicates on (a command id, a workflow operation id, a create
  operation id) or by a product-local identity when Plakous never sees it, and
  immutable in every field that identity binds. No runtime outcome moves an
  intent forward.
- A **view** is state derived from the session's change feed by the one
  projector below. Views are rebuildable from empty, and nothing but the
  projector writes them.

Store creation identity, lineage, workspace and title as intent for
created/cleared/imported sessions; projected fork/rebind successors join
the request to the publishing branch fact. A record's immutable node,
root profile and frozen tools are fixed at creation, with lineage and
roster rules in chapter 03 sections 1.2, 3. A switch keeps its node and fixes
the selected profile; a plain fork starts its own tree; rebind follows
its frozen tree selection (including a fresh root for py-sdk). Resolve
a predecessor's tree only when its node is shared. A rowless tree uses
the genesis profile; a real tree uses its recorded epoch. Import/carry
keeps a resolvable source profile, else the bound home default. Freeze
the root template's tools only for its exact tuple, including listed
MCP contracts and each server's single placement. Successors inherit
as specified by the workflow. Runner display is a saved copy, never
placement authority. Lifecycle overrides and archival are home-local,
revision-fenced and never overwritten by runtime saves.

Selection is the creation intent or the published workflow request;
non-root choices follow section 4.4.1. Derive head, cursor, last root turn, first
prompt and counters from followed facts, not an independent ledger.
The last root records command, outcome, exact plain operator prompt
when available, and whether more history committed; successors inherit
it. Count accepted roots, distinct prepared or completed call ids and
each committed compaction once. Counters start at the branch seed and
restart after feed retention loss. Update directory-attention time only
from matching terminal facts: capacity/recovery times follow their
pause anchor; quota follows its own branch until root admission.
No timestamp changes pause or recovery authority.

Queue revisions, prompt history, submissions, workflow requests,
operator notices and attention acknowledgements are intents. Notices
record only facts not implied by the feed, including imported rows.
A workflow intent freezes its exact source, reason or selection and
operation id; Switch now freezes the profile, roster digest and exact
rowless-tree snapshot when needed. Completions come from runtime
admission/settlement or the derived new-session creation. The identity
registry remains permanent even when an unadmitted request is
discarded. Pause causes join anchored terminal/refusal/workflow facts
and host-authored causes by request identity; newest wins. Drain is
not persisted. Suppress wakes on idle interrupt, preflight failure,
discard, cancellation or capacity stop of a wake, or root quota failure.
Only later accepted user prompt or exact recorded loss/handoff
continuation clears it, subject to intervening suppression. The ordered
interrupt and continuation intents apply even without tree rows
(chapter 03 section 14.1). Carry has its own write-ahead intent.
Exact columns and closed tags are in `bin/plakd/src/store/` and the
hosted `session_store` module.

**Write-ahead carries.** A same-store binding-repair carry saves its successor's
record, with its stable create operation id, its carried-forward link and its
`carry_intent`, before the runtime create, and saves the locator, clearing the
intent, only after it. A crash in between leaves a record that names exactly
the create it was waiting for. No other path creates that runtime: a host
asked to open a record that still has a `carry_intent` refuses to create an
empty session under its operation. A record with neither a locator nor a
`carry_intent` is a create that has not reached the runtime (`plakd host`'s
`new_session`, or a crash between a new session's product save and its
runtime create): every working face's open (`plakd agent --session`,
`plakd run --session`, `plakd host`'s attach) creates its runtime session under its
`plak:create:<id>`, which the runtime store creates once; a read refuses it
as having no locator.

Every startup of a working face (`plakd run --session`, `plakd agent --session`
and explicit host session operations) settles the
workspace's pending intents, and every open of a record settles its own first.
Settlement is owned: it takes the source branch's lease
(`AgentSessions::hold_branch`), the same lease the carry itself holds from
reading the source to its create, so a carry still running in another process
leaves its intent pending, untouched, and an open of it answers `the carry into
session <id> is pending: another plakd holds its source; retry in <N> s` with
the store's lease period (`AgentSessions::lease_period_seconds`). That is also
the answer for up to one lease period after a crash, until the crashed
process's lease lapses. The settlement releases its hold on every exit,
including a refusal or failure partway through, so a failed settlement never
leaves the source leased. Under the held lease no carry can commit, and:

1. The create operation published (its genesis has a feed): the record binds
   that genesis and the projector catches it up, once the genesis is a carry
   of the intent's source: the next head of the source's line, or a new line
   whose provenance is `carried from <source session>:<branch>`
   (`plakous::sessions::carried_from_provenance`, read back through
   `AgentSessions::line_provenance`). Any other session under the carry's
   operation is an integrity failure that leaves the record as it is.
2. It did not, and the source branch is still its line's head: the lease is
   released and the carry re-runs from a fresh export of the source under the
   same record and create operation; another owner that takes the source's
   lease first leaves the intent pending, as above.
3. Otherwise (the source's line moved elsewhere or ended, its record was
   deleted, or its runtime is archived or deleted) the publication is checked
   once more and, still unpublished, the intent's record is deleted with a
   note naming why; its create identity stays bound, so a replay is refused,
   and the open lands on the source when its record is left.

`plakd session delete` refuses a source whose carried successor is still an
intent: resuming either one settles it first. The working faces accept an
intent record's id, which has no locator yet, and land on the record its
settlement leaves; read-only commands (`session show`, `session export`) read
the exact record they name and refuse a record with no locator.

An open of a record whose runtime branch a carry superseded, refused by the
runtime as `NotLineHead`, follows the carried-forward link to its successor
(settling it first if it is still an intent) and resumes that, with the
opening note `session <id> was carried forward as <successor>; resuming it`,
instead of a read-only refusal; the headless faces print it on stderr.

Carries keep their own write-ahead marker rather than a `workflow_requests`
row. The product store retains the node, virtual root profile, runner display
copy, frozen MCP placement, `switch` workflow kind, root interrupt cause and
continuation decision intents. It also owns terminal workspace pins (section 2.2);
none of those pins turns a carry into a terminal or an agent job.

Transient store refusal classes on hosted session errors are attached only at
read/preflight boundaries, not by the general session-error conversion. A
runtime shutdown or scheduled-compaction failure during a child wake parks it
with a transcript row; it is not a transient-read retry.

Host wake preflight failures and undispatched-wake discards write their keyed
host intents before returning to idle; idle interrupt writes wake suppression.
An unavailable store leaves suppression active in the live process and an
unwritten intent pending; the next wake check retries it before admitting work.
Open and wake admission read suppression and pause causes from the joined views,
not session columns. Drain and the live suppression cache are process-local;
saving a session record never persists either. Session records carry no drain
or suppression column, and there is no parked-compaction mirror.

Nothing else is stored: no delivery or workflow state machine, no drain state
and no runtime terminal marker. An intent-backed view
is computed by the projector from its intents and facts in anchor order, so it
rebuilds exactly like any other view.

Queue visibility and edit locks join raw intents and projected command
facts; never persist the join. Acceptance consumes only the exact item
revision. Rejection makes that revision editable; an edit makes a new
drainable revision. Only a submission without a fact locks its item.
Safe-boundary decisions use the join; queue writes use raw state.
The projector alone supplies the head, including before capacity repair.

Bind each submission id permanently to kind, item revision, exact bytes,
target and time. Compare stored rows to binding, including on first load
per connection; a connection remembers unchanged verified bytes until
discard/delete, so a subsequent connection detects out-of-band binding
edits. Reads enumerate relevant keys in the snapshot and reread only
unverified images. Invalidate cached keys on local writes including
rollback, external change and schema change; never seed from an
uncommitted write.

After root/steer ack, allow a bounded projector wait. Timeout/refusal
records live debt, never fabricated queue flags or a resend. One async join
can be outstanding; update on submission or projection changes with a
one-shot retry after refusal, even during parked tool work. Do not install
an in-flight join against changed submissions. Send-now refreshes the join.
Empty feed pages still read submission/workflow authority for retention,
not notice bodies. A caught-up fact clears debt before turn settlement.
Debt gates automatic delivery and different send-now, not queued follow-up
or direct Steer. Only the unresolved item stays locked. A deferred
send-now gets one catching-up notice per episode; stale edits refuse and
republish the authoritative queue. Retry the same bytes/id only after
the fence clears. Reopen projects first, refreshes the join, shows the
restored paused queue, and only then may resubmit the exact command on
operator resume. Recovery feeds, opens the projected head, and feeds
again; no stale-locator adoption or separate terminal writer.

Root admission and send-now submit the intent, never a separate product
delivery receipt. A reopened steer uses its exact stored target; it never
becomes a root or moves to a later turn.

Quit and release write no handoff marker or locator-only commit. On a
busy quit or control disconnect, start the root's promoted-job stop before
cancel settlement only without planned handoff, attached one-shot or
background-job keeper. Joined and escalated release use that result before
recording terminals/releasing the lease. After the final pass, release
even if interactive catch-up times out; the next open applies debt and
uses the runtime closure. For a published record, a release receipt,
including failure with a released locator, gets one lease-free pass for
release/abandonment/job terminals. The normal pass is bounded; quit's
terminal, final product/tree and post-release stages share one second,
not renewed deadlines. Escalated quit without a keeper cuts the
pre-release pass early for non-root stops and lease release. One-shot
still reports required projection failure. No post-release pass starts
past the quit deadline. A post-release timeout leaves debt and preserves
the exit outcome; typed refusal is cleanup failure and never masks
canonical release failure. New terminal usage goes only to the log.

List/directory, show/log, doctor, deletion checks and usage/telemetry
read without first writing a view. The projected release bit does not
prove lease ownership. Rehearsal projects in memory; export and GC
catch up lease-free. Open, fork, rebind, Switch now, clear, compact and
queue decisions use fresh projection. A workflow's exact projected
source must match the attached head, never an idle record copy that is
a turn behind after settlement debt. Context-capacity terminals also
come from the feed and get no special reopen publication.

A switch tracks the old attachment's bounded release; it saves no source
record and writes no binding or workflow completion. A switch back
waits for release, then projects and opens its head; a still-running
release refuses and stays tracked. Failure or panic permits ordinary
runtime reopen, not product repair. Host exit joins remaining releases
under one deadline. Exact time allocations live in the hosted runtime.

Write the immutable rebind request before dispatch. Join its branch
fact to the request in the source cursor transaction; publish successor
binding, copied notices and imported intents atomically. Seed exact
target views at the branch sequence unless retention loss, an intent-only
compaction pause or seed refusal requires ordinary rebuild. Do not
overwrite an existing successor cursor or inherit source clear joins.
Seed and rebuild agree on that lineage; no later source fact enters
the seed. Fork preparation reports progress by applied sequence and
observed tail between pages. Derive successor identity from the immutable
workflow ID and take branch commit time. Copy prompt history at
publication, which may be later than branch commit. A refused page
publishes nothing. If the create identity remains but the record was
deleted, settle source replay without resurrecting it, in either backend.

A clear reserves the empty successor and derived identities with its
request before runtime creation, copying no conversation or notices.
Join the successor's creation in its target-view transaction and also
check it read-only before withdrawing source requests. Rebuild repeats
the join without creation. Recompute it on each source commit; a
same-cursor writer cannot erase target settlement. No empty-feed commit
without a missing or changed committed clear join. Withdrawal requires
proof of no runtime; remove an empty view-less reservation, request
and its one notice atomically. An already missing reservation is fine;
a nonempty or projected reservation refuses. Retain all identity claims.

**Row provenance.** Every persisted `TranscriptRow` field (section 2.6) has exactly one
source: (a) a feed fact, including the record header's `committed_at_ms`; (b) a
bounded read at the record's checkpoint (`feed_items`, `feed_call`,
`feed_terminal`, chapter 01 section 5.11); (c) a join with a product intent; (d) a
host-authored notice intent in lane 1; or (e) live only, shown live and absent
from the persisted row and from every rebuild.
Root and child canonical reads share one row-order mapper for prose, image
chips, visible reasoning and mail. Hidden reasoning contributes neither text
nor an artificial prose boundary. The same canonical mapper constructs tool
rows and settles their result state, detail and wait facts. Root feed and
child history adapters retain their own authoritative call ordering, lineage,
process subjects, compaction identities and timestamps; those facts are not
inferred by the shared row assembly.

Every compaction's live tool row (manual, scheduled, capacity recovery and
automatic in-turn folds) uses the projector's `compaction-<hex16>`
call id, derived from the runtime workflow identity determined by the operation
id and exact source locator. In-turn start and finish observations carry this
workflow identity; the live row never obtains its identity from a random id or
another running row. Admission and settlement replace that live row
in place; they never insert a second compact row under another call id.
Settlement replaces the preview with the projector's row, including the feed's
start and finish timestamps rather than time spent qualifying the operation.

| Row | Field | Source |
| --- | --- | --- |
| user | text | (b) the turn's prompt item, through `feed_items` of the `HistoryAppended` that commits it |
| user | `sent_at_ms` | (c) the `submitted_at_ms` of the submission whose command id the turn's `CommandAccepted` names, including source submissions inherited along fork/rebind ancestry on the same runtime session; clear/import stop that ancestry. Absent when no submission names it (a child, an imported row) |
| steer | the row and its text | (b) operator-authored items of a committed `HistoryAppended` Steering segment, through `feed_items`; keyed at application after the preceding round, not at command acceptance. Accepted-but-unapplied steering remains in the queue/HUD and its terminal recovery notice, not a transcript row |
| steer | `sent_at_ms` | absent: canonical Steering history does not bind an entry to the exact command submission's host timestamp. Identical text, acceptance order or a prior turn is not an identity join |
| assistant | text | (b) the text blocks of the response `HistoryAppended` commits, through `feed_items`; a model round's prose and thinking are keyed at the record of the round's provider decision (`OperationAdvanced` of its provider attempt, `Completed`), ahead of the round's tool rows, as they streamed live |
| assistant | the partial text an interrupted turn streamed | (e) live only; a rebuild shows only the interrupted marker, and no outcome record carries partial output |
| thinking | location key and text | (b) reasoning parts with display text, through `feed_items` |
| thinking | `elapsed_ms` | (e) live only |
| tool | call id, exposed name, lineage (`parent_call_id`, `cell_id`), subject | (a) the effect's `OperationAdvanced`; a call rejected before preparation has no operation and takes them from (b) its call block in the response, through `feed_items` of its `HistoryAppended`; a missing subject is derived from the canonical call arguments through the live subject formatter, redacted and bounded identically |
| tool | canonical `name`, activity kind, detail | (b) the call block and result through `feed_call`; the kind is a function of the canonical name |
| tool | state, failure reason | (a) the operation's newest state fact, or the `TurnTerminal` that closed its turn; (b) the failure reason from the committed result |
| tool | `started_at_ms`, `finished_at_ms` and so `done:<elapsed>` | (a) `committed_at_ms` of the records that move the operation to `Dispatched` and out of it |
| tool | wait `timeout_ms` | (b) the call's arguments through `feed_call` |
| tool | wait `woke_by`, settled agent | (b) the committed result, read whole through `feed_call` |
| Code Cell | call id, exposed name, subject | (a) the Code Cell's `OperationAdvanced` (the outer call's exposed name and subject, derived as an effect's); at settlement the subject is the tally of retained child-call rows derived from their effect facts |
| provider-hosted call | the row, its name, arguments and result | (b) the hosted call and result blocks of the response segment, through `feed_items` of its `HistoryAppended`; it has no operation, so its state is the segment's commit: a result block in the same item as its call settles it, and it counts once as a tool call |
| Compact | the row, its state and outcome line | (a) `WorkflowAdmitted` and `WorkflowSettled` of the workflow (joined by operation id; a turn's own fold by its derived identity); the figures (`199.7k -> 12.4k`) from `Compacted`'s `tokens_before` and `tokens_after`, the pass and segment count from its `pass` and `selected_segments`; a failure's class from `Failed` |
| Compact | `started_at_ms`, `finished_at_ms` and so the elapsed time | (a) `committed_at_ms` of the `WorkflowAdmitted` and `WorkflowSettled` records |
| Compact | "still over capacity" | (e) live only: a host measurement after the pass; when it must survive a restart the host writes it as (d) a notice intent |
| tool | wait `waited_ms` | (a) the tool's own start and finish stamps above |
| process | job id, outcome, duration | (a) the process session's `OperationAdvanced` facts and their `committed_at_ms`; (b) the exit status from its committed job terminal |
| process | subject | (b) the starting call's command through `feed_call`, redacted and bounded as a tool subject |
| retry | every field | (d) a notice intent: a transport retry is not a commit |
| milestone | every field | (d) a notice intent derived from durable tree attempts, questions and root adoption receipts; an `adopted` milestone's file count and identity come from the successful tree operation receipt, and an `adopt conflict` milestone's paths (not in the result) from the call's tool-boundary facts |
| notice, recovery and turn scope | the line and its tone | (a) the `TurnTerminal` (claim, cause, whether a model round and a tool round completed, steering clause) and (b) the terminal record through `feed_terminal`; a recovered turn that completed uses the live completion wording. A `RecoveryRequired` terminal that already carries an abandonment report derives the recovery line instead of the pending-recovery notice. If a later closure abandons that turn, it commits no fact of its own: the projector identifies the closing record by its history note for a turn the views no longer hold open and no `TurnTerminal`. In both cases it reads the report through `feed_terminal` at the record that closed the work; it does not depend on the queue's pause, which later facts may replace. The first record carrying the abandonment supplies its key; a later history note for that same turn does not derive a second line or observation. Its session-log record is at least once (section 4.2) |
| error row of a failed turn | the rendered text | (b) the failure kind and message of the terminal record through `feed_terminal`, rendered by a pure function whose only classifier is the typed model error kind; a message without a kind, or with a kind the renderer does not frame, is shown raw and its words are never read for a category |
| notice, compaction scope | the not-applied and outcome lines | (a) `WorkflowSettled` |
| notice, queue scope (recorded rejection) | the line | (a) `CommandRejected` |
| notice, tree scope (pause and wake-failure lines) | the line | (d) a notice intent |
| notice, any other persisted scope | the line | (d) a notice intent |
| interrupted marker | -- | (a) a `Cancelled` `TurnTerminal` whose cause is the operator's interrupt: cause `Requested`, or any `Cancelled` cause of a turn an accepted `Cancel` `CommandAccepted` named (a cancel of in-flight work may be settled by an abandonment closure); such a turn derives the marker, not the recovery line |
| truncation marker | -- | the transcript bound (section 2.2), a function of the rows in key order: the projector's rows and the notices and imported rows anchored before the record being applied, so an incremental and a rebuilt view truncate alike; only projector rows are dropped, and a product row older than the oldest kept projector row goes with them |
| auto-continue | -- | never derived; only an imported transcript carries one |
| session header | -- | not stored: the session record intent (section 2.6) |

A field this table does not name is not persisted. A live row may carry more
(an `elapsed_ms`, a streamed preview); the persisted row the projector writes,
and therefore every restore and rebuild, carries exactly the sourced fields.
The projector redacts and bounds each row once, when it writes it, and a
bounded row is a fixed point of that bounding. A read bounds every stored row
again, the projector's included (`ProductTranscript::stored`, which every
restore, export and terminal publication of a stored transcript reads
through): a row this build's bounding wrote is shown as stored, and a row an
older bounding wrote, by whatever build and whenever, is shown as this build
bounds it. A change to the display redactor or the row bounds therefore takes
effect on read, with no schema bump, no rebuild and no write; the stored row
and the view state's byte count stay as written until the projector writes
that row again.

One pure projector applies ordered feed facts to views and intents,
with bounded read-only facade reads at the named checkpoint
(chapter 01 sections 5.11, 12). It consults no clock, config, environment or
live event. Read each page before its intent snapshot; skip facts at
or below the cursor. Immediate transactions atomically write changed
views and advance the cursor by CAS. Retry busy/moved cursors without
installing uncommitted views. A sibling fact only advances the cursor
unless it publishes a branch from this source. Publish the successor,
inherited intents and eligible views in that same transaction, using
workflow-derived identities and branch commit time. Inherit only
notices strictly below that branch sequence. The successor seeds or
rebuilds from its own lineage/head, never later source work. Plain
forks inherit plan authority through fork edges only; rebinds use their
own. A recorded fork survives target projection/attach refusal without
moving the live source or requiring workflow replay. Resume the saved
successor explicitly.

Run the same projector on feed notification, through a live outcome's
sequence before reporting it, on open/recovery/export/GC, and in-memory
for rehearsal. One attachment task follows and coalesces requests;
blocking reads/commits stay off async workers. Tree projection stays
inline with tree writes. Retain committed views across pages and
reload on failed pass, moved cursor or replacement task. Emit only
new/changed settled tools, except one retained-view reconciliation
after task or subscription replacement. Prune call bookkeeping at turn
end, not transcript rows or counters. Only clear-related identities
require a clear join; ordinary passes do not reload records/transcripts
for it. Streaming does not wait for notification processing.

After ack, return only joined deliveries, root count, wake suppression
and applied checkpoint/watermark from the tail, not copied transcript
or decoded extra notices. A short watermark is debt; terminal publication
takes committed views. Before release request a final pass and stop
the task. After-ack/interactive terminal/release waits are bounded at
400 ms, or by the shared quit deadline. A lost task fails its waiter
immediately; debt does not publish stale rows.

When after-ack debt permits a direct admission, refresh only the root
count from a committed cursor/state pair. With no cursor keep the
held count; invalid or missing state under an existing cursor refuses
before save. This does not advance projection, read full views or replace
revision CAS. Run a root on event and result wakes, intents and live
tree/job/readiness publishers. Arm coalescing deadlines only for pending
assistant output, limited progress or unsettled notices, with earlier
response-boundary flushes. Do not poll an unchanged child or quiescent
session's durable rows. Reconcile tree notices only for a changed or
unsettled revision, not text or progress updates. Unwritten notices or
refused projection retry on a one-shot deadline; open Usage watch,
cancellation and quit have their own bounds. Between turns follow feed
notifications, not idle observation polls. Short checks serve pending
work; quiescent checks reuse the bound tree identity.

Take normalized, bounded committed views and counters directly from the
live task, publishing a patch or a snapshot after a gap. Do not reload a
record or transcript for terminal publication. A narrow queue/locator read
checks consumption and branch guards. One-shot waits for final projection
and fails on refusal. Reopen step 2 projects inline. Incomplete passes
log typed debt; before the session record exists they change nothing.
Capacity and output-length warnings each have a single authoritative
row, including at catch-up; a live warning writes no separate notice.
Name the prepared output limit when known.

Streamed previews never persist. Committed rows, including sealed
reasoning and tool elapsed time, replace provisional rows by identity
without duplication. Hosted calls with no local lifecycle follow the
same route. Refresh views/counters before idle. A composition tally
counts distinct retained child call rows, not droppable observations,
and marks partial when retention could have removed one.

**Rebuild from empty.** View and cursor deletion is safe. Start at the
retained floor. With feed from sequence 1 and all required checkpoints,
rebuild equals incremental exactly, including sealed reasoning. A
successor applies its recursive source lineage and source notices
strictly below the branch fact, then that fact and its own records.
Import starts from its anchored transcript intent. A pruned checkpoint
read falls back by entry identity at the current head; a missing item
yields an earlier-output-not-retained marker. The Working checkpoint
window in chapter 01 section 4 preserves exact reads within that window.

Behind retention, seed the followed branch's own current head and
bounded canonical tail with a leading truncation row, not a sibling.
Reset counters, start before the retained floor and rebuild from
there. Suppress every row-producing replay at or below the seed's
tail sequence so retained activity cannot precede or replace the seed;
still derive bookkeeping, counts and unapplied terminal usage.
After the frontier use normal derivation. Retained branch facts recover
lineage back to its oldest surviving ancestor, even without creation.

If creation is pruned, prove it only by the retained runtime identity
derived from the immutable create operation; that also settles clear.
An absent fact for a submission or workflow anchored before the retained
floor is consumed silently, never a command/counter, withdrawal notice
or deleted successor. Otherwise use normal pending rules. Anchored
operator notices survive every rebuild.

**Ordering product rows against runtime rows.** Every transcript row carries an
immutable `RowKey` (anchor, lane, ordinal), and the transcript is ordered by it.
`RowKey` and its `Lane` vocabulary belong to `plakous-host-protocol`, shared
by the hosted projector and presentation consumers; their stored encodings
remain unchanged.
The in-process presentation snapshot is schema **3**: a `scope` (`Root` or
`Agent(id)`), a presentation-local `revision`, and ordered
`TranscriptItem { key, row }` values. It retains projector keys rather than
deriving identities from vector positions. The synthetic session header uses
`(0, runtime, 0)` in this presentation; the stored truncation sentinel is
presented at `(0, runtime, 1)`, without changing the stored key. Live rows not
yet replaced by their projector rows use an attachment-local, non-persisted
key namespace (anchors starting at 2^63).
Tool expansion, detail and timing use semantic call identity (`call_id`), so
they survive the provisional key's replacement at settlement. A provisional
thinking row without elapsed time is still streaming, while a canonical
thinking row without a recorded duration is sealed. Resync preserves live
clocks; a sealed-thinking patch retires that live clock.
An unsaved notice receives its provisional identity once; projector reloads
carry that identity with the pending notice rather than allocating one from
the rebuilt window length. A reload shows the pending notices after the
committed rows, in key order, and drops a named pending notice whose identity
the store already holds; that notice is shown once, at its committed key.
Committed product rows publish at their durable keys. A product row published
before settlement is replaced by identity in one patch that deletes its
provisional key and upserts its durable key; an attach or repair baseline
captured before that patch shows only its provisional key.
A reopen that cannot read the committed intents keeps the projection
it shows and logs `transcript.reload_deferred` instead. A debug build asserts that a
pending notice never sorts before the rows already shown; a release build
gives such a notice a fresh provisional key. Skipped headers and blank thinking rows claim no
stored presentation key. A debug build asserts that the stored projection's
retained keys are strictly increasing.

A keyed transcript patch is atomic, bounded, ordered, disjoint and
scoped to one exact baseline revision; the target revision must advance.
A bad scope, revision or resulting view keeps the baseline and requires
resync. Revisions are presentation-local, not feed/tree cursors; JSONL v1
and persisted history are unchanged. Keep root and at most one opened
agent baseline per face. Settlement normally patches it, even with an
empty patch to close live previews. Attach/session switch, clear,
overflow and resync establish snapshots.

One live reducer stages assistant/reasoning deltas in their provisional
rows; tool updates use call identity and replay discards remove the
provisional response tail. Do not publish a keyed patch per delta.
Raw root events and in-process scoped appends share that live state;
publish at assistant, user/tool, reasoning, retry, status or idle
boundaries, or attachment repair. Compose successive same-scope
patches only without crossing same-scope appends; coalesce appends
without changing scope, location or boundary. Resync and automatic gap
repair use the same live baselines, preserving in-flight keys, clocks
and stream indices. Only the scoped publisher owns keyed frames.
Settle a steer at the next prepared-request boundary, after the
previous round's output and before following model output; acceptance
alone is not evidence of application. Keep tool identity and elapsed
time. A root gap repair does not pay agent debt; replacing the agent
scope retires its old patches and gap state. Refresh does not cancel
root continuation. Clients own folds, rendering and selection.

Invalid keyed views assert in debug; release builds install a repaired,
sorted, deduplicated, bounded snapshot and emit one content-free host
warning and anchored product-lane notice per cause/scope. Later
snapshots keep the repair notice at that original anchor until clearing
or retiring the view. A face refusing a bad snapshot keeps its last
good view, requests one resync and preserves its own anchored refusal
note. None of this repairs stored authority. Exact key/patch fields,
bounds and reserved repair ordinals are in
`crates/hosting/host-protocol/` and the hosted presentation publisher.
A runtime-derived row's anchor is its record's sequence, lane 0, and its ordinal
is its position among the rows that record derives. An operator notice's anchor
is the cursor the authoring host had applied when it wrote the notice, lane 1,
and its ordinal is a product-local counter. Intent-backed views order their
intents by the same anchor. Imported rows are anchor 0, lane 1, in document
order, ahead of every row of the new session's feed. They are notices under
`plak:import:<n>` identities, so imported rows and notices are one key space a
store numbers once: a carried session's first commit writes the imported rows
first, and the notices recorded before that commit follow them at anchor 0
under their own identities. A notice therefore follows every
row the operator could already see and precedes every row derived from a later
record, live and after any rebuild. A tool row replaced in place keeps the key
of the record that created it. Committed rows are identified by their row key
(a document's rows by their position), never by call id: projector rows,
notices and imported rows stay distinct rows even when they name the same call
id, through every rebuild, export and import. Call ids repeat across a carry
because a carried session's successor tree numbers its mail from the start, so
its result notices can reuse an imported row's `child-result:<message id>`;
that id format stays as it is, and the consumers carry the rule. A live
observation updates by call id only a runtime-lane row or a live
(provisional) row; it never updates a committed product-lane row (a notice or
an imported row), and one that repeats such a row exactly is already shown. A
face settles a newly keyed row into a live preview or a provisional-key block
of the same identity, never into a block at a committed key. When the
transcript bound drops a tool row,
its call bookkeeping becomes a settled tombstone until the owning turn ends.
A late result neither restores that key below the retained floor nor counts
the call again.

**Exactly-once submission.** An intent reaches the runtime only under its own
identity:

1. The host writes the intent (a submission with its exact bytes, or a workflow
   request), and only then submits it.
2. The outcome is learned from the feed, never from the acknowledgement alone;
   the acknowledgement's `feed_seq` only tells the projector how far to read.
3. After any crash, open applies the feed to its tail, under the new lease,
   before it submits anything (section 4.2). An intent with no fact at the tail was not
   recorded, because a record exists if and only if its commit does, and no other
   owner can record it while this one holds the lease. What happens to it
   depends on its kind, after applying this precedence: a present fact settles
   normally; otherwise, an immutable write anchor below the retained window
   means silent consumption; otherwise, resubmit or withdraw by kind below.
   Retention consumption never replaces a retained acceptance, rejection,
   workflow admission or workflow settlement, even when its intent's write
   anchor predates the retained window.
   The exact Duplicate rule applies only after resubmission:
   - A command submission is submitted again under the same identity and bytes
     when its item next drains or is sent now; the runtime's answer to a
     repeated identity is its recorded outcome, never a second execution. A
     resubmitted steer is refused for any turn other than its bound target.
   - A host-wake submission is discarded with its queue item, and its tree
     batch is withdrawn with its mail unread; it is never resubmitted (chapter
     03 section 8).
   - A workflow request (compact, fork, rebind, clear) is withdrawn with one
     operator notice and never resubmitted: a compact says a compaction-not-started notice with an explicit compact remedy, the others name their own retry. A scheduled
     or capacity-recovery pass is recomputed when the paused queue is resumed.

   A cursor that reached the tail through a `BehindRetention` rebuild proves
   nothing below `feed_retained_from`. An intent whose immutable write anchor
   predates that window is consumed without a notice or withdrawal, including
   a clear and its successor reservation. This silent consumption takes
   precedence over resubmission and its Duplicate/Reclaimed notices. A newer
   submission with no fact is
   resubmitted under its identity as above. After a projection to the feed
   tail, an accepted `Duplicate` whose acceptance fact is absent from the
   views and whose views have `retained_from > 0` settles as consumed: its
   acceptance predates the retained feed. This rule is independent of the
   acknowledgement's `feed_seq`. A present fact settles normally; an absent
   fact with `retained_from == 0` is an integrity refusal, never consumption.
   A `Reclaimed` refusal also settles as consumed. The atomic intent write
   removes the item and records one notice that its result is no longer kept;
   no runtime rows or counters are derived from the consumed submission.
4. An intent the runtime refused is settled by the refusal. A recorded refusal
   is a fact (`CommandRejected`, a `WorkflowSettled` failure) and the view shows
   it. A compaction outcome carried by `WorkflowSettled` is rendered live
   without authoring a second notice intent; only the product's parked or
   prompt-sent decision is an additional notice. An unrecorded definite refusal
   has no fact; the host removes the submission (the item stays queued).
   A definite synchronous no-commit workflow
   answer permits live removal of its request only after a tail projector pass
   proves no admission or refusal fact exists, under the session revision CAS.
   The same transaction terminalizes its identity binding as `discarded`, so
   even identical replay is refused. No notice is authored by this removal;
   it removes only that operation's request, leaving every other request to
   open step 3. A live fork with unresolved product work refuses without
   withdrawing it. A manual compact still shows its live outcome line. If the host dies before
   removal, open step 3 withdraws the request with one notice (section 4.2). An
   `OutcomeUnknown` error is not proof of no admission and leaves the request
   pending; a compact `Unavailable` reply is a definite pre-admission refusal
   and goes through the same fact-checked removal. Paid work is never
   resubmitted after admission: an admitted compaction has `WorkflowAdmitted`,
   and only the runtime closes it.

**Construction binding.** `sessions.locator` is the immutable runtime
construction binding, never the head. It is set at creation or by a one-time
bind of an unbound record. Once set, subsequent record saves ignore their locator
input and preserve this binding, even when the live head leads the projector. When views exist their head
wins, including an absent head. After views are deleted, the construction
binding locates the runtime genesis from which the projector rebuilds them.
The product store has no delivery table, stop-handoff marker, drain-state column
or child-wake flag: drain is process-local, and pause and wake suppression are
joined from intents and views.

**Projection debt.** The host admits a new root, steer or workflow only when the
cursor equals the tail it last observed. A refused projector transaction is
debt; every action applies it first, and an action that cannot is refused with
the store's reason while observation controls and quit stay available. Debt is
never a recovery fence and never needs an exact reopen.

## 3. The command line

### 3.1 Grammar

`runner connect --stdio --binary` selects a safe installed immutable
image by its exact executable digest prefix, before home or daemon setup.
It searches admitted installer snapshots only. Verify the safe manifest
and actual hash, refusing absence or mismatch with an install remedy;
no fallback, download, link rewrite or daemon/job adoption. For matching
safe cohorts, prefer newest snapshot directory and break ties by path.
Exec that image's ordinary stdio command with the caller environment
and streams, excluding the selector. Its exact triple, pairing and bind
still apply. The installer layout and digest grammar are owned by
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
its detached process with curated environment and a separate log.
Home-local startup never recreates a deleted home and reconciles before
local sessions open. Pairing requires known build identity and proves bind
over strict SSH before saving identity. Inspect a paired runner's own
host scope without job bodies. Unpair removes only the pairing and refuses
durable non-terminal jobs on that runner, including children of other
roots. Runner secrets are local to the runner; placement is explicit.
MCP setup and OAuth follow chapter 07 section 3.5 and sections 2.3, 8.3. A test uses
the real bind path and an isolated pool, reports omitted tools and enabled
resources, stops the server and calls no model. Prompt inspection lists
arguments or prints the sanitized flattened invocation without a model.
Removal leaves login state for logout.

Unpair inspects root records and child trees whose saved placement can
involve that runner; an unreadable unrelated session is not a job refusal.
Once any tree has a cross-runner child, the host must not run a build older
than cross-runner placement support until all such trees are closed or retired
 (section 4.6, chapter 03 section 14).

`session show` runs read-only before state admission and optional
diagnostics. Inspect the runtime head through an in-memory feed catch-up,
without lease, lock or work. Distinguish missing locator, recovery required,
observed local PID and unknown remote owner. Local PID liveness is a hint,
not holder proof; unavailable inspection is not absence. Retain phase and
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
A Working head supplies its exact head and recovery phase, noting
uncommitted items are absent; its header does not count against tail.
Items show identity, projected kind, display text and tool counts,
not replay or payloads. Compaction has its own kind, and shows pass
and count only with exact segment provenance. Apply kind filter
before tail; JSON emits these same rows as JSONL. Child reads precede
state admission, telemetry and diagnostics.

Parsing effort does not admit it. Codex intersects with the row's ladder
and withholds the orchestration-only `ultra` option, including as a
default, without dropping the row. Composition is in section 6.5. Only OpenRouter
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
rather than stop markers or delivery receipts. Without views, rebuild
with ordinary retained-history rules. Report closure, lag and view
validity (bounds, one terminal row, no accepted-and-pending submission),
not content. Projection lag alone passes; invalid views or a refused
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

Failures print to stderr prefixed `plakd: `, passed through the multi-line
terminal sanitizer of section 3.5. One-shot terminal failures are
printed once by the CLI result path; operational notes remain immediate and
JSONL retains its terminal error event. An explicitly attested Claude
subscription quota notice is preserved without an additional unknown-cause rate-limit summary. Parse errors
are deliberately payload-free -- a fixed sentence naming the class of mistake and pointing at
`plakd help` or `plakd <command> --help` -- so that argv content, which may carry
a secret, is never echoed.

Native credential failures identify the account, typed cause and repair
together. Preserve a known network phase; claim unchanged credentials
only on evidence that no request bytes were sent. Transport refresh
failure advises retry online, not new login. If a generic missing
credential would hide the reason, classify the exact slot offline.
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

`plakd run` opens or resumes, then drives distinct admitted turns to
terminal results until idle. Pending process notices or child Result/
Question mail wake another turn after completion; running budget-promoted
jobs or children cause turn-free waiting. Leftover groups do not:
conversion after leader exit requires observed live group members,
not a failed scan. Stop leftovers by default. Explicit
`--leave-jobs-running` releases them alive and unowned, outside future
stop, release, attempt-end and hard-cap control. The caller cleans up.
Record `Released` before releasing session authority, not a process
exit or unknown outcome. EOF-bound unowned drains keep piped writers
alive; prefer redirecting service output (chapter 01 section 8.5). Host and
JSONL keep leftovers owned. There is no separate consecutive-wake cap.
Exit with the last turn status; a refused, failed or interrupted
continuation ends without retry.

`run` is non-interactive: every effect approval, newly requested or restored on
`--session`, is denied through the ordinary approval control. Stderr names the
tool and says `run is non-interactive`; it never waits for approval input. The
model receives the denial and continues under the normal turn rules. A
restored turn finishes before the caller's new prompt is admitted.
Repeated observations of the same offered approval id print and send its denial
only once; a distinct id for the same tool is a new decision.

If capacity refuses an automatic continuation and storage remains unavailable,
the run emits `plakd: run stopped at storage unavailable`, maps a completed or
truncated last turn to interrupted (exit 4), and performs the same job
stop/disown and child interruption cleanup as a bound. `--leave-jobs-running`
still relinquishes leftover groups first. No unadmitted wake item is retained.

The turn limit counts admissions including the first. A whole-run timeout
is one absolute deadline from before credentials/catalog preparation
through hosted admission, turns and idle waits. Job hard caps are
independent. Expiry during preparation cancels without admission.
A completed final answer with no work left is not a timeout. A bound
interrupts the turn, stops owned jobs (relinquishing requested leftovers
first), interrupts children resumably and exits 6; SIGINT uses the same
cleanup and exits 4. Join child interruption/release under the retirement
deadline. Attempt all cleanup, preserving failures. Record child process
stops on quiescent heads before retirement, as for the root; closed
control ingress is skipped and backpressure delegates recording to the
driver. Those conditions do not change the exit class, but actual
checkpoint publication failure is fatal.

Exit pauses queue drain; reopen with queued work is paused, and an empty
queue without a pause cause is live. No flag is durable. Root wake
guidance applies regardless of `turn.auto_continue`. Report one waiting
line per phase and one line per continuation; parked children count
as running, with known waits shown. Bound diagnostics name stopped and
interrupted work. Only the last authoritative answer goes to stdout,
once after release. The trimmed post-`--` prompt must be nonempty and
uses the JSONL admission bound. Parser values are in `bin/plakd/src/cli/`.

A new run needs `--account` and `--model`; it takes an effort only where the
catalog requires one, and it never invents a default. After compatibility
admission it refreshes the stored OAuth credential, then revalidates the
authenticated catalog. Catalog discovery uses a zero-refresh request gate, so
an expired access token that still reports durable Ready is rotated here
before the catalog GET. `--print-session-id`
writes `session_id=<uuid>` to stdout *before* the turn starts, so a caller can
bind to the session even when the turn later fails or is interrupted.

A turn has no wall clock in any face: `plakd run`, `plakd host` and the JSONL host
all build the agent with no turn deadline and the product's
`turn.max_model_rounds` cap (spec 07 section 3.2), and a turn that reaches that cap
answers from a tool-free wrap-up round. SIGINT in `plakd run` and explicit wire interrupt operations
are the operator's stops. The subscription request gate carries no elapsed
clock either; a turn's auth and catalog refreshes are charged to that turn.

The terminal outcome maps to the process: a completed turn exits 0, an
interrupted turn exits 4, and an agent or recovery-required outcome exits 5. A
completed turn whose committed answer was truncated at its output limit
(Plakous section 5.5, length classification) prints that answer and exits 5
(`turn_failed:output-limit`). A
recovery-required startup refusal in `plakd agent --session` emits one JSONL
`error` and one terminal `bye` and exits 5; the worker startup/join boundary
preserves its typed failure rather than reconstructing an internal error from
the diagnostic text. An attach refused because another live `plakd` process
holds the session's agent tree (chapter 03 section 14) prints the typed
`tree_hosted_elsewhere (<binary id>)` refusal naming that process's host,
machine and instance, exits 7, and in `plakd agent` emits one JSONL `error`
with `code: "tree_hosted_elsewhere"` and one terminal `bye`. A session that runs
without a hub keeps the refusal typed when a later tree write meets it (the
root batch written ahead of a prompt, the prompt's tree pass, the wait-receipt
settlement): the turn ends with the same exit 7 and JSONL `code`, and nothing
is written. Before the host socket
this refusal is the only behavior: nothing is routed to the holding process. For a supported recoverable unfinished turn, the session
recovers automatically the next time it is used: `plakd run --session` opens it, which abandons the unfinished
turn once (Plakous section 13.1) and then runs the prompt. `plakd session recover
<uuid>` does the same without running a turn and exits 0, printing the operator
line, or `nothing to recover` when there was nothing to close.
When a completed turn contains failed tool calls, stderr reports their count
and the turn's completion. It does not claim that the model worked around
those failures or that the requested task succeeded.

A model refusal is a settled canonical terminal, but it did not fulfill the
request: `plakd run` exits 5 after product publication and session release.
The hosted one-shot result distinguishes `Refused` from `Completed`. CLI stderr reports `model refused the request`; JSONL emits the typed, turn-correlated
`model_refusal` observation after publication, including recovered refusals.
An optional bounded, sanitized `detail` carries the provider-supplied diagnostic;
plakd does not infer a refusal category when none was supplied.
Canonical assistant output stays exact and appears once; an empty refusal leaves
stdout empty. Streamed previews are provisional and must not be treated as a
completed response when the provider discards them at refusal. The hosted transcript drops only the assistant text and thinking of that
refused response, including text that preceded a tool call of it, and keep
text from earlier model calls of the same turn. JSONL consumers discard refused
provisional output when they receive `model_refusal`. The JSONL host
stays available for explicit user action. Refusal does not trigger automatic
retry, clearing, fallback, or another dispatch. Pending prompts remain durable
and their automatic drain is paused until explicit user action. A repeated service refusal may
require the user to rephrase or explicitly start a new conversation.

The one-shot face drives the same hosted admission, turn, projection and
release path as the interactive faces. It exits from the authoritative turn
result only after the projector applied the record carrying that turn's
`TurnTerminal` (`TurnResult::feed_seq`) and the canonical session is released;
observation markers such as `AssistantDone` do not authorize exit. Projection
and release failures remain command failures even if assistant text was
observed; the unapplied records stay in the feed for the next open. In the
interactive host, projection debt never holds the control loop: queue admission
waits for a missing command fact, while workflows and quit proceed. The next
pass or open applies the debt.
A completed result with no visible text still exits 0 and writes
no assistant text; preview text does not change that outcome.

`plakd run` buffers assistant stdout until that boundary, then writes the complete
authoritative text exactly once. Preview events may contain only a prefix or
diverge from the result; neither can replace canonical stdout or the durable
transcript. Tool progress and diagnostics continue on stderr during execution.
`--print-session-id` still writes the id before execution. A settled interrupted
turn writes its committed partial assistant projection and exits 4. Retained
queued work stays paused after every one-shot; it is never drained by that call.

### 4.2 Resume and tree resume

An exact `--session` rejects binding overrides. Record loading does not
write. Validate each intent before changing revision, identities or
bodies; a corrected refusal can retry its revision. Eviction never
unbinds an identity from its content. At most one submission lacks a
feed fact; acceptance settles when projected, so another same-turn
send-now need not wait for turn end.

**Reopen is projection, exact open, projection, then settlement.**
A switch back first joins tracked release without a source-finalization
write. All faces follow these steps, including after host loss:

0. Apply the feed to its tail without a lease to name the exact branch
   head, including unseen prior commits.
1. Read that head's construction and open it under a fresh lease.
   Runtime recovery commits its closures to the feed (chapter 01
   section 5.5). A stale head repeats step 0 once; a second stale
   refusal is contention, not recovery-required.
2. Apply the feed through the post-open observed tail by the live
   projector's page transactions. Crash checks require this before any
   harness catch-up; that pass must be idempotent.
3. Settle unrecorded intents by section 2.6 rule 3. An ordinary command
   stays pending until the operator drains its exact ID and bytes.
   Discard an unrecorded host wake and withdraw an unadmitted workflow
   in the same revision CAS as its single anchored notice and remedy.
   Never resubmit a workflow automatically. A refused pass leaves
   them intact. Wake cleanup reads the projected delivery view, not
   a separate runtime command-reconciliation API. Runtime owns admitted workflows. Discarded identities
   and below-retention intents author no notice or successor deletion.

The ordinary turn drive owns a restored decision, with the original
identity and result. Start it only after attachment and before another
prompt, including on launch, switch and recovery. The early bounded receiver preserves the event; JSONL
sends hello before approval and accepts the newly offered opaque handle,
interrupt and quit. This is neither abandonment nor effect replay.

The host prepares a tree-batch intent before product submission, even
without a live tree. A compound write publishes both together (section 2.2). Apply acknowledgements and withheld-mail returns from the same
feed before selecting another batch. Product delivery does not settle
tree mail. After a successful feed pass and wake discard, the sole
product-to-tree join keeps pending user IDs and withdraws other
unrecorded batches with mail unread. A refused pass cannot authorize
withdrawal. Commit submission/removal and queue changes with the
record CAS; an unrecorded session-wide refusal also writes its pause
cause, not a rejected command view. The item stays queued and drain
remains paused until explicit resume.

A product view can be behind but is never a contradictory head oracle.
Startup refuses only stale-head projection debt or the runtime's typed
integrity, compatibility, revalidation, storage or ownership causes.
Recovery-required is exit 5. A Reclaimed command is consumed with one
already-ran/result-not-retained notice, no rerun, new count or drain
pause. Classify rejection before acknowledgement disposition: Duplicate
Reclaimed consumes, other duplicate refusal rejects, and only accepted
acknowledgement admits. A definite rejection keeps its queued item;
item-specific rejections may continue the drain, session-wide ones stop.

**Terminal rows.** One projector derives a terminal row from its
committed fact and named checkpoint, with the same result on live and
open-time closure. Completion joins nonempty final text with blank
lines except already newline-ended text. One recovery notice names
accepted-but-unapplied steering, which is not retried. Applied steering
gets no recovery notice. Abandonment
has one claim/cause line and, if applicable, one unapplied steering
clause, retaining the canonical statement; CompactionNotApplied says
whether earlier completed rounds remain. Truthful facts take precedence
over byte-identical notes. A plain Failed or Cancelled terminal does not
grow a steering clause. Failed, Refused and RecoveryRequired use their
committed error; RecoveryRequired with an abandonment report uses the
recovery line instead. Capacity commits its error, pause and head
together. No other path writes a terminal row, and projection of its
head cannot omit it.

A fenced turn's abandonment is in its closing record, so projection
lag cannot lose the claim or recovery line. In-place recovery logs
abandonment before applying the closure; that log can repeat after
crash. Ordinary open logs after projection and may lose the observation
in that interval. TurnUsage, Recovered and their log observations emit
only for newly applied facts, subject to section 7.1. The transcript
is a projection, not an exactly-once telemetry outbox.

In-place recovery reopens a replacement attachment, eagerly at idle
unless Quit is already deferred. Answer incoming intents after reopen.
Report the actual newly projected terminal. Failure releases the
replacement and leaves unapplied facts for retry. Jobs without terminal
evidence recover with unknown outcome. A restored queue is paused
until explicit resume or exact send-now; its items have no invented
JSONL origin.

Emit a content-free `queue.persist_failed` log when a queue intent write
fails, including detached/attached, idle/busy, delivery and one-shot
post-turn pause paths. The action and failure classes are closed, with
unknown errors reduced to store failure; the revision is the attempted
CAS, not its successor. Emit none for successful saves, rejected stale
actions or projector/non-queue writes. Do not log paths, payloads or raw
causes. Republish the unchanged queue and return any unsaved draft.
Diagnostics do not change settlement or retry. The event schema is in
the hosted queue intent diagnostics.

A definite admission refusal reports prompt not admitted, not completed
or recovery-pending. There is no canonical prompt row or new turn
count. Retained input stays queued without a duplicate DraftRejected;
return a draft through DraftRejected only before queue acceptance. A recorded rejection
marks the exact item in the view for edit or explicit submission.
Continue a live pass only past a classified item-specific rejection;
capacity, storage/integrity or unclassified failure stops the pass.

A definite unrecorded backpressure, queue-full or storage refusal
removes only the submission written for that attempt, atomically with
queue consequences, not a prior submission or permanent identity
binding. The item stays pending; an item-local refusal does not pause
the queue. Shutdown, ledger exhaustion or a lost acknowledgement
leaves the intent pending while reopen projects any fact. Ledger
exhaustion is a definite Session error to convenience API callers.
If removal cannot commit, keep the exact identity for later
deduplication. Logical reserve is not physical disk space; render the
appropriate GC, delete or free-space remedy.

Drain and pause follow section 2.6. Nonempty restored queues pause;
a pause holds work waiting at that time. When queue and unadmitted
workflow work are empty, a fresh prompt or follow-up starts a live
batch at idle. The newest anchored pause cause, including a host-only
refusal, supplies the restored notice.

One Plakous scheduling verdict governs scheduled compaction, sendability
and at most one follow-on (chapter 01 section 10.3). The host qualifies
and remeasures the exact prompt with the chosen child-mail batch first.
Already fitting work needs no fold; a pass that does not change the
head cannot follow on. If a fresh mail batch still cannot fit, send
a fitting bare prompt and leave mail unread with one note, even when
compaction is disabled. Replay never drops or reselects the batch; an
oversize replay stays queued and paused. Disabled oversize work parks.

An uncompacted scheduled result leaves any unsent prompt queued with
drain paused and gives the exact outcome and retry remedy. A fitting
prompt can still send without another payment. NoEligibleRange pays
nothing, changes nothing and never follows on. Log its distinct outcome; a fitting prompt
sends with the no-range notice; a non-fitting draft returns with the
shorter-prompt remedy, no child mail or paid-retry advice. A host wake
returns no draft and suppresses auto-continue until a user prompt.
Definite failure never follows on: a fitting prompt sends with a
separate prompt-sent notice, without a duplicate workflow outcome.
An explicit retry is new paid work.

After a semantic cut keep recent content and tool correlation but not
native reasoning made stale by the cut. Append-only progress keeps
valid reasoning, including new reasoning after the cut (chapter 01
sections 6.1 and 10.1).
Compaction is a workflow intent, settled only by the runtime feed.
A synchronous NotNeeded, NoEligibleRange or Unavailable, or proven
pre-admission Busy/StaleLocator, has no fact. After a tail pass the
host may discard only that unadmitted request under the session CAS and
permanently terminalize its
identity, with no notice. If it crashes first, open withdraws once
with the did-not-start remedy. Unknown outcomes stay pending. Failed
projection/discard logs and defers without suppressing a committed
outcome. A recorded refusal or admitted compaction never takes the
discard path. Runtime closes admitted work, never redispatching it
(chapter 01 sections 5.5 and 10.5).

Abandoned unsent or uncertain summaries leave conversation unchanged
and yield one no-redispatch line, distinguishing proved unsent from
possible billing. Apply a completed recorded summary and settle
Compacted. The notice is not a new answer. Resuming a paused queue
recomputes scheduled or capacity work; no abandoned/unadmitted
result parks for another compact. Live and reopen use the same
settlement path for counters, rows and queue remeasurement.

A fenced root recovers in place, never by clearing. When idle, release
and run ordinary exact reopen; do not replay or invent a host pause
intent. Retained lease-loss evidence can record an owner-lost interrupt
after recovery (chapter 03 section 14.1); other fences keep the normal
operator pause. A crash before closure leaves it for the next opener;
after closure the claim remains in the feed. Projection debt alone
does not fence. If eager reopen fails, the next action requiring a
session retries first, refuses with the cause and returns any draft
on failure. Explicit recover retries at once. One-shot exits 5 and
recovers on the next exact open. Restored topology is live and follows
chapter 03 section 14.1. Republish the paused queue with its exact
resume control; a newly typed prompt still runs. Only explicit resume
or the matching admitted lease-loss continuation clears its pause.

Before prompt admission on attached xAI OAuth, refresh a stale
catalog/credential receipt under the exact recorded tuple. Require
unchanged selected/effective configuration, account, credential
authority and login epoch, without rollback of generation. Detach
and exactly reopen the same session with fresh model authority, keeping
tree and queue, before measure, fold or admit. Failure pauses drain
and sends nothing. This is not rebind, publishes no branch/epoch and
cannot replay paid work.

A fork/model change facing a recovery fence publishes no branch or
runtime fact. Withdraw with one retry notice; a crash before withdrawal
leaves open to do so once. No automatic replay. Only the branch fact
materializes the successor (the distinct clear reservation is section 2.6).

### 4.3 The JSONL host

`plakd agent` is a closed JSONL v1 projection of the shared hosted session,
not a separate control plane. It speaks stdio without a transport
subcommand. Agent transcript open/close, keyed snapshots and patches, and
scope resync have no JSONL command or event. Topology is the tree's own
observation (chapter 03 section 16), never inferred from a missing
locator or directory. Request the initial snapshot only with topology
enabled; an explicit command without a hub reports unavailability.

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
| `job_terminal` | `job_id`, `owner`, `status` (`exited`, `stopped`, `released`, `outcome_unknown`), `elapsed_ms`, `output`; optional `exit_code`, `stop_reason` (`model`, `user`, `session_exit`, `attempt_ended`, `hard_cap`) |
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
The transport owns exact capacities and deadlines
(`bin/plakd/src/agent_jsonl/`). Spans record command kind, session ID and
admitted-to-completed latency, never content.

### 4.4 Wire v2

The host serves client protocol **14** only.
`Welcome.state_key` identifies the serving host's
native state identity, alongside its binary id and process generation.
`host_generation` is a wall-clock-nanosecond identity, not a monotonic counter.
Compare generations for inequality only; numeric ordering confers no authority. An
ephemeral extension-free session host uses an empty key. Protocol 13 serves the
product advisory frame `host_lifecycle {host_generation, phase, reason,
seconds_remaining, deadline_at?, target?, retry_after_ms?}`. `phase` is
`starting`, `draining`, `restarting`, `stopping` or `running`; `reason` is
`startup`, `paired_upgrade`, `cross_key_upgrade` or `shutdown`.
The non-shutdown reasons remain reserved wire variants.
A target has exactly `binary_id` and `state_key`. An optional
retry hint is a u32 bounded to 30000 ms. These DTOs belong to `plakd-wire-types`;
the neutral envelope carries the product's lifecycle extension.
`seconds_remaining` is zero and `deadline_at` is omitted on frames this
build emits. Both fields remain decodable.

This build announces `stopping` / `shutdown` for every planned stop
including the stop of a restart upgrade, and `starting` / `startup` then
`running` / `startup` around the start's inventories (section 4.6, **Startup
readiness**); all other phases and reasons are reserved. Socket and web
writers make a bounded final send attempt before closing. Connection joins and
advisory delivery spend the same host-wide stop budget: handoff receives only
the time remaining since stop was observed, less the existing stop margin; slow or lost peers
can miss notices, and duplicate final notices are allowed. Notices never
acknowledge a prompt, authorize replay, or alter admission. The native client
keeps lifecycle in a separate latest-only slot (`try_host_lifecycle`), never in
the bounded operator-stream queue; unread notices coalesce. New
admitted connections are seeded with the current phase, including a directory
connection arriving during stop; registration cannot race publication and miss it.
The `running` notice goes only to connections seeded with `starting`; a
connection admitted after the start completed receives no startup notice. Failure without a
notice remains possible. A destination serves ordinary Welcome; committed,
ready carried-root aliases use the existing `RequestRefusal::Moved`, not a new
successor field. The served product listeners match versions exactly, without
negotiation. On those listeners, a protocol 13 Hello gets only
`{"frame":"refused","kind":"version_mismatch","host":14,"client":13}`.
There is no Welcome or lifecycle frame after that refusal.
The unsupported standalone neutral diagnostic accepts only its reserved
version, not any product version. The host protocol crate's neutral convenience
clients are not product clients; product clients use the exact contract in
`plakd-wire-types::v14`.

The public stdio bridge reads exactly one bounded newline-terminated Hello,
within the same ten-second handshake deadline and maximum line bound, before
discovery or explicit auto-start. It forwards that Hello unchanged if discovery
succeeds. A mismatch emits only `version_mismatch`, even if the host is absent.
On a matching version, discovery failure
emits one `HandshakeRefusal::BridgeUnavailable` and closes (exit 1):
`{"frame":"refused","kind":"bridge_unavailable","reason":"absent","retry_after_ms":500}`.
The closed `BridgeUnavailableReason` vocabulary is `absent`, `starting`,
`stopping`, `incompatible_state`, `verification_failed`, and `start_refused`. Optional hints use
serde default/skip-none and are bounded to 30000 ms. Absence, starting and stopping
are retryable; incompatible state, verification failure and start refusal need operator repair.
No path, socket, raw error or stderr parser is part of this shape.
Absence requires no live socket or kernel-held host lock; incompatible state
requires a proved live host under another key (or conflicting live hosts).
Starting means a helper timed out or readiness was not reached within the discovery
budget. Layout, private-directory and permission failures are `verification_failed`;
remote-shell and unit-managed startup policy refusals are `start_refused`, with no
retry hint. Stopping is backed by a stopping
diagnostic on a verified kernel-held private lock; stale file text grants no
authority. The source marks its held locks as soon as stop is observed, before
connection joins. A host stop is marked `stopping` and
refuses a bridge even with `--auto-start`. Verification failures never become
absence or auto-start permission.
These are neutral transport handshake reasons; product lifecycle phase, reason
and target DTOs remain in `plakd-wire-types` beneath the generic host envelope.

Required `SessionRow.created_at` is durable creation time in Unix
seconds, not a sentinel or modification time. Attach, turn and reopen
do not change it. Host protocol owns the neutral directory type.

A console validation refusal carries field, code and bounded guidance,
never a supplied value or raw parser/resolver error. Identify root or
working-set field and index, another affected profile by ID, and a
config type mismatch by dotted key. Empty named working sets and
missing templates refuse before publication. Undecodable frames remain
protocol errors; there is no permissive decode hook or migration.

Terminal operations are attachment-free product requests, with the
original request ID and exactly one response. Terminal streams use
a separate bounded queue and sequence from zero, independent of
attachment snapshots, jobs, accounting and agent observation.

Open selects a resident session, its recorded node, client terminal
ID and validated dimensions, never arbitrary workspace, command or
environment. Open/attach consume exact action consent bound to
principal, connection and generation. Same-ID/same-digest replay
recovers only a recorded receipt, never a shell. Proven-no-effect
refusal preserves the grant; ambiguous dispatch consumes it and reports
unknown outcome. Attach uses an instance-qualified cursor; a second
controller needs explicit takeover, which revokes only that principal's
old controller. Old-generation or changed-instance terminals are lost;
runner loss suspends without disconnecting the host. Never signal a
remembered PID or claim unproved death. Unproved cleanup pins the row
and refuses release. Release/stop waits less than runner cleanup
(chapter 04 section 2.9); a closing row can still settle after refusal.
The operator may acknowledge unknown survivors without claiming exit.
Release-session closes the caller's terminals before ordinary release,
never another principal's terminal or an agent as a side effect.

Input/output carry exact offsets and strict base64. Acceptance does
not prove execution; ambiguous input never replays, but a
proven-no-effect rate/backpressure refusal can retry on the same live
stream. Duplicate or gapped offsets never write again. Bound outstanding
decoded bytes per direction. Validate an entire distinct-stream credit
batch before applying any grant; its principal and connection must own
the streams. Credit cannot exceed sent unacknowledged bytes, and a
slow viewer exhausts credit rather than filling a spool. Runner-ring
gaps reset the emulator before replay. Exit and unknown survivors
are distinct. Idle warnings use the runner's awake input clock, not
the host clock. Completed receipts may leave the listing without
dropping replay fences. Debug and audit never include terminal bytes.

Round-robin credited streams after responses, transcript and directory.
Blocked output advances no sequence or byte count. A stream starts
after its attach answer; coalesce adjacent bytes without crossing a
reset. Exit or Suspended is deliverable and ends the stream. Close
admission before draining queued output; later input/credit has no
effect. Disconnect releases controllers, not the shell; reattach with
fresh consent, without retrying lost input. Hidden browser tabs detach.
The browser owns its private scheduler. The host advertises and
enforces face-effective capability, quotas and byte limits. Exact
fields/limits live in `plakd-wire-types`, the host terminal console and
`bin/plakd/src/terminal_registry/`. Rate refusal does not detach other
traffic.

Files and Changes are attachment-free observations, not tool effects.
Resolve the saved root or recorded node at its runner without opening,
waking or recreating work. Unknown/retired workspaces are unavailable;
an unavailable runner keeps its typed refusal, never falls back to local.
Use BuildRead rather than a runtime journal.

Account status may carry a settled refresh outcome, UTC time and
content-free class for its exact account. Later pending refresh cannot
erase it; missing attribution stays unknown. A named slot never
borrows a sibling/default outcome. This is display, not authority.

File reads return exact bytes. Continuations bind principal, generation,
target, runner instance, path and full-file digest; changed content
refuses. Reserve capacity before I/O, consume the cursor after success,
and never resume by offset alone. Depth-one lists respect ignore rules.
Literal search is bounded separately by walk, input and output. Requested
paths must be UTF-8; skip and count non-UTF-8 result names. Distinguish
incomplete and empty, fold ASCII only for case-insensitive matching,
and require case-sensitive matching for non-ASCII literals. Bound the
whole execution including workspace resolution; cancellation drops I/O.

Shared principal request/byte and process concurrency limits refuse
before dispatch. A page reserves full hash work, not just returned bytes.
File and search concurrency use separate limits. The host advertises
enforcement and the face-effective files capability; the home-only web
switch does not gate verified same-user sockets.

Changes compares worktree against HEAD and carries index state and
opaque entry tokens, never caller-selected path, revision, option or
argv. Tokens bind principal, target, runner instance, repository, HEAD,
index, worktree and retained revision; expiry or changed inputs refuse.
An implicit root and explicit root share one bounded result slot.
Reserve admission before executor dispatch; results do not survive
restart. The retained set may exceed the returned page; identity bytes
are not response bytes. Untracked files use Files, not no-index diff;
binary changes report bounded counts. Noncolocated jj refuses; colocated
jj reports a Git view. A local Git version mismatch reports found and
required; a paired one reports VCS unavailable without version fields.
Do not substitute the host Git version. See chapter 04 section 2.6 for
execution policy and `bin/plakd/src/host/console/` for exact limits.

`config_patch`, `template_put` and `profile_put`, introduced in protocol 7
(current client protocol 14), use the P6
attachment-free seam, typed allowlisted fields and mandatory if_match etags.
Prepare/confirm binds the exact target/revision; conflict never auto-merges.
Publication replies distinguish Saved from published/durability-uncertain
(section 07 sections 1, 3, 5). No persisted version, export encoding, binding input
or runner protocol changes are introduced by these console operations.

Protocol 13 template writes and reads, template readiness and profile roles
use nullable `service_tier`: `fast`, `ultrafast`, or null for Standard.
Profile differences identify the exact session value in `root_service_tier`.
The definition-only `templates_list` read returns
`readiness: {state: not_evaluated}`. The evaluated source is the
`template_readiness` observation at session open and on `RefreshTemplates`;
it reports `ready` or `not_ready {reason}`.
Protocol 13 includes `session_profile` in the root attach snapshot and
publishes the successor's row after a profile switch lands.
In profile roles, `label` remains the display name and `template` is the
exact template name, or null for a session root without a recorded template.
`templates_get` projects a bounded `resolved_tools` menu from the same tool
plan and surface compiler as runtime binding, at the template's declared
access ceiling and composition. The menu labels core and template extras;
it does not start MCP servers or resolve workspace skills or topology grants.
The separate session model picker and settings still use the generic extras
fields and only advertise a tier for an account and model offering it.

Remote `SaveSettings`, `ApplyProfile {apply:default}` and the legacy
`RefreshUsageCredential` are local-face-only: refusal is
`refused_for_role {row:local_face}` before dispatch, with no config/credential
write. Remote clients use the confirmed host operations for settings, profile
defaults and credential refresh. Session switch/fork/use remain explicit binding
actions. Remote Use now never bootstraps a fresh home's default; only the local
operation retains that behavior. Transport-stamped provenance, not client
correlation text, distinguishes them and survives asynchronous answers.
Operator defaults select materialized agent templates through `root.agent` and
`roster.working_set`; a profile id is neither a config key nor a template name.

`plakd-wire-types` owns the serialized product extension DTOs and their
protocol classification, over `plakous-host-protocol`. Product handlers,
configuration and reload-file/probe authority stay
outside that crate. Moving these types changes neither wire bytes nor schema.

List and watch use the same directory projection. Its `superseded_by`
names the current open target for a predecessor with a published same-node
switch or rebind; otherwise it is null. The field does not change open routing.

Directory attention is independent of activity. The protocol 13 directory
reports typed reasons with occurrence timestamps, preview, measured or unknown
cost, and running and held counts. Clients use busy activity to submit
`follow_up` (Queue), never infer idle merely from attention. A runner
reconciliation subphase has the same typed meaning in picker progress,
directory rows and placement refusals.

Every protocol-5 NodeView carries its own required runner `{name,runner_id}`.
Local is explicitly `{name:"local",runner_id:"local"}`. The saved node id is
authority; the host decorates the canonical configured alias, or uses the saved
id when no alias remains. This does not expand JSONL v1 tree frames.

Child spawn selects a currently paired placement through its model tool
arguments or frozen template card (chapter 03 section 2). The existing node
placement record and NodeView carry the result; neither client wire nor the
runner transport changes. The opaque topology tool arguments and result text
in model calls and maintainer `invoke_tool` gain the runner vocabulary.
A new child bind or exact reopen on its parent's runner also requires that
runner's admission barrier. While it is pending, binding refuses; the recovery
driver holds the affected node and retries after admission.

`SessionInfoView.runner` is also required and names the attached node's own
saved placement, decorated by the host. Clients pair the existing product
workspace text with this label; a child never borrows its root's placement.
This is in-process chrome, not a persisted/exported field or a JSONL v1 event.

Protocol 12 adds session account choice (section 4.4.1), `DeleteSession.abandon_jobs`
(default `false`) and the `running_jobs` lifecycle refusal (section 2.5.2). The client
protocol number is **13** and must match exactly; the runner transport has its
own version. These wire additions change neither canonical history nor exported
transcript rows. The separate JSONL v1 command changes are described in section 4.3.
Protocol 5 introduced explicit placement, bounded creation options, directory
lifecycle and process-local draft identity.

The protocol 14 schema pin is SHA-256
`aac3305a1854ec580a4435ccef73da40216b8bf6be7acca3a70b7f53d0dd11f6`:
serialize the schema document as compact JSON with sorted object keys and
remove only its build-specific `binary_id` field. The offline schema contract
checks this build-independent pin. `plakd wire schema` prints the serving
contract and binary identity. The schema title remains `plakd wire v2`.
The [protocol 13 predecessor reference](../protocol/13/README.md) describes newest-first
history, exact retained replay, keyed root appends and addressed repair.
These are product projections, not changes to persisted transcript rows.
The [protocol 14 contract](../protocol/14/README.md) adds attachment loss accounting.

Protocol 7 adds process-local `operator_prepare {action}` and
`operator_confirm {nonce}` through that same attachment-free seam. Prepare
returns a host-authored consequence and a random nonce; confirm replaces it
with a one-use grant. Both expire at the original 60-second deadline. Scope
includes the verified principal, connection, host generation and exact typed
action (account/options or definition ID/revision). No reusable elevated
session is created. Four outstanding nonces/grants per principal are allowed;
disconnect and restart retire them. Product refusals include
`confirmation_required`, `confirmation_expired` and `conflict {etag}`.
Credential/config write capabilities in welcome are independent of reads;
verified socket peers are trusted by default, web writes default off.
An admitted mutation whose worker or response deadline loses completion
evidence answers `operation_outcome_unknown`, not a no-effect refusal.
Clients reread status/configuration and never automatically replay it. Native
login progress distinguishes `cancelling` from the worker's terminal phase;
an exchange that wins a cancellation race may still succeed. Account-change
replies carry nullable `remote_grant_may_remain`: only subscription logout
reports a known revoke/local-retire consequence, never an inferred revocation.

P6's private `host` family reads home account status/recorded usage,
profiles, templates and allowlisted configuration without attaching or opening
a session. `profiles_list/get`, `templates_list/get`, `config_get` and
`console_metadata_get` require config-read capability. Exact listed logical
IDs are not trimmed, aliased or interpreted as paths. Templates return withheld
markers for hook/environment literals. Settings metadata comes from the product
registry; spec 07's host applicability is distinct from publication scope.

Definition snapshots include bounded config/profile/template bytes, comments,
missing-file markers and built-in/build identity in generation-scoped opaque
etags. Changed inputs refuse Busy rather than claiming a multi-file transaction.
Reads cap files at 256 KiB, dependency bytes at 8 MiB and entries at 512; symlinks
and non-regular input files are not followed.
`config.toml` read failures refuse the request. Unreadable, oversized, symlinked
or non-regular entries under `agents/` and `profiles/` are skipped with bounded
`definition_unavailable` diagnostics naming validated stems; unavailable
directories are skipped without following them. Scan and consumed-byte budgets
still apply. Profiles referencing skipped templates are unavailable.
Responses cap at 256 KiB; stable
principal/request/source-bound cursors expire after 30 s, with at most eight
live cursors per principal and 32 host-wide. A successful continuation retires
its input token; shared snapshots count once toward the byte budget. Usage
pages retain one SQLite snapshot and acceptance-time `as_of`; concurrent
telemetry writes do not invalidate them. Credential/key generations still
fence the after-check and continuations. There are at most 100 rows
per page. No cursor holds a SQLite transaction. A terminal truncated page is
not a complete inventory. Cached/bundled model pages never fetch or repair a
catalog, never confer admission, and leave an unknown capture time null.

Welcome reports face-effective accounts/config read capability, configured
switches and the same immutable limits enforced by dispatch. Web switches are
home-only, default false and restart-bound. Same-user sockets are trusted by
default. An unreadable startup configuration grants neither web capability
and emits one content-free diagnostic; it does not block the non-web session
directory. Web endpoint startup still refuses malformed configuration.
Existing remote settings/profile-default intents remain unchanged in
P6; P7 owns their write-authority cut.

Protocol 6 carries attachment-free product requests as
`{"frame":"request","id":7,"op":{"op":"host","request":...}}` and
private responses as `{"frame":"response","id":7,"outcome":{"ok":
{"answer":"host","response":...}}}`. These payloads belong to the product
extension, not SessionIntent, observations, transcripts or model tools.
Welcome has a required `extension` field; an extension-free host returns
explicit null. There is no negotiation or fallback to client 5. Product work
is bounded and polled beside ordinary frames, so a pending read does not hold
the frame loop or create a session worker. Connection departure cancels its
waiting reads. Console admission can refuse `capability_disabled` or
`rate_limited {retry_after_ms}` without closing the connection. A request
deadline answers `deadline_exceeded`, with no session, selector or detail:
"the request took too long; retry". Clients never retry automatically. The
expired future is removed and dropped, its permits released, and its late
completion cannot publish another answer.

The multi-session acceptor mints the verified socket uid or admitted web
login before the handshake. Welcome and connection require that same
principal; neither face nor a later setter supplies authority. One immutable
product limits value feeds welcome and admission: 64 KiB before product
payload decoding, 2 in flight per connection, 4 per principal and 32 per host,
a 10 s whole-request deadline, and a principal-wide 20 messages/s envelope
bucket with burst 60. Files enforces its own 10/s, burst-20 budget beneath
that envelope; reconnect never resets either. Console frames are classified before the web transport's separate
legacy session-message close bucket. Capacity or rate refusal does not close
the connection. Reconnect does not replenish the principal's burst. Completed
or departing reads release both aggregate permits. Futures are polled only
when enqueued or woken, with a real wake notification selected by both
acceptors; the nearest read deadline is also selected. Request ids are unique
across all pending host and session operations on a connection.

Product `accounts_status` and `accounts_usage` are home-scoped reads without
attachment or session admission. Exact canonical full account ids are required;
no whitespace repair, aliases, sibling or default fallback is allowed. The
roster includes all seven defaults, bounded named-account inventory and, for
usage, retained historical account groups. Raw invalid directory entries count
toward the 512-entry scan budget. Provider allowance observations are read-only,
one at a time per host with a timeout of at most 5 s, clipped to the remaining request
budget minus a 1 s reserve for the after-check and paging. Cache hits do not
acquire the provider permit; misses wait for it within that timeout. Once the
allowance budget is exhausted, remaining accounts carry `deadline` allowance
diagnostics, never a refusal replacing recorded subtotals. An unavailable
allowance does not erase recorded subtotals. Counters are decimal strings, unknowns are explicit null,
and windows are half-open 24 h, 7 d or 30 d intervals by terminal commit time.
Pages retain the accepted as-of instant and measured snapshot. Their opaque
cursors bind principal, filter, window, host generation and source revision;
they expire after 30 s or a credential/key generation change, not telemetry
file writes. Recorded subtotals cover `[coverage.from,to)`, excluding facts
before recording/retention's lower bound. Limits are 100 rows/page and 256 KiB
per response, with explicit truncated-page or typed refusal rather than a
fabricated complete list. No SQLite transaction is held between page requests.

Allowance sharing is asymmetric. Console reads coalesce among themselves and
may reuse a native allowance observation for 30 s while the exact account,
consent and credential fences still match. Under local custody they may also
reuse an observation from a legacy refresh or join its in-flight read.
Native account status takes email and plan from that same read; it leaves
identity absent if neither field is available. Legacy reads never consume the
console cache: they retain fresh provider reads, their existing per-session 60 s
aging and their unchanged freshness law. A console read never refreshes a token
or retries a rejected token with a grant. OpenRouter allowance reads only the
exact key's `GET /api/v1/key` (relayed through the gateway under gateway custody),
never the account Credits endpoint.

Wire v2 is the framed host protocol. The closed JSONL projection in section
4.3 remains a separate surface. Neutral frames, intent/observation types and
views live in `plakous-host-protocol`; product extension traffic uses
`plakd-wire-types`. The hidden, unsupported `plakd agent --wire v2` form exposes
a single-session stdio transport. Application clients SHOULD use the public
`plakd host connect --stdio` bridge, the host socket or authenticated WebSocket.

Settings views carry product fields, never client-local appearance preferences.
Config publication serializes on the home's `config.lock`; host settings merge
only fields changed from the original view into the fresh effective baseline.
If that baseline cannot be read, publication refuses before staging templates.
Other whole-config writers remain last-writer-wins for product fields. Addressed
settings, usage, profiles, MCP and verdict views remain host-owned metadata.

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
  match the serving endpoint exactly, with no negotiation. The session opens before the welcome is sent, so any
  failure before dispatch, `plakd agent --wire v2` included, is that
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
- **Local faces.** A connection's acceptor marks it a local face (stdio's
  `plakd agent --wire v2`) or a remote one (the web endpoint); a connection
  is remote unless marked. A remote face is refused, `refused_for_role` with row
  `local_face`, the intents that exec or hand off the host's own build or
  answer with the installed build's path and probe output: `check_build`,
  `probe_reload`, `accept_reload_request` and `refuse_reload_request`
  (chapter 04 section 4.6). Nor is a remote face's attachment delivered, or
  replayed on attach, the observations only a local face may receive:
  `build_status`, `reload_probed`, `reload_probe_failed`,
  `reload_requested` and `lookup_status`. They are skipped before they are
  numbered, so the attachment's sequence shows no gap for them.
- **Requests.** A `request` carries a client-chosen id and an `op`:
  `attach` (a node, by tree and agent id), `detach`, `intent` (an
  attachment and a session intent), `ping`, a session request,
  `stop_session {session}`, or a directory request (below). It gets exactly one `response` with that id:
  `attached`, `detached` (a `detach`, or a `quit` intent that detached its
  attachment), `accepted` (the intent entered the node's mailbox; what it
  does arrives as observations), `pong`, `stopped` or `moved` (a session
  request's switch, with the new root), or a refusal: `backpressure`, `one_in_flight`, `disconnected`,
  `refused_for_role` (with its role-table row), `unknown_node`,
  `unknown_session` (a `stop_session` naming a session the host does not
  serve), `moved`
  (with the served session's root: the attach named a root the connection
  told its client of, in its welcome or a `moved`, of a session that has
  since switched, so the client attaches that node instead), `node_closed`, `node_retiring`,
  `out_of_reach`, `mail_refused` (with the tree's reason), `not_attached`,
  `session_unavailable` (with why), `unknown_session`,
  `tree_hosted_elsewhere {host_name, binary?, pid}` (another host process
  holds the node's tree), `malformed` or `unsupported` (with what
  the host does not do yet). A refused request did nothing.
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
  An attach whose prepared viewport is invalidated has one recapture. If no
  coherent cut arrives within the bound or the recapture cannot be installed,
  it answers `session_unavailable`.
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
  parked children on available placements does not set it. A live child turn uses
  the existing `tools waiting  /  <runner>` label only while its placement is
  held, never for a permanent refusal, without a new wire field.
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
  handed to the writer is not replaced. Neither an attach-time nor a queued
  baseline consumes an event sequence number. Retained replay patches still
  consume numbers starting at one. A droppable event evicts the oldest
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
- **Node attach.** An attachment to a child node of the session's tree
  holds that node's transcript scope and nothing else. Its attach snapshot
  is that transcript's baseline: the session opens it for the scope's first
  holder and resnapshots it for a later one. The session serves one agent
  transcript, so while any attachment holds one, another agent's is refused
  (`refused_for_role`, `transcript`) to a child's attach and to a root
  attachment's open alike, and the last holder's detach (a child's `quit`
  included) closes it. The attachment takes no root state, root
  transcript, pending approval, credential wait, root event or root answer.
  It is an attachment to the node, not to one actor: when `recover_node`
  (chapter 03 section 14) rebinds the node after an exact reopen, the attachment stays and
  its controls reach the rebound child. Its intents are the node's
  controls, sent through the session's mailbox tagged with the attachment.
  It gets back the `IntentStarted` of each, and of what the session sends
  in that window only the answers the control's publisher marks as that
  control's: such an answer goes out in a window of its own, opened by an
  `IntentStarted` whose correlation is the requester's prefixed `answer:`
  and closed by the window it interrupted, and everything in it but a
  transcript observation is the child's, kept for no later attach.
  A child transcript read may refresh its saved projection. If the
  projection write is refused as busy or full, the read serves the exact
  read-only fold instead of failing; it does not advance the saved cursor.
  Everything else in a child's window, addressed answers and error rows
  included, is the root attachments'. `prompt` and `follow_up` are deferred tree mail from the
  operator to the node and `steer` urgent tree mail (the
  `mail_topology_node` intent; text only, images are `malformed`). The
  operator writes as the tree's root, so its mail reads as the root's and
  reaches the nodes the root may write to: an attach to, or a control of,
  any other node is `out_of_reach`. The mail is written before it is
  answered: its request's response is `accepted` once the mail is durable
  (the addressed `draft_accepted` in its window), or `mail_refused` with
  the tree's reason, and the send's delivery is answered later with a steer
  acknowledgement (`applied` when the node's running turn took it,
  `queued` otherwise) or the send's refusal as an error row. Mail to a
  child owed its `recover_node` is refused by the child's slot and stays
  durable; its delivery settles, and is answered, once that recovery has
  run. `interrupt` (or `interrupt_topology_node` naming the attached node)
  is the tree's interrupt of the node with the operator as its cause, run on
  the tree itself rather than through the root session's mailbox, so it is
  taken whatever the root runs and takes effect on an owed child too; the
  node's own actor cancels its turn, and a refusal is the attachment's
  answer as an error row. It runs on the executor of the root session that
  took the tree's first root lease; an interrupt that executor drops
  unrun (it stopped) is answered as refused (`the agent tree's executor
  stopped`). A face's stop is that
  interrupt or the node's close (`close_topology_node` naming the attached
  node); a `quit` detaches the attachment, answered `detached`, and the
  node runs on.
  `background` backgrounds the top-level process calls in flight in the
  node's running turn, through that turn's own control
  (`background_topology_node`), and a process stop stops the node's own
  processes only, those its lines attached as that node
  (`stop_topology_node_processes`; a stop that also interrupts is the
  node's stop alone). The extension a face reads the usage view with is
  that view with the node's own session ledger (`read_topology_node_usage`):
  the allowances the session last read, and the usage of the turns this
  host process projected for the node's session; a child's turn time is
  not the host's to measure. Call detail names the node; opening or
  resyncing the node's own transcript resyncs it and closing it does
  nothing. Every other intent is `refused_for_role` with its row (`queue`,
  `workflow`, `readiness`, `recover`, `navigator`, `transcript`,
  `templates`), approvals (`approval`) and tool calls (`invoke_tool`)
  included until their answers are routed to the node's attachment. An attach to, or a control of, a closed node is
  `node_closed`, of a node whose hub is shutting down `node_retiring`, of a
  node outside the operator's reach `out_of_reach`, and of a node the tree
  does not hold `unknown_node`; a `quit` still detaches. Every control but
  the interrupt goes through the root session's mailbox, so it is taken
  while the root runs a turn and waits while it runs a workflow.
- **Faces.** `plakd agent` JSONL v1 and an attached session command are
  in-process attachments of their session's service
  (`plakd_core::hosted::host_service::HostService::attach_face`). The
  faces' service (`HostService::for_faces`) holds the session's mailbox
  without being one of its senders, so
  the session still ends when its last face sender and attachment are
  gone. A face's intents pass through the service as its attachment's
  (`FaceSender`): an agent transcript is opened, held and released there as
  for any attachment, and an open the service refuses (another attachment
  holds another agent's) comes back as the intent's `Refused` refusal. They
  go out on the session's own mailbox sender tagged with the attachment, so
  the mailbox's urgent interrupt and quit lanes with their coalescing, its
  one clear, compaction or fork in flight, its shutdown hooks (run on quit
  or when the last sender drops) and its storage interrupt probe are
  unchanged. A face takes its observations through `FaceReceiver`, which
  has the observation mailbox's receiving methods: each observation the
  session published passes through the service on the face's own read,
  into the face's queue, which holds the root transcript and the agent
  transcript the face opened and is unbounded, so the face receives what
  the service routed to it, in order, with its own correlation (a JSONL
  command id) back in each `IntentStarted` it owns.
  The session's observation mailbox stays the bound a slow face meets,
  with its own loss and resnapshot rules. A face attaches before the
  session's first observation and asks it nothing; its attachment ends
  with its receiver and closes nothing in the session. A faces' service
  passes an `IntentStarted` naming an attachment it does not hold (another
  sender's correlation on the face's mailbox) through unchanged, as no
  attachment's. A JSONL v1 command whose intent the service refuses gets
  an `error` record with its id, and the stream goes on. A face's service
  names no root node. The session's background processes are the
  state observation `processes {views, running}`: every live and recently
  ended process row of the session's job registry that its tree shows, and
  how many of those visible rows are running or stopping (a running process
  of a branch or tree the session does not show is not counted). The host
  publishes it when the rows change (a running row's elapsed time only by
  the whole second), so every root attachment holds the latest in its
  attach snapshot; a session that has had no process since it opened
  publishes none, which a face reads as an empty list. A clear opens the
  next session without an opening, so the host follows its `clear_view`
  with an empty `processes` when it had published rows, and a face drops
  its list on `clear_view` as on `session_opening`. Each row's command is
  redacted as the raw command the runtime displays (chapter 04 section 5) and
  bounded as a tool row's subject is; its output tail goes through the
  display redactor a tool row's detail does, whole lines only (a tail the
  runtime cut inside its only line shows as its ellipsis mark), with a private
  key whose BEGIN the tail lost redacted up to its END (chapter 04 section 2.10). Every wire
  v2 face is shown a job's lifecycle the same way: `job_started`'s command
  and `job_terminal`'s output are redacted as a row's are, while JSONL v1
  (section 4.3.2) keeps them as the runtime displays them. A child
  attachment gets none, and JSONL v1 never projects
  it. The root-only `promptable` intent gates passive maintenance and has no
  answer window. A child attachment is refused (`refused_for_role`, row
  `readiness`); `plakd agent` does not send it.
- **Serde.** Frames, intents and observations refuse unknown fields;
  intents and observations are tagged objects (`kind`, and `body` when
  they carry one), snake case. A
  snapshot or patch decodes only when it validates; a diagnostic is
  bounded as one made here; image bytes are base64.
- **Schema.** `plakd agent`'s build publishes its own wire v2 schema: the
  supported `plakd wire schema` command, available in ordinary release builds,
  prints one JSON Schema (draft 2020-12) document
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
The tree records the template and the resulting exact account when it
spawns a child; a later choice does not rebind existing children.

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

Host rollback below the first build supporting cross-runner child placement
is unsupported once any tree has a cross-runner child, until all such trees
are closed or retired. These trees use existing store records, so an older
build would not be rejected by store admission and could route a child to
its root's runner instead of the child's saved placement.

**Restart upgrades.** The source stops and the candidate starts normally
on the same key and stores. Only the home, stores and daemon-held jobs
cross this boundary, not listeners, in-process authority or an upgrade
verdict. Ignore obsolete verdict files. A changed key requires offline
migration (section 2.5.1); operator tooling refuses before stopping.
Qualify while the source serves, using the candidate's inspection verbs,
without runtime/runner ownership, credential resolution or inference.

- `plakd doctor --json` and `plakd gateway check --json` (section 7.3, section 4.7) report
  the candidate's configuration, store and gateway verdicts as one object.
- `plakd store rehearse` makes a consistent read-only copy of the merged
  product store in a new home-local directory and applies the candidate's
  pending revisions there. It rehearses a pending runtime change on its
  own copy. Bound total work, remove partial copies on failure, and write
  no live store. Report pending revisions/bootstrap and the probe path.
- The candidate's `session check-binding --gating` and the independent
  source audit qualify live binding changes (section 4.5). If revisions
  are pending, point both candidate binding and reopen probes at the
  rehearsed product copy. A live probe does not apply pending revisions.
- `session check-reopen` verifies the root and every open child (section
  2.5.1). For a paired placement it connects read-only to an already
  running exact candidate daemon beside the incumbent, under the same
  runner home. The explicit probe command path leaves the runner link
  unchanged and cannot change the pairing identity, machine or roots.
  No answering daemon means refusal. Without a source baseline a
  build-attributable child fault refuses; missing, unreadable or
  byte-mismatched evaluator artifacts under a matching contract are
  pre-existing, not build-attributable.

A typed unsettled-work root is not a refusal when an identified child
is interrupted and no root turn is admitted. Record each root verdict
or deferral with heads, branch revisions, tree revision and placement.
Immediately before stop, reprobe only changed or unstamped roots unless
their runner is deferred. Do not probe or compare stamps after stop;
handoff writes invalidate them.

The service stops through planned SIGTERM, never by force. Admitted
root turns gate operator tooling, not host stop. Residents and their
children use planned handoff; lost owners follow the configured loss
policy (unset means continue here). No individual child consent is
required for a handoff. The stopping bound below applies.

Before starting the candidate, prove both host locks free, exclusive
standalone writer admission and no writable store users. Stopped backup
holds both host locks and writer admission, taking bounded synced copies
including committed WAL. Backup is required before a product revision
or runtime bootstrap. A same-key no-revision/no-bootstrap restart may
omit it, but still proves vacancy and relies on scheduled backup for
logical damage. Then move the stable host link and start the unit.

Start the candidate through ordinary stopped revisions, exact opens,
recovery and start scan, not a startup comparison with baseline data.
Before starting it, failure can restore the source links and restart.
Once it may have opened the stores, including failed start or absent
Welcome, fix forward with a build supporting every committed revision.
Returning to the source after a non-migrating restart is allowed only
when these predicates hold at recovery time:

- The state key and each SQLite revision match; no new pre-revision,
  pre-bootstrap or pre-admission copy exists.
- Clients speak the restored wire version and advanced runner links
  have been restored to the exact source snapshot.
- A runner line taken over by the candidate stays with that candidate.
  Never clear fences or roll back runner stores. Record paired job
  inventory at stop; prefer fix-forward after moving live job authority.

Restoring both stores from the same stopped backup is manual disaster
recovery only, with every user stopped. The source then starts from the
backup and loses later writes. Neither a one-store restore nor automatic
host recovery rolls back the cohort.

Clients reconnect to a new generation. Unknown submissions are not
replayed. `plakd host wake` submits one fresh ID to an already running
host and never resends a lost answer. Operator rollout can wait until
no admitted root turn remains, including the requester's, then send
the classified result once to the requesting session after service.

Settle old-protocol local jobs before upgrading; their later inspection
reports unknown outcome. Same-protocol revision/flavor changes carry
promoted running and terminal jobs under chapter 01 section 8.4's
retention protocol. The candidate runs new work on its native daemon;
sweeping takes each recorded head lease and controls only allocations
identified at their original endpoint. Jobs do not move or restart.
The durable consumption and runner ledgers prevent duplicate results,
starts and ambiguous writes. Only confirmed original-daemon loss without
terminal evidence yields unknown outcome; transient loss is not an exit.
The original daemon leaves after obligations and idle grace end. With
live jobs, do not skip beyond the compatible retention versions.

A reverse same-key restart does not reverse process authority. A root
transferred through retention cannot reopen or wake in the original
runner namespace, including a former protocol-keyed local layout. The
fence survives empty inventories and daemon restart. Return to the
compatible exact-triple build, sidecars and links; preserve both stores.

Start and qualify each paired candidate daemon beside its incumbent.
Advance and verify dedicated runner links immediately before host stop.
From that point the source opens no new connections; existing transports
and jobs remain with the incumbent. The installed candidate command
must prove its exact triple, pinned runner identity and roots. An
undeployed Mac runner may be deferred under chapter 06 section 8; its
placements remain unavailable until qualified and deployed.

Shutdown closes the MCP pool and bars new source-owned helpers. Stop/reap
owned SSH, launch, evaluator, Changes and stdio MCP helpers within one
cleanup budget, logging incomplete cleanup without waiting on unrelated
children. A successor opens fresh transport/pool entries under frozen
bindings. Independent daemons are not helpers and keep their jobs.

Native login, introduced in protocol 7 (current client protocol 14), runs in
a dedicated account-service worker, never the
session intent mailbox or host action loop. Only the owning authenticated
connection receives its challenge; poll returns sanitized phase, not a replay
of the challenge. Disconnect cancels the attempt. No attempt or completion
authority is recovered after host restart. Cancellation uses an attempt-local
channel, not process SIGINT; an exchange already admitted retains the facade's
existing recovery/quarantine law. A missing completion answer requires a
status reread, not a second exchange.

The supported command `plakd host` (feature `web`, enabled by default)
is the per-user host process, run in the foreground under a systemd
user unit or a terminal multiplexer on the host machine. It serves every
session of the home, across workspaces, to the clients of its control
socket and, with `--web`, of its web endpoint (section 4.5), through the session
directory (section 4.4).

The service refreshes native catalogs at startup without requiring a client.

**Discovery and auto-start.** The stdio bridge checks the client's one
bounded Hello before discovery, then forwards it unchanged; it never
handshakes twice or falls back to embedded execution. Inspect all live
keys: a different key or multiple keys refuses. Stdout carries only
protocol bytes and stderr carries diagnostics. Flush promptly in both
directions. Input EOF closes only that client's write half; do not
reconnect or replay ambiguous input.

Only proven absence and explicit local auto-start permit an unmanaged
host. SSH and any current or legacy installed service entry refuse,
even in a managed restart gap and without inspecting the unit's home.
All starts share the home guard. Startup allows a longer bound than
ordinary discovery. A starter that loses the log lock retries discovery
rather than assuming service. The detached starter uses chapter 07
section 1's environment, the public home as cwd, null stdin/stdout and a
private bounded stderr log supervised by a reaper. The launcher waits
until the child claims the home or exits; a losing child cannot start
late after the winner exits. This receipt is not a Hello. The service
uses only admitted recent or explicit workspaces, never the home itself.

An unmanaged auto-start host exits only after a full idle interval with
no connections, resident/opening/releasing sessions, startup continuations,
pending Stops or handoffs. Activity resets the interval; uncertain
eligibility prevents exit. The scan and idle check use the same uncapped
durable candidates, including beyond the directory limit. Check durable
debt off the accept loop and before expiration. An unserved continuation
or a runner with unresolved stop debt blocks exit; ordinary unavailable
placement does not. A turn waiting for placement remains resident.
Log content-free blocker changes; never evict to become idle. Foreground
and managed hosts do not idle-exit.

Retry startup opens only on explicitly transient pre-admission runner
inspection or unavailable/busy line-identity errors, not explicit runner
refusal, ownership, protocol, recovery or unreadable eligibility. Retry
with capped backoff while eligible, waking early on runner change.
Recheck stops, archival/deletion and current loss policy on every attempt.
Reuse the slot, not prompt or effect inputs. A closed inspection socket
or uncertain stop does not prove idleness. Embedded inspection covers
all root/child lines; its timeout covers communication, not storage.

On idle expiration unlink the socket while holding the home lock, then
drain its backlog even if already absent. Queued clients cancel exit,
reset the interval and are served after rebind. Without a queued client,
discovery retries under the held lock. Retirement or rebind failure
ends service rather than keeping the lock without discovery.

A serving terminal displays a connection-local, nonblocking build mismatch
with a planned restart remedy when both known identities differ; neither
reconnect nor matching/unknown identity carries a mismatch. Neither a
probe nor background executable hashing delays the first frame or
Welcome. No client automatically restarts the host.

Bind all endpoints before starting a home-local runner probe. Bind
failure starts no daemon and stops no incumbent daemon or job. Local
admission waits for readiness, which settles asynchronously. The exact
startup, socket and retry bounds are in `bin/plakd/src/host/`.

- **One per home.** Direct, unit-managed and starter-created hosts take the
  exclusive `host/host.lock` before startup and hold it through shutdown.
  They also retain `state/<key>/host.lock` for state-key liveness and holder
  diagnostics. All `host/run/*.sock` entries and every state's kernel lock
  are checked: a live other-key host refuses the start with the key/holder
  diagnosis; multiple keys are reported, never silently selected or stopped.
  A missing or stale socket does not prove absence. A held kernel lock is
  authoritative even if its pid text is stale; a free lock naming a live pid
  is not a live host. Unverifiable files/directories fail closed. No
  start crosses this guard, including the start of a restart upgrade. Existing jobs must settle and the old host must
  stop before a manual state-key transition.
- **Identity.** It binds its custody identity at start (chapter 03 section 14): the
  home's `host-id` and this process's instance, which its start line names.
- **Control socket.** `host/run/<key>.sock` under the home, 0600 in a 0700
  `run/` under a 0700 `host/`; a socket found there is a dead host's, since
  only the holder of `host.lock` replaces it, and the host removes its own
  socket, before releasing the lock, when it stops. Only the user who owns the
  directory may speak on it (chapter 04 section 4.7). A connection speaks wire v2
  lines as stdio does: its hello is answered with a welcome that names no
  session, or refused (`version_mismatch`, `malformed`, `busy` past 64
  connections), and then it is a client of the session directory. It is a
  remote face (section 4.4): nothing on it execs or hands off the host's build. At
  most 16 connections wait for their hello at once; another is closed
  unanswered, and a failed accept is retried after 100 ms. A client that
  leaves, or one whose write makes no byte progress for 10 s, detaches;
  its sessions run on. A connection is detached if its outbox exceeds 8192
  frames or 64 MiB of non-snapshot output, including ordinary output being
  sent. Snapshots are paced separately (section 4.4). Output failures log the
  queued bytes and lines, connection age and in-flight frame kind without
  frame contents. A pending batch retains
  a hard 30-minute total send bound. A large baseline that continues making byte
  progress is not detached merely because the batch takes more than 10 s;
  neither a slow nor a stalled client holds up another client's sends.
  Sending checks host stop within 50 ms and abandons the connection
  on stop, including idle-exit stop; the hard batch bound cannot delay the
  planned 45 s session handoff. The WebSocket sender obeys the same stop
  rule. The reader can admit an intent while a baseline is in flight; its
  answer can pass queued pages but still waits for the current frame.
  The WebSocket and Unix control socket drivers check for ready client
  messages before settling replies and again before draining the
  attachment, in bursts of at most eight frames. When the previous
  ordered batch had drained before reply settlement, that turn's replies
  and attachment output can enter the same batch in order.
  An intent whose answer is lost or timed out has unknown outcome, not
  permission to mint another submission id. Other connections remain
  independent. The host uses one shared Tokio runtime for its connections
  and sessions, with a bounded asynchronous worker pool. SQLite and other
  synchronous work do not occupy asynchronous workers.
- **Sessions.** A session opens in its own workspace's product context
  (section 1), as `plakd agent` opens it with no overrides, when a client first
  attaches it. Each resident root has a task on the shared runtime and a
  blocking driver that does not run another root. Admission is bounded so
  resident roots do not exhaust the blocking pool. A session panic fails
  that worker without stopping other sessions, and the host drains session
  workers before stopping the runtime.
  A session stays resident while anything keeps it (section 4.4, residency in a
  host); it releases after the idle release, 300 s (the hidden
  `--idle-release <seconds>` sets it), and the next attach opens it again.
  An open refused because another live process holds the session is
  `tree_hosted_elsewhere` with that process's machine, binary (when it
  recorded one) and pid; any other failed open is `session_unavailable`
  with why. A working face (`plakd agent --session`, `plakd run --session`) whose open is refused for a lease another live process
  holds is refused the same way, exit 7, naming that process, and a running
  `plakd host` as such with how to release the session there; the lease's
  own refusal, with its retry time, follows. Only the open's refusal is
  named: a holder whose lease lapsed while it lives (a stopped process) is
  taken over under the lease law (section 2.6), not refused. The directory's rows are the home's newest 256 sessions. A
  dormant row's activity is its root's durable record: `stopped` after a
  stop, `held_after_loss` while a lost host's turn waits for Resume,
  `continuing` while a continuation that runs by itself waits for the next
  open (a planned handoff, or a decided continuation a crash left pending),
  `idle` otherwise; its live work is none. A resident row counts non-root
  pending, running (including parked), paused and sealing nodes as
  `children`, along with interrupted children that have an automatic
  continuation (a handoff hold, a pending or running continuation, or an
  owner-loss hold under the continue policy that did not interrupt a
  continuation); only owner-loss holds that require consent (under the
  hold policy or after an interrupted continuation) count as
  `held_children`, never in both counts. Any live child also makes the
  row busy unless operator attention takes precedence. A session is held elsewhere by its tree's
  custody holder or, for every session, by the holder of its runtime
  lease, whose holder record names the process (spec 01's runtime store
  holder proof; `plakous::sessions::holder::sqlite_branch_holder`); either is
  named only when it is not this process and not proven gone: a holder on
  this machine whose lock is free is a crashed session process's, and its
  session reads free; one on another machine reads held. A missing lock
  file reads a custody holder held (it may have been removed under a live
  one, chapter 03 section 14) and a lease holder free (a live holder keeps its
  lock while it holds any record). A store that cannot be read fails the read rather than
  read a holder free. This process's probes of a lock are serialized, and
  a lock found held is asked again twice, 5 ms apart, so a probe never reads
  a dead holder alive because another probe held its lock that moment.
- **New session.** `new_session {runner, workspace, profile?, template?, model?, request_id}` creates
  a dormant session on the selected pinned runner. Workspace is an absolute,
  canonical directory on that runner: creation refuses changed canonical
  spelling before saving, never rewrites the requested bytes. Profile selects
  root template plus working-set names and is exclusive with advanced
  template/model overrides; model is `{account,model}` and affects only the
  root binding, not grants or child cards. Omission uses the home default.
  Freeze root_profile names and root account/model/effort at creation;
  card/tool bodies still freeze at first open/genesis. Every session-aware
  roster/root-tool resolution uses the saved selection through selection_config;
  a removed saved template refuses rather than substituting a default.
  Embedded NewSession stays payload-free. The request id must be a
  uuid; the session's id is the version 5 uuid of it in the namespace of
  the home's `host-id`, so a retry of a request whose answer was lost finds
  the session it made and answers the same `created`, and never makes a
  second one. The record is one product commit; the runtime session is
  created when it is first opened, under the open's own law (section 2.6). The
  session is dormant until attached, and any face may open it first: the
  first open of a session no face has opened creates its runtime session.
  Check committed replay before runner probes or profile/default resolution.
  Compare only stored runner id, workspace bytes and explicitly supplied
  template/model facts; changed alias labels or profile files do not invalidate
  it. A conflict is malformed. Remote contexts never load host-side project
  overlays for remote path spellings (chapter 04 section 2.10).
- **Release.** `release_session {session}` releases the host's attachment
  without waiting out the idle release: every attachment of the session
  ends, the asker's own included, each with the host frame `detached`, and
  the session releases as soon as nothing else keeps it resident (its
  actor's idle release, asked to release now, decides it as it decides an
  idle release, so a turn, pending work, a process or a resident child still
  keeps it, and so does an attach made since). The answer is `released` once
  the release committed, so another host attachment may open the session at
  once. An embedded face may open when the home-local daemon has no running
  job or live foreground process on any line of its tree; retained process-free lines
  does not prevent release to an embedded face. When no release
  began within 10 s, the answer is `resident {reason}` (`attachment` when one
  was made since or another connection still holds the session, a stop
  still draining included, `processes` while one runs, `work` otherwise),
  and then the request is withdrawn, so the session does not release by
  itself later. A
  dormant session is `released`; one the host does not know is
  `unknown_session`. The release writes nothing of its own: it is the idle
  release's joined quit.
- **Startup readiness.** The control socket and the web endpoint serve as
  soon as custody, the state-key locks, store schema and revisions, stopped
  store revisions and the listeners are settled. Welcome and exact-node saved
  reads do not wait for the start's inventories: the runner placement and
  process-stop inventory with the local workspace catalog, the first
  directory projection, and the continuation inventory of the start scan.
  These run in the background, placement first so the runner probes start
  early; every runner probe still follows endpoint binding. Each connection
  admitted before they complete is seeded with `host_lifecycle` `starting` /
  `startup` and receives `running` / `startup` when they complete; the host
  then logs `plakd host: startup complete in <ms> ms`. Until then:
  attach of a known node resolves only that node's tree head and serves its
  saved first page read-only, reading the session row and the paged history
  rather than the whole saved presentation; a session open, `new_session`,
  dormant Stop, archive, delete, rebind and the placement picker wait up to
  30 s and then refuse with the retryable reconciliation placement refusal,
  so no turn is admitted and no runner effect depends on unread stop or
  recovery evidence; a directory list waits up to 10 s for the first
  projection and a directory watch sends its first snapshot when the
  projection is published; and an auto-started host cannot idle-exit. A
  failed inventory logs `plakd host: startup failed: <why>` and stops the
  host as a planned stop with a failed exit, which a unit's
  `Restart=on-failure` restarts. Any stop during the start, including an
  idle retirement or a failed rebind, ends it before its next step: no
  runner probe, home-local daemon start or continuation inventory begins,
  `running` is not sent, and the stop waits at most 3 s for the step under
  way. A failed first directory projection does not stop the host: directory
  reads answer that the directory could not be read until a later
  revalidation rebuilds it. Advisory notices still never decide admission.
- **Start scan.** Before admitting work, the host reads which of the directory's
  sessions the last host left a continuation that runs by itself: a root
  whose latest loss is a planned handoff, a root continuation decided and
  not yet admitted (a crash left it pending), and, under `[host]
  resume_after_loss = "continue"`, a root whose lost turn waits for Resume
  and was not itself a continuation.
  A thread of its own then opens each, one at a time, printing
  `plakd host: continuing session <id>`; the open runs the continuation as
  any open does (chapter 03 section 14.1), once, and the session stays resident
  while anything keeps it. A stop ends the scan. A stopped root, or one
  holding for Resume under `hold`, is not opened for that root alone.
  The scan also reads persisted trees, independently of root interrupt rows:
  an eligible child handoff (held or pending, not already running) owes an
  open of the tree's current product-session head even when its root is idle.
  The normal parent-tree open continues that child once, with no client
  attachment; the existing attempt ceiling and continuation authority still
  decide eligibility. Archived heads are not opened, and predecessor sessions
  are not substituted for them. The scan rechecks eligibility before every
  retry, so a later stop or settled handoff withdraws the open. It reports
  `plakd host: continuation scan complete` after this pass. A child without a
  recorded handoff does not itself cause an eager open; a crashed host's turn
  whose loss no open has recorded yet is still found only at the next open.
Standalone remote import holds exclusive home runner custody through
its admitted probes; hosts share custody across keys. The kernel lock,
not socket/PID text, decides vacancy. A live host refuses before bind;
another standalone owner returns home-busy. Standalone local import
starts no daemon (section 2.5.1).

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
Stops and stop-only retries share this gate; contention refuses before
recording cancellation. A skipped sweep requests one fresh pass after
the last failed open releases the gate, including failures before
lease acquisition; a successful overlapping open suppresses retry.

An idle remote picker keeps no SSH link. Unsettled recorded Stops keep
needed links and one delayed retry. That retry does not close Ready:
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
never turn handoff into a SessionExit stop. Embedded direct exit stops
its jobs. An embedded open checks live holders first, then inspects
every recorded root and child head line on live current-protocol
local daemons, including pre-transfer originals. It opens no sessions
or stops jobs to inspect. Live processes, including a held child's,
refuse with the daemon remedy; invalid locator or unknown head
refuses with the inspection remedy, never partial inspection. If no
daemon answers under the normal absence proof, canonical lease
admission applies. Timing and refusal details live in the host runner
reconciliation and standalone admission code.
**Tool environment.** At startup capture login-shell PATH with a bounded
isolated group probe and cleanup. The runner does the same when its
`runner.toml` has no path. Fall back to the current PATH then the system
default; log only the source. A start carries that host's PATH/HOME,
workspace cwd, required prefix identity and discovery ceiling, not the
daemon environment or delegated secret values. File and VCS operations
remain direct and the binding remains local.

**Stopping.** SIGTERM, SIGHUP or SIGINT closes admission and connections
and removes the socket. Finish an already-started open. Release all
residents concurrently as planned handoffs within 45 seconds, writing
continuation evidence while leaving daemon jobs running. Release the
host lock. The process exits within 50 seconds of the signal; an
unreleased session follows owner-loss recovery. The ready listener's
start diagnostic precedes the startup inventories. SIGUSR1 is instead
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
Unix listener and UI paths, not a TCP or dev-login option. It installs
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

One gateway process holds exclusive credential custody and publishes its
Unix address only after both configured listeners bind. Its directory
and socket are private. Chapter 04 section 2.11 owns listener authentication,
source scopes and local administration; section 2.3 owns exact state-root
and API-key shelf resolution.

The service advertises gateway protocols 1 and 2. Both use the same
credential store and leases. V1 serves the former path-based Codex and
SuperGrok binding and selection facts; v2 serves location-independent
authority (chapter 01 section 7.5). The host negotiates the highest common version,
and Codex and SuperGrok cannot use a v1-only gateway for new-build admission
or revalidation. Upgrade the gateway before offline migration so the source
can still speak v1 and the destination can bind with v2. A serving host
keeps its custody and negotiated version for its lifetime. If the destination
is already serving, restart it after the gateway upgrade so it negotiates v2.
The refusal is `gateway protocol too old; upgrade the gateway`.

The closed gateway configuration and defaults are owned by
`bin/plakd/src/gateway/`. Unknown keys refuse; only serve, init and
status dry-run read it. In-flight requests are bounded separately from
buffered bytes. Reserve the exact length or maximum envelope/body
before reading, retain the reservation through forwarding, and refuse
budget exhaustion before dispatch.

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

The account bridge runs off listener runtime under existing exclusive
custody. Status reads posture without provider I/O; list/status refuse
an unreadable roster rather than inventing partial or empty results.
An admin panic is logged without payload and refuses that call only.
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

Other admin verbs stay on the account bridge. The
buffered dispatcher cannot stream a relay, so a relay it decodes is refused
`internal` and nothing is dialed. OpenRouter allowance is one
`GET /api/v1/key` from this process; other API-key kinds answer Allowance
with `not-observed`. Subscription Allowance runs the held slot's provider usage
workflow and returns its projected usage view or an explicit unavailable reason.

Install a separate gateway service even on a single machine (section 4.6).
Gateway-only install seeds an absent dedicated executable link but
never retargets an existing one, runs no service, and preserves
identical definitions. Refuse foreign, edited, pinned-old or linked
definitions and nonempty drop-ins. Service configuration is owned
by `bin/plakd/src/gateway/`.

Upgrade gateway before host: drain, wait for exit, atomically switch
only its dedicated link to the tested snapshot, start and check.
On Linux start after a successful drain, not stop/restart. Do not
edit or reload a unit for a link flip. Existing credentials, account
authority and the host link stay unchanged.

An already-serving host's ordinary turn can wait out the listener gap while
acquiring authority before dispatch, up to the caller-side bound in chapter
01 section 7.5. The wait does not restart a relayed request that went upstream.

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
Template readiness is computed by the host, not by a client during
rendering. Queue, recovery and lifecycle intents keep their typed identity fences;
an unknown reply never authorizes a new submission identity.
Build inspection and upgrade are host product services (sections 2.5.1, 4.6).
Admit images as explicit CLI files or wire input, never clipboard state.
Adapter absence changes no version, retention or authority.

### 5.1 Reload requests

When enabled, the same-user channel carries reload announcements from
the session service to the requesting face (chapter 04 section 4.6). The
session service tracks refusals even when detached. Unchanged notices
and configuration inputs use metadata checks between full reloads;
never cache an I/O failure. The host offers the request until the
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

Freeze enablement through the canonical Skill registration. New sessions,
child spawn and clear sample the setting. Exact reopen and compaction
keep the sealed registration/listing and grant the user-root read
exception only when the session froze a listing or tool. Fork and
recompiling rebind/switch inherit source enablement, rediscover for their
family and report listing changes where applicable. Refuse an unexpected
binding change, leaving the source attached; start fresh instead. These
rules also cover previously disabled sessions and reconstructed forks.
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

The product selects parity or legacy at profile selection
(`PLAK_PROMPT_VARIANT`; unset or unrecognized selects parity). Pass the
variant explicitly to the facade; library construction reads no environment
(chapter 01 section 2.1). Exact resume keeps recorded instructions. Parity uses
the family opening rather than repeating the tool paragraph's identity.
Legacy retains that opening. JS/Python compositions replace family bases.

Codex parity uses the vendored base; Direct and native Code Mode select
the GPT-6 base for `gpt-6` ids, otherwise the earlier one. Source ranges,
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

Successful file changes in every vocabulary (Codex `apply_patch`, Claude
`Edit`/`Write`, Grok `search_replace`/`write`, pi `edit`/`write`, neutral
`apply_patch` and explicitly enrolled SDK `edit_files`) return `changed_files=N`
followed by every changed workspace-relative path in lexical order, one per
line, as A/M/D plus a space and a JSON-quoted path. Unchanged files are omitted;
moves name D source and A destination, and zero changes is exactly
`changed_files=0`. The result is preflighted before mutation rather than
silently cutting paths. Typed `FileChanges` and result raising are preserved.

Whole-file writes to existing files require an explicit successful text read
in this session attachment and unchanged whole-file content, including when
only a page was read. This is not an mtime check. Missing files can be created
without a read; context-checked patch edits need no prior Read. SDK `expect`
does not bypass this guard; writes to files created in the same SDK transaction
need no prior read. Successful mutations consume the touched read observations,
including both sides of a move and no-ops. Resume/reload, fork/import and another
agent start without observations; reread existing files after resume/reload.
Shell reads, search, images, process outputs and implicit patch reads do not
authorize Write. Direct and nested calls have the same guard.

Unread and stale writes are definite unsuccessful tool results with no target
changes. Their exact texts follow (`{path}` is a JSON-quoted workspace-relative
path), including create races and content conflicts caught at commit:

```text
Write refused: {path} has no current read in this session (each change to that file, resume or reload consumes earlier reads). Read the file with the file-reading tool, then retry.
Write refused: {path} changed on disk since its last read. Read the file again with the file-reading tool, then retry; no files were changed.
Write refused: {path} is binary and the file-reading tool cannot read it. Delete it in a separate tool call, then create it again; no files were changed.
File change refused: {path} exceeds the readable file-size limit. Use a process tool to remove or shrink it, then retry; no files were changed.
File change refused: {path} is a directory. Choose a file path, then retry; no files were changed.
File change refused: {path} has a parent component that is not a directory. Choose a path inside an existing directory, then retry; no files were changed.
```

Binary files (NUL in the first 8 KiB) cannot acquire a text-read observation;
their overwrite refusal names delete-then-create instead of a futile reread.
Over-limit files, directory targets and targets beneath a file or other
non-directory component also refuse before effects, with the remedies above;
SDK `edit_files` prefixes each with its `op N:` index. Containment and other I/O failures retain their truthful errors; a publication
failure remains recovery-required, never a fabricated successful path listing.
This accidental-clobber guard adds no sandbox against intentional patches or
shell writes and no isolation from external writers or per-file publication.

Each vertical presents the tool names its model was trained on, over one
canonical Plakous tool set. The pack is the model-visible surface; the lowering
is which canonical tool each name binds to.

The exact Direct pack and schema are defined by
`crates/core/tools/src/coding_presentation.rs` and the hosted
`coding_routes` module. API verticals use the corresponding native
vocabulary without its subscription costume; OpenRouter and Compatible
Chat use the generic pi pack.

Codex Direct registers `view_image` even when the model lacks image
input; refuse at call time. It takes one workspace path and returns one
high-detail image, not a text-read observation. Native Code Mode offers
it neither outside nor inside the cell, which cannot return image results.
Claude Direct `Read` returns one image part for admitted image files and
refuses unsupported image input; other files (including PDF) use text
pagination. Cells, Grok, pi and neutral reads stay text-only. Job-output
and skill-root exceptions stay on the text path.

Image tools enforce the same workspace source bound before sniffing;
decode supported images and reject malformed data. Keep valid fitting
PNG/JPEG/WebP bytes, convert the first GIF frame to PNG and downscale
oversize images. Bound tool-result JSON including base64, not the
attachment budget. Decode off the tool future; cancellation discards
ongoing decode and returns immediately. Image bounds and format details
are in `crates/common/image/` and the hosted `visual_read` module.

A template's hosted-retrieval tools append after the pack, in the order
`web_search`, `web_fetch`, `x_search`, under the vocabulary's names: Claude
and Anthropic API `WebSearch`, `WebFetch`; SuperGrok and xAI API
`web_search`, `x_search`; Codex, OpenAI API and OpenRouter `web_search`.
Their results begin with the untrusted-data line and end with the sources
list; the row's presentation subject is the query, or the fetched host.

See section 6.1.1 for the frozen skill listing and menu. Claude Direct places
`Skill` after topology and planned tools only with a nonempty listing.
Version-one cells retain the original skills-enabled menu including an
empty tool; the typed SDK never exposes it. Enabled nodes register the
same executor across family switches. Calls load only the named,
unshadowed rendered entry whose current listing matches the frozen one;
reread and validate its discovered SKILL.md. The read-only parallel
result names the skill/base directory and body and appends optional
arguments. An absent or invalid entry refuses; an oversize result points
to paged `Read`. No forked/background/plugin skill execution is admitted.
The row subject is the skill name; adding this tool does not rotate
profile identity. Schema, bounds and strings live in the hosted
`skills` module and the facade's `prompt_impl/skills/`.

Provider output limits and compaction bounds follow chapter 01 sections 6.3,
10.2. Native Claude requests the smaller of the admitted bound and its
row's request default; SuperGrok caps its row at the product ceiling;
Codex OAuth sends no output request bound. Larger requests do not relax
stream or terminal validation. A truncated Messages stream or an
unfinished function call at a Responses output limit runs no tool.
The latter may retry once with a split-call instruction naming the
prepared wire maximum when known (chapter 01 sections 6.7, 13.1).

Vendor captures witness vocabulary, not byte parity. Describe real
capabilities; fresh Codex Direct omits no-op sandbox permission fields,
while frozen schemas still accept them without granting authority.
Describe the shell, workspace, page and observation deadline actually
used. Show omitted output and nonzero exit status. Process awaits yield
on steer and consume only terminal notices. Grok and pi use their process
wait/stop names for children only when granted topology tools: those
operations are await and interrupt, never close (chapter 03 sections 3, 4.4).
Process-only calls keep leaf semantics; non-process ids on leaves refuse
before effects. Codex and Claude retain distinct agent tools.

Claude Bash waits for its foreground budget unless directed to observe
background briefly; work still running returns its id and notifies when
done. Process-only TaskStop never interrupts a child. Result and notice
name the issued full-output path where present. Claude Read and Grok/
neutral reads accept only their authorized output path; wrong agent,
pre-restart paths and incomplete writes follow chapter 04 section 2.1.
The start description states promotion, automatic completion,
runner retention across quit/upgrade, and release/stop/attempt-end/cap
closure. Wait/stop descriptions state actual budgets without repeating
the lifecycle. Name edit or topology tools only when present.

OpenRouter wears pi across all protocols. Pi has no search, plan or
image tool; search uses bash. Bash timeout is observation (zero starts
background), not a kill timer. Continue paged text from the last returned
line even after context clipping. Multi-edit matches all nonempty unique
nonoverlapping spans against the original file, atomically; write creates
parents. Wait snapshots at zero timeout or returns on steer, timeout or
the first newly terminal watched process, including an unreported past
completion. Return current status, exit and output; consume only
terminal notices. Already-reported ids do not end a wait. A topology-enabled
bare wait includes eligible unreported children as well as processes.
Keep process-only bytes when no child is pending or an own process is
already terminal and unreported. Exact arguments and timeout values are
in the facade coding pack and hosted `coding_routes` module.

Compiled guidance names only the process wait tool actually presented by the
route (`write_stdin`, `get_command_or_subagent_output`, `wait`, or, for Claude,
a `Bash` timeout). A node whose host wakes it -- an interactive or `plakd run`
root with host continuation enabled, including a root without child-spawn
tools, and every child of the tree host (chapter 03 section 5.2) -- ends its turn when
only waiting remains, because completion notices start a new turn, and uses
the presented in-turn wait (`write_stdin`, the Grok output await with a nonzero
`timeout_ms`, pi's `wait`, a `Bash` timeout of at most 10 minutes, or
`wait_agent`) only
when it needs the result to continue the turn. Claude's wording follows Claude
Code's own background guidance: it is notified when a background `Bash`
command finishes and does not poll. JSONL roots and embedders without a wake
loop await processes with the presented process wait tool (a Claude node gives
a long command a `Bash` timeout long enough to finish), and agents with
`wait_agent` where presented (on a Grok node granted agent tools,
`get_command_or_subagent_output` naming the child; on a pi node, `wait`).
Activity rows, wait facts and subjects read a Grok output or kill call, or a pi
`wait` or `stop`, that names a child as `wait_agent` or `interrupt_agent`, and
a pi `wait` or `stop` naming processes (history rows included) as the process
wait or stop. A bare pi `wait` starts as the process wait; once it settles with
the tree's await receipt (the topology envelope, or the raw receipt in a cell)
it reads as `wait_agent`, with the observation's presentation subject (the woken agent ids),
what woke it and its ceiling (300000 ms when omitted), live, in a child's live
view and restored alike; runtime decisions (parked waits, wake, mail consumption,
receipts) stay on operation identity. No role sleep-polls; servers no longer
needed are stopped before a turn ends. The host fact is per node; the tools the node
compiled choose the root, hub or assignee wording.


Keep file content separate from pagination metadata; preserve CRLF and
final-newline presence. Grok Direct shows verbatim text then metadata,
not JSON or numbered lines; a separator is not file content. Context
clipping marks the cut and continues after the last returned line.
Claude Direct numbers text lines; pi keeps plain lines. Their context
cuts preserve whole lines and a continuation; nested cells receive
neutral JSON with parsing guidance. Workspace and issued output paths
follow chapter 04 section 2.1; Grok grep can use an issued output path, but only
read can use the skill exception. Mutation and directory listing have
neither exception. Missing paths refuse. Distinguish no matches, skipped
entries and out-of-range offsets. Bound match and context rows equally.
Grok grep defaults to case-sensitive, respects glob before type and
does not match across lines; fresh Direct omits multiline, exact
version-one cells keep their original schemas. Paging and search values
are owned by the tool implementations.

Git-style unified patches require LF-terminated physical hunk body lines.
Content without a final newline requires the explicit `\ No newline at end of file`
marker; the marker itself may end at EOF. An unterminated body without that
marker fails the complete patch preflight before any file changes; the tool
never repairs patch bytes or infers the intended file newline.

Lowering is per name, not per family. Grok's `todo_write` binds to the neutral
canonical merge-plan tool with its id-merge read-modify-write semantics, and
canonical `update_plan` is untouched. Claude presents no plan tool and no
search tool: Claude Code's native build searches through the shell, so the
Claude pack does too, and the host needs `grep`, `rg` or `find` on `PATH`.
Claude's `Write` and Grok's `write` create or overwrite, and every create makes
its missing parent directories. An empty `old_string` in Grok's
`search_replace` only creates. Grok's `list_dir` requires a directory path
(`.` for the root) and lists its immediate non-dot entries, even if ignored.
Grok's `grep` honours `.gitignore`, and a
`glob` pattern is relative to the searched `path`. Content search
scans at most **256 MiB**, traversal visits at most **10,000 tree entries**,
and files over **1 MiB** and binary files are skipped and counted. Every search
description names its bounds. An incomplete result announces the bound and
how to narrow path, glob or query on its **first line**, before matches; skipped
file counts remain visible. Edit failures name
`old_string`, not another vendor's tool.

Family tool paragraphs name only compiled tools and forbid inventing
others. Prefer the surfaced edit tool to shell rewrites; use shell
search when no search capability is exposed. Do not claim the family
pack is complete when topology tools join it. Pi renders its preamble,
compiled tool list and rules, not its vendor documentation. Assemble
remaining instructions as section 6.1 specifies.

Bind template-selected optional tools on every route before topology
attach or surface compile. Refuse the session/spawn if a requested
capability is unsupported, unqualified or not implemented; name the tool,
route and remedy instead of silently omitting it. Route-owned retrieval
and generation admission is chapter 01 section 8.6; local fetch binds
independently under frozen limits (section 8.5 of that chapter).

MCP uses the frozen root or child-epoch server definition in the node's
workspace and a shared pool keyed by both. Validate named secrets and
reread values on each start, never retaining them in the binding. Freeze
the tool listing. Startup/listing/selection refusal names the remedy;
an OAuth refusal keeps its own login remedy without duplication.
An unrepresentable wildcard-selected tool is omitted with notice; an
explicitly named one refuses. Resolve HTTP headers by name on each
connection; admitted destinations and auth follow chapter 07 section 3.5 and
chapter 04 sections 2.7, 3.1. OAuth requires a usable exact server login before
connection. A resources selection adds a read tool only if the server
advertises resources; otherwise refuse bind. MCP tools are server-owned,
mutating, nested-eligible and exclusive per server. Bound MCP tools earn
the untrusted-data instruction. Optional tools append in plan order
after topology: retrieval, local fetch/generation, then MCP ordered by
server id and exposed name. An empty plan changes no presentation or
identity.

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
and a fixed core catalog, without optional tools or topology even
when globally enabled. Require awaited I/O; direct long work to
`proc.start` and host-wake waits to `proc.join`. Require structured
tools and an exact Direct-capable configuration. Default never selects it.

Both PTC harnesses tell the model that if the user supplies JavaScript or
Python, it calls the cell tool with that source rather than echoing it as
assistant text. An OAuth or OpenRouter PTC plan **replaces** the family Direct
catalog with composition-specific instructions; it never prepends onto it.

### 6.6 The template card

A spawn-capable node's `spawn_agent` description carries, after the tool's own
semantics and one delegation sentence, the working set as cards:

The rendered card and exact grant vocabulary are owned by the facade's
prompt module and chapter 03 section 1.

The model routes on the template's description and ceiling, never on an account
or an effort, and the model id appears only where the template asked for it. A
template that selects optional tools ends its capability line with
`  /  tools <names>` in the template's order (`tools web_search, x_search,
mcp:github`); one that selects none renders exactly as above.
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
3,850 for the earlier base). `view_image` is not offered on that outer
surface or inside the cell: native Codex shows it only inside the cell, and
this version does not, because a cell cannot return an image result. The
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

plakd attaches a telemetry sink to every runtime it constructs -- `plakd run`,
`plakd agent`, and hosted sessions -- and persists two families of typed, content-free
observations into `telemetry/telemetry-v<schema>.sqlite3`. The bounded
provider-prose exceptions are the model failure excerpt below and the
credential-filtered OAuth refresh `oauth_error_description`; the latter
contains printable ASCII only, never raw bodies or token fields. Each schema version
has its own file; builds never destructively rebuild another schema. Old and
legacy files remain untouched and doctor reports them for explicit removal.
The library's sink and its lifecycle
observation kinds are chapter 01 section 11.2. What plakd adds is the product half:
tree spawn, attach, detach, rebind and epoch advance; JSONL command admission
and completion latency; session open and resume duration; and process resource
samples; and partial-response replay-loss observations per retry from host ModelRetry handling. Product observations fan into the **same** writer as the library's;
they do not extend the library's enum.

The writer is one dedicated thread behind a bounded channel. **The agent path
never blocks and never fsyncs for analytics.** A full channel drops the
observation and counts the drop, and on process exit whatever is still queued
is dropped by design: there is no blocking flush of numbers to disk. A sink
that fails or panics is retired for the rest of the process rather than being
allowed to keep costing every turn.

The schema and typed projections live in `bin/plakd/src/telemetry_store/`
and `bin/plakd/src/telemetry_sink/`. All diagnostics are content-free.
A Messages cache diagnosis records only the closed class and optional
missed-input count; unknown keys are ignored and malformed diagnostics
never fail a turn. It is not usage. Tool measurements are keyed by turn
and call (nested ids repeat), with presented alias where available. A
private per-driver salt makes access digests joinable only within that
driver; record none if randomness is unavailable. No raw path, query,
argument, output or message body is recorded. Only a bounded non-secret
program class is stored for process starts. Wait measurements distinguish
children from processes and terminal outcomes from observation timeouts.

Measure prepared input and idle gaps at request preparation; record
instruction/schema sizes only on the first attempt. Compaction records
the measurement that decided it, or null when there was none. Clean
commit has one durability settlement; failures and reconciliation retain
separate attempts. The served-path fingerprint describes the final
response's deltas normalized to observed output, excludes replayed-away
deltas, and is null without positive output. It is not a service tier.
Record automatic history-prune successes that removed checkpoints and
failures, not deferred object reclamation as part of the acknowledgement.
These diagnostics neither admit nor recover work.

Model, account, effort, and composition provenance is **joined, never copied**.
The join is on the Plakous session id, recovered from the locator prefix in the
product store -- root sessions from the sessions table, spawned children from
`product.agent_nodes`. A tree
node id is not a Plakous agent id and is never a join key. The tree is never duplicated into telemetry.

Cost is recorded as tokens by class plus `cost_micros` and a `cost_status` of
`reported` or `unknown`; USD is a plakd-side join against a versioned price
table, never a library field. A gateway that reports a cost fills both; every
other route stays `unknown` with a null cost.
`compactions` records its own token buckets and provider-reported cost,
including a failed fold when an exact completed response is available. Those
rows are separate from `turns` usage. A missing completed response or a
response without cost leaves `cost_micros` null and `cost_status=unknown`;
compaction cost is never inferred from a turn row.

The winning projector commit emits exact `TurnTerminal` usage once,
after commit, for the product session's own branch segment. Reopen and
recovery use the same path. Inherited terminals rebuild views without
emitting logs, observations, telemetry or ledger increments. Children
emit after their winning tree save; root facts there emit nothing.
A losing cursor CAS or failed tree save emits nothing. Rebuild upserts
the same keys and does not increase totals; behind-retention catch-up
applies retained terminals without reconstructing usage from history or
deleting telemetry. Model attempts and live `TurnFinished` diagnostics
are never sources of durable usage, cost or commit time.

All store wrappers forward each winning commit's batch, including
after-ack, duplicate and open catch-up. A lease-free pass without a
writer opens telemetry once to write that batch atomically. Missing
live identity stays unknown; a later observation fills only empty
diagnostic IDs. The attached runtime emits ledger, TurnUsage and log
once per newly applied turn. Live usage follows lifecycle/result and
assistant completion and precedes idle; join the projector so a
background winner cannot publish it late.

The product sink records content-free observed and declined model
retries, including children. Never store provider prose or request
content in those rows. Decline records the failed generation and
proposed attempt, not discarded output or sent work. Record semantic
stall counts and gaps cumulatively per logical attempt. Job rows
record classified promotion, wait, committed notice delivery and
preemption. Context previews and terminal reads are not delivery.
Join route by session, not copied event data. A run bound records
its class rather than stopped-job text. Host wakes retain their own
origin for all routes and after steering, not human attribution.
Exact columns and enum values are in `bin/plakd/src/telemetry_store/`
and `bin/plakd/src/telemetry_sink/`. These rows are best effort and
not recovery authority.

A terminal provider status/code produces a bounded failure log and
independent telemetry event joined by attempt ID. An absent status/code
stays null. Use the operator-safe diagnostic, never the raw body or
nested upstream error. Redact secrets, account/email identifiers and
format characters, then cap to one line. Redaction cannot guarantee
absence of arbitrary echoed content. Do not recover withheld provider
prose from a raw response.

Telemetry status reports schema, allocation, retention and writer
condition. SQL opens without symlinks and attaches product/runtime
read-only when present. Provenance is a temporary view joining the
current locator and recorded selection, with frozen child template
or null for root. Operator SQL can expose stored prompt text and is
not a content-free export. Blob columns show length only; suggested
views use digests, not paths. Code owns the SQL and column inventory.

Prune whole sessions, oldest activity first; age-expired sessions first.
Credential refresh rows are age-only. Hold an in-flight row only while
neither durable finish nor live diagnostic termination is recorded.
Measure allocated main/WAL/SHM lengths, reclaim between bounded
deletions and stop on a busy checkpoint rather than delete more to chase
a pinned WAL. Capacity is best effort; startup uses the same policy.
`telemetry sql` is strictly read-only. Status can create the current
schema. A mismatched schema refuses without wiping or migrating data.
Only explicit legacy pruning selects admitted older/unversioned
telemetry names and sidecars; current, newer and malformed names are
untouched. Doctor uses the same classifier.

`PLAK_LOG` installs a content-free boundary-span log at `~/.plak/logs/plak.log`
-- JSONL command, store open and resume, attach and rebind, provider
request -- carrying ids, counts, lengths, and durations, never prompt or
tool content. The bounded `plak.model` failure event is described above.
The live `turn` span contains only diagnostic timings, status and counts,
never usage tokens or cost. Product turn totals come from the SQLite
projection, not the diagnostic operation usage of individual model and
compaction calls.

### 7.2 Usage and allowances

`account_refresh` is an explicit confirmed refresh, not an effect of a
read. Use the ordinary claim, scoped readiness recheck and telemetry
rules; allowance/status reads never rotate a credential.

`plakd usage` renders the host-owned usage projection. Clients consume the
typed usage facts rather than reconstructing provider policy.

Until refresh telemetry attributes exact account references, a default account's
status, doctor and Usage omit recorded refresh outcomes whenever any named slot
of the same vertical exists. The vertical-only row might belong to that sibling;
local credential state remains visible and authoritative.

Every allowance request carries the current session account reference, including
a detached shell and a session switched in-process. The worker derives a named
native slot from that reference before reading it; a previously selected store
or cached projection never supplies another account's allowance under its label.
The same account check gates stale in-turn views. A retained observation clock
is reused only when that account's previous Ready meters actually survive.

The honesty clauses are the governing law of the whole surface:

1. exact current-turn input, output, reasoning, provider-reported cached input,
   and reporting coverage;
2. canonical context status from Plakous, and nothing else;
3. subscription allowance and reset **only** when an authenticated provider
   endpoint supplied them -- a non-Ready vertical is never painted as connected,
   and the UI does not invent a meter bar;
4. explicit unknown or unavailable values otherwise.

Terminal presentation takes its prepared-input peak only from the durable
turn aggregate. A streamed-only peak is not carried across the drive/projector
boundary; when the aggregate has no peak, that presentation value is unknown.

After a completed interactive turn, the context meter keeps its last
observation until the next prompt's exact pending-input preflight publishes a
new one, or until an idle host step leaves no prompt, stop, or release work
waiting. Read traffic does not defer the refresh. The idle refresh measures
the latest settled context on the attached branch; it does not measure each
intermediate head in a burst of prompts. A completed turn's clear of earlier
capacity-recovery guidance is deferred to that idle refresh, not the next
completed terminal. A newer terminal capacity stop publishes its recovery
decision immediately and cancels any earlier idle refresh, so that decision
remains visible. One-shot completion still publishes its settled context
before returning.

A Messages cache-miss diagnosis is not one of these counters. It stays in
telemetry (chapter 01 section 7.2) and is not printed here.

plakd makes no local allowance estimate, never subtracts cached input from
context admission, never uses an allowance API as a compaction gate, and
**never prints `$0` for an unknown cost** -- the honest string is `not
available`, with its reason.

**All four verticals are listed in the unfiltered view.** A vertical with no data is listed
with its reason, not omitted, and the reason is its own: a local lock, a lease,
a credential state, and an HTTP failure are named as exactly what they are; a
local refusal is never reported as a transport failure. A non-Ready vertical
renders one plain line naming
the command that repairs it and **no bar**. Login is an explicit operator action, never a read side effect; Usage
may perform an explicit credential refresh as described below.

No usage read refreshes an expired token, on any account (chapter 01 section 7.3): an
expired access token is `RefreshRequired` without network I/O, and the next
turn, `plakd refresh <account>`, or a confirmed host credential-refresh operation
refreshes it. A usage endpoint that rejects
a fresh token (401/403) gets one forced claimed refresh and one more read; a
failed grant shows the credential's resulting state, decorated with the
recorded refresh failure below. A still-expired Ready token
is never provider staleness. Shared Ready leases do not block a credential-free fence read.
`Busy` means local writer or refresh contention: a writer's brief record
replacement, or a refresh claim still in flight in this or another process,
which is not reported as a quarantine. Usage prepares its manager and snapshots
the consent and credential generations under the compatibility lock, with a
100 ms try-lock retry budget before reporting Busy, then
releases that guard before network I/O. The provider's Ready lease still
protects the credential across processes. After the read, Usage reacquires the
compatibility lock with the same bounded wait and discards an observation whose consent or credential
generation changed. Sibling providers' concurrent network reads do not make
one another Busy. The line does not guess which process holds a credential:
`the subscription credential is busy (usage read, login, or refresh); nothing
was sent, retry in a moment`. A forced refresh still retains the compatibility
guard through the claimed mutation. The hosted usage read
retries `Busy`.
Native allowance reads run concurrently with a separate five-second deadline
for each provider, including that provider's busy-lock retries. The native
batch waits at most the same five seconds, not three consecutive budgets.
A deadline renders `provider allowance refresh timed out; retry to refresh`
only for that vertical; completed siblings keep their own observations.
This does not bypass the shared compatibility lock: genuine contention remains
`Busy`, with the existing last-Ready retention rule. Rate-limited and Busy
reads retain existing last-known meters; a timeout remains explicitly
unavailable rather than presenting old numbers as fresh. OpenRouter's separate
on-demand read is unchanged.
`Stale` means only "provider reported a usage window that has already ended".
Unsafe local storage remains a local-state refusal. A settled quarantine names
`plakd login <account>` as its remedy, except for Grok, whose next refresh
reclaims an ambiguous outcome: there the line names the next turn or
`plakd refresh grok` first and `plakd login grok` only as the fallback.

The usage view and `plakd usage` decorate only their display copy with the newest
failed credential refresh recorded in telemetry. A newer `Began` row does not
hide that failure; a later `Completed` clears it (equal timestamps use insertion
order). Refresh-required and quarantine prose is replaced by the failure's local
`HH:MM`, transport phase or non-network cause (a validation failure names its
sub-reason, for example `refresh response could not be validated
(id_token_exp)`; a retired-format record says it was written by an older build,
no request was sent, and names `plakd login <account>`), and remedy. A failure
row whose claim generation is more than one behind the current credential
record (a later login, logout, or refresh) is history and is not shown. Otherwise the failure
is a separate note; valid allowance bars remain valid. `plakd status` and the
provider status view uses the same reader and wording without changing credential
readiness. Only a `Restored` result says `credential unchanged`; unknown or
quarantined outcomes name that uncertainty. Missing or unreadable telemetry
keeps the ordinary credential text. These read-only queries never rebuild the
disposable database, refresh credentials, or drive admission or recovery.

OpenRouter usage distinguishes HTTP 401 (invalid or revoked key) from HTTP 403
(forbidden access). Its refusal names only the winning environment-variable
name or key-file fingerprint and the remedy: unset or replace
`OPENROUTER_API_KEY`, or run `plakd key set openrouter` for a file key.

Each meter is one row with a label column measured once across every vertical,
so a bar starts in the same column under every provider and every amount is
right-aligned in one column. The bar is exactly 20 cells, and **its fill is
the percent *left*** -- a full bar is an untouched limit and an empty bar a limit
that has been reached. Fill and unused cells are the same mid-cell black
square so the track cannot sit taller than the fill and the bar sits on the
same midline as `[` `]` in real terminal emulators (not on the cell baseline
a lower-block occupies, and not as a hairline); unused cells recede by
colour -- a grey SGR in `plakd usage`. The percent is floored to match provider truncation, and the reset
clause is omitted rather than guessed when the provider reported none. Meters
the provider groups render as an indented sub-block under the group name, so
two windows can never be read as one. Balances close a block without a bar:
they are amounts, not allowances.

Show a subscription account line only for authenticated reported email
or plan. Keep the vertical as header. For OpenRouter show key source
or short fingerprint and only attested free tier, never a provider key
label or masked key portion (chapter 04 section 3.1).

The session ledger counts new terminal projections since opening the
runtime, including recovery closures. Reopen starts empty; a client
reconnect to the same runtime does not reset it. Never replay already
applied terminals or sum historical telemetry. Child ledgers are also
process-local; per-child attempts stay in the tree. The ledger shows
input, cached input, output, reasoning, model calls, cost and
host-measured wall time including local tools and approvals.

Reuse a fresh idle projection. Busy or rate-limited default rows keep
prior Ready meters; a Busy-only read does not establish freshness.
Named account exceptions are in section 8.2. Busy-turn reads show held
data and its age rather than re-querying. The account filter narrows
both provider reads and output; an unprobed account is not disconnected.
Only session-filtered usage opens a runtime, on the exact recorded
descriptor; without it there is no turn ledger.

### 7.3 `plakd doctor`

Doctor inspects the configured home and state roots without creating
directories, credentials, logs or telemetry. The analyzer is pure and
consumes captured probes; output carries no secrets. Absent first-use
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
06 section 6.1. Terminal checks neither read nor write the streams.

Only configured OpenRouter model discovery can contact a provider, and
only with a resolved key. It never dispatches inference. All other
readiness checks use saved catalogs and offline posture, including root
and spawn templates. Runner SSH configuration inspection never connects.
Legacy path inspection follows section 2.5; unreadable sizes warn
without blocking the remainder. Never auto-remove legacy state.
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

Named slots scope source authority, not provider model/profile behavior. Default
account binding/configuration identities and prompt renders are unchanged.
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
key/OAuth fallback (chapter 04 section 3.4). Login refuses API-key accounts and
key set refuses OAuth. CLI and confirmed host requests share the gateway
account service; clients do not resolve or store provider credentials.
One pinned integration profile binds the endpoints, registration, grant,
scopes, truthful identity and dialect. Missing, withdrawn, mismatched
or unreviewed evidence refuses before credential access or dispatch;
discovery and pasted credentials do not confer authority. No other CLI
is required. The account port carries no terminal streams or inference.
Begin login with display instructions and an opaque token; finish consumes
that same token rather than reconstructing authority from pasted values.
Product I/O owns browser, reminders and typed input; facade/gateway
own validation and credential writes.

### 8.3 Local and remote

Confirmed host login uses Remote mode. The start binds exact notice
revision, replacement consent, principal, connection and generation.
Acknowledge the exact notice, report the actual stored classification
separately from requested consent, and never run terminal confirmation.
Keep the opaque token. A private request response carries the challenge,
never a snapshot or resync. Warn if a retired local record may retain a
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
before exchange. Unavailable device authorization gives a local or
explicitly forwarded loopback remedy, never automatic fallback or
copied credentials.

All flows use exact registered PKCE/redirect and state validation
(chapter 04 section 3.6), including nonce where issued. Claude accepts
its bound code/state, callback URL (including admitted legacy host),
code query or bare code forms. The paste prompt allows copying the
authorize URL again; an empty line cancels. Bound the raw line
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

Before dispatch a refresh claims the slot with an outcome-unknown
marker. Codex and Claude quarantine an unknown result; only login
clears that condition. SuperGrok can restore readiness for retryable
transport, 429/5xx, invalid success or aborted-after-send outcomes,
and the next refresh is a new claim, never replay of the ambiguous
POST. Other 4xx, invalid grant or changed account remain unknown
and require login. Freshness margin and claims follow chapter 01
section 7.3 and chapter 04 section 3.3.

On a 401 head in an ordinary root turn, each native route can claim
one refresh and retry the same logical operation exactly once within
the shared retry budget (chapter 01 section 13.1). A rejected refresh
surfaces the original 401 and not-ready state; a second 401 surfaces
as received. No retry after acceptance or possible hosted effect.
This changes scheduling, not quarantine. Workflows including native
compaction return their first 401 without this hook or a second send.

Every other automatic replay of a turn's model request follows the turn retry
policy (Plakous spec 01 section 13.1): refused or unsent requests, cost-only requests
whose response head never arrived or that drew HTTP 500/502/504/408, and
cost-only streams that broke, or ended in the provider's own rate-limit or
overload refusal, including after a local tool call began streaming. No tool
from an incomplete response executes; the complete partial is discarded and
only a complete replay can reach history. Hosted side-effect ambiguity still
stops with `OutcomeUnknown`. Standalone compaction retries only on typed proof
of an unsent request, never on a refusal status or possible acceptance. Quota,
billing and usage-limit bodies and `x-should-retry: false` are terminal even
with Retry-After; `true` never widens replay. The kernel announces each
replay as a typed `ModelEvent::Retry`, and plakd shows it on every face:

- **JSONL.** One `retry` frame, which is in the required (never dropped) kind
  set: `attempt`, `max_attempts`, `delay_ms`, `cause_kind` (`http_status`,
  `connect`, `record_rejected_in_transit`, `transport_after_send`, `stream_interrupted`), `cause` (operator
  text) and `output_discarded`. A client that accumulated `assistant` or
  `reasoning` frames for this model call drops them when `output_discarded`
  is true.
- **`plakd run`.** One stderr line,
  `plakd: retrying in 1.5s (2/4): <cause>`, with `; partial output discarded`
  appended when it applies.
- **Log.** A `plak.retry` tracing record with session, branch, agent and turn ids, the next and maximum attempt,
  delay, cause kind, discard flag, `host`, `route` (path only, no query),
  `request_bytes` (serialized body byte count, never content), and a bounded `detail`: the transport phase,
  transmission fact, checkout idle age when pooled, and cause, which for an HTTP-status or in-stream refusal
  is the provider's own error message after credential filtering. Root and child
  retries share the application logging hook at the single-agent model boundary;
  logs do not depend on child transcript attachment or analytics availability.
  A separate bounded 64-record background queue keeps log writes and rotation
  off the agent driver; saturation drops a log record rather than delaying a
  resend. This best-effort log queue is not telemetry or recovery authority.

When the first hosted tool is enabled for live use, hosted unknown-outcome
messaging on host wire views, `plakd run`, JSONL and child status rows must name the tool,
its class, failure phase, that nothing was retried, and the remedy. Today the
root waits for an explicit prompt or a recovery operation; children show
`recovery_required`, which the host recovers, leaving the parent model to decide.
No automatic "continue" is dispatched. Read-only hosted retrieval defaults to
an isolated local wrapper whose failure is an ordinary tool observation;
inline retrieval and class-specific hosted messages are implemented with the
first hosted tool enabled for live use, as specified in chapter 01 section 8.6.

The host drops the discarded call's assistant text (truncating the turn's text
back to where the last completed response left it), its open and held
reasoning, and its in-flight usage, so neither the persisted assistant text --
including the text an interrupted turn keeps -- nor the turn usage counts the
discarded request, and nothing an earlier response of the turn streamed is
lost. An output-limit retry and an overflow fold dim the current request's
streamed text; that mark is in-process only and is not a persisted record.
The turn fails only when the budget is spent or the failure is not
replayable.

The status words are closed and each means one thing: refresh required (the
access token aged out and the stored refresh cannot renew it), refresh outcome
unknown (an ambiguous claimed refresh), revoked (the provider ended the grant),
acceptance required (a revision-pinned compatibility notice must be accepted
again), and compatibility inactive (the pinned profile is no longer active and
the build must be updated). **A quarantined credential is never painted as
expired.**

Claimed refreshes are recorded as telemetry through the ordinary sink, and
`plakd doctor` prints each vertical's status, generation, record age, and the
latest refresh phase, failure class, and nullable transport phase
(`resolution`, `connect`, `tls`, `send`, or `response`) -- or an explicit unavailable detail when
the telemetry schema cannot be read.

Refresh failure rows also retain the provider's OAuth `error` code (at most
32 bytes) and sanitized `error_description` (at most 112 bytes on the telemetry
lane). Parsing is bounded; only those two fields are considered, control
characters and non-ASCII characters (including Unicode format/bidi/zero-width
characters) are stripped, and token-looking values are redacted before
truncation. Raw bodies, token fields and headers are never recorded. All three
native providers use this path. Doctor and status show the available failure
code, description, time and claimed generation; absent fields are explicitly
not recorded. Telemetry remains disposable and never authorizes recovery.

Claude participates in the host's native freshness re-resolution. Quarantined
credentials name `plakd login claude`; a changed account refuses exact reopen
and names restoration of the original account or an explicit history carry.
Attach guidance distinguishes a frozen binding mismatch, a missing login and
quarantine; selecting a profile is not represented as repair for a binding
mismatch. A same-account Claude login preserves its stable account binding.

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

An OAuth account whose offline read fails is still a row, under Setup needed.
Its PROFILE is `--` and its CREDENTIAL names the state and the repair from the
same classification as other native-subscription failures: `Unsafe storage  /  ...`
with the path and the mode repair the
store inspection names, and that classification's repair text otherwise. When
that unsafe-storage repair would exceed the 512-character cell cap, the cell is
`Unsafe storage - run plakd status <account> for the fix` instead of a path cut
mid-remedy; `plakd status <account>` prints the repair in full. A
credential this build can read but not use stays a normal row; login-required
(an earlier build's Codex login, or a payload this build cannot parse) reads
`Login required - plakd login <account>`. A Grok or Claude record written under
another compatibility profile, or by an older build whose format reads as one,
reads `Profile changed - run plakd login <account>` with its compatibility
acceptance read on its own, and `plakd status <account>` prints
`credential=profile-changed` and exits 0; `plakd login <account>` replaces it and
says so. A record a newer build wrote reads
`Written by a newer plakd build - use that build, or plakd login <account> to
replace it`, and `plakd status <account>` prints `credential=written-by-newer-build`. The other OAuth accounts and the
API-key rows are printed either way, and one API-key read that fails is an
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
